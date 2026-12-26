//! Lecteur de clips. Un thread décode les images en avance, un autre joue le son et tient
//! l'horloge ; l'interface ne fait que prendre l'image due.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use parking_lot::{Condvar, Mutex};

use super::mp4::{Kind, Movie};
use super::picture::Film;
pub(crate) use super::picture::Picture;
use super::sound::{Layout, Mixdown};
use super::speaker;
pub(crate) use super::survey::{STRIP, Survey};
use crate::system::{MediaSession, TICKS_PER_SECOND, now_ticks};

/// Images décodées d'avance pendant la lecture.
const AHEAD: usize = 5;
/// Attente maximale de l'image avant de lancer le son après un saut.
const PICTURE_PATIENCE: Duration = Duration::from_millis(700);

type Wake = Arc<dyn Fn() + Send + Sync>;

/// Ce que l'on sait d'un clip une fois ouvert.
pub(crate) struct Info {
    pub duration: i64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Instants d'affichage, triés.
    pub frames: Vec<i64>,
    /// Pistes réglables, dans l'ordre des volumes.
    pub tracks: Vec<String>,
    pub survey: Arc<Survey>,
}

pub(crate) enum Event {
    PictureSaved(PathBuf),
    Failed(String),
}

#[derive(Clone)]
struct Control {
    playing: bool,
    /// Augmente à chaque saut : tout ce qui date d'avant est périmé.
    epoch: u64,
    view: (u32, u32),
    gains: Vec<f32>,
    volume: f32,
    snapshot: Option<PathBuf>,
    quit: bool,
}

/// Position dans le film, qui avance seule depuis `since` pendant la lecture.
struct Clock {
    position: i64,
    since: Option<i64>,
}

struct Frame {
    epoch: u64,
    time: i64,
    /// Première image après un saut : à montrer sans attendre son heure.
    first: bool,
    picture: Picture,
}

enum Stage {
    Loading,
    Ready(Arc<Info>),
    Failed(String),
}

struct Shared {
    control: Mutex<Control>,
    changed: Condvar,
    clock: Mutex<Clock>,
    frames: Mutex<VecDeque<Frame>>,
    /// Dernier saut dont l'image est prête.
    pictured: Mutex<u64>,
    stage: Mutex<Stage>,
    events: Mutex<Vec<Event>>,
    wake: Wake,
}

impl Shared {
    fn position(&self) -> i64 {
        let clock = self.clock.lock();
        clock.position + clock.since.map_or(0, |since| now_ticks() - since)
    }

    fn fail(&self, error: &anyhow::Error) {
        self.events.lock().push(Event::Failed(format!("{error:#}")));
        (self.wake)();
    }
}

pub(crate) struct Player {
    shared: Arc<Shared>,
}

impl Player {
    /// Ouvre un clip en arrière-plan ; `wake` est appelé dès qu'il y a du nouveau.
    pub fn open(path: &Path, volume: f32, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let shared = Arc::new(Shared {
            control: Mutex::new(Control {
                playing: false,
                epoch: 1,
                view: (1280, 720),
                gains: Vec::new(),
                volume,
                snapshot: None,
                quit: false,
            }),
            changed: Condvar::new(),
            clock: Mutex::new(Clock {
                position: 0,
                since: None,
            }),
            frames: Mutex::default(),
            pictured: Mutex::new(0),
            stage: Mutex::new(Stage::Loading),
            events: Mutex::default(),
            wake: Arc::new(wake),
        });
        let (path, thread_shared) = (path.to_owned(), Arc::clone(&shared));
        let spawned = std::thread::Builder::new()
            .name("lecteur-image".into())
            .spawn(move || {
                if let Err(e) = run_pictures(&path, &thread_shared) {
                    *thread_shared.stage.lock() = Stage::Failed(format!("{e:#}"));
                    (thread_shared.wake)();
                }
            });
        if let Err(e) = spawned {
            *shared.stage.lock() = Stage::Failed(e.to_string());
        }
        Self { shared }
    }

