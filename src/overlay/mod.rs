//! Annonce affichée par-dessus le jeu : clip enregistré, sortie audio changée.
//!
//! La fenêtre est exclue de toute capture d'écran par Windows lui-même. Si cette exclusion
//! échoue, l'annonce n'est pas montrée : elle ne doit jamais se retrouver dans une vidéo.

#[cfg(windows)]
mod windows;

use parking_lot::Mutex;

#[cfg(all(test, windows))]
pub(crate) use self::windows::preview;
#[cfg(windows)]
pub(crate) use self::windows::show;
use crate::config::DEFAULT_ACCENT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Reste affichée jusqu'à la suivante.
    Working,
    Done,
    Failed,
}

#[derive(Clone, Debug)]
pub(crate) struct Notice {
    pub kind: Kind,
    pub title: String,
    pub detail: String,
    /// S'affiche même quand Memento est la fenêtre active, pour ce que sa page ne dit pas.
    pub over_memento: bool,
}

/// Couleurs réglables. L'annonce part d'un autre thread que l'interface.
#[derive(Clone, Copy)]
pub(crate) struct Colors {
    pub accent: [u8; 3],
    pub surface: [u8; 3],
    pub muted: [u8; 3],
}

static COLORS: Mutex<Colors> = Mutex::new(Colors {
    accent: DEFAULT_ACCENT,
    surface: [0x2E, 0x1F, 0x32],
    muted: [0xBF, 0xAA, 0xBB],
});

pub(crate) fn set_colors(colors: Colors) {
    *COLORS.lock() = colors;
}

/// Rien à annoncer tant que l'enregistrement n'existe pas sur ce système.
#[cfg(unix)]
pub(crate) fn show(_notice: Notice) {}
