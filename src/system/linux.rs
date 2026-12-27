//! Ce que Linux dit des programmes qui tournent.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub(crate) struct Process {
    pub path: Option<PathBuf>,
    /// Lancé par Steam comme un jeu.
    pub game: bool,
}

impl Process {
    pub fn of(pid: u32) -> Self {
        let folder = Path::new("/proc").join(pid.to_string());
        let program = std::fs::read_link(folder.join("exe")).ok();
        let words = std::fs::read(folder.join("cmdline")).unwrap_or_default();
        let first = words.split(|b| *b == 0).next().unwrap_or_default();
        let first = String::from_utf8_lossy(first).into_owned();
        // Sous Wine, le vrai programme est le premier mot : « Z:\jeux\Hades.exe ».
        let path = if first.to_lowercase().ends_with(".exe") {
            Some(PathBuf::from(first))
        } else {
            program
        };
        let launcher = path.as_ref().and_then(|p| p.file_name()).is_some_and(|n| {
            let name = n.to_string_lossy().to_lowercase();
            name.starts_with("steam") || name.starts_with("pressure-vessel")
        });
        // Steam numérote les jeux qu'il lance.
        let around = std::fs::read(folder.join("environ")).unwrap_or_default();
        let numbered = around.split(|b| *b == 0).any(|variable| {
            variable
                .strip_prefix(b"SteamAppId=")
                .is_some_and(|id| !id.is_empty() && id != b"0")
        });
        Self {
            path,
            game: numbered && !launcher,
        }
    }
}
