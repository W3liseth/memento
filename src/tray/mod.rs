//! Icône de la zone de notification, et rappel de la fenêtre par un second lancement.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(crate) use self::unix::{Tray, icon_side, reopen};
#[cfg(windows)]
pub(crate) use self::windows::{Tray, icon_side, reopen};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Request {
    Open,
    Clip,
    ToggleBuffer,
    Quit,
}

/// Image RGBA carrée, non prémultipliée.
pub(crate) struct Image {
    pub rgba: Vec<u8>,
    pub size: u32,
}
