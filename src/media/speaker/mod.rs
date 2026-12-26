//! Sortie audio du lecteur.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(super) use self::unix::play;
#[cfg(windows)]
pub(super) use self::windows::play;
