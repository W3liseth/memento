//! Replay instantané : capture en continu, garde les X dernières minutes, en fait des clips.

#[cfg(windows)]
mod encoder;
mod export;
#[cfg(windows)]
mod loopback;
mod nal;
mod sources;
#[cfg(windows)]
mod stems;
mod store;
#[cfg(windows)]
mod video;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::Mutex;

pub(crate) use export::file_name;
pub use sources::{MonitorInfo, WindowInfo, list_monitors, list_windows};
pub use store::clean_leftovers;

use crate::audio::Roster;
use crate::config::{CaptureConfig, Source};
use crate::overlay::{self, Kind, Notice};
use crate::system;
#[cfg(windows)]
use loopback::{AudioInput, Take};
use sources::{Resolved, Target};
use store::Store;
#[cfg(windows)]
use store::Track;

/// Ce que la capture enregistre en ce moment, pour l'affichage.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveInfo {
    pub source: String,
    /// Programme filmé, si la source en est un.
    pub process: Option<String>,
    pub encoder: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum State {
    #[default]
    Off,
    /// La source est le jeu au premier plan, et il n'y en a pas encore.
    Waiting,
    Starting,
    Running(LiveInfo),
    Failed(String),
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub state: State,
    pub buffered: Duration,
    pub buffer_bytes: u64,
    /// Images réellement encodées pendant la dernière seconde.
    pub measured_fps: f32,
    /// Problème audio non bloquant (micro absent, par exemple).
    pub audio_warning: Option<String>,
    pub saving: bool,
}

#[derive(Clone, Debug)]
pub enum Event {
    Saved { path: PathBuf, duration: Duration },
    SaveFailed(String),
    NothingToSave,
}

enum Command {
    Start,
    Stop,
    Configure(CaptureConfig),
    Clip,
    Quit,
}

/// Compteurs et drapeaux partagés avec les threads d'une session.
pub(crate) struct Session {
    pub config: CaptureConfig,
    pub store: Store,
    pub stop: AtomicBool,
    pub fps_milli: AtomicU32,
    pub live: Mutex<Option<LiveInfo>>,
    pub failure: Mutex<Option<String>>,
    pub audio_warnings: Mutex<[Option<String>; 2]>,
    /// Nom du jeu ou de la fenêtre au premier plan, pour ranger les clips.
    pub subject: Mutex<Option<String>>,
    /// Jeu suivi quand la source est le jeu au premier plan.
    game: Mutex<Option<Resolved>>,
    /// Ce jeu est fermé pour de bon : il n'y a plus rien à enregistrer.
    pub game_over: AtomicBool,
    pub roster: Roster,
}

impl Session {
    pub fn is_stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

pub struct Replay {
    commands: Sender<Command>,
    status: Arc<Mutex<Status>>,
    events: Receiver<Event>,
    thread: Option<JoinHandle<()>>,
}

/// Poignée clonable qui ne sait que déclencher un clip : donnée au thread du raccourci.
#[derive(Clone)]
pub struct ClipTrigger(Sender<Command>);

impl ClipTrigger {
    pub fn fire(&self) {
        let _ = self.0.send(Command::Clip);
    }
}

impl Replay {
    /// `wake` est appelé à chaque événement, pour réveiller l'interface.
    pub fn spawn(
        config: CaptureConfig,
        roster: Roster,
        wake: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let (commands, receiver) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let supervisor = Supervisor {
            config,
            roster,
            status: Arc::clone(&status),
            events: event_tx,
            wake: Box::new(wake),
            running: None,
            retry_at: None,
            watch: None,
            game: None,
            announced: None,
            retired: Vec::new(),
            export: None,
        };
        let thread = std::thread::Builder::new()
            .name("replay".into())
            .spawn(move || supervisor.run(&receiver))
            .context("démarrage du replay")?;
        Ok(Self {
            commands,
            status,
            events,
            thread: Some(thread),
        })
    }

    pub fn status(&self) -> Status {
        self.status.lock().clone()
    }

