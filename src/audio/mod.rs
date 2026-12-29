//! Mixeur : regroupe les applications qui jouent du son en canaux et pilote leur volume.
//!
//! Sous Windows, le volume, le mode muet et la sortie d'une
//! application sont réglés par les API de session ; un canal à effets passe en plus par Memento,
//! qui rejoue son son traité : voir `lane`. Linux fonctionne de même, voir `linux`. macOS n'a pas
//! de tels réglages : tout y passe par Memento, voir `macos`.
//!
//! Les canaux sont aussi des périphériques du système : une application qui en choisit un est
//! rangée dans ce canal. Linux et macOS savent les créer ; Windows demande un pilote, voir `cable`.

#[cfg(windows)]
mod cable;
mod classify;
#[cfg(unix)]
mod clock;
pub(crate) mod dsp;
#[cfg(windows)]
mod guard;
#[cfg(windows)]
mod lane;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod outputs;
#[cfg(windows)]
mod own;
#[cfg(any(target_os = "macos", test))]
mod planes;
#[cfg(windows)]
mod policy;
#[cfg(windows)]
pub(crate) mod processes;
#[cfg(windows)]
pub(crate) mod tap;
#[cfg(windows)]
mod worker;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::mpsc::{self, Sender, SyncSender};
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use parking_lot::Mutex;

pub use classify::{classify, is_companion, is_installed_game, is_probably_game};
#[cfg(unix)]
pub(crate) use clock::Clock;
#[cfg(windows)]
pub(crate) use guard::run as run_guard;
#[cfg(target_os = "linux")]
use linux as worker;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use linux::tests::note_at;
#[cfg(target_os = "linux")]
pub(crate) use linux::{Ear, Loudspeaker, run_guard};
#[cfg(target_os = "macos")]
use macos as worker;
#[cfg(target_os = "macos")]
#[cfg(all(test, target_os = "macos"))]
pub(crate) use macos::tests as macos_tests;
#[cfg(target_os = "macos")]
pub(crate) use macos::{Identity, Microphone, is_game, is_mixing_supported, run_guard};

use crate::config::{AppRule, Channel, ChannelId, Config, MicrophoneRoute, RealDevices};
use crate::effects::Effects;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

/// État d'une sortie ou d'une entrée par défaut de Windows.
#[derive(Clone, Debug, Default)]
pub struct Endpoint {
    pub device: Option<Device>,
    pub volume: f32,
    pub muted: bool,
    pub peak: f32,
}

#[derive(Clone, Debug)]
pub struct AudioApp {
    /// Nom de l'exécutable en minuscules : clé stable d'une session à l'autre.
    pub exe: String,
    pub name: String,
    pub path: Option<std::path::PathBuf>,
    pub rule: AppRule,
    pub peak: f32,
    /// Au moins un flux est en cours de lecture.
    pub active: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub master: Endpoint,
    pub mic: Endpoint,
    /// Des applications utilisent le micro en ce moment.
    pub mic_in_use: bool,
    pub outputs: Vec<Device>,
    pub inputs: Vec<Device>,
    pub apps: Vec<AudioApp>,
    /// Crête de chaque canal après son volume : 1 est le maximum possible.
    pub levels: BTreeMap<ChannelId, f32>,
    /// À retenir dans les réglages.
    pub real: RealDevices,
    /// « Memento Game » est la sortie par défaut du système. `None` tant qu'il n'y est pas.
    pub game_by_default: Option<bool>,
    pub error: Option<String>,
}

/// Processus qui joue du son, avec son canal. Sans canal, il est rangé sous Master.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Voice {
    pub pid: u32,
    pub channel: ChannelId,
    /// Numéro de ce son chez le serveur de son.
    #[cfg(target_os = "linux")]
    pub stream: u32,
}

/// Ce que l'enregistrement doit savoir du mixeur pour séparer les pistes.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RosterState {
    pub names: Vec<(ChannelId, String)>,
    pub voices: Vec<Voice>,
    /// Processus dont le son passe par les effets de Memento ; sous Linux, numéros de ces sons.
    /// Vide sous macOS.
    pub lanes: BTreeSet<u32>,
    /// Effets à appliquer au micro enregistré.
    pub microphone: Option<Effects>,
}

