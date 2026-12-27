//! Écrans et fenêtres que l'on peut filmer.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use std::path::PathBuf;

#[cfg(target_os = "linux")]
use self::linux as os;
#[cfg(target_os = "linux")]
pub(super) use self::linux::{PORTAL, monitor_place};
#[cfg(target_os = "macos")]
use self::macos as os;
#[cfg(all(test, target_os = "macos"))]
pub(super) use self::macos::PRETENDED_FRONT;
#[cfg(target_os = "macos")]
pub(super) use self::macos::{monitor_size, window_size};
#[cfg(windows)]
use self::windows as os;
#[cfg(all(test, windows))]
pub(super) use self::windows::PRETENDED_FRONT;
#[cfg(windows)]
pub(super) use self::windows::{client_area, window_minimized};
pub(super) use os::{foreground_game, game_to_record, resolve, screen_size, window_exists};
pub use os::{list_monitors, list_windows};

/// Ce que la capture doit filmer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Monitor(isize),
    Window(isize),
}

#[derive(Clone, Debug)]
pub(super) struct Resolved {
    pub target: Target,
    pub label: String,
    /// Programme filmé, tel que le Gestionnaire des tâches le nomme.
    pub process: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorInfo {
    pub device: String,
    pub number: u32,
    pub primary: bool,
    pub width: u32,
    pub height: u32,
    pub(super) handle: isize,
    left: i32,
}

impl MonitorInfo {
    /// Écran que le système fait choisir lui-même, au moment d'enregistrer.
    pub fn is_chooser(&self) -> bool {
        self.number == 0
    }

    pub fn label(&self) -> String {
        if self.is_chooser() {
            "Écran partagé".to_owned()
        } else {
            format!("Écran {}", self.number)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub title: String,
    pub exe: String,
    pub path: PathBuf,
    pub(super) handle: isize,
}
