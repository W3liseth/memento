//! Écrans et fenêtres sous Linux, et détection du jeu au premier plan.
//!
//! Les fenêtres se voient par X11, même sur un bureau Wayland, où XWayland héberge les jeux. Un
//! écran Wayland, lui, se choisit dans la fenêtre du système.

use anyhow::{Context, Result, bail};
use x11rb::protocol::randr::{self, MonitorInfo as Output};
use x11rb::protocol::xproto::{ConnectionExt, MapState, Window};

use super::{MonitorInfo, Resolved, Target, WindowInfo};
use crate::audio::{Roster, is_companion, is_installed_game, is_probably_game};
use crate::config::{ChannelId, Source};
use crate::system::Process;
use crate::system::x11::{Desk, is_wayland};

/// Écran ou fenêtre que le système fait choisir.
pub(in crate::capture) const PORTAL: isize = -1;
const PORTAL_NAME: &str = "portail";

/// En dessous, c'est l'image d'attente d'un jeu plutôt que le jeu.
const SMALLEST_GAME: (u32, u32) = (640, 400);

/// Bureau lui-même, et ce qui l'entoure.
const SHELL: &[&str] = &[
    "plasmashell",
    "gnome-shell",
    "mutter-x11-frames",
    "xdg-desktop-portal-gtk",
    "ksmserver",
    "kwin_x11",
    "xfdesktop",
    "xfce4-panel",
    "nemo-desktop",
    "cinnamon",
];

#[derive(Clone, Copy)]
struct Rect {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
}

impl Rect {
    fn covers(self, other: Self) -> bool {
        self.left <= other.left
            && self.top <= other.top
            && self.left + self.width as i32 >= other.left + other.width as i32
            && self.top + self.height as i32 >= other.top + other.height as i32
    }

    /// Surface commune.
    fn shared(self, other: Self) -> i64 {
        let along = |a: i32, length: u32, b: i32, other: u32| {
            i64::from((a + length as i32).min(b + other as i32) - a.max(b)).max(0)
        };
        along(self.left, self.width, other.left, other.width)
            * along(self.top, self.height, other.top, other.height)
    }
}

fn outputs(desk: &Desk) -> Vec<Output> {
    let ask = randr::get_monitors(&desk.conn, desk.root, true);
    let reply = ask.ok().and_then(|cookie| cookie.reply().ok());
    reply.map(|reply| reply.monitors).unwrap_or_default()
}

fn place(output: &Output) -> Rect {
    Rect {
        left: output.x.into(),
        top: output.y.into(),
        width: output.width.into(),
        height: output.height.into(),
    }
}

pub fn list_monitors() -> Vec<MonitorInfo> {
    let desk = Desk::shared();
    let mut outputs = desk.map(outputs).unwrap_or_default();
    if is_wayland() {
        // La taille ne sert qu'à estimer le poids des clips.
        let main = outputs.iter().find(|o| o.primary).or(outputs.first());
        let (width, height) = main.map_or((1920, 1080), |o| (o.width.into(), o.height.into()));
        return vec![MonitorInfo {
            device: PORTAL_NAME.to_owned(),
            number: 0,
            primary: true,
            width,
            height,
            handle: PORTAL,
            left: 0,
        }];
    }
    let Some(desk) = desk else { return Vec::new() };
    outputs.sort_by_key(|o| o.x);
    let has_primary = outputs.iter().any(|o| o.primary);
    let numbered = outputs.iter().zip(1..);
    numbered
        .filter_map(|(output, number)| {
            let name = desk.conn.get_atom_name(output.name).ok()?.reply().ok()?;
            Some(MonitorInfo {
                device: String::from_utf8_lossy(&name.name).into_owned(),
                number,
                primary: output.primary || !has_primary && number == 1,
                width: output.width.into(),
                height: output.height.into(),
                handle: output.name as isize,
                left: output.x.into(),
            })
        })
        .collect()
}