/// Son d'une application après les effets de son canal.
pub(crate) struct Processed {
    pub channel: ChannelId,
    /// Zéro quand le canal est traité d'un bloc.
    pub pid: u32,
    /// Instant où l'application l'a joué, en unités de 100 ns.
    pub time: i64,
    pub frames: Vec<dsp::Frame>,
}

/// Liste tenue par le mixeur et lue par l'enregistrement.
#[derive(Clone, Default)]
pub struct Roster(Arc<RosterShared>);

#[derive(Default)]
struct RosterShared {
    state: Mutex<RosterState>,
    listener: Mutex<Option<SyncSender<Processed>>>,
}

impl Roster {
    pub(crate) fn lock(&self) -> parking_lot::MutexGuard<'_, RosterState> {
        self.0.state.lock()
    }

    pub(crate) fn microphone(&self) -> Option<Effects> {
        self.lock().microphone.clone()
    }

    /// Un enregistrement est en cours.
    #[cfg(target_os = "macos")]
    fn is_listened(&self) -> bool {
        self.0.listener.lock().is_some()
    }

    pub(crate) fn listen(&self, listener: Option<SyncSender<Processed>>) {
        *self.0.listener.lock() = listener;
    }

    /// Donne un bloc à l'enregistrement, s'il y en a un. Ne bloque jamais le son.
    pub(crate) fn hand_over(&self, block: impl FnOnce() -> Processed) {
        if let Some(listener) = &*self.0.listener.lock() {
            let _ = listener.try_send(block());
        }
    }
}

/// Ce que l'interface demande au mixeur d'appliquer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MixPlan {
    pub channels: Vec<Channel>,
    pub apps: BTreeMap<String, AppRule>,
    pub chatmix: f32,
    /// Périphériques que le raccourci de sortie doit sauter.
    pub hidden: BTreeSet<String>,
    /// Annonce les changements de sortie par-dessus le jeu.
    pub overlay: bool,
    pub microphone: MicrophoneRoute,
    /// Fait entendre le micro traité dans la sortie de Windows.
    pub monitor: bool,
    /// Lus au démarrage, puis tenus par le mixeur : voir `renew`.
    pub real: RealDevices,
}

impl MixPlan {
    pub fn from_config(config: &Config) -> Self {
        Self {
            channels: config.channels.clone(),
            apps: config.apps.clone(),
            chatmix: config.chatmix,
            hidden: config.hidden_devices.keys().cloned().collect(),
            overlay: config.capture.overlay,
            microphone: config.microphone.clone(),
            monitor: false,
            real: config.real_devices.clone(),
        }
    }

    /// Prend de nouveaux réglages, sauf les vrais périphériques : le raccourci a pu en changer
    /// sans que l'interface le sache encore.
    fn renew(&mut self, plan: Self) {
        let real = std::mem::take(&mut self.real);
        *self = Self { real, ..plan };
    }

    /// Canaux à montrer dans le système, avec le nom de leur périphérique. Master n'en est pas :
    /// c'est la vraie sortie.
    fn devices(&self) -> impl Iterator<Item = (ChannelId, String)> {
        let shown = self.channels.iter().filter(|c| c.id != ChannelId::MASTER);
        shown.map(|c| (c.id, format!("Memento {}", c.name)))
    }

