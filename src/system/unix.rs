//! macOS et Linux.

use std::fs::{File, TryLockError};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;

use anyhow::Result;

/// Dossier de Memento dans ceux du système, écrit selon l'usage de chacun.
const FOLDER: &str = if cfg!(target_os = "macos") {
    "Memento"
} else {
    "memento"
};

/// Rien à préparer avant d'utiliser les codecs.
pub struct MediaSession;

impl MediaSession {
    pub fn start() -> Result<Self> {
        Ok(Self)
    }
}

/// Horloge monotone en unités de 100 ns.
pub fn now_ticks() -> i64 {
    static START: OnceLock<Instant> = OnceLock::new();
    (START.get_or_init(Instant::now).elapsed().as_nanos() / 100) as i64
}

/// Fait passer le thread courant après les autres : un travail de fond ne ralentit pas un jeu.
pub fn step_aside() {
    // SAFETY: ne change que le thread courant, que Linux désigne par zéro ; un refus le laisse
    // comme il était.
    #[cfg(target_os = "linux")]
    let _ = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
    // SAFETY: ne change que le thread courant ; un refus le laisse comme il était.
    #[cfg(target_os = "macos")]
    let _ = unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
}

pub(super) fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(FOLDER)
}

pub(super) fn buffer_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(FOLDER)
        .join("buffer")
}

pub(super) fn clips_dir() -> PathBuf {
    dirs::video_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("Memento")
}

/// Verrou d'instance unique. Le système le lève à la fin du processus, même brutale.
pub struct SingleInstance {
    _lock: Option<File>,
}

impl SingleInstance {
    /// Rend `None` si une autre instance tourne.
    pub fn acquire() -> Option<Self> {
        let dir = super::config_dir();
        let lock = std::fs::create_dir_all(&dir).and_then(|()| File::create(dir.join("lock")));
        // Sans fichier de verrou, mieux vaut une instance de trop qu'aucune.
        let Ok(lock) = lock else {
            return Some(Self { _lock: None });
        };
        match lock.try_lock() {
            Err(TryLockError::WouldBlock) => None,
            Ok(()) | Err(TryLockError::Error(_)) => Some(Self { _lock: Some(lock) }),
        }
    }
}
