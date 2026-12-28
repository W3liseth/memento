//! Petits utilitaires système partagés par les moteurs et l'interface.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) mod portal;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
pub(crate) mod x11;

use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
pub(crate) use linux::Process;
#[cfg(unix)]
use unix as os;
#[cfg(windows)]
use windows as os;

#[cfg(windows)]
pub use os::{ComGuard, friendly_name, process_path, take_com_string};
pub use os::{MediaSession, SingleInstance, now_ticks, step_aside};

/// Unités de temps de Media Foundation et de WASAPI, reprises partout : 100 ns.
pub const TICKS_PER_SECOND: i64 = 10_000_000;

/// Nom du système, pour les textes de l'interface.
pub const NAME: &str = if cfg!(windows) {
    "Windows"
} else if cfg!(target_os = "macos") {
    "macOS"
} else {
    "Linux"
};

/// Erreur d'un moteur qui n'existe que pour Windows.
#[cfg(unix)]
pub(crate) fn unavailable(what: &str) -> anyhow::Error {
    anyhow::anyhow!("{what} : pas encore disponible sur {NAME}")
}

/// Dossier de données de test : isole la configuration, le tampon et les clips.
fn override_dir() -> Option<PathBuf> {
    std::env::var_os("MEMENTO_DATA_DIR").map(PathBuf::from)
}

pub fn config_dir() -> PathBuf {
    override_dir().unwrap_or_else(os::config_dir)
}

pub fn buffer_dir() -> PathBuf {
    override_dir().map_or_else(os::buffer_dir, |dir| dir.join("buffer"))
}

pub fn default_clips_dir() -> PathBuf {
    override_dir().map_or_else(os::clips_dir, |dir| dir.join("clips"))
}

/// Attend que l'instance qui se ferme laisse la place, après une mise à jour.
pub fn wait_for_instance() -> Option<SingleInstance> {
    for _ in 0..200 {
        if let Some(instance) = SingleInstance::acquire() {
            return Some(instance);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    None
}

/// Nom propre à cette instance : une instance de test ignore l'application normale.
pub fn instance_name() -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    match override_dir() {
        None => "Memento".to_owned(),
        Some(dir) => {
            let mut hasher = DefaultHasher::new();
            dir.hash(&mut hasher);
            format!("Memento-{:016x}", hasher.finish())
        }
    }
}

/// Chemin libre dans un dossier : « nom.mp4 », puis « nom (2).mp4 », etc.
pub fn free_path(dir: &Path, stem: &str, extension: &str) -> PathBuf {
    let mut path = dir.join(format!("{stem}.{extension}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem} ({n}).{extension}"));
        n += 1;
    }
    path
}