    fn channel(&self, id: ChannelId) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }

    /// Volume effectif d'un canal, équilibre jeu/chat compris.
    pub(crate) fn gain(&self, id: Option<ChannelId>) -> f32 {
        let Some(channel) = id.and_then(|id| self.channel(id)) else {
            return 1.0;
        };
        let balance = match channel.id {
            ChannelId::GAME => 1.0 - self.chatmix.max(0.0),
            ChannelId::CHAT => 1.0 + self.chatmix.min(0.0),
            _ => 1.0,
        };
        (channel.volume * balance).clamp(0.0, 1.0)
    }

    /// Effets que traverse le son d'un canal : les siens, puis ceux de Master.
    fn effects(&self, id: ChannelId) -> Vec<Effects> {
        let mut route = vec![id];
        if id.holds_apps() {
            route.push(ChannelId::MASTER);
        }
        let active = |id| {
            self.channel(id)
                .map(|c| &c.effects)
                .filter(|e| e.is_active())
        };
        route.into_iter().filter_map(active).cloned().collect()
    }

    fn is_muted(&self, id: Option<ChannelId>) -> bool {
        id.and_then(|id| self.channel(id)).is_some_and(|c| c.muted)
    }

    fn output(&self, id: Option<ChannelId>) -> Option<&str> {
        id.and_then(|id| self.channel(id))?.device.as_deref()
    }
}

pub(crate) enum Command {
    Plan(MixPlan),
    MasterVolume(f32),
    MasterMute(bool),
    MicVolume(f32),
    MicMute(bool),
    DefaultOutput(String),
    DefaultInput(String),
    NextOutput,
    GameByDefault,
    Quit,
}

/// Applications que l'utilisateur a rangées depuis le système, en leur donnant le périphérique
/// d'un canal. L'interface les inscrit dans les réglages.
#[derive(Clone, Default)]
struct Moves(Arc<Mutex<BTreeMap<String, ChannelId>>>);

impl Moves {
    fn add(&self, app: &str, channel: ChannelId) {
        self.0.lock().insert(app.to_owned(), channel);
    }

