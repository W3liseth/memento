//! Écrans et fenêtres sous macOS, et détection du jeu au premier plan.

use std::path::Path;

use anyhow::{Context, Result, bail};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::*;
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

use super::{MonitorInfo, Resolved, Target, WindowInfo};
use crate::audio::{Identity, Roster, is_companion, is_game, is_installed_game, is_probably_game};
use crate::config::{ChannelId, Source};

/// En dessous, c'est l'image d'attente d'un jeu plutôt que le jeu.
const SMALLEST_GAME: (f64, f64) = (640.0, 400.0);

/// Bureau lui-même, et ce qui l'entoure.
const SHELL: &[&str] = &["finder", "dock", "loginwindow", "screencaptureui"];

/// Numéro de la fenêtre que les essais disent au premier plan. Négatif : demander à macOS.
#[cfg(test)]
pub(in crate::capture) static PRETENDED_FRONT: std::sync::atomic::AtomicIsize =
    std::sync::atomic::AtomicIsize::new(-1);

fn displays() -> Vec<CGDirectDisplayID> {
    let mut list = [0; 32];
    let mut count = 0;
    // SAFETY: tableau de la taille annoncée.
    let status =
        unsafe { CGGetActiveDisplayList(list.len() as u32, list.as_mut_ptr(), &raw mut count) };
    if status != CGError::Success {
        return Vec::new();
    }
    list[..(count as usize).min(list.len())].to_vec()
}

/// Taille d'un écran, en pixels.
pub(in crate::capture) fn monitor_size(handle: isize) -> Option<(u32, u32)> {
    let mode = CGDisplayCopyDisplayMode(CGDirectDisplayID::try_from(handle).ok()?)?;
    let (width, height) = (
        CGDisplayMode::pixel_width(Some(&mode)),
        CGDisplayMode::pixel_height(Some(&mode)),
    );
    (width > 0 && height > 0).then_some((width as u32, height as u32))
}

pub fn list_monitors() -> Vec<MonitorInfo> {
    let mut displays = displays();
    displays.sort_by_key(|id| CGDisplayBounds(*id).origin.x as i64);
    let mut monitors: Vec<MonitorInfo> = Vec::new();
    for (id, number) in displays.into_iter().zip(1..) {
        let Some((width, height)) = monitor_size(id as isize) else {
            continue;
        };
        // Le numéro que donne macOS change d'un branchement à l'autre, pas celui du constructeur.
        let mut device = format!(
            "{:x}-{:x}-{:x}",
            CGDisplayVendorNumber(id),
            CGDisplayModelNumber(id),
            CGDisplaySerialNumber(id)
        );
        let twins = monitors.iter().filter(|m| m.device.starts_with(&device));
        match twins.count() {
            0 => {}
            twins => device.push_str(&format!("-{}", twins + 1)),
        }
        monitors.push(MonitorInfo {
            device,
            number,
            primary: CGDisplayIsMain(id),
            width,
            height,
            handle: id as isize,
            left: CGDisplayBounds(id).origin.x as i32,
        });
    }
    monitors
}

/// Fenêtre telle que macOS la décrit.
struct Window {
    number: isize,
    pid: i32,
    layer: i64,
    title: String,
    /// En points.
    place: CGRect,
    visible: bool,
}

type Description = NSDictionary<NSString, AnyObject>;

fn windows(options: CGWindowListOption, relative: CGWindowID) -> Vec<Window> {
    autoreleasepool(|_| {
        let Some(list) = CGWindowListCopyWindowInfo(options, relative) else {
            return Vec::new();
        };
        // SAFETY: macOS rend un tableau de dictionnaires dont les clés sont des textes, et
        // CFArray et NSArray sont le même objet, à libérer dans les deux cas.
        let list: Retained<NSArray<Description>> = unsafe {
            let list = CFRetained::into_raw(list).as_ptr().cast();
            Retained::from_raw(list).expect("liste non nulle")
        };
        list.iter().filter_map(|entry| describe(&entry)).collect()
    })
}