/// Place d'un écran dans l'image du bureau.
pub(in crate::capture) fn monitor_place(handle: isize) -> Option<(i32, i32, u32, u32)> {
    let mut outputs = outputs(Desk::shared()?).into_iter();
    let place = place(&outputs.find(|o| o.name as isize == handle)?);
    Some((place.left, place.top, place.width, place.height))
}

/// Fenêtre d'un programme, telle que la capture en a besoin.
struct Program {
    pid: u32,
    exe: String,
    process: Process,
}

fn program(desk: &Desk, window: Window) -> Option<Program> {
    let pid = desk.owner(window)?;
    if pid == std::process::id() {
        return None;
    }
    let process = Process::of(pid);
    let name = process.path.as_ref()?.to_string_lossy();
    let exe = name.rsplit(['/', '\\']).next()?.to_lowercase();
    Some(Program { pid, exe, process })
}

/// Nom du programme, avec ses majuscules.
fn program_name(program: &Program) -> Option<String> {
    let path = program.process.path.as_ref()?.to_string_lossy();
    path.rsplit(['/', '\\']).next().map(str::to_owned)
}

/// Fenêtres ordinaires, visibles et titrées, hors Memento.
pub fn list_windows() -> Vec<WindowInfo> {
    let Some(desk) = Desk::shared() else {
        return Vec::new();
    };
    let clients = desk.numbers(desk.root, desk.atoms._NET_CLIENT_LIST);
    let mut windows: Vec<_> = clients
        .into_iter()
        .filter_map(|window| describe(desk, window))
        .collect();
    windows.sort_by_key(|w| w.title.to_lowercase());
    windows
}

fn describe(desk: &Desk, window: Window) -> Option<WindowInfo> {
    let kinds = desk.numbers(window, desk.atoms._NET_WM_WINDOW_TYPE);
    let furniture = [
        desk.atoms._NET_WM_WINDOW_TYPE_DESKTOP,
        desk.atoms._NET_WM_WINDOW_TYPE_DOCK,
    ];
    if kinds.iter().any(|kind| furniture.contains(kind)) {
        return None;
    }
    let title = desk.title(window);
    let program = program(desk, window)?;
    if title.is_empty() || SHELL.contains(&program.exe.as_str()) {
        return None;
    }
    Some(WindowInfo {
        title,
        exe: program.exe,
        path: program.process.path?,
        handle: window as isize,
    })
}

fn geometry(desk: &Desk, window: Window) -> Option<Rect> {
    let size = desk.conn.get_geometry(window).ok()?;
    let corner = desk
        .conn
        .translate_coordinates(window, desk.root, 0, 0)
        .ok()?;
    let (size, corner) = (size.reply().ok()?, corner.reply().ok()?);
    Some(Rect {
        left: corner.dst_x.into(),
        top: corner.dst_y.into(),
        width: size.width.into(),
        height: size.height.into(),
    })
}

pub(in crate::capture) fn window_exists(handle: isize) -> bool {
    Desk::shared().is_some_and(|desk| geometry(desk, handle as Window).is_some())
}

fn window_minimized(desk: &Desk, window: Window) -> bool {
    let ask = desk.conn.get_window_attributes(window).ok();
    let shown = ask.and_then(|cookie| cookie.reply().ok());
    shown.is_none_or(|shown| shown.map_state != MapState::VIEWABLE)
        || desk
            .numbers(window, desk.atoms._NET_WM_STATE)
            .contains(&desk.atoms._NET_WM_STATE_HIDDEN)
}

/// Écran où se trouve la plus grande partie de la fenêtre.
fn window_screen(desk: &Desk, window: Rect) -> Option<Rect> {
    let screens = outputs(desk).into_iter().map(|output| place(&output));
    screens.max_by_key(|screen| window.shared(*screen))
}

/// Taille de l'écran où se trouve la fenêtre.
pub(in crate::capture) fn screen_size(handle: isize) -> Option<(u32, u32)> {
    let desk = Desk::shared()?;
    let screen = window_screen(desk, geometry(desk, handle as Window)?)?;
    Some((screen.width, screen.height))
}