    /// Un plan envoyé avant que l'interface ne l'apprenne ne doit pas défaire le rangement.
    fn replay(&self, plan: &mut MixPlan) {
        for (app, channel) in &*self.0.lock() {
            if let Some(rule) = plan.apps.get_mut(app) {
                rule.channel = Some(*channel);
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Shared {
    snapshot: Mutex<Snapshot>,
    roster: Roster,
    moves: Moves,
}

/// Poignée qui ne sait que passer à la sortie suivante : donnée au thread des raccourcis.
pub struct OutputSwitch(Sender<Command>);

impl OutputSwitch {
    pub fn fire(&self) {
        let _ = self.0.send(Command::NextOutput);
    }
}

pub struct Mixer {
    commands: Sender<Command>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Mixer {
    pub fn spawn(plan: MixPlan) -> Result<Self> {
        let (commands, receiver) = mpsc::channel();
        let shared = Arc::new(Shared::default());
        shared.snapshot.lock().real = plan.real.clone();
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("mixeur".into())
            .spawn(move || worker::run(plan, &receiver, &thread_shared))
            .context("démarrage du mixeur")?;
        Ok(Self {
            commands,
            shared,
            thread: Some(thread),
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        self.shared.snapshot.lock().clone()
    }

    /// Applications rangées depuis le système depuis le dernier appel, avec leur canal.
    pub fn take_moves(&self) -> BTreeMap<String, ChannelId> {
        std::mem::take(&mut *self.shared.moves.0.lock())
    }

    pub fn roster(&self) -> Roster {
        self.shared.roster.clone()
    }

    pub fn output_switch(&self) -> OutputSwitch {
        OutputSwitch(self.commands.clone())
    }

    fn send(&self, command: Command) {
        // Le thread ne s'arrête qu'à la destruction du Mixer : un échec ici est sans conséquence.
        let _ = self.commands.send(command);
    }

    pub fn apply(&self, plan: MixPlan) {
        self.send(Command::Plan(plan));
    }

    pub fn set_master_volume(&self, volume: f32) {
        self.shared.snapshot.lock().master.volume = volume;
        self.send(Command::MasterVolume(volume));
    }

    pub fn set_master_mute(&self, muted: bool) {
        self.shared.snapshot.lock().master.muted = muted;
        self.send(Command::MasterMute(muted));
    }

    pub fn set_mic_volume(&self, volume: f32) {
        self.shared.snapshot.lock().mic.volume = volume;
        self.send(Command::MicVolume(volume));
    }

    pub fn set_mic_mute(&self, muted: bool) {
        self.shared.snapshot.lock().mic.muted = muted;
        self.send(Command::MicMute(muted));
    }

    /// Change la sortie de Master : celle par défaut du système ou, si c'est celle d'un canal, la
    /// vraie sortie derrière elle.
    pub fn set_default_output(&self, id: String) {
        self.send(Command::DefaultOutput(id));
    }

    /// Fait de « Memento Game » la sortie par défaut du système. Le son garde sa vraie sortie.
    pub fn put_game_by_default(&self) {
        self.send(Command::GameByDefault);
    }

    /// Change le micro, de la même façon.
    pub fn set_default_input(&self, id: String) {
        self.send(Command::DefaultInput(id));
    }
}

/// Micro virtuel que Memento crée lui-même, là où le système le permet.
#[cfg(target_os = "linux")]
const OWN_MICROPHONE: &str = "memento.micro";

/// Ce micro virtuel, à choisir comme destination du micro traité.
pub fn own_microphone() -> Option<Device> {
    #[cfg(target_os = "linux")]
    return Some(Device {
        id: OWN_MICROPHONE.to_owned(),
        name: "Memento Micro".to_owned(),
    });
    #[cfg(not(target_os = "linux"))]
    None
}

/// Entrée ou sortie d'un câble audio virtuel, d'après son nom.
pub fn is_virtual(device: &Device) -> bool {
    let name = device.name.to_lowercase();
    [
        "cable",
        "vb-audio",
        "voicemeeter",
        "virtual",
        "blackhole",
        "soundflower",
    ]
    .iter()
    .any(|mark| name.contains(mark))
}

impl Drop for Mixer {
    fn drop(&mut self) {
        self.send(Command::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(chatmix: f32) -> MixPlan {
        let mut config = Config {
            chatmix,
            ..Config::default()
        };
        config
            .channel_mut(ChannelId::GAME)
            .expect("canal de base")
            .volume = 0.8;
        MixPlan::from_config(&config)
    }

    #[test]
    fn chatmix_only_lowers_the_opposite_side() {
        let centered = plan(0.0);
        assert_eq!(centered.gain(Some(ChannelId::GAME)), 0.8);
        assert_eq!(centered.gain(Some(ChannelId::CHAT)), 1.0);

        let toward_chat = plan(1.0);
        assert_eq!(toward_chat.gain(Some(ChannelId::GAME)), 0.0);
        assert_eq!(toward_chat.gain(Some(ChannelId::CHAT)), 1.0);

        let toward_game = plan(-0.5);
        assert_eq!(toward_game.gain(Some(ChannelId::GAME)), 0.8);
        assert_eq!(toward_game.gain(Some(ChannelId::CHAT)), 0.5);
        assert_eq!(toward_game.gain(Some(ChannelId::MEDIA)), 1.0);
    }

    #[test]
    fn master_effects_come_after_those_of_the_channel() {
        let mut config = Config::default();
        let boost = |gain| Effects {
            boost: true,
            boost_gain: gain,
            ..Effects::default()
        };
        for (id, gain) in [(ChannelId::MASTER, 3.0), (ChannelId::GAME, 9.0)] {
            config.channel_mut(id).expect("canal de base").effects = boost(gain);
        }
        let plan = MixPlan::from_config(&config);
        assert_eq!(plan.effects(ChannelId::GAME), [boost(9.0), boost(3.0)]);
        assert_eq!(plan.effects(ChannelId::CHAT), [boost(3.0)]);
        assert_eq!(plan.effects(ChannelId::MASTER), [boost(3.0)]);
        assert_eq!(plan.effects(ChannelId::MIC), []);
    }

    #[test]
    fn new_settings_do_not_undo_a_switch() {
        let mut current = plan(0.0);
        current.real.output = Some("enceintes".to_owned());
        let mut late = plan(1.0);
        late.real.output = Some("casque".to_owned());
        current.renew(late);
        assert_eq!(current.chatmix, 1.0);
        assert_eq!(current.real.output.as_deref(), Some("enceintes"));
    }

    #[test]
    fn unassigned_apps_are_left_at_full_gain() {
        assert_eq!(plan(1.0).gain(None), 1.0);
        assert!(!plan(0.0).is_muted(None));
    }
}
