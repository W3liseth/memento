//! Interface egui. Tout le travail lent se fait dans les moteurs ; ici on lit leur état.

mod capture_panel;
mod clips;
mod editor;
mod effects_page;
mod mixer;
mod outputs;
mod proposals;
mod settings_page;
mod shortcuts;
mod sidebar;
mod status_bar;
mod theme;
#[cfg(windows)]
mod title_bar;
mod updates;
mod widgets;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Frame, Margin, Panel, Stroke, TextureHandle, TextureOptions, Ui, ViewportCommand,
    vec2,
};
use eframe::{egui_wgpu, wgpu};

use crate::audio::{self, MixPlan, Mixer, Snapshot};
use crate::capture::{self, Event, MonitorInfo, Replay, State, Status, WindowInfo};
use crate::config::{AppRule, Appearance, CaptureConfig, ChannelId, Config, Page, Source};
use crate::hotkey::{Action, Bindings, HotkeyListener};
use crate::library::{Clip, Library, Reply};
use crate::tray::{self, Buffer, Request, Tray};
use crate::update::{self, Updater};
use crate::{autostart, driver, logo, overlay, system, window};
use theme::{icons, *};

#[cfg(windows)]
use title_bar::BAR_HEIGHT;
/// Le bureau dessine lui-même la barre de titre, hors de la zone de l'application.
#[cfg(unix)]
const BAR_HEIGHT: f32 = 0.0;

const TITLE: &str = "Memento";
const SAVE_DELAY: Duration = Duration::from_millis(500);
/// Au-delà, les vignettes les moins récemment vues sont libérées.
const MAX_PICTURES: usize = 240;

pub fn run() -> eframe::Result {
    let has_argument = |wanted: &str| std::env::args().any(|a| a == wanted);
    if has_argument(update::VERSION_ARGUMENT) {
        println!("{}", update::VERSION);
        return Ok(());
    }
    if let Some(code) = driver::run_command() {
        std::process::exit(code);
    }
    if audio::run_guard() {
        return Ok(());
    }
    let launched_with_session = has_argument(autostart::ARGUMENT);
    let instance = if has_argument(update::RESTART_ARGUMENT) {
        system::wait_for_instance()
    } else {
        system::SingleInstance::acquire()
    };
    let Some(_instance) = instance else {
        if !launched_with_session {
            tray::reopen(&system::instance_name());
        }
        return Ok(());
    };
    let (config, load_error) = Config::load();
    let hidden = launched_with_session && config.close_to_tray;
    capture::clean_leftovers(&system::buffer_dir());

    let viewport = egui::ViewportBuilder::default()
        .with_title(TITLE)
        .with_app_id("memento")
        .with_inner_size([1240.0, 800.0])
        .with_min_inner_size([1030.0, 676.0])
        .with_active(!hidden)
        // Un fond opaque est peint par-dessus tant que l'effet n'est pas demandé.
        .with_transparent(cfg!(windows))
        .with_icon(window_icon());
    let options = eframe::NativeOptions {
        viewport: window::prepare(viewport, config.window.as_ref()),
        centered: true,
        wgpu_options: graphics(),
        ..Default::default()
    };
    eframe::run_native(
        "memento",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, config, load_error, hidden)?))),
    )
}

/// Metal, Vulkan ou OpenGL : le choix d'eframe convient.
#[cfg(unix)]
fn graphics() -> egui_wgpu::WgpuConfiguration {
    egui_wgpu::WgpuConfiguration::default()
}

/// Avec DirectX 12 et DirectComposition, la fenêtre peut être transparente, ce que Vulkan refuse
/// sur la plupart des cartes. Sans DirectX 12, tout marche encore, l'effet en moins.
#[cfg(windows)]
fn graphics() -> egui_wgpu::WgpuConfiguration {
    let mut setup = egui_wgpu::WgpuSetupCreateNew::without_display_handle();
    setup
        .instance_descriptor
        .backend_options
        .dx12
        .presentation_system = wgpu::Dx12SwapchainKind::DxgiFromVisual;
    setup.native_adapter_selector = Some(Arc::new(|adapters, surface| {
        adapters
            .iter()
            .filter(|a| surface.is_none_or(|s| a.is_surface_supported(s)))
            .min_by_key(|a| {
                let info = a.get_info();
                let speed = match info.device_type {
                    wgpu::DeviceType::DiscreteGpu => 0,
                    wgpu::DeviceType::IntegratedGpu => 1,
                    wgpu::DeviceType::VirtualGpu | wgpu::DeviceType::Other => 2,
                    wgpu::DeviceType::Cpu => 3,
                };
                (speed == 3, info.backend != wgpu::Backend::Dx12, speed)
            })
            .cloned()
            .ok_or_else(|| "aucune carte graphique utilisable".to_owned())
    }));
    egui_wgpu::WgpuConfiguration {
        wgpu_setup: setup.into(),
        ..Default::default()
    }
}

