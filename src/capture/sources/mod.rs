//! Écrans et fenêtres que l'on peut filmer.

#[cfg(windows)]
mod windows;

use std::path::PathBuf;

#[cfg(windows)]
pub(super) use self::windows::{
    Resolved, Target, client_area, foreground_game, resolve, window_exists, window_minimized,
};
#[cfg(windows)]
pub use self::windows::{list_monitors, list_windows};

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
pub fn list_monitors() -> Vec<MonitorInfo> {
    Vec::new()
}

#[cfg(unix)]
pub fn list_windows() -> Vec<WindowInfo> {
    Vec::new()
}
