//! Ce qu'eframe ne sait pas faire de la fenêtre : place d'une session à l'autre, barre de titre
//! intégrée, liseré et matière du fond.
//!
//! macOS et Linux gardent la fenêtre ordinaire de leur bureau.

#[cfg(windows)]
pub mod frame;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use self::unix::*;
#[cfg(windows)]
pub use self::windows::*;