fn window_icon() -> egui::IconData {
    const SIDE: usize = 64;
    egui::IconData {
        rgba: logo::draw(SIDE),
        width: SIDE as u32,
        height: SIDE as u32,
    }
}

struct Toast {
    message: String,
    is_error: bool,
    clip: Option<PathBuf>,
    born: Instant,
}

enum PictureState {
    Pending,
    Missing,
    Ready(TextureHandle),
}

struct Picture {
    state: PictureState,
    last_used: Instant,
}

/// Images venues du shell : vignettes de clips et icônes d'applications.
#[derive(Default)]
struct Pictures(HashMap<PathBuf, Picture>);

impl Pictures {
    fn get(&mut self, path: &Path, request: impl FnOnce(&Path)) -> Option<&TextureHandle> {
        if !self.0.contains_key(path) {
            request(path);
            self.0.insert(
                path.to_owned(),
                Picture {
                    state: PictureState::Pending,
                    last_used: Instant::now(),
                },
            );
        }
        let picture = self.0.get_mut(path)?;
        picture.last_used = Instant::now();
        match &picture.state {
            PictureState::Ready(texture) => Some(texture),
            PictureState::Pending | PictureState::Missing => None,
        }
    }

    fn receive(
        &mut self,
        ctx: &egui::Context,
        path: PathBuf,
        image: Option<crate::library::Picture>,
    ) {
        let state = match image {
            Some(image) => {
                let pixels = egui::ColorImage::from_rgba_premultiplied(
                    [image.width, image.height],
                    &image.rgba,
                );
                let name = path.to_string_lossy();
                PictureState::Ready(ctx.load_texture(name, pixels, TextureOptions::LINEAR))
            }
            None => PictureState::Missing,
        };
        self.0.insert(
            path,
            Picture {
                state,
                last_used: Instant::now(),
            },
        );
        if self.0.len() > MAX_PICTURES {
            let oldest = self
                .0
                .iter()
                .min_by_key(|(_, p)| p.last_used)
                .map(|(path, _)| path.clone());
            if let Some(oldest) = oldest {
                self.0.remove(&oldest);
            }
        }
    }
}

pub(crate) struct App {
    config: Config,
    saved: Config,
    unsaved_since: Option<Instant>,

    mixer: Mixer,
    applied_plan: MixPlan,
    audio: Snapshot,
    /// Niveaux lissés pour l'affichage.
    meters: BTreeMap<ChannelId, f32>,

    replay: Replay,
    applied_capture: CaptureConfig,
    status: Status,
    /// Le tampon tourne dès l'ouverture ; la pause ne vaut que jusqu'à la fermeture.
    replay_on: bool,
    hotkey: Option<HotkeyListener>,
    applied_bindings: Bindings,
    hotkey_failure: Option<String>,
    recording_hotkey: Option<shortcuts::HotkeyEntry>,

    library: Library,
    clips: Option<Vec<Clip>>,
    /// Clip ouvert : il prend toute la fenêtre.
    editor: Option<editor::Editor>,
    cut: Option<editor::CutJob>,
    pictures: Pictures,
    clips_ui: clips::ClipsUi,
    mixer_ui: mixer::MixerUi,

    monitors: Vec<MonitorInfo>,
    windows: Vec<WindowInfo>,
    folder_choice: Option<Receiver<PathBuf>>,

    /// Fenêtre native, pour ce qu'eframe ne sait pas faire.
    window: Option<window::Handle>,
    tray: Option<Tray>,
    tray_failure: Option<String>,
    /// Images produites avant de montrer une fenêtre remise en place.
    settling: u8,
    applied_appearance: Option<Appearance>,
    /// La carte graphique sait rendre la fenêtre transparente.
    can_see_through: bool,
    /// La fenêtre est rangée dans la zone de notification.
    hidden: bool,
    /// « Quitter » a été choisi : la fermeture en est une vraie.
    quitting: bool,
    autostart: bool,