/// Jeu qui a le focus : plein écran, ou en fenêtre s'il est installé avec les jeux ou rangé
/// dans le canal Game.
pub(in crate::capture) fn foreground_game(roster: &Roster) -> Option<Resolved> {
    let desk = Desk::shared()?;
    let front = desk.numbers(desk.root, desk.atoms._NET_ACTIVE_WINDOW);
    let window = *front.first().filter(|window| **window != 0)?;
    let program = program(desk, window)?;
    if SHELL.contains(&program.exe.as_str()) {
        return None;
    }
    let in_game_channel = || {
        let roster = roster.lock();
        let mut voices = roster.voices.iter();
        voices.any(|v| v.pid == program.pid && v.channel == ChannelId::GAME)
    };
    let place = geometry(desk, window)?;
    let path = program.process.path.as_deref()?;
    let fullscreen = window_screen(desk, place).is_some_and(|screen| place.covers(screen));
    let large = place.width >= SMALLEST_GAME.0 && place.height >= SMALLEST_GAME.1;
    let installed = is_installed_game(&program.exe, path)
        || program.process.game && !is_companion(&program.exe);
    let is_game = (is_probably_game(&program.exe, Some(path)) && fullscreen)
        || (large && (installed || in_game_channel()));
    if !is_game {
        return None;
    }
    let title = desk.title(window);
    let process = program_name(&program);
    let label = if title.is_empty() || title.chars().count() > 48 {
        process.clone()?
    } else {
        title
    };
    Some(Resolved {
        target: Target::Window(window as isize),
        label,
        process,
    })
}

/// Jeu à suivre : celui au premier plan, sinon le précédent tant que sa fenêtre existe.
fn follow_game(roster: &Roster, known: Option<&Resolved>) -> Option<Resolved> {
    foreground_game(roster).or_else(|| {
        let known = known?;
        matches!(known.target, Target::Window(handle) if window_exists(handle))
            .then(|| known.clone())
    })
}

/// Jeu par lequel démarrer le tampon. Une fenêtre réduite n'a aucune image à donner.
pub(in crate::capture) fn game_to_record(
    roster: &Roster,
    known: Option<&Resolved>,
) -> Option<Resolved> {
    let desk = Desk::shared()?;
    let minimized = |target| matches!(target, Target::Window(handle) if window_minimized(desk, handle as Window));
    follow_game(roster, known).filter(|game| !minimized(game.target))
}

/// Traduit la source choisie en cible concrète. `current` évite de quitter un jeu en cours
/// quand l'utilisateur change de fenêtre.
pub(in crate::capture) fn resolve(
    source: &Source,
    current: Option<&Resolved>,
    roster: &Roster,
) -> Result<Resolved> {
    match source {
        Source::Auto => follow_game(roster, current).context("aucun jeu au premier plan"),
        Source::Monitor { device } => {
            let monitors = list_monitors();
            let named = monitors.iter().find(|m| m.device == *device);
            let monitor = named.or_else(|| monitors.iter().find(|m| m.primary));
            let monitor = monitor.context("aucun écran détecté")?;
            Ok(Resolved {
                target: Target::Monitor(monitor.handle),
                label: monitor.label(),
                process: None,
            })
        }
        Source::Window { exe, title } => {
            if let Some(current) = current
                && let Target::Window(handle) = current.target
                && window_exists(handle)
            {
                return Ok(current.clone());
            }
            let windows = list_windows();
            let same_app = || windows.iter().filter(|w| w.exe == *exe);
            // Le titre change souvent (onglet, niveau) : l'exécutable suffit à défaut.
            let Some(window) = same_app()
                .find(|w| w.title == *title)
                .or_else(|| same_app().next())
            else {
                bail!("la fenêtre « {title} » n'est pas ouverte");
            };
            let name = window.path.to_string_lossy();
            let process = name.rsplit(['/', '\\']).next().map(str::to_owned);
            Ok(Resolved {
                target: Target::Window(window.handle),
                label: process.clone().unwrap_or_else(|| title.clone()),
                process,
            })
        }
    }
}
