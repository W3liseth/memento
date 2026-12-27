//! Écrans et fenêtres capturables, et détection du jeu au premier plan.

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MONITORINFOEXW, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GWL_STYLE, GetClientRect, GetWindowLongW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
    MONITORINFOF_PRIMARY, WS_CAPTION, WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;

use super::{MonitorInfo, Resolved, Target, WindowInfo};
use crate::audio::{Roster, is_installed_game, is_probably_game};
use crate::config::{ChannelId, Source};
use crate::system;

/// Zone de contenu d'une fenêtre, relative à l'image que Windows en capture (qui suit les
/// bords visibles, sans l'ombre).
pub(in crate::capture) fn client_area(handle: isize) -> Option<RECT> {
    let window = HWND(handle as *mut _);
    let mut frame = RECT::default();
    let mut client = RECT::default();
    let mut origin = POINT::default();
    // SAFETY: sorties locales de la bonne taille ; un handle périmé rend une erreur.
    unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut frame).cast(),
            size_of::<RECT>() as u32,
        )
        .ok()?;
        GetClientRect(window, &mut client).ok()?;
        ClientToScreen(window, &mut origin).ok().ok()?;
    }
    let (left, top) = (origin.x - frame.left, origin.y - frame.top);
    Some(RECT {
        left,
        top,
        right: left + client.right,
        bottom: top + client.bottom,
    })
}

pub fn list_monitors() -> Vec<MonitorInfo> {
    unsafe extern "system" fn visit(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        // SAFETY: `data` est le Vec passé ci-dessous, vivant pendant l'énumération synchrone.
        let list = unsafe { &mut *(data.0 as *mut Vec<MonitorInfo>) };
        list.extend(monitor_info(monitor));
        true.into()
    }
    let mut list: Vec<MonitorInfo> = Vec::new();
    // SAFETY: énumération synchrone, le pointeur ne lui survit pas.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(visit), LPARAM(&raw mut list as isize)) };
    list.sort_by_key(|m| m.left);
    list
}

fn monitor_info(monitor: HMONITOR) -> Option<MonitorInfo> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: cbSize annonce la structure étendue.
    unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()) }
        .ok()
        .ok()?;
    let rect = info.monitorInfo.rcMonitor;
    let device = wide_to_string(&info.szDevice);
    Some(MonitorInfo {
        number: device
            .trim_start_matches(|c: char| !c.is_ascii_digit())
            .parse()
            .unwrap_or(0),
        device,
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        width: (rect.right - rect.left).unsigned_abs(),
        height: (rect.bottom - rect.top).unsigned_abs(),
        handle: monitor.0 as isize,
        left: rect.left,
    })
}

