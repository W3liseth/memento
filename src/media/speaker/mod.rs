//! Sortie audio du lecteur.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(super) use self::linux::play;
#[cfg(target_os = "macos")]
pub(super) use self::macos::play;
#[cfg(windows)]
pub(super) use self::windows::play;
