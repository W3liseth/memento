//! Application à laquelle appartient un son, d'après ce qu'elle dit au serveur de son.

use std::ffi::CStr;
use std::path::{Path, PathBuf};

use crate::audio::classify;
use crate::config::ChannelId;

/// Clé commune avec Windows et macOS.
const SYSTEM_SOUNDS: &str = "sons-systeme";

/// Programmes qui en font tourner d'autres : leur propre nom ne dit rien.
const HOSTS: &[&str] = &[
    "wine",
    "wine64",
    "wine-preloader",
    "wine64-preloader",
    "python",
    "python3",
    "java",
    "electron",
    "node",
    "mono",
    "gjs",
    "gjs-console",
    "bwrap",
];

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Identity {
    pub key: String,
    pub name: String,
    pub path: Option<PathBuf>,
    /// Lancé par Steam comme un jeu.
    game: bool,
}

impl Identity {
    /// `property` rend une propriété du son ou, à défaut, de l'application.
    pub fn of(property: impl Fn(&CStr) -> Option<String>) -> Self {
        let role = property(c"media.role");
        if role.as_deref() == Some("event") || property(c"event.id").is_some() {
            return Self {
                key: SYSTEM_SOUNDS.to_owned(),
                name: "Sons système".to_owned(),
                path: None,
                game: false,
            };
        }
        let said = property(c"application.name").or_else(|| property(c"node.name"));
        let binary = property(c"application.process.binary");
        let pid = property(c"application.process.id").and_then(|pid| pid.parse::<u32>().ok());
        let process = pid.map(Process::of).unwrap_or_default();
        Self::from(said.as_deref(), binary.as_deref(), process)
    }

    fn from(said: Option<&str>, binary: Option<&str>, process: Process) -> Self {
        let base = |text: &str| text.rsplit(['/', '\\']).next().unwrap_or(text).to_owned();
        let binary = binary.map(base);
        let is_windows = |name: &str| name.to_lowercase().ends_with(".exe");
        let helpful = binary.as_deref().filter(|b| {
            let version = |c: char| c.is_ascii_digit() || c == '.';
            !HOSTS.contains(&b.to_lowercase().trim_end_matches(version))
                && !HOSTS.contains(&b.to_lowercase().as_str())
        });
        // Wine donne le nom du programme Windows : la même clé que sous Windows.
        let program = said
            .filter(|name| is_windows(name))
            .map(base)
            .or_else(|| helpful.map(str::to_owned))
            .or_else(|| said.map(str::to_owned))
            .or(binary.clone())
            .unwrap_or_else(|| "inconnue".to_owned());
        let key = program.to_lowercase();
        let short = key.strip_suffix(".exe").unwrap_or(&key);
        // « Firefox » vaut mieux que « firefox », mais pas « WEBRTC VoiceEngine » que Discord.
        let telling = said.filter(|name| {
            let name = name.to_lowercase();
            !is_windows(&name) && !name.contains('[') && name.contains(short)
        });
        let name = telling.map_or_else(|| title(&program), str::to_owned);
        // Dans un bac à sable, ce numéro désigne un autre programme.
        let known = process.path.filter(|path| {
            let file = path.file_name().map(|f| f.to_string_lossy().to_lowercase());
            is_windows(&path.to_string_lossy())
                || file.as_deref() == binary.as_deref().map(str::to_lowercase).as_deref()
        });
        Self {
            key,
            name,
            game: process.game && known.is_some(),
            path: known,
        }
    }

    pub fn is_system(&self) -> bool {
        self.key == SYSTEM_SOUNDS
    }

    pub fn channel(&self) -> Option<ChannelId> {
        classify(&self.key, self.path.as_deref()).or_else(|| self.game.then_some(ChannelId::GAME))
    }
}

/// « hades.exe » devient « Hades ».
fn title(program: &str) -> String {
    let ending = program.len().saturating_sub(4);
    let stem = match program.get(ending..) {
        Some(end) if end.eq_ignore_ascii_case(".exe") => &program[..ending],
        _ => program,
    };
    let mut letters = stem.chars();
    letters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(letters).collect()
    })
}

#[derive(Default)]
struct Process {
    path: Option<PathBuf>,
    game: bool,
}

impl Process {
    fn of(pid: u32) -> Self {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn process(path: &str, game: bool) -> Process {
        Process {
            path: Some(PathBuf::from(path)),
            game,
        }
    }

    #[test]
    fn an_application_is_named_by_its_program() {
        let browser = process("/usr/lib/firefox/firefox", false);
        let firefox = Identity::from(Some("Firefox"), Some("firefox"), browser);
        assert_eq!((&*firefox.key, &*firefox.name), ("firefox", "Firefox"));
        assert_eq!(firefox.channel(), Some(ChannelId::MEDIA));

        let voice = Some("WEBRTC VoiceEngine");
        let discord = Identity::from(voice, Some("Discord"), Process::default());
        assert_eq!((&*discord.key, &*discord.name), ("discord", "Discord"));
        assert_eq!(discord.channel(), Some(ChannelId::CHAT));
    }

    #[test]
    fn a_windows_game_keeps_its_windows_name() {
        let path = r"Z:\home\a\.steam\steamapps\common\Hades\Hades.exe";
        let hades = Identity::from(
            Some("Hades.exe"),
            Some("wine64-preloader"),
            process(path, true),
        );
        assert_eq!((&*hades.key, &*hades.name), ("hades.exe", "Hades"));
        assert_eq!(hades.channel(), Some(ChannelId::GAME));
    }

    #[test]
    fn steam_says_which_programs_are_games() {
        let play = |binary, path, game| {
            Identity::from(Some("SDL Application"), Some(binary), process(path, game)).channel()
        };
        assert_eq!(
            play("celeste", "/jeux/celeste", true),
            Some(ChannelId::GAME)
        );
        assert_eq!(play("celeste", "/jeux/celeste", false), None);
        // Un numéro de processus vu d'un bac à sable n'apprend rien.
        assert_eq!(play("celeste", "/usr/bin/autre", true), None);
    }

    #[test]
    fn an_interpreter_does_not_give_its_name() {
        let script = Identity::from(Some("Lollypop"), Some("python3.13"), Process::default());
        assert_eq!((&*script.key, &*script.name), ("lollypop", "Lollypop"));
        let sound = |key: &CStr| (key == c"media.role").then(|| "event".to_owned());
        assert!(Identity::of(sound).is_system());
    }
}