    /// De quoi montrer les canaux dans le système, au dernier contrôle.
    driver: driver::State,
    proposals: proposals::Proposals,
    /// Installation du pilote en cours.
    installing: Option<Receiver<anyhow::Result<bool>>>,

    updater: Updater,
    updates_ui: updates::UpdatesUi,

    page: Page,
    toasts: Vec<Toast>,
    was_focused: bool,
}

impl App {
    fn new(
        cc: &eframe::CreationContext<'_>,
        mut config: Config,
        load_error: Option<String>,
        start_hidden: bool,
    ) -> anyhow::Result<Self> {
        theme::install(&cc.egui_ctx);
        let loaded = config.clone();
        let window = window::adopt(cc, config.window.as_ref());

        let plan = MixPlan::from_config(&config);
        let waker = || {
            let ctx = cc.egui_ctx.clone();
            move || ctx.request_repaint()
        };
        let mixer = Mixer::spawn(plan.clone())?;
        let replay = Replay::spawn(config.capture.clone(), mixer.roster(), waker())?;
        replay.start();
        let trigger = replay.trigger();
        let outputs = mixer.output_switch();
        let (hotkey, hotkey_failure) =
            match HotkeyListener::spawn(Bindings::default(), move |action| match action {
                Action::Clip => trigger.fire(),
                Action::NextOutput => outputs.fire(),
            }) {
                Ok(listener) => (Some(listener), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            };
        let side = tray::icon_side();
        let image = tray::Image {
            rgba: logo::draw(side as usize),
            size: side,
        };
        let (tray, tray_failure) = match Tray::spawn(image, waker()) {
            Ok(tray) => (Some(tray), None),
            Err(e) => (
                None,
                Some(format!("Zone de notification indisponible : {e:#}")),
            ),
        };
        // Sans icône, une fenêtre cachée serait introuvable.
        let hidden = start_hidden && tray.is_some();
        if hidden && let Some(window) = window {
            window::cloak(window, true);
        }
        let updates_ui = updates::UpdatesUi::new(&mut config);
        let library = Library::spawn(waker())?;
        library.scan(&config.capture.clips_dir);

        let mut app = Self {
            mixer,
            applied_plan: plan,
            audio: Snapshot::default(),
            meters: BTreeMap::new(),
            replay,
            applied_capture: config.capture.clone(),
            status: Status::default(),
            replay_on: true,
            hotkey,
            applied_bindings: Bindings::default(),
            hotkey_failure,
            recording_hotkey: None,
            library,
            clips: None,
            editor: None,
            cut: None,
            pictures: Pictures::default(),
            clips_ui: clips::ClipsUi::default(),
            mixer_ui: mixer::MixerUi::default(),
            monitors: Vec::new(),
            windows: Vec::new(),
            folder_choice: None,
            window,
            tray,
            tray_failure,
            settling: if config.window.is_some() { 3 } else { 0 },
            applied_appearance: None,
            can_see_through: cc
                .wgpu_render_state
                .as_ref()
                .is_some_and(|state| state.adapter.get_info().backend == wgpu::Backend::Dx12),
            hidden,
            quitting: false,
            autostart: autostart::is_enabled(),
            driver: driver::state(),
            proposals: proposals::Proposals::default(),
            installing: None,
            updater: Updater::new(waker()),
            updates_ui,
            page: config.page,
            toasts: Vec::new(),
            was_focused: false,
            saved: loaded,
            unsaved_since: None,
            config,
        };
        app.apply_appearance(&cc.egui_ctx);
        if let Some(error) = load_error {
            app.notify_error(error);
        }
        // Le pilote fait partie de la mise à jour : c'est le moment de demander l'accord.
        if std::env::args().any(|a| a == update::RESTART_ARGUMENT)
            && app.driver == driver::State::Missing
        {
            app.install_driver(&cc.egui_ctx);
        }
        Ok(app)
    }

    fn apply_appearance(&mut self, ctx: &egui::Context) {
        let wanted = &self.config.appearance;
        if self.applied_appearance.as_ref() == Some(wanted) {
            return;
        }
        let look = theme::personalize(ctx, wanted.accent, wanted.background);
        if let Some(window) = self.window {
            window::tint_border(window, look.background);
            let before = self.applied_appearance.as_ref().map(|a| a.transparency);
            if before != Some(wanted.transparency) {
                let on = wanted.transparency && self.can_see_through;
                self.can_see_through &= window::set_transparent(window, on);
            }
        }
        overlay::set_colors(overlay::Colors {
            accent: look.accent,
            surface: look.surface,
            muted: look.muted,
        });
        self.applied_appearance = Some(wanted.clone());
    }

    /// Retient la place de la fenêtre, sauf quand elle n'est que passagère.
    fn remember_window(&mut self, ctx: &egui::Context) {
        self.config.page = self.page;
        if self.hidden || self.settling > 0 {
            return;
        }
        let last = self.config.window.as_ref();
        let place = ctx.input(|i| {
            let viewport = i.viewport();
            let passing =
                viewport.minimized.unwrap_or(false) || viewport.fullscreen.unwrap_or(false);
            (!passing).then(|| window::place(self.window, i, last))
        });
        if let Some(Some(place)) = place {
            self.config.window = Some(place);
        }
    }

    fn notify(&mut self, message: String, clip: Option<PathBuf>) {
        self.push_toast(message, false, clip);
    }

    fn notify_error(&mut self, message: String) {
        self.push_toast(message, true, None);
    }

    fn push_toast(&mut self, message: String, is_error: bool, clip: Option<PathBuf>) {
        self.toasts.retain(|t| t.message != message);
        self.toasts.push(Toast {
            message,
            is_error,
            clip,
            born: Instant::now(),
        });
        if self.toasts.len() > 3 {
            self.toasts.remove(0);
        }
    }

    fn set_replay(&mut self, on: bool) {
        self.replay_on = on;
        if on {
            self.replay.start();
        } else {
            self.replay.stop();
        }
    }

    fn rescan(&self) {
        self.library.scan(&self.config.capture.clips_dir);
    }

    /// Relève tout ce que les moteurs ont produit depuis la dernière image.
    fn receive(&mut self, ctx: &egui::Context) {
        self.audio = self.mixer.snapshot();
        self.remember_apps();
        self.config.real_devices.clone_from(&self.audio.real);
        self.proposals.follow(self.audio.game_by_default);
        self.follow_driver();
        self.smooth_meters(ctx.input(|i| i.stable_dt).min(0.1));

        self.status = self.replay.status();
        while let Some(event) = self.replay.poll_event() {
            match event {
                Event::Saved { path, duration } => {
                    let length = widgets::format_clock(duration.as_secs_f64());
                    self.notify(format!("Clip de {length} enregistré"), Some(path));
                    self.rescan();
                }
                Event::SaveFailed(reason) => {
                    self.notify_error(format!("Clip perdu : {reason}"));
                }
                Event::NothingToSave => {
                    let reason = if self.status.state == State::Waiting {
                        "Rien à garder : le tampon attend un jeu"
                    } else {
                        "Rien à garder : le tampon est en pause ou vide"
                    };
                    self.notify_error(reason.into());
                }
            }
        }
        self.receive_cut();

        while let Some(reply) = self.library.poll() {
            match reply {
                Reply::Clips(clips) => self.clips = Some(clips),
                Reply::Picture(path, image) => self.pictures.receive(ctx, path, image),
                Reply::Trashed(path) => {
                    self.config.favorites.remove(&favorite_key(&path));
                    self.notify("Clip mis à la corbeille".into(), None);
                    self.rescan();
                }
                Reply::Renamed(from, to) => {
                    if self.config.favorites.remove(&favorite_key(&from)) {
                        self.config.favorites.insert(favorite_key(&to));
                    }
                    self.rescan();
                }
                Reply::Copied => {
                    self.notify("Clip copié : il ne reste qu'à le coller".into(), None);
                }
                Reply::Failed(message) => self.notify_error(message),
            }
        }

        if let Some(choice) = &self.folder_choice {
            match choice.try_recv() {
                Ok(dir) => {
                    self.config.capture.clips_dir = dir;
                    self.folder_choice = None;
                    self.rescan();
                }
                Err(TryRecvError::Disconnected) => self.folder_choice = None,
                Err(TryRecvError::Empty) => {}
            }
        }

        // Des fichiers ont pu bouger dans l'explorateur pendant que l'on était ailleurs.
        let focused = ctx.input(|i| i.focused);
        if focused && !self.was_focused {
            self.rescan();
            self.refresh_sources();
        }
        self.was_focused = focused;
        #[cfg(unix)]
        overlay::set_memento_in_front(focused);
    }

    fn refresh_sources(&mut self) {
        self.monitors = capture::list_monitors();
        self.windows = capture::list_windows();
    }

    /// Fait des canaux de vrais périphériques, avec l'accord que le système demande.
    fn install_driver(&mut self, ctx: &egui::Context) {
        if self.installing.is_some() {
            return;
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        let work = move || {
            let _ = sender.send(driver::install());
            ctx.request_repaint();
        };
        match std::thread::Builder::new()
            .name("pilote".into())
            .spawn(work)
        {
            Ok(_) => self.installing = Some(receiver),
            Err(e) => self.notify_error(format!("Pilote audio non installé : {e}")),
        }
    }

    fn follow_driver(&mut self) {
        let Some(result) = self.installing.as_ref().and_then(|r| r.try_recv().ok()) else {
            return;
        };
        self.installing = None;
        self.driver = driver::state();
        match result {
            Ok(false) => self.notify("Les canaux apparaissent dans Windows".to_owned(), None),
            Ok(true) => {
                self.proposals.wait_for_restart();
                self.notify("Redémarrer Windows pour y voir les canaux".to_owned(), None);
            }
            Err(e) => self.notify_error(format!("Canaux absents de Windows : {e:#}")),
        }
    }

    /// Les canaux font partie des périphériques du système.
    fn has_system_channels(&self) -> bool {
        self.driver == driver::State::Ready
    }

    /// Inscrit dans la configuration les applications rangées automatiquement.
    fn remember_apps(&mut self) {
        for (exe, channel) in self.mixer.take_moves() {
            let known = self.audio.apps.iter().find(|a| a.exe == exe);
            let rule = self.config.apps.entry(exe);
            rule.or_insert_with(|| AppRule {
                channel: None,
                trim: known.map_or(1.0, |app| app.rule.trim),
                routed: None,
            })
            .channel = Some(channel);
        }
        for app in &self.audio.apps {
            match self.config.apps.get_mut(&app.exe) {
                Some(rule) => rule.routed.clone_from(&app.rule.routed),
                None if app.rule.channel.is_some() => {
                    self.config.apps.insert(app.exe.clone(), app.rule.clone());
                }
                None => {}
            }
        }
    }

    /// Montée immédiate, descente progressive : une crête brève reste lisible.
    fn smooth_meters(&mut self, dt: f32) {
        for channel in &self.config.channels {
            let level = self.audio.levels.get(&channel.id).copied().unwrap_or(0.0);
            let shown = self.meters.entry(channel.id).or_default();
            *shown = level.min(1.0).max(*shown - dt * 1.6);
        }
    }

    /// Transmet aux moteurs ce que l'utilisateur vient de changer, puis enregistre.
    fn commit(&mut self, ctx: &egui::Context) {
        self.apply_bindings();
        self.apply_appearance(ctx);
        let look = &self.config.appearance;
        let clear = if look.transparency && self.can_see_through {
            f32::from(look.transparency_level) / 100.0
        } else {
            0.0
        };
        theme::see_through(ctx, clear);
        // S'écouter ne vaut que tant que la page du micro est sous les yeux.
        let watching = self.page == Page::Mixer
            && self.mixer_ui.open == Some(ChannelId::MIC)
            && self.editor.is_none()
            && !self.hidden;
        self.mixer_ui.monitor &= watching;
        let plan = MixPlan {
            monitor: self.mixer_ui.monitor,
            ..MixPlan::from_config(&self.config)
        };
        if plan != self.applied_plan {
            self.mixer.apply(plan.clone());
            self.applied_plan = plan;
        }
        if self.config.capture != self.applied_capture {
            self.replay.configure(self.config.capture.clone());
            self.applied_capture = self.config.capture.clone();
        }
        if self.config != self.saved {
            let since = *self.unsaved_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= SAVE_DELAY {
                self.save();
            } else {
                ctx.request_repaint_after(SAVE_DELAY);
            }
        }
    }

    fn save(&mut self) {
        self.unsaved_since = None;
        self.saved = self.config.clone();
        if let Err(e) = self.config.save() {
            self.notify_error(format!("Réglages non enregistrés : {e:#}"));
        }
    }

    fn show_toasts(&mut self, ctx: &egui::Context) {
        const FADE: f32 = 0.25;
        let lifetime = |toast: &Toast| if toast.is_error { 8.0 } else { 5.0 };
        self.toasts
            .retain(|t| t.born.elapsed().as_secs_f32() < lifetime(t));
        let mut closed = None;
        let mut opened = None;
        // Sous l'en-tête des pages, dont les boutons doivent rester accessibles. Sur la page Clips,
        // le haut est pris par les réglages : les messages montent depuis le bouton Clipper.
        let (corner, mut y, upward) = if self.page == Page::Clips && self.editor.is_none() {
            (Align2::RIGHT_BOTTOM, -108.0, -1.0)
        } else {
            (Align2::RIGHT_TOP, 72.0 + BAR_HEIGHT, 1.0)
        };
        for (index, toast) in self.toasts.iter().enumerate() {
            let age = toast.born.elapsed().as_secs_f32();
            let entering = (age / FADE).min(1.0);
            let leaving = ((lifetime(toast) - age) / FADE).clamp(0.0, 1.0);
            let slide = (1.0 - entering).powi(3) * 30.0;
            let area = egui::Area::new(egui::Id::unique(("annonce", toast.born)))
                .order(egui::Order::Foreground)
                .anchor(corner, vec2(slide - 20.0, y))
                .show(ctx, |ui| {
                    ui.set_opacity(entering * leaving);
                    Frame::new()
                        .fill(raised())
                        .stroke(Stroke::new(
                            1.0,
                            if toast.is_error { DANGER } else { line() },
                        ))
                        .corner_radius(RADIUS)
                        .inner_margin(Margin::symmetric(14, 9))
                        .show(ui, |ui| {
                            ui.set_max_width(440.0);
                            ui.horizontal(|ui| {
                                let (glyph, color) = if toast.is_error {
                                    (icons::WARNING, DANGER)
                                } else {
                                    (icons::CHECK, accent())
                                };
                                ui.label(
                                    egui::RichText::new(glyph)
                                        .font(theme::icon(18.0))
                                        .color(color),
                                );
                                ui.label(&toast.message);
                                if let Some(clip) = &toast.clip
                                    && widgets::button(ui, None, "Voir").clicked()
                                {
                                    opened = Some(clip.clone());
                                }
                                if widgets::icon_button(ui, icons::X, "Fermer").clicked() {
                                    closed = Some(index);
                                }
                            });
                        });
                });
            y += upward * (area.response.rect.height() + 8.0);
        }
        if let Some(clip) = opened {
            // Une image enregistrée s'ouvre avec le système, un clip dans l'éditeur.
            if clip
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
            {
                self.open_clip(ctx, &clip);
            } else {
                self.library.open(&clip);
            }
        }
        if let Some(index) = closed {
            self.toasts.remove(index);
        }
    }

    fn is_game_running(&self) -> bool {
        self.config.capture.source == Source::Auto && matches!(self.status.state, State::Running(_))
    }

    /// Cadence d'affichage : fluide au premier plan, discrète pendant une partie.
    fn schedule_repaint(&self, ctx: &egui::Context) {
        let (focused, minimized) =
            ctx.input(|i| (i.focused, i.viewport().minimized.unwrap_or(false)));
        let delay = match (minimized, focused) {
            // Le son et la capture ont leurs propres threads : ici, il n'y a rien à montrer.
            _ if self.hidden => Duration::from_secs(1),
            (true, _) => Duration::from_secs(1),
            (false, true) => Duration::from_millis(16),
            // Un jeu a mieux à faire de la carte graphique que nos indicateurs.
            (false, false) if self.is_game_running() => Duration::from_millis(200),
            (false, false) => Duration::from_millis(66),
        };
        ctx.request_repaint_after(delay);
    }
}

impl eframe::App for App {
    /// Appelée avant chaque image, et aussi quand la fenêtre est réduite ou cachée.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.receive(ctx);
        self.settle(ctx);
        self.follow_tray(ctx);
        self.follow_updates(ctx);
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        if self.hidden || minimized {
            self.commit(ctx);
            self.schedule_repaint(ctx);
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        if self.hidden {
            return;
        }
        let ctx = ui.ctx().clone();
        self.read_hotkey_entry(ui);

        // Le lecteur en plein écran couvre tout l'écran.
        #[cfg(windows)]
        if !ctx.input(|i| i.viewport().fullscreen.unwrap_or(false)) {
            Panel::top("barre")
                .exact_size(BAR_HEIGHT)
                .resizable(false)
                .show_separator_line(false)
                .frame(Frame::new().fill(background()))
                .show(ui, |ui| self.title_bar(ui));
        }
        if self.editor.is_some() {
            self.editor_screen(ui);
        } else {
            self.pages(ui);
        }
        self.updates_window(&ctx);
        self.show_toasts(&ctx);

        self.remember_window(&ctx);
        self.commit(&ctx);
        self.schedule_repaint(&ctx);
    }

    fn on_exit(&mut self) {
        if let Some(job) = self.cut.take() {
            job.cancel();
        }
        if self.config != self.saved {
            self.save();
        }
        // Le successeur attend la fin de ce programme-ci avant d'ouvrir sa fenêtre.
        if let Some(program) = &self.updates_ui.successor
            && let Err(e) = update::restart(program)
        {
            eprintln!("{e:#}");
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if theme::is_see_through() {
            [0.0; 4]
        } else {
            bg().to_normalized_gamma_f32()
        }
    }
}

impl App {
    /// Montre la fenêtre remise en place, une fois peinte à sa taille définitive.
    fn settle(&mut self, ctx: &egui::Context) {
        if self.settling == 0 {
            return;
        }
        self.settling -= 1;
        ctx.request_repaint();
        if self.settling == 0
            && !self.hidden
            && let Some(window) = self.window
        {
            window::cloak(window, false);
        }
    }

    /// Fermeture vers la zone de notification, et demandes venues de son icône.
    fn follow_tray(&mut self, ctx: &egui::Context) {
        while let Some(request) = self.tray.as_ref().and_then(Tray::poll) {
            match request {
                Request::Open => self.show_window(ctx),
                Request::Clip => self.replay.clip(),
                Request::ToggleBuffer => self.set_replay(!self.replay_on),
                Request::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                    ctx.request_repaint();
                }
            }
        }
        let closing = ctx.input(|i| i.viewport().close_requested());
        if closing && !self.quitting && self.config.close_to_tray && self.tray.is_some() {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.hide_window();
        }
        if self.hidden {
            // Répété sans effet : eframe montre la fenêtre de lui-même à la première image.
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        }
        if let Some(tray) = &self.tray {
            let buffer = match self.status.state {
                _ if !self.replay_on => Buffer::Paused,
                State::Waiting => Buffer::Waiting,
                _ => Buffer::Active,
            };
            tray.update(self.config.close_to_tray, buffer);
        }
    }

    fn hide_window(&mut self) {
        self.hidden = true;
        self.recording_hotkey = None;
        if let Some(editor) = &self.editor {
            editor.pause();
        }
        if self.config != self.saved {
            self.save();
        }
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.hidden = false;
        if let Some(window) = self.window {
            window::cloak(window, false);
        }
        for command in [
            ViewportCommand::Visible(true),
            ViewportCommand::Minimized(false),
            ViewportCommand::Focus,
        ] {
            ctx.send_viewport_cmd(command);
        }
        ctx.request_repaint();
    }

    fn pages(&mut self, ui: &mut Ui) {
        Panel::left("menu")
            .exact_size(sidebar::WIDTH)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new().fill(background()))
            .show(ui, |ui| self.sidebar(ui));
        Panel::bottom("etat")
            .exact_size(status_bar::HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new().fill(background()))
            .show(ui, |ui| self.status_bar(ui));
        egui::CentralPanel::default()
            .frame(Frame::new().fill(background()).inner_margin(Margin {
                left: 20,
                right: 20,
                top: 12,
                bottom: 14,
            }))
            .show(ui, |ui| {
                self.audio_error(ui);
                self.proposal(ui);
                match self.page {
                    Page::Mixer => self.mixer_page(ui),
                    Page::Clips => self.clips_page(ui),
                    Page::Settings => self.settings_page(ui),
                }
            });
    }
}

impl App {
    fn audio_error(&self, ui: &mut Ui) {
        let Some(error) = &self.audio.error else {
            return;
        };
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(icons::WARNING)
                    .font(theme::icon(17.0))
                    .color(DANGER),
            );
            let room = ui.available_width();
            let galley = widgets::elided(ui, error, theme::text(13.0), DANGER, room);
            ui.label(galley).on_hover_text(error);
        });
    }
}

fn favorite_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}