    pub fn info(&self) -> Option<Arc<Info>> {
        match &*self.shared.stage.lock() {
            Stage::Ready(info) => Some(Arc::clone(info)),
            Stage::Loading | Stage::Failed(_) => None,
        }
    }

    pub fn failure(&self) -> Option<String> {
        match &*self.shared.stage.lock() {
            Stage::Failed(reason) => Some(reason.clone()),
            Stage::Loading | Stage::Ready(_) => None,
        }
    }

    fn duration(&self) -> i64 {
        self.info().map_or(0, |i| i.duration)
    }

    pub fn position(&self) -> i64 {
        self.shared.position().clamp(0, self.duration())
    }

    pub fn is_playing(&self) -> bool {
        self.shared.control.lock().playing
    }

    pub fn play(&self) {
        let mut control = self.shared.control.lock();
        if !control.playing {
            control.playing = true;
            self.shared.changed.notify_all();
        }
    }

    pub fn pause(&self) {
        let mut control = self.shared.control.lock();
        if control.playing {
            control.playing = false;
            let position = self.shared.position();
            *self.shared.clock.lock() = Clock {
                position,
                since: None,
            };
            self.shared.changed.notify_all();
        }
    }

    pub fn seek(&self, ticks: i64) {
        let ticks = ticks.clamp(0, self.duration());
        let mut control = self.shared.control.lock();
        control.epoch += 1;
        *self.shared.clock.lock() = Clock {
            position: ticks,
            since: None,
        };
        self.shared.changed.notify_all();
    }

    /// Met en pause et avance (ou recule) d'un nombre d'images.
    pub fn step(&self, frames: isize) {
        self.pause();
        let Some(info) = self.info() else { return };
        let current = info
            .frames
            .partition_point(|&t| t <= self.position() + 2)
            .saturating_sub(1);
        let target = current
            .saturating_add_signed(frames)
            .min(info.frames.len().saturating_sub(1));
        if let Some(&time) = info.frames.get(target) {
            self.seek(time);
        }
    }

    pub fn set_gains(&self, gains: &[f32]) {
        gains.clone_into(&mut self.shared.control.lock().gains);
    }

    pub fn set_volume(&self, volume: f32) {
        self.shared.control.lock().volume = volume;
    }

    /// Taille d'affichage en pixels physiques : inutile de rapatrier plus grand.
    pub fn set_view(&self, view: (u32, u32)) {
        let mut control = self.shared.control.lock();
        if control.view != view {
            control.view = view;
            self.shared.changed.notify_all();
        }
    }

    /// Enregistre l'image affichée en PNG, à la taille d'origine.
    pub fn save_picture(&self, path: PathBuf) {
        self.shared.control.lock().snapshot = Some(path);
        self.shared.changed.notify_all();
    }

    pub fn poll_event(&self) -> Option<Event> {
        self.shared.events.lock().pop()
    }

    /// Image à montrer maintenant, si elle a changé.
    pub fn take_picture(&self) -> Option<Picture> {
        let epoch = self.shared.control.lock().epoch;
        let position = self.shared.position();
        let mut frames = self.shared.frames.lock();
        let mut due = None;
        while let Some(frame) = frames.front() {
            // Pendant un déplacement rapide, une image périmée vaut mieux qu'une image figée.
            let outdated = frame.epoch < epoch;
            if !frame.first && !outdated && frame.time > position {
                break;
            }
            let frame = frames.pop_front()?;
            if frame.first || !outdated {
                due = Some(frame.picture);
            }
        }
        drop(frames);
        if due.is_some() {
            self.shared.changed.notify_all();
        }
        due
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // Les threads finissent seuls : attendre une image en cours figerait l'interface.
        self.shared.control.lock().quit = true;
        self.shared.changed.notify_all();
        if let Stage::Ready(info) = &*self.shared.stage.lock() {
            info.survey.cancel();
        }
    }
}

