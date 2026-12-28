//! Replay instantané : capture en continu, garde les X dernières minutes, en fait des clips.

mod export;
mod loopback;
mod nal;
mod sources;
mod stems;
mod store;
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
#[cfg(target_os = "linux")]
pub(crate) use video::forget_choice;

use crate::audio::Roster;
use crate::config::{CaptureConfig, Source};
use crate::overlay::{self, Kind, Notice};
use crate::system;
use loopback::{AudioInput, Take};
use sources::{Resolved, Target};
use store::{Store, Track};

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
    Failed {
        reason: String,
        /// Un nouvel essai suivra de lui-même.
        retry: bool,
    },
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
    pub failure: Mutex<Option<anyhow::Error>>,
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
        if self.config.source == Source::Auto {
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
            Err(e) => self.fail(&e),
        }
    }

    fn fail(&mut self, reason: &anyhow::Error) {
        self.announced = None;
        let retry = !is_final(reason);
        self.status.lock().state = State::Failed {
            reason: format!("{reason:#}"),
            retry,
        };
        self.retry_at = retry.then(|| Instant::now() + RETRY);
    }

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
                        *video.failure.lock() = Some(e);
                    }
                })?,
        );
        self.record_sound(&session, &mut running.threads)?;
        Ok(running)
    }

    fn record_sound(
        &self,
        session: &Arc<Session>,
        threads: &mut Vec<JoinHandle<()>>,
    ) -> Result<()> {
        let inputs = [
            // Linux additionne les applications : l'écho d'une sortie contiendrait aussi ce que
            // Memento y joue.
            #[cfg(not(target_os = "linux"))]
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
            let audio = Arc::clone(session);
            let take = Take {
                input,
                track,
                warning: Some(index),
                stop: Arc::new(AtomicBool::new(false)),
            };
            threads.push(
                std::thread::Builder::new()
                    .name("capture-audio".into())
                    .spawn(move || loopback::run(&audio, &take))?,
            );
        }
        if self.config.record_system_audio {
            let apps = Arc::clone(session);
            threads.push(
                std::thread::Builder::new()
                    .name("capture-apps".into())
                    .spawn(move || stems::run(&apps))?,
            );
        }
        Ok(())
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
        let other_source = old.source != new.source;
        let same_stream = !other_source
            && old.quality == new.quality
            && old.resolution == new.resolution
            && old.fps == new.fps
            && old.record_system_audio == new.record_system_audio
            && old.record_mic == new.record_mic
            && old.show_cursor == new.show_cursor;
        let Some(running) = &self.running else {
            if other_source {
                self.game = None;
            }
            // La nouvelle source est peut-être la bonne : inutile d'attendre.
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
            if other_source {
                // Sa fenêtre existe encore : elle passerait pour celle que l'utilisateur choisit.
                self.game = None;
            }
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
            self.fail(&failure);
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

/// L'utilisateur a refusé, ou arrêté lui-même : réessayer irait contre lui, sans fin.
fn is_final(reason: &anyhow::Error) -> bool {
    #[cfg(target_os = "linux")]
    return reason.is::<system::portal::Declined>();
    #[cfg(target_os = "macos")]
    return reason.is::<video::Stopped>();
    #[cfg(windows)]
    {
        let _ = reason;
        false
    }
}

/// Dort jusqu'à `deadline` si elle est à venir.
pub(crate) fn sleep_until(deadline: Instant) {
    let now = Instant::now();
    if deadline > now {
        std::thread::sleep(deadline - now);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command as Program, Stdio};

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

    /// Met une fenêtre au premier plan, sans jamais prendre le focus de l'utilisateur.
    #[cfg(not(target_os = "linux"))]
    fn front(window: isize) {
        sources::PRETENDED_FRONT.store(window, Ordering::Relaxed);
    }

    /// L'essai tient le rôle du gestionnaire de fenêtres, absent de son serveur X.
    #[cfg(target_os = "linux")]
    fn front(window: isize) {
        use x11rb::protocol::xproto::{AtomEnum, PropMode};
        use x11rb::wrapper::ConnectionExt as _;
        let desk = system::x11::Desk::shared().expect("serveur X");
        let (kind, property) = (AtomEnum::WINDOW, desk.atoms._NET_ACTIVE_WINDOW);
        let set = desk.conn.change_property32(
            PropMode::REPLACE,
            desk.root,
            property,
            kind,
            &[window as u32],
        );
        set.expect("question").check().expect("premier plan");
    }

    #[test]
    #[ignore = "lancé par a_game_starts_and_stops_the_buffer"]
    pub(crate) fn a_fake_game() {
        // Ne survit pas à un essai interrompu.
        fake_game(Instant::now() + Duration::from_secs(90));
    }

    #[cfg(windows)]
    fn fake_game(end: Instant) {
        use ::windows::Win32::UI::WindowsAndMessaging::*;
        use ::windows::core::{HSTRING, w};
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
            let mut message = MSG::default();
            while Instant::now() < end {
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    }

    /// Fenêtre rouge, dont le haut change sans cesse.
    #[cfg(target_os = "linux")]
    fn fake_game(end: Instant) {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::*;
        use x11rb::wrapper::ConnectionExt as _;
        let desk = system::x11::Desk::open().expect("serveur X");
        let conn = &desk.conn;
        let window = conn.generate_id().expect("numéro");
        let look = CreateWindowAux::new().background_pixel(0xFF_0000);
        let copy = x11rb::COPY_FROM_PARENT;
        let class = WindowClass::INPUT_OUTPUT;
        conn.create_window(
            24, window, desk.root, 60, 60, 1000, 640, 0, class, copy, &look,
        )
        .expect("fenêtre");
        let (title, kind) = (desk.atoms._NET_WM_NAME, desk.atoms.UTF8_STRING);
        conn.change_property8(PropMode::REPLACE, window, title, kind, TITLE.as_bytes())
            .expect("titre");
        conn.map_window(window).expect("affichage");
        let brush = conn.generate_id().expect("numéro");
        conn.create_gc(brush, window, &CreateGCAux::new())
            .expect("pinceau");
        conn.sync().expect("serveur X");
        println!("\nfenêtre={window}");
        let mut color = 0u32;
        while Instant::now() < end {
            color = color.wrapping_add(0x10_2030) & 0xFF_FFFF;
            conn.change_gc(brush, &ChangeGCAux::new().foreground(color))
                .expect("couleur");
            let band = Rectangle {
                x: 0,
                y: 0,
                width: 1000,
                height: 100,
            };
            conn.poly_fill_rectangle(window, brush, &[band])
                .expect("dessin");
            conn.flush().expect("serveur X");
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// Fenêtre rouge, dont le haut change sans cesse.
    #[cfg(target_os = "macos")]
    fn fake_game(end: Instant) {
        use objc2::{MainThreadMarker, MainThreadOnly};
        use objc2_app_kit::*;
        use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSPoint, NSRect, NSSize, NSString};
        let main = MainThreadMarker::new().expect("premier fil");
        let application = NSApplication::sharedApplication(main);
        application.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        application.finishLaunching();
        let place =
            |x, y, width, height| NSRect::new(NSPoint::new(x, y), NSSize::new(width, height));
        // SAFETY: `Retained` garde la fenêtre, jamais fermée.
        let window = unsafe {
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(main),
                place(60.0, 60.0, 1000.0, 640.0),
                NSWindowStyleMask::Titled,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window
        };
        window.setTitle(&NSString::from_str(TITLE));
        window.setBackgroundColor(Some(&NSColor::redColor()));
        let band = NSBox::initWithFrame(NSBox::alloc(main), place(0.0, 540.0, 1000.0, 100.0));
        band.setBoxType(NSBoxType::Custom);
        band.setBorderWidth(0.0);
        band.setTitlePosition(NSTitlePosition::NoTitle);
        window.contentView().expect("contenu").addSubview(&band);
        window.orderFrontRegardless();
        println!("\nfenêtre={}", window.windowNumber());
        let mut hue = 0.0;
        while Instant::now() < end {
            objc2::rc::autoreleasepool(|_| {
                hue = (hue + 0.01) % 1.0;
                band.setFillColor(&NSColor::colorWithHue_saturation_brightness_alpha(
                    hue, 1.0, 1.0, 1.0,
                ));
                let soon = NSDate::dateWithTimeIntervalSinceNow(0.015);
                // SAFETY: constante de macOS.
                let mode = unsafe { NSDefaultRunLoopMode };
                let event = application.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask::Any,
                    Some(&soon),
                    mode,
                    true,
                );
                if let Some(event) = event {
                    application.sendEvent(&event);
                }
            });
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
    #[ignore = "demande MEMENTO_DATA_DIR, et sous Linux un serveur X à part"]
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
        front(0);
        let replay = Replay::spawn(config.clone(), Roster::default(), || {}).expect("replay");
        let live = || match replay.status().state {
            State::Running(live) => Some(live),
            State::Failed { reason, .. } => panic!("{reason}"),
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
        let (path, duration) = match clip(&replay) {
            Event::Saved { path, duration } => (path, duration),
            Event::SaveFailed(reason) => panic!("clip refusé : {reason}"),
            Event::NothingToSave => panic!("tampon vide"),
        };
        println!("{} · {duration:?}", path.display());
        assert!(
            path.parent()
                .is_some_and(|dir| dir.ends_with(file_name(TITLE)))
        );
        assert!(duration > Duration::from_secs(1));

        let auto = config.clone();
        config.source = Source::Window {
            exe: "absent.exe".into(),
            title: "Absente".into(),
        };
        replay.configure(config.clone());
        wait_for("le jeu ne remplace pas la fenêtre choisie", 10, || {
            matches!(replay.status().state, State::Failed { .. })
        });
        config = auto;
        replay.configure(config.clone());
        wait_for("de nouveau en attente", 3, waiting);
        std::thread::sleep(Duration::from_millis(2500));
        assert!(waiting(), "choisir cette source ne démarre rien sans jeu");
        front(game.window);
        wait_for("reprise avec le jeu", 10, || live().is_some());
        front(0);
        std::thread::sleep(Duration::from_secs(2));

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

    /// Demande aussi le son préparé par `installeurs/essai-linux-son.sh`, ou sous macOS par
    /// `installeurs/essai-macos-son.sh`.
    #[cfg(unix)]
    #[test]
    #[ignore = "demande MEMENTO_DATA_DIR, un écran et un serveur de son à part"]
    fn a_clip_keeps_the_sound_of_each_channel() {
        use crate::audio::{MixPlan, Mixer};
        use crate::config::{AppRule, ChannelId, Config};
        use crate::media::mp4::{Kind, Movie};
        use crate::media::picture::Film;
        use crate::media::sound::Stream;
        use crate::system::TICKS_PER_SECOND;

        let data = PathBuf::from(std::env::var_os("MEMENTO_DATA_DIR").expect("MEMENTO_DATA_DIR"));
        let mut config = Config::default();
        for (name, channel) in [
            ("jeu-essai", ChannelId::GAME),
            ("musique", ChannelId::MEDIA),
        ] {
            let rule = AppRule {
                channel: Some(channel),
                trim: 1.0,
                routed: None,
            };
            config.apps.insert(name.to_owned(), rule);
        }
        let media = config.channel_mut(ChannelId::MEDIA).expect("canal");
        (media.effects.boost, media.effects.boost_gain) = (true, 6.0);
        config.capture = CaptureConfig {
            resolution: Resolution::P720,
            fps: 60,
            record_system_audio: true,
            record_mic: true,
            chime: false,
            overlay: false,
            clips_dir: data.join("sons"),
            ..CaptureConfig::default()
        };
        #[cfg(target_os = "linux")]
        let _sounds = {
            use crate::audio::note_at;
            [
                note_at(440.0, 0.3, "jeu-essai", None),
                note_at(550.0, 0.2, "musique", None),
                note_at(330.0, 0.1, "voix", Some("salle")),
            ]
        };
        #[cfg(target_os = "macos")]
        let _sounds = {
            use crate::audio::macos_tests::{note_at, use_blackhole};
            use_blackhole();
            [
                note_at(440.0, 0.3, "jeu-essai", &data),
                note_at(550.0, 0.2, "musique", &data),
                note_at(330.0, 0.1, "voix", &data),
            ]
        };
        std::thread::sleep(Duration::from_secs(3));
        let mixer = Mixer::spawn(MixPlan::from_config(&config)).expect("mixeur");
        std::thread::sleep(Duration::from_secs(2));

        let game = FakeGame::open(&data);
        front(game.window);
        let replay = Replay::spawn(config.capture.clone(), mixer.roster(), || {}).expect("replay");
        replay.start();
        wait_for("démarrage", 10, || {
            matches!(replay.status().state, State::Running(_))
        });
        std::thread::sleep(Duration::from_secs(8));
        assert_eq!(replay.status().audio_warning, None);
        let Event::Saved { path, duration } = clip(&replay) else {
            panic!("clip refusé");
        };
        println!("{} · {duration:?}", path.display());

        let movie = Movie::open(&path).expect("clip");
        let pictures = movie.video().expect("images").samples.len();
        let rate = pictures as f64 / duration.as_secs_f64();
        println!("{rate:.1} images par seconde");
        // Les machines d'essai de Windows et de Linux encodent parfois sans carte graphique ;
        // celles de macOS, partagées, se figent parfois un instant.
        assert!(!cfg!(target_os = "macos") || rate > 40.0, "clip saccadé");
        let mut levels = std::collections::BTreeMap::new();
        for track in movie.audio() {
            let mut stream = Stream::open(&path, track).expect("piste");
            // Passé le démarrage : la note doit couler sans trou ni saut.
            stream.seek(2 * TICKS_PER_SECOND).expect("départ");
            let mut sound = vec![0i16; 2 * 48_000 * 4];
            stream.read(&mut sound).expect("son");
            let left: Vec<f32> = sound
                .iter()
                .step_by(2)
                .map(|s| f32::from(*s) / 32768.0)
                .collect();
            let peaks = left
                .chunks(480)
                .map(|b| b.iter().fold(0f32, |m, s| m.max(s.abs())));
            let (low, high) = peaks.fold((1f32, 0f32), |(a, b), p| (a.min(p), b.max(p)));
            // Une note pure ne bouge jamais plus vite que sa pente.
            let slope = left
                .windows(2)
                .map(|w| (w[1] - w[0]).abs())
                .fold(0.0, f32::max);
            let steepest = high * std::f32::consts::TAU * 550.0 / 48_000.0;
            println!(
                "{} : {low:.3} à {high:.3}, saut {:.2}",
                track.name,
                slope / steepest
            );
            levels.insert(track.name.clone(), (low, high, slope / steepest));
        }
        // Sous macOS, le micro est la sortie elle-même : il entend les trois notes à la fois.
        let microphone = if cfg!(target_os = "macos") {
            0.5..0.82
        } else {
            0.08..0.12
        };
        for (name, level) in [
            ("Game", 0.28..0.32),
            ("Media", 0.38..0.42),
            ("Micro", microphone),
            ("Autres", 0.08..0.12),
        ] {
            let (low, high, jump) = levels[name];
            assert!(
                level.contains(&low) && level.contains(&high) && high - low < 0.04,
                "{name}"
            );
            assert!(jump < 1.3, "{name} : son coupé");
        }
        assert_eq!(levels.len(), 5, "les quatre pistes et le mixage");
        // Plus fort que la plus forte des trois notes, qui ne tombent pas toujours en même temps.
        assert!(levels[crate::media::MIX_NAME].1 > 0.5);

        let Kind::Video { width, height } = movie.video().expect("vidéo").kind else {
            panic!("piste vidéo");
        };
        let mut film = Film::open(&path, &movie).expect("décodeur");
        film.seek(3 * TICKS_PER_SECOND).expect("image");
        let picture = film.picture((width, height)).expect("image");
        // La fenêtre est rouge, sauf en haut.
        let middle = ((picture.height * 3 / 4 * picture.width + picture.width / 2) * 4) as usize;
        let color = &picture.rgba[middle..middle + 4];
        println!("couleur : {color:?}");
        assert!(color[0] > 245 && color[1] < 10 && color[2] < 10);
        // Moins haute que l'image, elle en tient le milieu.
        #[cfg(target_os = "macos")]
        for line in [height / 72, height - 1 - height / 72] {
            let edge = ((line * width + width / 2) * 4) as usize;
            let edge = &picture.rgba[edge..edge + 3];
            assert!(
                edge.iter().all(|part| *part < 16),
                "ligne {line} : {edge:?}"
            );
        }
    }

    /// Les annonces passent devant tout, mais jamais dans une vidéo de l'écran.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "demande MEMENTO_DATA_DIR et le premier fil"]
    pub(crate) fn a_notice_never_shows_in_a_recording() {
        use crate::media::mp4::{Kind, Movie};
        use crate::media::picture::Film;
        use crate::overlay::{Kind as Mood, Notice, macos_tests::pump, show};

        let data = PathBuf::from(std::env::var_os("MEMENTO_DATA_DIR").expect("MEMENTO_DATA_DIR"));
        // Coin de l'annonce, sans la barre des menus, où l'heure tourne.
        let corner = |pixels: &[u8], row: usize, height: usize| -> Vec<u8> {
            let lines = pixels.chunks(row).skip(height / 16).take(height / 8);
            lines
                .flat_map(|line| &line[row * 3 / 4..])
                .copied()
                .collect()
        };
        let apart = |a: &[u8], b: &[u8]| {
            let pairs = a.iter().zip(b);
            let apart = pairs.filter(|(a, b)| a.abs_diff(**b) > 24).count();
            println!("{apart} valeurs différentes sur {}", a.len());
            apart as f64 / a.len() as f64
        };
        let screenshot = |name| {
            let shot = data.join(name);
            let taken = Program::new("screencapture").arg("-x").arg(&shot).status();
            assert!(taken.expect("screencapture").success());
            let file = BufReader::new(std::fs::File::open(shot).expect("capture d'écran"));
            let mut decoder = png::Decoder::new(file);
            decoder.set_transformations(png::Transformations::normalize_to_color8());
            let mut reader = decoder.read_info().expect("image");
            let mut pixels = vec![0; reader.output_buffer_size().expect("taille")];
            let info = reader.next_frame(&mut pixels).expect("image");
            corner(&pixels, info.line_size, info.height as usize)
        };
        let empty = screenshot("sans-annonce.png");
        let mut first = None;
        for noticed in [false, true] {
            let show = || {
                show(Notice {
                    kind: Mood::Working,
                    title: "Clip enregistré".to_owned(),
                    detail: "Hunt Showdown 1896 · 1 min 30".to_owned(),
                    over_memento: false,
                });
            };
            if noticed {
                show();
                pump(Duration::from_secs(1));
                let covered = apart(&empty, &screenshot("annonce.png"));
                assert!(covered > 0.2, "l'annonce n'est pas à l'écran");
            }
            let config = CaptureConfig {
                source: Source::Monitor {
                    device: list_monitors()[0].device.clone(),
                },
                resolution: Resolution::P720,
                fps: 30,
                record_system_audio: false,
                record_mic: false,
                chime: false,
                overlay: false,
                clips_dir: data.join("ecran"),
                ..CaptureConfig::default()
            };
            let replay = Replay::spawn(config, Roster::default(), || {}).expect("replay");
            replay.start();
            wait_for("démarrage", 20, || {
                pump(Duration::from_millis(10));
                matches!(replay.status().state, State::Running(_))
            });
            if noticed {
                show();
            }
            pump(Duration::from_secs(3));
            let Event::Saved { path, duration } = clip(&replay) else {
                panic!("clip refusé");
            };
            println!("{} · {duration:?}", path.display());
            let movie = Movie::open(&path).expect("clip");
            let Kind::Video { width, height } = movie.video().expect("vidéo").kind else {
                panic!("piste vidéo");
            };
            let mut film = Film::open(&path, &movie).expect("décodeur");
            film.seek(2 * system::TICKS_PER_SECOND).expect("image");
            let picture = film.picture((width, height)).expect("image");
            let row = picture.width as usize * 4;
            let corner = corner(&picture.rgba, row, height as usize);
            let Some(first) = &first else {
                first = Some(corner);
                continue;
            };
            assert!(apart(first, &corner) < 0.005, "l'annonce est dans la vidéo");
        }
    }

    /// Demande un bus de session avec le vrai portail, et deux vidéos PipeWire toutes rouges.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "demande MEMENTO_DATA_DIR, MEMENTO_TEST_NODES et un bus de session à part"]
    fn a_shared_screen_is_recorded() {
        use crate::media::mp4::{Kind, Movie};
        use crate::media::picture::Film;

        let data = PathBuf::from(std::env::var_os("MEMENTO_DATA_DIR").expect("MEMENTO_DATA_DIR"));
        let nodes = std::env::var("MEMENTO_TEST_NODES").expect("MEMENTO_TEST_NODES");
        let nodes = nodes.split_whitespace().map(|n| n.parse().expect("nombre"));
        let desktop = system::portal::tests::Desktop::open(nodes.collect());
        assert!(
            desktop.wait_for("org.freedesktop.portal.ScreenCast"),
            "portail absent"
        );
        let monitors = list_monitors();
        println!("{monitors:?}");
        let config = CaptureConfig {
            source: Source::Monitor {
                device: monitors[0].device.clone(),
            },
            resolution: Resolution::P720,
            fps: 60,
            record_system_audio: false,
            record_mic: false,
            chime: false,
            overlay: false,
            clips_dir: data.join("wayland"),
            ..CaptureConfig::default()
        };
        // La seconde fois, l'accord déjà donné ressert.
        for again in [false, true] {
            let replay = Replay::spawn(config.clone(), Roster::default(), || {}).expect("replay");
            replay.start();
            wait_for("démarrage", 20, || match replay.status().state {
                State::Running(live) => {
                    println!("{live:?}");
                    true
                }
                State::Failed { reason, .. } => panic!("{reason}"),
                _ => false,
            });
            assert_eq!(desktop.remembered(), again);
            std::thread::sleep(Duration::from_secs(3));
            let Event::Saved { path, duration } = clip(&replay) else {
                panic!("clip refusé");
            };
            println!("{} · {duration:?}", path.display());
            assert!(duration > Duration::from_secs(2));
            let movie = Movie::open(&path).expect("clip");
            let Kind::Video { width, height } = movie.video().expect("vidéo").kind else {
                panic!("piste vidéo");
            };
            let mut film = Film::open(&path, &movie).expect("décodeur");
            film.seek(0).expect("image");
            let picture = film.picture((width, height)).expect("image");
            let middle = ((height / 2 * width + width / 2) * 4) as usize;
            let color = &picture.rgba[middle..middle + 4];
            println!("{width} x {height}, couleur : {color:?}");
            assert!(color[0] > 245 && color[1] < 10 && color[2] < 10);
        }
    }
}