/// Fenêtres ordinaires, visibles et titrées, hors Memento.
pub fn list_windows() -> Vec<WindowInfo> {
    unsafe extern "system" fn visit(window: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` est le Vec passé ci-dessous, vivant pendant l'énumération synchrone.
        let list = unsafe { &mut *(data.0 as *mut Vec<HWND>) };
        list.push(window);
        true.into()
    }
    let mut handles: Vec<HWND> = Vec::new();
    // SAFETY: énumération synchrone, le pointeur ne lui survit pas.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut handles as isize)) };
    let mut windows: Vec<_> = handles.into_iter().filter_map(describe_window).collect();
    windows.sort_by_key(|w| w.title.to_lowercase());
    windows
}

fn describe_window(window: HWND) -> Option<WindowInfo> {
    // SAFETY: lectures d'attributs ; une fenêtre fermée entre-temps rend des valeurs vides.
    unsafe {
        if !IsWindowVisible(window).as_bool()
            || GetWindowLongW(window, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0
        {
            return None;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
        if cloaked != 0 {
            return None;
        }
    }
    let title = window_title(window);
    if title.is_empty() {
        return None;
    }
    let (_, exe, path) = window_process(window)?;
    // La « fenêtre » de l'explorateur est le bureau.
    if exe == "explorer.exe" && title == "Program Manager" {
        return None;
    }
    Some(WindowInfo {
        title,
        exe,
        path,
        handle: window.0 as isize,
    })
}

fn window_title(window: HWND) -> String {
    let mut buffer = [0u16; 256];
    // SAFETY: la longueur du tampon est portée par la slice.
    let length = unsafe { GetWindowTextW(window, &mut buffer) };
    String::from_utf16_lossy(&buffer[..length.max(0) as usize])
        .trim()
        .to_owned()
}

/// Identifiant, nom en minuscules et chemin du programme d'une fenêtre, hors Memento.
fn window_process(window: HWND) -> Option<(u32, String, PathBuf)> {
    let mut pid = 0;
    // SAFETY: pointeur local valide.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if pid == std::process::id() {
        return None;
    }
    let path = system::process_path(pid)?;
    let exe = path.file_name()?.to_string_lossy().to_lowercase();
    Some((pid, exe, path))
}

fn hwnd(handle: isize) -> HWND {
    HWND(handle as *mut _)
}

pub(in crate::capture) fn window_exists(handle: isize) -> bool {
    // SAFETY: accepte n'importe quelle valeur de handle.
    unsafe { IsWindow(Some(hwnd(handle))).as_bool() }
}

pub(in crate::capture) fn window_minimized(handle: isize) -> bool {
    // SAFETY: accepte n'importe quelle valeur de handle.
    unsafe { IsIconic(hwnd(handle)).as_bool() }
}

const SHELL: &[&str] = &[
    "explorer.exe",
    "shellexperiencehost.exe",
    "searchhost.exe",
    "startmenuexperiencehost.exe",
    "lockapp.exe",
    "textinputhost.exe",
    "screenclippinghost.exe",
    "snippingtool.exe",
];

/// En dessous, c'est l'image d'attente d'un jeu plutôt que le jeu.
const SMALLEST_GAME: (i32, i32) = (640, 400);

/// Sans bordure et sur tout l'écran.
fn is_fullscreen(window: HWND) -> bool {
    let mut rect = RECT::default();
    // SAFETY: lectures d'attributs sur une fenêtre qui peut disparaître sans danger.
    unsafe {
        if GetWindowLongW(window, GWL_STYLE) as u32 & WS_CAPTION.0 == WS_CAPTION.0
            || GetWindowRect(window, &mut rect).is_err()
        {
            return false;
        }
    }
    window_screen(window).is_some_and(|screen| {
        rect.left <= screen.left
            && rect.top <= screen.top
            && rect.right >= screen.right
            && rect.bottom >= screen.bottom
    })
}

/// Écran où se trouve la fenêtre.
fn window_screen(window: HWND) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: cbSize annonce la structure ; une fenêtre périmée rend l'écran le plus proche.
    unsafe {
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, &mut info).ok().ok()?;
    }
    Some(info.rcMonitor)
}

/// Taille de l'écran où se trouve la fenêtre.
pub(in crate::capture) fn screen_size(handle: isize) -> Option<(u32, u32)> {
    let screen = window_screen(hwnd(handle))?;
    Some((
        (screen.right - screen.left).unsigned_abs(),
        (screen.bottom - screen.top).unsigned_abs(),
    ))
}

/// Remplace la fenêtre active pendant les essais, pour ne jamais prendre le focus.
#[cfg(test)]
pub(in crate::capture) static PRETENDED_FRONT: std::sync::atomic::AtomicIsize =
    std::sync::atomic::AtomicIsize::new(0);

fn front_window() -> Option<HWND> {
    #[cfg(test)]
    let window = hwnd(PRETENDED_FRONT.load(std::sync::atomic::Ordering::Relaxed));
    // SAFETY: lecture sans condition ; la fenêtre peut être nulle.
    #[cfg(not(test))]
    let window = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
    (!window.is_invalid()).then_some(window)
}

/// Jeu qui a le focus : plein écran, ou en fenêtre s'il est installé avec les jeux ou rangé
/// dans le canal Game.
pub(in crate::capture) fn foreground_game(roster: &Roster) -> Option<Resolved> {
    let window = front_window()?;
    let (pid, exe, path) = window_process(window)?;
    if SHELL.contains(&exe.as_str()) {
        return None;
    }
    let in_game_channel = || {
        let roster = roster.lock();
        let mut voices = roster.voices.iter();
        voices.any(|v| v.pid == pid && v.channel == ChannelId::GAME)
    };
    let mut client = RECT::default();
    // SAFETY: sortie locale ; en cas d'erreur la taille reste nulle.
    let _ = unsafe { GetClientRect(window, &mut client) };
    let large = client.right >= SMALLEST_GAME.0 && client.bottom >= SMALLEST_GAME.1;
    let is_game = (is_probably_game(&exe, Some(&path)) && is_fullscreen(window))
        || (large && (is_installed_game(&exe, &path) || in_game_channel()));
    if !is_game {
        return None;
    }
    let title = window_title(window);
    let label = if title.is_empty() || title.chars().count() > 48 {
        system::friendly_name(&path)
    } else {
        title
    };
    Some(Resolved {
        target: Target::Window(window.0 as isize),
        label,
        process: process_name(&path),
    })
}

fn process_name(path: &std::path::Path) -> Option<String> {
    Some(path.file_name()?.to_string_lossy().into_owned())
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
    follow_game(roster, known)
        .filter(|game| !matches!(game.target, Target::Window(handle) if window_minimized(handle)))
}

fn primary_monitor() -> Result<Resolved> {
    // SAFETY: rend toujours un écran avec ce drapeau s'il en existe un.
    let handle = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
    let info = monitor_info(handle).ok_or_else(|| anyhow!("aucun écran détecté"))?;
    Ok(Resolved {
        target: Target::Monitor(info.handle),
        label: info.label(),
        process: None,
    })
}

/// Traduit la source choisie en cible concrète. `current` évite de quitter un jeu en cours
/// quand l'utilisateur fait Alt+Tab.
pub(in crate::capture) fn resolve(
    source: &Source,
    current: Option<&Resolved>,
    roster: &Roster,
) -> Result<Resolved> {
    match source {
        Source::Auto => follow_game(roster, current).context("aucun jeu au premier plan"),
        Source::Monitor { device } => {
            match list_monitors().into_iter().find(|m| m.device == *device) {
                Some(monitor) => Ok(Resolved {
                    target: Target::Monitor(monitor.handle),
                    label: monitor.label(),
                    process: None,
                }),
                None => primary_monitor(),
            }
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
            Ok(Resolved {
                target: Target::Window(window.handle),
                label: system::friendly_name(&window.path),
                process: process_name(&window.path),
            })
        }
    }
}

pub(in crate::capture) fn wide_to_string(text: &[u16]) -> String {
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}