fn run_pictures(path: &Path, shared: &Arc<Shared>) -> Result<()> {
    let _codecs = MediaSession::start()?;
    let movie = Arc::new(Movie::open(path)?);
    let mut film = Film::open(path, &movie)?;
    let info = Arc::new(describe(path, &movie, shared)?);
    shared.control.lock().gains = vec![1.0; info.tracks.len()];
    *shared.stage.lock() = Stage::Ready(Arc::clone(&info));
    (shared.wake)();

    let (sound_shared, sound_path) = (Arc::clone(shared), path.to_owned());
    std::thread::Builder::new()
        .name("lecteur-son".into())
        .spawn(move || run_sound(&sound_path, &movie, info.duration, &sound_shared))?;

    let mut seen_epoch = 0;
    let mut seen_view = (0, 0);
    let mut last_queued = i64::MIN;
    let mut at_end = false;
    loop {
        // Attend d'avoir quelque chose à faire.
        let control = {
            let mut control = shared.control.lock();
            loop {
                let room = control.playing && !at_end && shared.frames.lock().len() < AHEAD;
                if control.quit {
                    return Ok(());
                }
                if control.epoch != seen_epoch
                    || control.view != seen_view
                    || control.snapshot.is_some()
                    || room
                {
                    break;
                }
                shared
                    .changed
                    .wait_for(&mut control, Duration::from_millis(100));
            }
            let current = control.clone();
            control.snapshot = None;
            current
        };

        if let Some(target) = &control.snapshot {
            let saved = film
                .seek(shared.position())
                .and_then(|_| film.picture(film.size()))
                .and_then(|picture| write_png(target, &picture));
            match saved {
                Ok(()) => {
                    let event = Event::PictureSaved(target.clone());
                    shared.events.lock().push(event);
                    (shared.wake)();
                }
                Err(e) => shared.fail(&e.context("image non enregistrée")),
            }
        }
        if control.epoch != seen_epoch || control.view != seen_view {
            let jumped = control.epoch != seen_epoch;
            seen_epoch = control.epoch;
            seen_view = control.view;
            at_end = false;
            let time = film.seek(shared.position())?;
            if let Some(time) = time {
                let picture = film.picture(seen_view)?;
                let mut frames = shared.frames.lock();
                frames.clear();
                frames.push_back(Frame {
                    epoch: seen_epoch,
                    time,
                    first: true,
                    picture,
                });
                last_queued = time;
            }
            if jumped {
                *shared.pictured.lock() = seen_epoch;
            }
            (shared.wake)();
            continue;
        }
        if control.playing && !at_end {
            if !film.advance()? {
                at_end = true;
                continue;
            }
            let time = film.time().unwrap_or(last_queued);
            // En retard : décoder suffit, inutile de convertir une image déjà passée.
            let late = time < shared.position() - TICKS_PER_SECOND / 20;
            if time <= last_queued || (late && !shared.frames.lock().is_empty()) {
                continue;
            }
            let picture = film.picture(seen_view)?;
            last_queued = time;
            shared.frames.lock().push_back(Frame {
                epoch: seen_epoch,
                time,
                first: false,
                picture,
            });
        }
    }
}

fn describe(path: &Path, movie: &Arc<Movie>, shared: &Arc<Shared>) -> Result<Info> {
    let track = movie
        .video()
        .context("ce fichier ne contient pas d'image")?;
    let mut frames: Vec<i64> = track
        .samples
        .iter()
        .map(|s| track.to_ticks(s.time + i64::from(s.shift)))
        .collect();
    frames.sort_unstable();
    let duration = track.to_ticks(track.end);
    ensure!(duration > 0, "vidéo vide");
    // Une coupe commence avant le premier instant montré : ces images restent cachées.
    let hidden = frames.partition_point(|&t| t < 0);
    if frames.get(hidden).is_none_or(|&t| t > 0) && hidden > 0 {
        frames[hidden - 1] = 0;
        frames.drain(..hidden - 1);
    } else {
        frames.drain(..hidden);
    }
    let Kind::Video { width, height } = track.kind else {
        anyhow::bail!("piste vidéo inattendue");
    };
    Ok(Info {
        duration,
        width,
        height,
        fps: frames.len() as f64 * TICKS_PER_SECOND as f64 / duration as f64,
        frames,
        tracks: Layout::of(movie)
            .stems
            .iter()
            .map(|t| t.name.clone())
            .collect(),
        survey: Survey::start(path, movie, duration, &shared.wake),
    })
}

