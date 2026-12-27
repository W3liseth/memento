//! Écrans et fenêtres que l'on peut filmer.

#[cfg(windows)]
mod windows;

use std::path::PathBuf;

#[cfg(all(test, windows))]
pub(super) use self::windows::PRETENDED_FRONT;
#[cfg(windows)]
pub(super) use self::windows::{
    client_area, foreground_game, game_to_record, resolve, screen_size, window_exists,
    window_minimized,
};
#[cfg(windows)]
pub use self::windows::{list_monitors, list_windows};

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
    pub fn label(&self) -> String {
        format!("Écran {}", self.number)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub title: String,
    pub exe: String,
    pub path: PathBuf,
    pub(super) handle: isize,
}

#[cfg(unix)]
pub(super) fn game_to_record(_: &crate::audio::Roster, _: Option<&Resolved>) -> Option<Resolved> {
    None
}

#[cfg(unix)]
pub fn list_monitors() -> Vec<MonitorInfo> {
    Vec::new()
}

#[cfg(unix)]
pub fn list_windows() -> Vec<WindowInfo> {
    Vec::new()
}
