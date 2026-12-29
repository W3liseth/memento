//! Configuration persistée au format JSON.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::effects::Effects;
use crate::hotkey::Hotkey;
use crate::system;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChannelId(pub u32);

impl ChannelId {
    pub const MASTER: Self = Self(0);
    pub const GAME: Self = Self(1);
    pub const CHAT: Self = Self(2);
    pub const MEDIA: Self = Self(3);
    pub const AUX: Self = Self(4);
    pub const MIC: Self = Self(5);
    const FIRST_CUSTOM: u32 = 6;

    /// Les six canaux de base ne peuvent être ni supprimés ni renommés.
    pub fn is_builtin(self) -> bool {
        self.0 < Self::FIRST_CUSTOM
    }

    /// Un canal « logiciel » regroupe des applications, contrairement à Master et Micro.
    pub fn holds_apps(self) -> bool {
        self != Self::MASTER && self != Self::MIC
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Channel {
    pub id: ChannelId,
    pub name: String,
    pub volume: f32,
    pub muted: bool,
    /// Sortie audio imposée aux applications du canal ; `None` suit la sortie par défaut.
    #[serde(default)]
    pub device: Option<String>,
    /// Icône choisie pour un canal ajouté, par son nom ; `None` prend celle par défaut.
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub effects: Effects,
}

impl Channel {
    fn new(id: ChannelId, name: &str) -> Self {
        Self {
            id,
            name: name.to_owned(),
            volume: 1.0,
            muted: false,
            device: None,
            icon: None,
            effects: Effects::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppRule {
    /// `None` : l'application reste sous Master, sans canal.
    pub channel: Option<ChannelId>,
    /// Volume propre à l'application, multiplié par celui du canal.
    pub trim: f32,
    /// Dernière sortie imposée par Memento, pour savoir s'il faut l'annuler.
    #[serde(default)]
    pub routed: Option<String>,
}

/// Trajet du micro traité vers les autres applications.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MicrophoneRoute {
    /// Micro à traiter ; `None` prend celui du système.
    pub source: Option<String>,
    /// Entrée d'un câble audio virtuel, ou micro créé par Memento, que Discord ou un jeu voit
    /// comme un micro.
    pub cable: Option<String>,
}

/// Vrais périphériques choisis dans Memento pendant que celui par défaut du système est celui
/// d'un canal : le système ne les connaît pas, c'est à Memento de les retenir.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RealDevices {
    pub output: Option<String>,
    pub input: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Low,
    Medium,
    High,
    VeryHigh,
}

impl Quality {
    pub const ALL: [Self; 4] = [Self::Low, Self::Medium, Self::High, Self::VeryHigh];

    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Légère",
            Self::Medium => "Moyenne",
            Self::High => "Élevée",
            Self::VeryHigh => "Très élevée",
        }
    }

    /// Mesuré sur des scènes de feuillage en mouvement : c'est le débit, et presque lui seul,
    /// qui sépare une image nette d'une image pixélisée.
    fn bits_per_pixel(self) -> f64 {
        match self {
            Self::Low => 0.10,
            Self::Medium => 0.20,
            Self::High => 0.36,
            Self::VeryHigh => 0.54,
        }
    }

    /// Débit vidéo moyen visé, en bits par seconde.
    pub fn bitrate(self, width: u32, height: u32, fps: u32) -> u32 {
        // Au-delà de 60 i/s les images se ressemblent davantage : le coût croît moins vite.
        let effective_fps = f64::from(fps.min(60)) + f64::from(fps.saturating_sub(60)) * 0.5;
        let bits = f64::from(width) * f64::from(height) * effective_fps * self.bits_per_pixel();
        bits.clamp(4_000_000.0, 240_000_000.0) as u32
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Native,
    P2160,
    P1440,
    P1080,
    P720,
}

impl Resolution {
    pub const ALL: [Self; 5] = [
        Self::P720,
        Self::P1080,
        Self::P1440,
        Self::P2160,
        Self::Native,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::P2160 => "2160p",
            Self::P1440 => "1440p",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
        }
    }

    /// Taille encodée pour une source donnée : proportions gardées, jamais agrandie, paire.
    pub fn output_size(self, source: (u32, u32)) -> (u32, u32) {
        let (width, height) = (source.0.max(2), source.1.max(2));
        let target = match self {
            Self::Native => height,
            Self::P2160 => 2160,
            Self::P1440 => 1440,
            Self::P1080 => 1080,
            Self::P720 => 720,
        }
        .min(height);
        let scaled =
            (u64::from(width) * u64::from(target) + u64::from(height) / 2) / u64::from(height);
        // H.264 matériel plafonne à 4096 pixels de large.
        if scaled > 4096 {
            let shrunk = u64::from(target) * 4096 / scaled;
            return (4096, (shrunk as u32) & !1);
        }
        ((scaled as u32).max(2) & !1, target & !1)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Source {
    /// Suit le jeu plein écran au premier plan, sinon l'écran principal.
    Auto,
    Monitor {
        device: String,
    },
    Window {
        exe: String,
        title: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureConfig {
    pub source: Source,
    pub duration_secs: u32,
    pub quality: Quality,
    pub resolution: Resolution,
    pub fps: u32,
    pub hotkey: Hotkey,
    pub record_system_audio: bool,
    pub record_mic: bool,
    pub show_cursor: bool,
    pub chime: bool,
    /// Annonce les clips par-dessus le jeu, sans jamais apparaître dans les vidéos.
    pub overlay: bool,
    pub clips_dir: PathBuf,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            source: Source::Auto,
            duration_secs: 300,
            quality: Quality::High,
            resolution: Resolution::P1440,
            fps: 60,
            hotkey: Hotkey::default(),
            record_system_audio: true,
            record_mic: true,
            show_cursor: true,
            chime: true,
            overlay: true,
            clips_dir: system::default_clips_dir(),
        }
    }
}

pub const DURATION_CHOICES: [u32; 9] = [15, 30, 60, 120, 180, 300, 600, 900, 1200];
pub const FPS_CHOICES: [u32; 4] = [30, 60, 90, 120];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipsView {
    Grid,
    List,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Page {
    Mixer,
    Clips,
    Settings,
}

/// Couleur souci, celle du logo.
pub const DEFAULT_ACCENT: [u8; 3] = [0xFF, 0xB2, 0x2E];

/// Aubergine.
pub const DEFAULT_BACKGROUND: [u8; 3] = [0x21, 0x15, 0x24];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    pub accent: [u8; 3],
    pub background: [u8; 3],
    /// Laisse deviner, floue, ce qui se trouve derrière la fenêtre.
    pub transparency: bool,
    /// Intensité de l'effet, en pour cent.
    pub transparency_level: u8,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            accent: DEFAULT_ACCENT,
            background: DEFAULT_BACKGROUND,
            transparency: false,
            transparency_level: 65,
        }
    }
}

/// Place de la fenêtre sur le bureau, en pixels physiques.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowPlace {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    /// Agrandie ; le reste décrit alors la taille à reprendre ensuite.
    pub maximized: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub channels: Vec<Channel>,
    pub apps: BTreeMap<String, AppRule>,
    /// Équilibre jeu/chat : -1 = jeu seul, 1 = chat seul.
    pub chatmix: f32,
    /// Périphériques écartés des menus et du raccourci, avec leur nom pour les retrouver
    /// même débranchés.
    pub hidden_devices: BTreeMap<String, String>,
    /// Passe à la sortie audio suivante.
    pub output_hotkey: Option<Hotkey>,
    pub microphone: MicrophoneRoute,
    pub real_devices: RealDevices,
    /// Propose « Memento Game » quand la sortie par défaut du système est une autre.
    pub propose_game: bool,
    pub capture: CaptureConfig,
    pub favorites: BTreeSet<String>,
    pub clips_view: ClipsView,
    /// Volume du lecteur de clips.
    pub player_volume: f32,
    /// Fermer la fenêtre laisse Memento dans la zone de notification.
    pub close_to_tray: bool,
    pub appearance: Appearance,
    /// Dernière place de la fenêtre et dernière page, reprises à l'ouverture.
    pub window: Option<WindowPlace>,
    pub page: Page,
    /// Demande à GitHub, à l'ouverture puis de temps en temps, s'il existe une version récente.
    pub check_updates: bool,
    /// Dernière version ouverte : les nouveautés d'une mise à jour ne s'affichent qu'une fois.
    pub seen_version: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            channels: vec![
                Channel::new(ChannelId::MASTER, "Master"),
                Channel::new(ChannelId::GAME, "Game"),
                Channel::new(ChannelId::CHAT, "Chat"),
                Channel::new(ChannelId::MEDIA, "Media"),
                Channel::new(ChannelId::AUX, "Aux"),
                Channel::new(ChannelId::MIC, "Micro"),
            ],
            apps: BTreeMap::new(),
            chatmix: 0.0,
            hidden_devices: BTreeMap::new(),
            output_hotkey: None,
            microphone: MicrophoneRoute::default(),
            real_devices: RealDevices::default(),
            propose_game: true,
            capture: CaptureConfig::default(),
            favorites: BTreeSet::new(),
            clips_view: ClipsView::Grid,
            player_volume: 1.0,
            close_to_tray: false,
            appearance: Appearance::default(),
            window: None,
            page: Page::Mixer,
            check_updates: true,
            seen_version: None,
        }
    }
}

