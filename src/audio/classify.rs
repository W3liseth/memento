//! Affectation automatique d'une application inconnue à un canal.

use std::path::Path;

use crate::config::ChannelId;

const CHAT: &[&str] = &[
    "discord",
    "discordptb",
    "discordcanary",
    "vesktop",
    "teams",
    "ms-teams",
    "slack",
    "zoom",
    "skype",
    "telegram",
    "whatsapp",
    "whatsapp.root",
    "signal",
    "mumble",
    "element",
    "ts3client_win64",
    "teamspeak",
    // macOS nomme une application comme son dossier.
    "zoom.us",
    "microsoft teams",
    "facetime",
    "teamspeak 3",
    "teamspeak 3 client",
    "discord ptb",
    "discord canary",
];

const MEDIA: &[&str] = &[
    "brave",
    "chrome",
    "firefox",
    "msedge",
    "opera",
    "opera_gx",
    "vivaldi",
    "arc",
    "zen",
    "librewolf",
    "spotify",
    "deezer",
    "tidal",
    "vlc",
    "mpv",
    "mpc-hc64",
    "mpc-be64",
    "plex",
    "applemusic",
    "itunes",
    "foobar2000",
    "musicbee",
    "aimp",
    "netflix",
    "microsoft.media.player",
    "wmplayer",
    "stremio",
    "qobuz",
    "safari",
    "google chrome",
    "microsoft edge",
    "brave browser",
    "opera gx",
    "music",
    "tv",
    "podcasts",
    "quicktime player",
    "iina",
];

const GAME_FOLDERS: &[&str] = &[
    "/steamapps/common/",
    "/epic games/",
    "/riot games/",
    "/xboxgames/",
    "/gog games/",
    "/gog galaxy/games/",
    "/ubisoft game launcher/games/",
    "/ea games/",
    "/rockstar games/",
    "/battlestate games/",
];

const LAUNCHERS: &[&str] = &[
    "steam",
    "steamwebhelper",
    "epicgameslauncher",
    "epic games launcher",
    "riotclientservices",
    "riotclientux",
    "wallpaper32",
    "wallpaper64",
    "launcher",
    "eadesktop",
    "socialclubhelper",
];

/// Canal proposé pour une application jamais rencontrée ; `None` la laisse sous Master.
pub fn classify(exe: &str, path: Option<&Path>) -> Option<ChannelId> {
    let stem = exe.strip_suffix(".exe").unwrap_or(exe);
    if CHAT.contains(&stem) {
        Some(ChannelId::CHAT)
    } else if MEDIA.contains(&stem) {
        Some(ChannelId::MEDIA)
    } else if path.is_some_and(|p| is_in_game_folder(stem, p)) {
        Some(ChannelId::GAME)
    } else {
        None
    }
}

fn is_in_game_folder(stem: &str, path: &Path) -> bool {
    if LAUNCHERS.contains(&stem) {
        return false;
    }
    let path = path.to_string_lossy().to_lowercase().replace('\\', "/");
    GAME_FOLDERS.iter().any(|folder| path.contains(folder))
}

/// Une fenêtre plein écran est un jeu, sauf si c'est un navigateur, un lecteur ou une messagerie.
pub fn is_probably_game(exe: &str, path: Option<&Path>) -> bool {
    matches!(classify(exe, path), None | Some(ChannelId::GAME))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_apps_land_in_their_channel() {
        assert_eq!(classify("discord.exe", None), Some(ChannelId::CHAT));
        assert_eq!(classify("brave.exe", None), Some(ChannelId::MEDIA));
        let hunt =
            Path::new(r"D:\SteamLibrary\steamapps\common\Hunt Showdown 1896\bin\HuntGame.exe");
        assert_eq!(classify("huntgame.exe", Some(hunt)), Some(ChannelId::GAME));
        let hades = "/Users/a/Library/Application Support/Steam/steamapps/common/Hades/Hades.app";
        let hades = Some(Path::new(hades));
        assert_eq!(classify("hades", hades), Some(ChannelId::GAME));
        assert_eq!(classify("google chrome", None), Some(ChannelId::MEDIA));
    }

    #[test]
    fn launchers_and_unknown_apps_stay_unassigned() {
        let launcher = Path::new(r"C:\Program Files\Epic Games\Launcher\EpicGamesLauncher.exe");
        assert_eq!(classify("epicgameslauncher.exe", Some(launcher)), None);
        assert_eq!(classify("notepad.exe", None), None);
    }

    #[test]
    fn fullscreen_browser_is_not_a_game() {
        assert!(!is_probably_game("brave.exe", None));
        assert!(is_probably_game("inconnu.exe", None));
    }
}