fn describe(entry: &Description) -> Option<Window> {
    let value = |key: &str| entry.objectForKey(&NSString::from_str(key));
    let number = |key: &str| value(key)?.downcast::<NSNumber>().ok();
    let bounds = value("kCGWindowBounds")?.downcast::<NSDictionary>().ok()?;
    let side = |key: &str| {
        let side = bounds.objectForKey(&NSString::from_str(key))?;
        Some(side.downcast::<NSNumber>().ok()?.as_f64())
    };
    let title = value("kCGWindowName").and_then(|t| t.downcast::<NSString>().ok());
    Some(Window {
        number: number("kCGWindowNumber")?.as_isize(),
        pid: number("kCGWindowOwnerPID")?.as_i32(),
        layer: number("kCGWindowLayer")?.as_i64(),
        title: title.map(|t| t.to_string()).unwrap_or_default(),
        place: CGRect {
            origin: CGPoint {
                x: side("X")?,
                y: side("Y")?,
            },
            size: CGSize {
                width: side("Width")?,
                height: side("Height")?,
            },
        },
        visible: number("kCGWindowIsOnscreen").is_some_and(|n| n.as_bool()),
    })
}

fn visible_windows() -> Vec<Window> {
    windows(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    )
}

fn window(handle: isize) -> Option<Window> {
    let number = CGWindowID::try_from(handle).ok()?;
    let mut found = windows(CGWindowListOption::OptionIncludingWindow, number).into_iter();
    found.find(|window| window.number == handle)
}

pub(in crate::capture) fn window_exists(handle: isize) -> bool {
    window(handle).is_some()
}

/// Écran où se trouve la plus grande partie d'une fenêtre.
fn screen_of(place: CGRect) -> Option<CGDirectDisplayID> {
    let along =
        |a: f64, length: f64, b: f64, other: f64| ((a + length).min(b + other) - a.max(b)).max(0.0);
    let shared = |id: &CGDirectDisplayID| {
        let screen = CGDisplayBounds(*id);
        along(
            place.origin.x,
            place.size.width,
            screen.origin.x,
            screen.size.width,
        ) * along(
            place.origin.y,
            place.size.height,
            screen.origin.y,
            screen.size.height,
        )
    };
    let screens = displays().into_iter();
    screens.max_by(|a, b| shared(a).total_cmp(&shared(b)))
}

/// Taille d'une fenêtre, en pixels.
pub(in crate::capture) fn window_size(handle: isize) -> Option<(u32, u32)> {
    let place = window(handle)?.place;
    let screen = screen_of(place)?;
    let scale = f64::from(monitor_size(screen as isize)?.0) / CGDisplayBounds(screen).size.width;
    let pixels = |length: f64| (length * scale).round() as u32;
    let size = (pixels(place.size.width), pixels(place.size.height));
    (size.0 > 1 && size.1 > 1).then_some(size)
}

/// Taille de l'écran où se trouve la fenêtre.
pub(in crate::capture) fn screen_size(handle: isize) -> Option<(u32, u32)> {
    monitor_size(screen_of(window(handle)?.place)? as isize)
}

fn program(window: &Window) -> Option<Identity> {
    Identity::of_pid(window.pid).filter(|program| !SHELL.contains(&program.key.as_str()))
}

/// Nom du programme filmé : celui de l'application, ou du fichier s'il n'y en a pas.
fn program_name(path: &Path) -> Option<String> {
    let bundled = path.extension().is_some_and(|e| e == "app");
    let name = if bundled {
        path.file_stem()
    } else {
        path.file_name()
    };
    Some(name?.to_string_lossy().into_owned())
}

/// Une vraie application, avec sa place dans le Dock.
fn is_ordinary(pid: i32) -> bool {
    let application = NSRunningApplication::runningApplicationWithProcessIdentifier(pid);
    application.is_some_and(|a| a.activationPolicy() == NSApplicationActivationPolicy::Regular)
}