fn write_png(path: &Path, picture: &Picture) -> Result<()> {
    let file = File::create(path).with_context(|| format!("création de {}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), picture.width, picture.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&picture.rgba)?;
    writer.finish()?;
    Ok(())
}

fn run_sound(path: &Path, movie: &Movie, duration: i64, shared: &Shared) {
    let _codecs = MediaSession::start();
    let mut mixdown = Mixdown::open(path, movie).ok().filter(|m| !m.is_empty());
    if mixdown.is_none() && movie.audio().next().is_some() {
        let e = anyhow::anyhow!("lecture sans son : seul l'AAC stéréo à 48 kHz est pris en charge");
        shared.fail(&e);
    }
    loop {
        let epoch = {
            let mut control = shared.control.lock();
            while !control.playing && !control.quit {
                shared.changed.wait(&mut control);
            }
            if control.quit {
                return;
            }
            control.epoch
        };
        let patience = Instant::now() + PICTURE_PATIENCE;
        while *shared.pictured.lock() < epoch && Instant::now() < patience {
            std::thread::sleep(Duration::from_millis(2));
        }
        let run = Run {
            shared,
            epoch,
            from: shared.clock.lock().position,
            duration,
        };
        let heard = match &mut mixdown {
            Some(mixdown) => run.with_device(mixdown),
            None => run.without_device(),
        };
        if let Err(e) = heard {
            shared.fail(&e.context("lecture sans son"));
            mixdown = None;
        }
    }
}

/// Une lecture ininterrompue, d'un saut ou d'une reprise jusqu'à la pause suivante.
struct Run<'a> {
    shared: &'a Shared,
    epoch: u64,
    from: i64,
    duration: i64,
}

impl Run<'_> {
    fn is_current(&self) -> bool {
        let control = self.shared.control.lock();
        control.playing && !control.quit && control.epoch == self.epoch
    }

    /// Recale l'horloge sur le son réellement sorti. Rend `false` quand il faut s'arrêter.
    fn follow(&self, position: i64) -> bool {
        let mut control = self.shared.control.lock();
        if !control.playing || control.quit || control.epoch != self.epoch {
            return false;
        }
        let ended = position >= self.duration;
        *self.shared.clock.lock() = Clock {
            position: position.min(self.duration),
            since: (!ended).then(now_ticks),
        };
        if ended {
            control.playing = false;
            (self.shared.wake)();
        }
        !ended
    }

    fn without_device(&self) -> Result<()> {
        let started = Instant::now();
        while self.follow(self.from + (started.elapsed().as_nanos() / 100) as i64) {
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    fn with_device(&self, mixdown: &mut Mixdown) -> Result<()> {
        mixdown.seek(self.from)?;
        speaker::play(
            &mut |samples| {
                let (gains, volume) = {
                    let control = self.shared.control.lock();
                    (control.gains.clone(), control.volume)
                };
                mixdown.read(&gains, volume, samples)
            },
            &|played| self.follow(self.from + played),
            &|| self.is_current(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::cut::{self, Cut};
    use super::*;

    fn clip() -> PathBuf {
        PathBuf::from(std::env::var("MEMENTO_TEST_CLIP").expect("MEMENTO_TEST_CLIP"))
    }

    fn opened(path: &Path) -> (Player, Arc<Info>) {
        let player = Player::open(path, 0.0, || {});
        let started = Instant::now();
        loop {
            if let Some(info) = player.info() {
                return (player, info);
            }
            assert_eq!(player.failure(), None);
            assert!(started.elapsed() < Duration::from_secs(10), "ouverture");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn wait_picture(player: &Player) -> Picture {
        let started = Instant::now();
        loop {
            if let Some(picture) = player.take_picture() {
                return picture;
            }
            assert!(started.elapsed() < Duration::from_secs(5), "image");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    #[ignore = "a besoin d'un clip (MEMENTO_TEST_CLIP) et d'une carte graphique"]
    fn a_clip_plays_in_time_and_seeks_exactly() {
        let started = Instant::now();
        let (player, info) = opened(&clip());
        // La plus grande image à rapatrier : le plein écran.
        player.set_view((info.width, info.height));
        wait_picture(&player);
        println!(
            "ouvert en {:?} : {} s, {:.2} i/s, pistes {:?}",
            started.elapsed(),
            info.duration as f64 / 1e7,
            info.fps,
            info.tracks
        );

        for seconds in [4.0, 1.7, 5.9, 0.0] {
            let started = Instant::now();
            player.seek((seconds * 1e7) as i64);
            let epoch = player.shared.control.lock().epoch;
            while *player.shared.pictured.lock() < epoch {
                std::thread::sleep(Duration::from_millis(1));
            }
            let picture = wait_picture(&player);
            println!(
                "saut à {seconds} s : {:?}, {}x{}",
                started.elapsed(),
                picture.width,
                picture.height
            );
        }

        player.step(1);
        assert_eq!(player.position(), info.frames[1]);
        player.step(3);
        player.step(-2);
        assert_eq!(player.position(), info.frames[2]);
        player.seek(0);
        wait_picture(&player);

        player.play();
        let started = Instant::now();
        let mut shown = 0;
        while started.elapsed() < Duration::from_secs(4) {
            shown += usize::from(player.take_picture().is_some());
            std::thread::sleep(Duration::from_millis(2));
        }
        let position = player.position() as f64 / 1e7;
        println!("4 s de lecture : position {position:.3} s, {shown} images montrées");
        player.pause();
        let rest = player.position();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(player.position(), rest);
        assert!((3.7..4.05).contains(&position));
        assert!(shown as f64 > position * info.fps * 0.95);

        player.seek(info.duration - TICKS_PER_SECOND / 2);
        player.play();
        std::thread::sleep(Duration::from_millis(1100));
        assert!(!player.is_playing());
        assert_eq!(player.position(), info.duration);

        for (name, peaks) in info.tracks.iter().zip(&info.survey.peaks) {
            let peaks = peaks.lock();
            println!(
                "{name} : {} paquets, crête {:.4}",
                peaks.len(),
                Survey::peak(&peaks, 0, info.duration)
            );
        }
        println!("pellicule : {} images", info.survey.strip.lock().len());
        while let Some(event) = player.poll_event() {
            if let Event::Failed(reason) = event {
                panic!("{reason}");
            }
        }
    }

    /// Écrit des images et des coupes à comparer avec ffmpeg.
    #[test]
    #[ignore = "a besoin d'un clip (MEMENTO_TEST_CLIP) et d'une carte graphique"]
    fn cuts_and_pictures_are_written() {
        let out = PathBuf::from(std::env::var("MEMENTO_TEST_OUT").expect("MEMENTO_TEST_OUT"));
        let source = clip();
        let (from, to) = (17_000_000, 42_000_000);
        let (player, info) = opened(&source);
        let count = info.tracks.len();
        player.seek(from);
        player.save_picture(out.join("image_source.png"));
        let mut gains = vec![1.0; count];
        let started = Instant::now();
        let save = |name: &str, gains: &[f32]| {
            let target = out.join(name);
            let cut = Cut {
                from,
                to,
                gains: gains.to_vec(),
            };
            cut::save(&source, &cut, &target, &mut |_| true).expect("coupe");
            target
        };
        let plain = save("coupe.mp4", &gains);
        if let Some(first) = gains.first_mut() {
            *first = 0.0;
        }
        save("coupe_volumes.mp4", &gains);
        println!("deux coupes en {:?}", started.elapsed());

        let (cut_player, cut_info) = opened(&plain);
        assert!(
            (cut_info.duration - (to - from)).abs() < 400_000,
            "{}",
            cut_info.duration
        );
        assert_eq!(cut_info.frames[0], 0);
        cut_player.seek(0);
        cut_player.save_picture(out.join("image_coupe.png"));
        for player in [&player, &cut_player] {
            let started = Instant::now();
            loop {
                match player.poll_event() {
                    Some(Event::PictureSaved(_)) => break,
                    Some(Event::Failed(reason)) => panic!("{reason}"),
                    None => assert!(started.elapsed() < Duration::from_secs(5)),
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}