impl Config {
    fn path() -> PathBuf {
        system::config_dir().join("config.json")
    }

    /// Charge la configuration. Un fichier illisible est mis de côté, jamais écrasé.
    pub fn load() -> (Self, Option<String>) {
        let path = Self::path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Self::default(), None),
            Err(e) => {
                return (
                    Self::default(),
                    Some(format!("Configuration illisible : {e}")),
                );
            }
        };
        match serde_json::from_str::<Self>(&text) {
            Ok(mut config) => {
                config.sanitize();
                (config, None)
            }
            Err(e) => {
                let backup = path.with_extension("json.bak");
                let kept = std::fs::rename(&path, &backup).is_ok();
                let suffix = if kept {
                    format!(" L'ancienne est gardée dans {}.", backup.display())
                } else {
                    String::new()
                };
                (
                    Self::default(),
                    Some(format!(
                        "Configuration invalide ({e}), réglages par défaut chargés.{suffix}"
                    )),
                )
            }
        }
    }

    /// Écrit via un fichier temporaire pour ne jamais laisser une configuration tronquée.
    pub fn save(&self) -> Result<()> {
        let path = Self::path();
        let dir = system::config_dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("création de {}", dir.display()))?;
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, serde_json::to_vec_pretty(self)?)
            .with_context(|| format!("écriture de {}", temporary.display()))?;
        std::fs::rename(&temporary, &path)
            .with_context(|| format!("remplacement de {}", path.display()))?;
        Ok(())
    }

    /// Remet dans les bornes les valeurs modifiées à la main et rétablit les canaux de base.
    fn sanitize(&mut self) {
        for (index, builtin) in Self::default().channels.into_iter().enumerate() {
            if !self.channels.iter().any(|c| c.id == builtin.id) {
                let at = index.min(self.channels.len());
                self.channels.insert(at, builtin);
            }
        }
        for channel in &mut self.channels {
            channel.volume = finite_or(channel.volume, 1.0).clamp(0.0, 1.0);
            channel.effects.sanitize();
            channel.effects.studio &= channel.id == ChannelId::MIC;
        }
        let known: BTreeSet<_> = self.channels.iter().map(|c| c.id).collect();
        for rule in self.apps.values_mut() {
            rule.trim = finite_or(rule.trim, 1.0).clamp(0.0, 1.0);
            if rule.channel.is_some_and(|id| !known.contains(&id)) {
                rule.channel = None;
            }
        }
        self.player_volume = finite_or(self.player_volume, 1.0).clamp(0.0, 1.0);
        self.chatmix = finite_or(self.chatmix, 0.0).clamp(-1.0, 1.0);
        self.capture.duration_secs = self.capture.duration_secs.clamp(15, 1200);
        self.capture.fps = self.capture.fps.clamp(15, 144);
        let level = &mut self.appearance.transparency_level;
        *level = (*level).clamp(10, 100);
        if let Some(window) = &self.window
            && !((200..=20_000).contains(&window.width) && (200..=20_000).contains(&window.height))
        {
            self.window = None;
        }
        if self.output_hotkey == Some(self.capture.hotkey) {
            self.output_hotkey = None;
        }
    }

    pub fn channel(&self, id: ChannelId) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }

    pub fn channel_mut(&mut self, id: ChannelId) -> Option<&mut Channel> {
        self.channels.iter_mut().find(|c| c.id == id)
    }

    /// Ajoute un canal personnalisé, placé juste avant le micro.
    pub fn add_channel(&mut self, name: &str) -> ChannelId {
        let next = self
            .channels
            .iter()
            .map(|c| c.id.0 + 1)
            .max()
            .unwrap_or(0)
            .max(ChannelId::FIRST_CUSTOM);
        let id = ChannelId(next);
        let at = self
            .channels
            .iter()
            .position(|c| c.id == ChannelId::MIC)
            .unwrap_or(self.channels.len());
        self.channels.insert(at, Channel::new(id, name));
        id
    }

    /// Supprime un canal personnalisé ; ses applications repassent sous Master.
    pub fn remove_channel(&mut self, id: ChannelId) {
        if id.is_builtin() {
            return;
        }
        self.channels.retain(|c| c.id != id);
        for rule in self.apps.values_mut() {
            if rule.channel == Some(id) {
                rule.channel = None;
            }
        }
    }
}

fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_size_keeps_aspect_ratio_and_never_upscales() {
        assert_eq!(Resolution::P1080.output_size((2560, 1440)), (1920, 1080));
        assert_eq!(Resolution::P2160.output_size((1920, 1080)), (1920, 1080));
        assert_eq!(Resolution::P1080.output_size((3440, 1440)), (2580, 1080));
        assert_eq!(Resolution::Native.output_size((1367, 769)), (1366, 768));
        assert_eq!(Resolution::Native.output_size((5120, 1440)), (4096, 1152));
    }

    #[test]
    fn removing_a_channel_sends_its_apps_back_to_master() {
        let mut config = Config::default();
        let id = config.add_channel("Musique");
        config.apps.insert(
            "spotify.exe".into(),
            AppRule {
                channel: Some(id),
                trim: 0.5,
                routed: None,
            },
        );
        config.remove_channel(id);
        assert!(config.channel(id).is_none());
        assert_eq!(config.apps["spotify.exe"].channel, None);
    }

    #[test]
    fn builtin_channels_cannot_be_removed() {
        let mut config = Config::default();
        config.remove_channel(ChannelId::GAME);
        assert_eq!(config, Config::default());
    }

    #[test]
    fn sanitize_restores_missing_channels_and_bounds() {
        let mut config: Config = serde_json::from_str(
            r#"{"channels":[{"id":3,"name":"Media","volume":9.0,"muted":false}],"chatmix":-4.0}"#,
        )
        .expect("JSON de test valide");
        config.sanitize();
        assert_eq!(config.channels.len(), 6);
        assert_eq!(
            config.channel(ChannelId::MEDIA).map(|c| c.volume),
            Some(1.0)
        );
        assert_eq!(config.chatmix, -1.0);
    }
}