/// Fenêtres ordinaires, visibles et titrées, hors Memento.
pub fn list_windows() -> Vec<WindowInfo> {
    let mut windows: Vec<_> = visible_windows()
        .into_iter()
        .filter(|w| w.layer == 0 && w.place.size.width > 80.0 && w.place.size.height > 60.0)
        .filter(|w| is_ordinary(w.pid))
        .filter_map(|window| {
            let program = program(&window)?;
            Some(WindowInfo {
                // Sans l'autorisation de filmer, macOS tait les titres.
                title: if window.title.is_empty() {
                    program.name
                } else {
                    window.title
                },
                exe: program.key,
                path: program.path,
                handle: window.number,
            })
        })
        .collect();
    windows.sort_by_key(|w| w.title.to_lowercase());
    windows
}

/// Plus grande fenêtre de l'application active.
fn front_window() -> Option<Window> {
    #[cfg(test)]
    {
        let pretended = PRETENDED_FRONT.load(std::sync::atomic::Ordering::Relaxed);
        if pretended >= 0 {
            return window(pretended);
        }
    }
    let front = NSWorkspace::sharedWorkspace().frontmostApplication()?;
    let pid = front.processIdentifier();
    let area = |w: &Window| w.place.size.width * w.place.size.height;
    let windows = visible_windows().into_iter().filter(|w| w.pid == pid);
    windows.max_by(|a, b| area(a).total_cmp(&area(b)))
}

/// Jeu qui a le focus : plein écran, ou en fenêtre s'il est installé avec les jeux, se dit jeu ou
/// est rangé dans le canal Game.
pub(in crate::capture) fn foreground_game(roster: &Roster) -> Option<Resolved> {
    let window = front_window()?;
    let program = program(&window)?;
    let in_game_channel = || {
        let roster = roster.lock();
        let mut voices = roster.voices.iter();
        voices.any(|v| v.pid == program.pid && v.channel == ChannelId::GAME)
    };
    let CGSize { width, height } = window.place.size;
    let fullscreen = || {
        screen_of(window.place).is_some_and(|screen| {
            let screen = CGDisplayBounds(screen).size;
            width >= screen.width && height >= screen.height
        })
    };
    let category = program.category();
    let installed = is_installed_game(&program.key, &program.path)
        || is_game(category.as_deref()) && !is_companion(&program.key);
    let large = width >= SMALLEST_GAME.0 && height >= SMALLEST_GAME.1;
    // Sur un Mac, toute application passe en plein écran d'un clic : une qui dit ce qu'elle est,
    // et qui n'est pas un jeu, n'en est pas un.
    let unknown = category.is_none() && !program.path.starts_with("/System");
    let is_game = (large && (installed || in_game_channel()))
        || (unknown && is_probably_game(&program.key, Some(&program.path)) && fullscreen());
    if !is_game {
        return None;
    }
    let process = program_name(&program.path);
    let label = if window.title.is_empty() || window.title.chars().count() > 48 {
        process.clone()?
    } else {
        window.title
    };
    Some(Resolved {
        target: Target::Window(window.number),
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

/// Jeu par lequel démarrer le tampon. Une fenêtre rangée dans le Dock n'a aucune image à donner.
pub(in crate::capture) fn game_to_record(
    roster: &Roster,
    known: Option<&Resolved>,
) -> Option<Resolved> {
    let hidden = |target| matches!(target, Target::Window(handle) if !window(handle).is_some_and(|w| w.visible));
    follow_game(roster, known).filter(|game| !hidden(game.target))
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
            // Le titre change souvent (onglet, niveau) : l'application suffit à défaut.
            let Some(window) = same_app()
                .find(|w| w.title == *title)
                .or_else(|| same_app().next())
            else {
                bail!("la fenêtre « {title} » n'est pas ouverte");
            };
            let process = program_name(&window.path);
            Ok(Resolved {
                target: Target::Window(window.handle),
                label: process.clone().unwrap_or_else(|| title.clone()),
                process,
            })
        }
    }
}
