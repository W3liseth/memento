//! Lancement à l'ouverture de la session.

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use self::windows::{is_enabled, set};

/// Argument reçu quand c'est le système qui lance Memento.
pub const ARGUMENT: &str = "--demarrage";

/// Sans tampon ni raccourcis, démarrer avec la session n'apporterait rien : pas proposé.
#[cfg(unix)]
pub fn is_enabled() -> bool {
    false
}

#[cfg(unix)]
pub fn set(_enabled: bool) -> anyhow::Result<()> {
    Err(crate::system::unavailable("Démarrage automatique"))
}