    pub fn poll_event(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    pub fn trigger(&self) -> ClipTrigger {
        ClipTrigger(self.commands.clone())
    }

    fn send(&self, command: Command) {
        // Le superviseur ne s'arrête qu'à la destruction de Replay.
        let _ = self.commands.send(command);
    }

    pub fn start(&self) {
        self.send(Command::Start);
    }

    pub fn stop(&self) {
        self.send(Command::Stop);
    }

    pub fn configure(&self, config: CaptureConfig) {
        self.send(Command::Configure(config));
    }

    pub fn clip(&self) {
        self.send(Command::Clip);
    }
}

impl Drop for Replay {
    fn drop(&mut self) {
        self.send(Command::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Attente entre deux essais quand la source manque, le temps que le jeu se lance.
const RETRY: Duration = Duration::from_secs(5);

/// Rythme auquel on regarde si un jeu est passé au premier plan.
const LOOK: Duration = Duration::from_secs(1);

/// Attente d'un jeu à enregistrer.
struct Watch {
    next: Instant,
    /// Jeu vu la dernière fois : il doit rester là deux fois de suite, ce qui écarte les
    /// images d'attente.
    seen: Option<Target>,
}

struct Running {
    session: Arc<Session>,
    threads: Vec<JoinHandle<()>>,
}

struct Supervisor {
    config: CaptureConfig,
    roster: Roster,
    status: Arc<Mutex<Status>>,
    events: Sender<Event>,
    wake: Box<dyn Fn() + Send>,
    running: Option<Running>,
    /// Prochain essai après un échec, tant que l'utilisateur veut le tampon.
    retry_at: Option<Instant>,
    /// Présent tant qu'on attend un jeu.
    watch: Option<Watch>,
    /// Dernier jeu enregistré, repris sans attendre qu'il revienne au premier plan.
    game: Option<Resolved>,
    /// Source annoncée en dernier : un simple changement de réglage ne la répète pas.
    announced: Option<String>,
    /// Threads d'export en cours, attendus à la fermeture pour ne pas tronquer un clip.
    retired: Vec<JoinHandle<()>>,
    export: Option<Receiver<Event>>,
}

impl Supervisor {
    fn run(mut self, commands: &Receiver<Command>) {
        loop {
            match commands.recv_timeout(Duration::from_millis(100)) {
                Ok(Command::Start) => self.start(),
                Ok(Command::Stop) => {
                    self.stop();
                    self.announced = None;
                    self.status.lock().state = State::Off;
                }
                Ok(Command::Configure(config)) => self.configure(config),
                Ok(Command::Clip) => self.clip(),
                Ok(Command::Quit) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            self.refresh();
        }
        self.stop();
        for export in self.retired.drain(..) {
            let _ = export.join();
        }
    }

    fn start(&mut self) {
        if self.running.is_some() {
            return;
        }
        self.status.lock().state = State::Starting;
        self.begin();
    }

    /// Lance le tampon, ou l'attente d'un jeu si c'est la source choisie.
    fn begin(&mut self) {
        self.retry_at = None;
        self.watch = None;
        if cfg!(windows) && self.config.source == Source::Auto {
            self.watch = Some(Watch {
                next: Instant::now(),
                seen: None,
            });
        } else {
            self.try_launch();
        }
    }

    /// Lance le tampon dès qu'un jeu est là pour de bon.
    fn look_for_game(&mut self) {
        let now = Instant::now();
        let Some(watch) = self.watch.as_mut().filter(|w| now >= w.next) else {
            return;
        };
        watch.next = now + LOOK;
        let found = sources::game_to_record(&self.roster, self.game.as_ref());
        let target = found.as_ref().map(|game| game.target);
        let seen = std::mem::replace(&mut watch.seen, target);
        if found.is_none() {
            let mut status = self.status.lock();
            if status.state != State::Waiting {
                status.state = State::Waiting;
                drop(status);
                (self.wake)();
            }
            return;
        }
        if target == seen || target == self.game.as_ref().map(|game| game.target) {
            self.game = found;
            self.watch = None;
            self.try_launch();
        }
    }

    fn try_launch(&mut self) {
        match self.launch() {
            Ok(running) => self.running = Some(running),
            Err(e) => self.fail(format!("{e:#}")),
        }
    }

    fn fail(&mut self, reason: String) {
        self.announced = None;
        self.status.lock().state = State::Failed(reason);
        // Ailleurs que sous Windows, réessayer n'y changerait rien.
        self.retry_at = cfg!(windows).then(|| Instant::now() + RETRY);
    }

    #[cfg(unix)]
    fn launch(&self) -> Result<Running> {
        Err(system::unavailable("Enregistrement"))
    }

    #[cfg(windows)]
    fn launch(&self) -> Result<Running> {
        let retention = Duration::from_secs(u64::from(self.config.duration_secs));
        let session = Arc::new(Session {
            store: Store::create(&system::buffer_dir(), retention)?,
            config: self.config.clone(),
            stop: AtomicBool::new(false),
            fps_milli: AtomicU32::new(0),
            live: Mutex::new(None),
            failure: Mutex::new(None),
            audio_warnings: Mutex::new([None, None]),
            subject: Mutex::new(None),
            game: Mutex::new(self.game.clone()),
            game_over: AtomicBool::new(false),
            roster: self.roster.clone(),
        });
        let mut running = Running {
            session: Arc::clone(&session),
            threads: Vec::with_capacity(4),
        };
        let video = Arc::clone(&session);
        running.threads.push(
            std::thread::Builder::new()
                .name("capture-video".into())
                .spawn(move || {
                    if let Err(e) = video::run(&video) {
                        *video.failure.lock() = Some(format!("{e:#}"));
                    }
                })?,
        );
        let inputs = [
            (
                self.config.record_system_audio,
                AudioInput::System,
                Track::System,
            ),
            (self.config.record_mic, AudioInput::Microphone, Track::Mic),
        ];
        for (index, (enabled, input, track)) in inputs.into_iter().enumerate() {
            if !enabled {
                continue;
            }
            let audio = Arc::clone(&session);
            let take = Take {
                input,
                track,
                warning: Some(index),
                stop: Arc::new(AtomicBool::new(false)),
            };
            running.threads.push(
                std::thread::Builder::new()
                    .name("capture-audio".into())
                    .spawn(move || loopback::run(&audio, &take))?,
            );
        }
        if self.config.record_system_audio {
            let apps = Arc::clone(&session);
            running.threads.push(
                std::thread::Builder::new()
                    .name("capture-apps".into())
                    .spawn(move || stems::run(&apps))?,
            );
        }
        Ok(running)
    }

    fn stop(&mut self) {
        self.retry_at = None;
        self.watch = None;
        if let Some(running) = self.running.take() {
            running.session.stop.store(true, Ordering::Relaxed);
            self.game = running.session.game.lock().take();
            for thread in running.threads {
                let _ = thread.join();
            }
        }
        let mut status = self.status.lock();
        status.buffered = Duration::ZERO;
        status.buffer_bytes = 0;
        status.measured_fps = 0.0;
        status.audio_warning = None;
    }

    fn configure(&mut self, config: CaptureConfig) {
        let old = std::mem::replace(&mut self.config, config);
        let new = &self.config;
        let same_stream = old.source == new.source
            && old.quality == new.quality
            && old.resolution == new.resolution
            && old.fps == new.fps
            && old.record_system_audio == new.record_system_audio
            && old.record_mic == new.record_mic
            && old.show_cursor == new.show_cursor;
        let Some(running) = &self.running else {
            // La nouvelle source est peut-être la bonne : inutile d'attendre.
            let other_source = old.source != new.source;
            if self.retry_at.is_some() || (self.watch.is_some() && other_source) {
                self.start();
            }
            return;
        };
        if same_stream {
            // Changer la durée ne coûte rien : le tampon déjà rempli est conservé.
            running
                .session
                .store
                .set_retention(Duration::from_secs(u64::from(new.duration_secs)));
        } else {
            self.stop();
            self.start();
        }
    }

    fn clip(&mut self) {
        if self.export.is_some() {
            return;
        }
        let Some(running) = &self.running else {
            self.emit(Event::NothingToSave);
            return;
        };
        let session = Arc::clone(&running.session);
        let config = self.config.clone();
        let pressed = system::now_ticks();
        let (sender, receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("export-clip".into())
            .spawn(move || {
                let event = match export::save_clip(&session, &config, pressed) {
                    Ok(Some((path, duration))) => Event::Saved { path, duration },
                    Ok(None) => Event::NothingToSave,
                    Err(e) => Event::SaveFailed(format!("{e:#}")),
                };
                let _ = sender.send(event);
            });
        match spawned {
            Ok(thread) => {
                self.retired.push(thread);
                self.export = Some(receiver);
                self.status.lock().saving = true;
                let title = "Enregistrement du clip…";
                self.announce(Kind::Working, title, String::new(), false);
            }
            Err(e) => self.emit(Event::SaveFailed(e.to_string())),
        }
    }

    /// Prévient par-dessus le jeu, si l'utilisateur le veut.
    fn announce(&self, kind: Kind, title: &str, detail: String, over_memento: bool) {
        if self.config.overlay {
            overlay::show(Notice {
                kind,
                title: title.to_owned(),
                detail,
                over_memento,
            });
        }
    }

    fn emit(&self, event: Event) {
        match &event {
            Event::Saved { path, duration } => {
                let game = path.parent().and_then(|dir| dir.file_name());
                let game = game.map(|g| g.to_string_lossy()).unwrap_or_default();
                let seconds = duration.as_secs_f64().round() as u64;
                let detail = format!("{game} · {}:{:02}", seconds / 60, seconds % 60);
                self.announce(Kind::Done, "Clip enregistré", detail, false);
            }
            Event::SaveFailed(reason) => {
                self.announce(Kind::Failed, "Clip perdu", reason.clone(), false);
            }
            Event::NothingToSave => {
                let detail = if self.watch.is_some() {
                    "Le tampon attend un jeu"
                } else {
                    "Le tampon est en pause ou vide"
                };
                self.announce(Kind::Failed, "Rien à garder", detail.to_owned(), false);
            }
        }
        let _ = self.events.send(event);
        (self.wake)();
    }

    fn refresh(&mut self) {
        let finished = match self.export.as_ref().map(Receiver::try_recv) {
            Some(Ok(event)) => Some(event),
            // Le thread a disparu sans répondre : panique dans l'export.
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                Some(Event::SaveFailed("l'export s'est interrompu".into()))
            }
            Some(Err(mpsc::TryRecvError::Empty)) | None => None,
        };
        if let Some(event) = finished {
            self.export = None;
            self.retired.retain(|t| !t.is_finished());
            self.status.lock().saving = false;
            if self.config.chime && matches!(event, Event::Saved { .. }) {
                crate::sound::play_chime();
            }
            self.emit(event);
        }

        // L'échec reste affiché pendant l'essai, pour que le message ne clignote pas.
        if self.retry_at.is_some_and(|at| Instant::now() >= at) {
            self.begin();
        }
        self.look_for_game();
        let Some(running) = &self.running else { return };
        let session = Arc::clone(&running.session);
        let failure = session.failure.lock().take();
        if let Some(failure) = failure {
            self.stop();
            self.fail(failure);
            (self.wake)();
            return;
        }
        if session.game_over.load(Ordering::Relaxed) {
            self.stop();
            self.announced = None;
            self.start();
            (self.wake)();
            return;
        }
        let live = session.live.lock().clone();
        if let Some(live) = &live
            && self.announced.as_ref() != Some(&live.source)
        {
            self.announced = Some(live.source.clone());
            self.announce(Kind::Done, "Tampon actif", live.source.clone(), true);
            (self.wake)();
        }
        let (buffered, buffer_bytes) = session.store.usage();
        let mut status = self.status.lock();
        status.buffered = buffered;
        status.buffer_bytes = buffer_bytes;
        status.measured_fps = session.fps_milli.load(Ordering::Relaxed) as f32 / 1000.0;
        status.audio_warning = session
            .audio_warnings
            .lock()
            .iter()
            .flatten()
            .next()
            .cloned();
        if let Some(live) = live {
            status.state = State::Running(live);
        }
    }
}

/// Dort jusqu'à `deadline` si elle est à venir.
pub(crate) fn sleep_until(deadline: Instant) {
    let now = Instant::now();
    if deadline > now {
        std::thread::sleep(deadline - now);
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command as Program, Stdio};

    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::{HSTRING, w};

    use super::*;
    use crate::config::{Quality, Resolution};

    const TITLE: &str = "Essai : le jeu";

    /// Programme rangé dans un dossier de jeux, avec une fenêtre derrière toutes les autres.
    struct FakeGame {
        program: Child,
        window: isize,
    }

    impl FakeGame {
        fn open(folder: &std::path::Path) -> Self {
            let folder = folder.join("steamapps/common/Essai");
            std::fs::create_dir_all(&folder).expect("dossier");
            let exe = folder.join("FauxJeu.exe");
            std::fs::copy(std::env::current_exe().expect("programme"), &exe).expect("copie");
            let mut program = Program::new(exe)
                .args(["--ignored", "--nocapture", "--exact"])
                .arg("capture::tests::a_fake_game")
                .stdout(Stdio::piped())
                .spawn()
                .expect("faux jeu");
            let output = BufReader::new(program.stdout.take().expect("sortie"));
            let window = output
                .lines()
                .map_while(Result::ok)
                .find_map(|line| line.split_once("fenêtre=")?.1.parse().ok())
                .expect("fenêtre du faux jeu");
            Self { program, window }
        }

        fn close(&mut self) {
            let _ = self.program.kill();
            let _ = self.program.wait();
        }
    }

    impl Drop for FakeGame {
        fn drop(&mut self) {
            self.close();
        }
    }

    #[test]
    #[ignore = "lancé par a_game_starts_and_stops_the_buffer"]
    fn a_fake_game() {
        // SAFETY: fenêtre d'une classe de Windows, dont ce thread traite les messages.
        unsafe {
            let window = CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                &HSTRING::from(TITLE),
                WS_OVERLAPPEDWINDOW,
                60,
                60,
                1000,
                640,
                None,
                None,
                None,
                None,
            )
            .expect("fenêtre");
            let behind = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW;
            SetWindowPos(window, Some(HWND_BOTTOM), 0, 0, 0, 0, behind).expect("affichage");
            println!("\nfenêtre={}", window.0 as isize);
            // Ne survit pas à un essai interrompu.
            let end = Instant::now() + Duration::from_secs(90);
            let mut message = MSG::default();
            while Instant::now() < end {
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    }

    fn wait_for(what: &str, limit: u64, mut ready: impl FnMut() -> bool) -> Duration {
        let started = Instant::now();
        while !ready() {
            assert!(started.elapsed() < Duration::from_secs(limit), "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
        started.elapsed()
    }

    fn clip(replay: &Replay) -> Event {
        replay.clip();
        let mut event = None;
        wait_for("réponse au clip", 20, || {
            event = replay.poll_event();
            event.is_some()
        });
        event.expect("événement")
    }

    #[test]
    #[ignore = "demande une carte graphique et MEMENTO_DATA_DIR"]
    fn a_game_starts_and_stops_the_buffer() {
        let data = PathBuf::from(std::env::var_os("MEMENTO_DATA_DIR").expect("MEMENTO_DATA_DIR"));
        let mut config = CaptureConfig {
            quality: Quality::High,
            resolution: Resolution::P720,
            fps: 30,
            record_system_audio: false,
            record_mic: false,
            chime: false,
            overlay: false,
            clips_dir: data.join("clips"),
            ..CaptureConfig::default()
        };
        assert_eq!(config.source, Source::Auto);
        let front = |window| sources::PRETENDED_FRONT.store(window, Ordering::Relaxed);
        let replay = Replay::spawn(config.clone(), Roster::default(), || {}).expect("replay");
        let live = || match replay.status().state {
            State::Running(live) => Some(live),
            State::Failed(reason) => panic!("{reason}"),
            _ => None,
        };
        let waiting = || replay.status().state == State::Waiting;

        replay.start();
        wait_for("attente d'un jeu", 3, waiting);
        assert!(matches!(clip(&replay), Event::NothingToSave));

        let mut game = FakeGame::open(&data);
        std::thread::sleep(Duration::from_millis(2500));
        assert!(waiting(), "le jeu n'est pas encore au premier plan");

        front(game.window);
        let delay = wait_for("démarrage avec le jeu", 10, || live().is_some());
        println!("démarré en {delay:?} : {:?}", live());
        let seen = live().expect("tampon");
        assert_eq!(seen.source, TITLE);
        assert_eq!(seen.process.as_deref(), Some("FauxJeu.exe"));
        assert_eq!(seen.height, 720);

        front(0);
        std::thread::sleep(Duration::from_millis(2500));
        assert!(live().is_some(), "quitter le jeu des yeux garde le tampon");

        config.fps = 60;
        replay.configure(config.clone());
        wait_for("reprise sans revenir au jeu", 10, || {
            live().is_some_and(|live| live.fps == 60)
        });
        std::thread::sleep(Duration::from_secs(2));
        let Event::Saved { path, duration } = clip(&replay) else {
            panic!("clip refusé");
        };
        println!("{} · {duration:?}", path.display());
        assert!(
            path.parent()
                .is_some_and(|dir| dir.ends_with(file_name(TITLE)))
        );
        assert!(duration > Duration::from_secs(1));

        game.close();
        std::thread::sleep(Duration::from_secs(4));
        assert!(
            matches!(clip(&replay), Event::Saved { .. }),
            "fin de partie"
        );
        let delay = wait_for("arrêt avec le jeu", 15, waiting);
        println!("arrêté en {delay:?}");
        assert!(replay.status().buffered.is_zero());

        config.source = Source::Monitor {
            device: list_monitors()[0].device.clone(),
        };
        replay.configure(config);
        wait_for("un écran démarre aussitôt", 10, || live().is_some());
    }
}
