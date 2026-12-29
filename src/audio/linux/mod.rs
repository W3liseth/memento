//! Thread du mixeur sous Linux : relève les applications, règle leur volume et leur sortie, et
//! ouvre les canaux à effets.
//!
//! Le serveur de son sait régler chaque application : tant qu'un canal n'a pas d'effet, Memento
//! ne touche à rien d'autre, et le son n'a aucun retard. Un canal à effets reçoit ses
//! applications sur une sortie virtuelle, que Memento écoute, traite et rejoue : voir `lane`.

mod apps;
mod ear;
mod guard;
mod lane;
mod loudspeaker;
mod pulse;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::CString;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::Result;
use pulseaudio::protocol::command::{
    ClientInfoList, CreateRecordStreamReply, MoveStreamParams, RecordStreamParams,
    SetDeviceMuteParams, SetDeviceVolumeParams, SetStreamMuteParams, SinkInfoList,
    SinkInputInfoList, SourceInfoList, SourceOutputInfo, SourceOutputInfoList,
    SubscriptionEventFacility, SubscriptionEventType, SubscriptionMask,
};
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{
    self, ChannelMap, Props, SampleFormat, SampleSpec, ServerInfo, SinkInfo, SinkInputInfo,
    SourceInfo,
};

use apps::Identity;
pub(crate) use ear::Ear;
pub(crate) use guard::run as run_guard;
use guard::{Guard, OWN, Return, Returns, is_own};
use lane::{Lane, Route, Settings};
pub(crate) use loudspeaker::Loudspeaker;
use pulse::{Connection, Event, moved, position, property, tolerate};

use super::outputs::{Forgetting, behind, next_output};
use super::{
    AudioApp, Command, Device, Endpoint, MixPlan, Moves, OWN_MICROPHONE, Roster, RosterState,
    Shared, Snapshot, Voice, is_virtual,
};
use crate::config::{AppRule, ChannelId};

const TICK: Duration = Duration::from_millis(33);
/// Relevé après un changement, puis de toute façon de temps en temps.
const RESCAN_SOON: Duration = Duration::from_millis(100);
const RESCAN: Duration = Duration::from_secs(2);
const ERROR_DISPLAY: Duration = Duration::from_secs(8);
/// Attente avant de rouvrir un canal en panne, ou de rappeler le serveur de son.
const RETRY: Duration = Duration::from_secs(3);
/// Un canal reste prêt après la fin de sa dernière application : la suivante n'attendra pas.
const LINGER: Duration = Duration::from_secs(30);
/// Temps que met le serveur à déplacer les applications après un changement de sortie.
const SETTLING: Duration = Duration::from_secs(2);
/// Mesures de niveau par seconde.
const METER_RATE: u32 = 40;
/// Une mesure plus vieille ne compte plus.
const STALE: Duration = Duration::from_millis(150);

pub(super) fn run(mut plan: MixPlan, commands: &Receiver<Command>, shared: &Shared) {
    let mut discovered = BTreeMap::new();
    loop {
        let failure = match Worker::open(plan.clone(), std::mem::take(&mut discovered), shared) {
            Ok(mut worker) => {
                let result = worker.work(commands, shared);
                plan.clone_from(&worker.plan);
                discovered.clone_from(&worker.discovered);
                worker.close(result.is_err());
                match result {
                    Ok(()) => return,
                    Err(e) => e,
                }
            }
            Err(e) => e,
        };
        *shared.snapshot.lock() = Snapshot {
            real: plan.real.clone(),
            error: Some(format!("{failure:#}")),
            ..Snapshot::default()
        };
        let until = Instant::now() + RETRY;
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            match commands.recv_timeout(left) {
                Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Command::Plan(newer)) => plan.renew(newer),
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

/// Un son que joue une application. Une application peut en avoir plusieurs.
struct Stream {
    info: SinkInputInfo,
    identity: Identity,
    /// Dernières valeurs écrites. On ne réécrit que si la cible change, pour ne pas lutter
    /// contre un réglage fait ailleurs.
    applied_gain: Option<f32>,
    applied_mute: Option<bool>,
    /// Sortie demandée par Memento ; `None` laisse faire le serveur.
    asked: Option<String>,
    /// Canal dont l'utilisateur a donné la sortie à l'application, depuis son bureau.
    placed: Option<ChannelId>,
    /// Mesure du niveau : sa voie, et la sortie écoutée.
    meter: Option<(u32, u32)>,
    meter_failed: Option<Instant>,
    peak: f32,
    heard: Option<Instant>,
}

impl Stream {
    fn level(&self) -> f32 {
        let fresh = self.heard.is_some_and(|at| at.elapsed() < STALE);
        if fresh && !self.info.muted {
            self.peak
        } else {
            0.0
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum LaneKey {
    Channel(ChannelId),
    /// Vers le micro que Memento crée.
    Own,
    Cable,
    Monitor,
}

/// Un canal ouvert, et celui qu'il remplace tant qu'il n'est pas prêt.
struct Slot {
    lane: Lane,
    leaving: Option<Lane>,
}

struct Worker {
    server: Connection,
    roster: Roster,
    moves: Moves,
    plan: MixPlan,
    /// Règles des applications vues mais absentes du plan : classement automatique.
    discovered: BTreeMap<String, AppRule>,
    streams: BTreeMap<u32, Stream>,
    sinks: Vec<SinkInfo>,
    sources: Vec<SourceInfo>,
    output: Option<String>,
    /// Sortie par défaut du serveur, même quand c'est une de Memento.
    usual: Option<String>,
    /// Dernier changement de la sortie par défaut.
    switched: Option<Instant>,
    input: Option<String>,
    /// Le micro par défaut du serveur est celui de Memento.
    speaks_through_memento: bool,
    forgetting_output: Forgetting,
    forgetting_input: Forgetting,
    mic_in_use: bool,
    /// Une application écoute le micro que Memento a créé.
    mic_wanted: bool,
    mic_meter: Option<(u32, u32)>,
    mic_peak: (f32, Option<Instant>),
    slots: BTreeMap<LaneKey, Slot>,
    failed: HashMap<LaneKey, Instant>,
    /// Sorties virtuelles des canaux, avec leur module et leur nom.
    channels: BTreeMap<ChannelId, (u32, String)>,
    /// Canaux que Memento rejoue en entier, et pas seulement pour qui a choisi leur sortie.
    treated: BTreeSet<ChannelId>,
    used: BTreeMap<ChannelId, Instant>,
    /// Dernier changement de nom d'une sortie, qui demande de la recréer.
    renamed: Option<Instant>,
    /// Modules du micro virtuel.
    microphone: Vec<u32>,
    /// Dernier essai de rebranchement de ce micro.
    plugged: Option<Instant>,
    guard: Option<Guard>,
    changed: bool,
    appeared: bool,
    scanned: Option<Instant>,
    /// Échec d'une action demandée, montré quelques secondes.
    action_error: Option<(Instant, String)>,
}

fn name_of(channel: ChannelId) -> String {
    format!("{OWN}{}", channel.0)
}

fn channel_of(sink: &str) -> Option<ChannelId> {
    sink.strip_prefix(OWN)?.parse().ok().map(ChannelId)
}

fn lossy(name: &CString) -> String {
    name.to_string_lossy().into_owned()
}

/// Les sons de Memento lui-même.
fn is_ours(props: &Props) -> bool {
    property(props, c"application.id").as_deref() == Some("memento")
}

impl Worker {
    fn open(plan: MixPlan, discovered: BTreeMap<String, AppRule>, shared: &Shared) -> Result<Self> {
        let mut server = Connection::open()?;
        // Restes d'un arrêt brutal de l'ordinateur ou du garde.
        guard::hand_back(&mut server, &Returns::new())?;
        let mask = SubscriptionMask::SINK
            | SubscriptionMask::SOURCE
            | SubscriptionMask::SINK_INPUT
            | SubscriptionMask::SOURCE_OUTPUT
            | SubscriptionMask::SERVER;
        server.tell(protocol::Command::Subscribe(mask))?;
        Ok(Self {
            server,
            roster: shared.roster.clone(),
            moves: shared.moves.clone(),
            plan,
            discovered,
            streams: BTreeMap::new(),
            sinks: Vec::new(),
            sources: Vec::new(),
            output: None,
            usual: None,
            switched: None,
            input: None,
            speaks_through_memento: false,
            forgetting_output: Forgetting::default(),
            forgetting_input: Forgetting::default(),
            mic_in_use: false,
            mic_wanted: false,
            mic_meter: None,
            mic_peak: (0.0, None),
            slots: BTreeMap::new(),
            failed: HashMap::new(),
            channels: BTreeMap::new(),
            treated: BTreeSet::new(),
            used: BTreeMap::new(),
            renamed: None,
            microphone: Vec::new(),
            plugged: None,
            guard: None,
            changed: true,
            appeared: true,
            scanned: None,
            action_error: None,
        })
    }

    /// Travaille jusqu'à la fermeture de Memento, ou jusqu'à la perte du serveur de son.
    fn work(&mut self, commands: &Receiver<Command>, shared: &Shared) -> Result<()> {
        loop {
            match commands.recv_timeout(TICK) {
                Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
                Ok(command) => {
                    // Un glissement de fader envoie des rafales : on les absorbe d'un bloc.
                    let mut quit = false;
                    for command in std::iter::once(command).chain(commands.try_iter()) {
                        quit |= matches!(command, Command::Quit);
                        self.handle(command)?;
                    }
                    if quit {
                        return Ok(());
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            while let Some(event) = self.server.next(Duration::ZERO)? {
                self.hear(event);
            }
            let age = self.scanned.map(|at| at.elapsed());
            let due = |limit| age.is_none_or(|age| age >= limit);
            if self.appeared || self.changed && due(RESCAN_SOON) || due(RESCAN) {
                self.rescan()?;
            }
            let wanted = self.wanted_lanes();
            self.direct_lanes(&wanted)?;
            self.apply_plan(&wanted)?;
            self.close_lanes(&wanted)?;
            // Après ce qui s'entend déjà : le serveur prend son temps pour chaque sortie.
            self.open_channels()?;
            self.open_microphone()?;
            self.measure()?;
            self.publish(shared);
        }
    }

    /// Rend leur son aux applications. `lost` : le serveur ne répond plus à cette connexion.
    fn close(mut self, lost: bool) {
        let returned = !lost && {
            let returns = self.returns();
            guard::hand_back(&mut self.server, &returns).is_ok()
        };
        for slot in std::mem::take(&mut self.slots).into_values() {
            slot.leaving.into_iter().for_each(Lane::finish);
            slot.lane.finish();
        }
        match self.guard.take() {
            Some(guard) if returned => guard.dismiss(),
            Some(guard) => guard.release(),
            None => {}
        }
    }

    /// PipeWire emmène sur la nouvelle sortie par défaut même les applications que Memento avait
    /// placées sur l'ancienne : celles-ci seront à replacer.
    fn find_displaced(&mut self) {
        if self.switched.is_none_or(|at| at.elapsed() > SETTLING) {
            return;
        }
        for stream in self.streams.values_mut() {
            let mut sinks = self.sinks.iter();
            let sink = sinks.find(|s| s.index == stream.info.sink_index);
            let current = sink.map(|s| s.name.to_bytes());
            let asked = stream.asked.as_ref().map(String::as_bytes);
            if asked.is_some() && asked != current {
                stream.asked = None;
            }
        }
    }

    fn hear(&mut self, event: Event) {
        match event {
            Event::Sound { channel, bytes } => {
                let (samples, _) = bytes.as_chunks::<4>();
                let peak = samples
                    .iter()
                    .map(|b| f32::from_ne_bytes(*b).abs())
                    .fold(0.0, f32::max);
                let now = Instant::now();
                if self.mic_meter.is_some_and(|(own, _)| own == channel) {
                    self.mic_peak = (peak, Some(now));
                }
                let mut streams = self.streams.values_mut();
                let own = |s: &&mut Stream| s.meter.is_some_and(|(own, _)| own == channel);
                if let Some(stream) = streams.find(own) {
                    stream.peak = peak;
                    stream.heard = Some(now);
                }
            }
            Event::Message(message) => match *message {
                protocol::Command::SubscribeEvent(event) => {
                    self.changed = true;
                    self.appeared |= event.event_type == SubscriptionEventType::New
                        && event.event_facility == SubscriptionEventFacility::SinkInput;
                }
                protocol::Command::RecordStreamKilled(channel) => self.forget_meter(channel),
                _ => {}
            },
        }
    }

    fn forget_meter(&mut self, channel: u32) {
        let own = |meter: Option<(u32, u32)>| meter.is_some_and(|(own, _)| own == channel);
        for stream in self.streams.values_mut().filter(|s| own(s.meter)) {
            stream.meter = None;
        }
        if own(self.mic_meter) {
            self.mic_meter = None;
        }
    }

    fn handle(&mut self, command: Command) -> Result<()> {
        let result = match command {
            Command::Plan(plan) => {
                self.plan.renew(plan);
                self.moves.replay(&mut self.plan);
                Ok(())
            }
            Command::MasterVolume(volume) => self.for_used_outputs(|sink| {
                protocol::Command::SetSinkVolume(SetDeviceVolumeParams {
                    device_index: Some(sink.index),
                    device_name: None,
                    volume: moved(&sink.cvolume, volume),
                })
            }),
            Command::MasterMute(mute) => self.for_used_outputs(|sink| {
                protocol::Command::SetSinkMute(SetDeviceMuteParams {
                    device_index: Some(sink.index),
                    device_name: None,
                    mute,
                })
            }),
            Command::MicVolume(volume) => match self.default_source() {
                Some(source) => {
                    let order = protocol::Command::SetSourceVolume(SetDeviceVolumeParams {
                        device_index: Some(source.index),
                        device_name: None,
                        volume: moved(&source.cvolume, volume),
                    });
                    self.server.tell(order)
                }
                None => Ok(()),
            },
            Command::MicMute(mute) => match self.default_source() {
                Some(source) => {
                    let order = protocol::Command::SetSourceMute(SetDeviceMuteParams {
                        device_index: Some(source.index),
                        device_name: None,
                        mute,
                    });
                    self.server.tell(order)
                }
                None => Ok(()),
            },
            Command::DefaultOutput(id) => self.set_default_output(&id),
            Command::DefaultInput(id) => self.set_default_input(&id),
            Command::NextOutput => match self.following_output()? {
                Some(next) => self.set_default_output(&next),
                None => {
                    let message = "Aucune autre sortie. Brancher ou réafficher un périphérique";
                    self.complain(message.to_owned());
                    Ok(())
                }
            },
            Command::GameByDefault => self.put_game_by_default(),
            Command::Quit => Ok(()),
        };
        if let Some(refusal) = tolerate(result)? {
            self.complain(refusal.to_string());
        }
        Ok(())
    }

    fn complain(&mut self, message: String) {
        self.action_error = Some((Instant::now(), message));
    }

    fn following_output(&mut self) -> Result<Option<String>> {
        // Un casque branché à l'instant doit déjà compter.
        self.rescan()?;
        let outputs = self.outputs();
        let next = next_output(&outputs, self.output.as_deref(), &self.plan.hidden);
        Ok(next.map(|device| device.id.clone()))
    }

    /// Un canal que l'utilisateur a pris comme sortie par défaut le reste : seule change la vraie
    /// sortie derrière lui, où `apply_plan` emmène ce qui n'y passe pas.
    fn set_default_output(&mut self, name: &str) -> Result<()> {
        if self.usual_channel().is_some() {
            self.plan.real.output = Some(name.to_owned());
            return self.rescan();
        }
        let left = self.output.as_deref().and_then(|name| self.sink(name));
        let left = left.map(|sink| sink.index);
        let order = protocol::Command::SetDefaultSink(CString::new(name)?);
        self.server.tell(order)?;
        self.plan.real.output = Some(name.to_owned());
        self.rescan()?;
        // Les serveurs anciens laissent les applications sur la sortie précédente.
        let Some(sink) = self.sink(name).map(|sink| sink.index) else {
            return Ok(());
        };
        let streams = self.streams.values_mut();
        for stream in streams.filter(|s| s.asked.is_none() && Some(s.info.sink_index) == left) {
            tolerate(guard::move_to(&mut self.server, stream.info.index, sink))?;
            stream.info.sink_index = sink;
        }
        Ok(())
    }

    fn put_game_by_default(&mut self) -> Result<()> {
        if !self.channels.contains_key(&ChannelId::GAME) {
            self.complain("« Memento Game » n'est pas encore parmi les sorties".to_owned());
            return Ok(());
        }
        self.plan.real.output.clone_from(&self.output);
        let game = CString::new(name_of(ChannelId::GAME))?;
        self.server.tell(protocol::Command::SetDefaultSink(game))?;
        self.rescan()
    }

    fn set_default_input(&mut self, name: &str) -> Result<()> {
        if !self.speaks_through_memento {
            let order = protocol::Command::SetDefaultSource(CString::new(name)?);
            self.server.tell(order)?;
        }
        self.plan.real.input = Some(name.to_owned());
        self.changed = true;
        Ok(())
    }

    /// Canal dont la sortie est celle par défaut du serveur.
    fn usual_channel(&self) -> Option<ChannelId> {
        self.usual.as_deref().and_then(channel_of)
    }

    /// Master agit sur la sortie par défaut et sur celles que des canaux utilisent.
    fn for_used_outputs(&mut self, order: impl Fn(&SinkInfo) -> protocol::Command) -> Result<()> {
        // Les volumes ont pu changer ailleurs depuis le dernier relevé.
        self.sinks = self.sink_list()?;
        let used = |sink: &&SinkInfo| {
            let name = sink.name.to_string_lossy();
            let mut channels = self.plan.channels.iter();
            self.output.as_deref() == Some(&*name)
                || channels.any(|c| c.device.as_deref() == Some(&*name))
        };
        let orders: Vec<_> = self.sinks.iter().filter(used).map(order).collect();
        for order in orders {
            self.server.tell(order)?;
        }
        self.changed = true;
        Ok(())
    }

    fn sink_list(&mut self) -> Result<Vec<SinkInfo>> {
        let sinks: SinkInfoList = self.server.ask(protocol::Command::GetSinkInfoList)?;
        Ok(sinks)
    }

    fn sink(&self, name: &str) -> Option<&SinkInfo> {
        let mut sinks = self.sinks.iter();
        sinks.find(|s| s.name.to_bytes() == name.as_bytes())
    }

    fn default_source(&self) -> Option<&SourceInfo> {
        let name = self.input.as_ref()?;
        let mut sources = self.sources.iter();
        sources.find(|s| s.name.to_bytes() == name.as_bytes())
    }

    /// Vraies sorties, sans celles de Memento.
    fn outputs(&self) -> Vec<Device> {
        let real = self.sinks.iter().filter(|s| !is_own(s));
        real.map(|s| device(&s.name, s.description.as_ref()))
            .collect()
    }

    /// Vrais micros : ni ceux de Memento, ni l'écho que chaque sortie a pour source.
    fn inputs(&self) -> Vec<Device> {
        let real = self.sources.iter().filter(|s| is_microphone(s));
        real.map(|s| device(&s.name, s.description.as_ref()))
            .collect()
    }

    fn rescan(&mut self) -> Result<()> {
        (self.changed, self.appeared) = (false, false);
        self.scanned = Some(Instant::now());
        let info: ServerInfo = self.server.ask(protocol::Command::GetServerInfo)?;
        self.sinks = self.sink_list()?;
        let sources: SourceInfoList = self.server.ask(protocol::Command::GetSourceInfoList)?;
        self.sources = sources;
        let inputs: SinkInputInfoList = self.server.ask(protocol::Command::GetSinkInputInfoList)?;
        let clients: ClientInfoList = self.server.ask(protocol::Command::GetClientInfoList)?;
        let listeners: SourceOutputInfoList = self
            .server
            .ask(protocol::Command::GetSourceOutputInfoList)?;

        // Une sortie virtuelle de Memento n'est jamais celle où rejouer le son.
        let outputs = self.outputs();
        let usual = info.default_sink_name.as_ref().map(lossy);
        let real = |name: &String| outputs.iter().any(|d| d.id == *name);
        let output = usual.clone().filter(real).or_else(|| {
            let (chosen, last) = (self.plan.real.output.as_deref(), self.output.as_deref());
            behind(&outputs, |d| &d.id, chosen, last).map(|d| d.id.clone())
        });
        if self.output != output || self.usual != usual {
            self.switched = Some(Instant::now());
            self.output = output;
            self.usual = usual;
        }
        let named = info.default_source_name.as_ref().map(lossy);
        let microphones = self.inputs();
        self.speaks_through_memento = named
            .as_ref()
            .is_some_and(|name| name.starts_with(OWN_MICROPHONE));
        self.input = if self.speaks_through_memento {
            let (chosen, last) = (self.plan.real.input.as_deref(), self.input.as_deref());
            behind(&microphones, |d| &d.id, chosen, last).map(|d| d.id.clone())
        } else {
            named.filter(|name| microphones.iter().any(|d| d.id == *name))
        };
        self.forget_choices();

        let own = format!("{OWN_MICROPHONE}.source");
        let index = |name: &str| {
            let mut sources = self.sources.iter();
            let found = sources.find(|s| s.name.to_bytes() == name.as_bytes());
            found.map(|s| s.index)
        };
        let (virtual_source, usual) = (index(&own), self.input.as_deref().and_then(index));
        let mut others = listeners.iter().filter(|l| !l.corked && !is_ours(&l.props));
        let hears = |source: Option<u32>| move |s: u32| Some(s) == source;
        self.mic_wanted = others
            .clone()
            .any(|l| hears(virtual_source)(l.source_index));
        self.mic_in_use = others.any(|l| hears(usual)(l.source_index));

        self.plug_microphone(&listeners)?;

        let mut known = std::mem::take(&mut self.streams);
        let mut arrived = BTreeSet::new();
        for input in inputs {
            // Sans application derrière lui, un son vient du serveur lui-même.
            let client = clients.iter().find(|c| Some(c.index) == input.client_index);
            let Some(client) = client.filter(|_| input.has_volume && input.volume_writable) else {
                continue;
            };
            if is_ours(&input.props) || is_ours(&client.props) {
                continue;
            }
            let index = input.index;
            let stream = match known.remove(&index) {
                Some(stream) => Stream {
                    info: input,
                    ..stream
                },
                None => {
                    let identity = Identity::of(|key| {
                        property(&input.props, key).or_else(|| property(&client.props, key))
                    });
                    self.adopt(&identity, &input);
                    arrived.insert(index);
                    Stream {
                        info: input,
                        identity,
                        applied_gain: None,
                        applied_mute: None,
                        asked: None,
                        placed: None,
                        meter: None,
                        meter_failed: None,
                        peak: 0.0,
                        heard: None,
                    }
                }
            };
            self.streams.insert(index, stream);
        }
        self.find_displaced();
        self.find_placed(&arrived);
        Ok(())
    }

    fn forget_choices(&mut self) {
        let is_settled = self
            .plan
            .devices()
            .all(|(id, _)| !id.holds_apps() || self.channels.contains_key(&id));
        let is_back = is_settled && self.output.is_some() && self.usual_channel().is_none();
        let (now, real) = (Instant::now(), &mut self.plan.real);
        self.forgetting_output.tend(&mut real.output, is_back, now);
        let is_settled = !self.microphone.is_empty();
        let is_back = is_settled && self.input.is_some() && !self.speaks_through_memento;
        self.forgetting_input.tend(&mut real.input, is_back, now);
    }

    /// Une application envoyée sur la sortie d'un canal, depuis les réglages du bureau ou les
    /// siens, est rangée dans ce canal.
    fn find_placed(&mut self, arrived: &BTreeSet<u32>) {
        let usual = self.usual_channel();
        for index in self.streams.keys().copied().collect::<Vec<_>>() {
            let stream = &self.streams[&index];
            let key = stream.identity.key.clone();
            let rule = self.rule(&key);
            let mut sinks = self.sinks.iter();
            let sink = sinks.find(|s| s.index == stream.info.sink_index);
            let sink = sink
                .map(|s| lossy(&s.name))
                .filter(|s| channel_of(s).is_some());
            let mut placed = stream.placed.filter(|id| rule.channel == Some(*id));
            if let Some(name) = sink.filter(|name| stream.asked.as_ref() != Some(name))
                && !stream.identity.is_system()
            {
                let id = channel_of(&name);
                // Le serveur l'y remet de lui-même, en souvenir de la dernière fois.
                let is_memory = arrived.contains(&index) && rule.routed.as_ref() == Some(&name);
                // Elle ne fait que suivre la sortie par défaut, et son canal est déjà choisi.
                let follows = id == usual && rule.channel.is_some() && rule.channel != id;
                if !is_memory && !follows {
                    placed = id;
                }
            }
            if let Some(stream) = self.streams.get_mut(&index) {
                if placed.is_some() && placed != stream.placed {
                    stream.asked = placed.map(name_of);
                }
                stream.placed = placed;
            }
            if let Some(id) = placed.filter(|_| placed != rule.channel) {
                let known = self.plan.apps.get_mut(&key);
                if let Some(rule) = known.or(self.discovered.get_mut(&key)) {
                    (rule.channel, rule.routed) = (Some(id), Some(name_of(id)));
                }
                self.moves.add(&key, id);
            }
        }
    }

    /// Une application jamais vue garde le volume que l'utilisateur lui avait donné : il devient
    /// son volume propre, si bien que rien ne saute à l'oreille.
    fn adopt(&mut self, identity: &Identity, input: &SinkInputInfo) {
        let key = &identity.key;
        if self.plan.apps.contains_key(key) || self.discovered.contains_key(key) {
            return;
        }
        let sink = self.sinks.iter().find(|s| s.index == input.sink_index);
        let full = guard::full(sink).max(0.01);
        let rule = AppRule {
            channel: identity.channel(),
            trim: (position(&input.cvolume) / full).powi(3).min(1.0),
            routed: None,
        };
        self.discovered.insert(key.clone(), rule);
    }

    fn rule(&self, key: &str) -> AppRule {
        let rule = self.plan.apps.get(key).or(self.discovered.get(key));
        rule.cloned().unwrap_or(AppRule {
            channel: None,
            trim: 1.0,
            routed: None,
        })
    }

    /// Sortie choisie pour un canal, tant qu'elle est branchée.
    fn chosen_output(&self, channel: Option<ChannelId>) -> Option<String> {
        let name = self.plan.output(channel)?;
        let sink = self.sink(name).filter(|s| !is_own(s));
        sink.map(|_| name.to_owned())
    }

    /// Crée ou retire le micro virtuel, que les autres applications peuvent choisir.
    fn open_microphone(&mut self) -> Result<()> {
        let shown = self.plan.devices().find(|(id, _)| *id == ChannelId::MIC);
        let wanted =
            shown.is_some() || self.plan.microphone.cable.as_deref() == Some(OWN_MICROPHONE);
        if wanted && self.microphone.is_empty() && !self.is_waiting(LaneKey::Own) {
            let label = shown.map_or_else(|| "Memento Micro".to_owned(), |(_, name)| plain(&name));
            let source = format!(
                "master={OWN_MICROPHONE}.monitor source_name={OWN_MICROPHONE}.source source_properties=\"device.description='{label}'\""
            );
            let made = self
                .add_sink(OWN_MICROPHONE, "Memento, micro traité")
                .and_then(|sink| {
                    self.microphone.push(sink);
                    self.server.load(c"module-remap-source", &source)
                });
            match made {
                Ok(module) => self.microphone.push(module),
                Err(e) => self.give_up(LaneKey::Own, e.context("création du micro virtuel"))?,
            }
            self.changed = true;
        }
        if !wanted || self.microphone.len() == 1 {
            for module in std::mem::take(&mut self.microphone).into_iter().rev() {
                tolerate(self.server.tell(protocol::Command::UnloadModule(module)))?;
                self.changed = true;
            }
        }
        Ok(())
    }

    /// Crée les sorties virtuelles des canaux, que les autres applications peuvent choisir. Une à
    /// la fois : pendant ce temps, rien d'autre n'avance.
    fn open_channels(&mut self) -> Result<()> {
        let devices: Vec<_> = self
            .plan
            .devices()
            .filter(|(id, _)| id.holds_apps())
            .collect();
        for (id, name) in devices {
            let label = plain(&name);
            let sink = self.sink(&name_of(id)).map(|s| s.index);
            let mut streams = self.streams.values();
            if let Some((module, current)) = self.channels.get(&id) {
                // Un canal renommé attend que plus rien ne passe par sa sortie.
                let busy = streams.any(|s| Some(s.info.sink_index) == sink)
                    || self.slots.contains_key(&LaneKey::Channel(id));
                if *current == label || busy || self.renamed.is_some_and(|at| at.elapsed() < RETRY)
                {
                    continue;
                }
                let module = *module;
                self.renamed = Some(Instant::now());
                self.channels.remove(&id);
                tolerate(self.server.tell(protocol::Command::UnloadModule(module)))?;
            }
            if self.open_channel(id, label)? {
                break;
            }
        }
        Ok(())
    }

    /// Rend `false` si le serveur l'a refusé : à retenter plus tard.
    fn open_channel(&mut self, id: ChannelId, label: String) -> Result<bool> {
        let key = LaneKey::Channel(id);
        if self.channels.contains_key(&id) {
            return Ok(true);
        }
        if self.is_waiting(key) {
            return Ok(false);
        }
        match self.add_sink(&name_of(id), &label) {
            Ok(module) => {
                self.channels.insert(id, (module, label));
                self.rescan()?;
                Ok(true)
            }
            Err(e) => {
                self.give_up(key, e.context("création de la sortie d'un canal"))?;
                Ok(false)
            }
        }
    }

    /// Jusqu'à la version 0.3.48 au moins, PipeWire branche le micro virtuel sur le vrai micro au
    /// lieu de la sortie qui reçoit la voix traitée.
    fn plug_microphone(&mut self, listeners: &[SourceOutputInfo]) -> Result<()> {
        let mut sinks = self.sinks.iter();
        let sink = sinks.find(|s| s.name.to_bytes() == OWN_MICROPHONE.as_bytes());
        let Some(voice) = sink.and_then(|s| s.monitor_source_index) else {
            return Ok(());
        };
        let name = format!("input.{OWN_MICROPHONE}.source");
        let own = |l: &&SourceOutputInfo| property(&l.props, c"node.name").as_ref() == Some(&name);
        let astray = listeners.iter().find(own);
        let astray = astray.filter(|l| l.source_index != voice);
        let recent = |at: Instant| at.elapsed() < RESCAN;
        if let Some(listener) = astray.filter(|_| !self.plugged.is_some_and(recent)) {
            self.plugged = Some(Instant::now());
            let order = protocol::Command::MoveSourceOutput(MoveStreamParams {
                index: Some(listener.index),
                device_index: Some(voice),
                device_name: None,
            });
            tolerate(self.server.tell(order))?;
        }
        Ok(())
    }

    /// Ajoute une sortie virtuelle et rend le numéro de son module.
    fn add_sink(&mut self, name: &str, description: &str) -> Result<u32> {
        self.watch()?;
        let arguments = format!(
            "sink_name={name} rate=48000 channels=2 sink_properties=\"device.description='{description}'\""
        );
        // Sans cette option, PulseAudio prépare deux secondes de silence avant le premier son.
        // Ses anciennes versions ne la connaissent pas.
        let quick = format!("{arguments} norewinds=1");
        match self.server.load(c"module-null-sink", &quick) {
            Err(e) if e.is::<pulse::Refusal>() => self.server.load(c"module-null-sink", &arguments),
            made => made,
        }
    }

    /// Lance le garde : rien n'est ajouté au serveur sans quelqu'un pour le retirer.
    fn watch(&mut self) -> Result<()> {
        if self.guard.is_none() {
            self.guard = Some(Guard::spawn()?);
        }
        Ok(())
    }

    fn is_waiting(&self, key: LaneKey) -> bool {
        self.failed.get(&key).is_some_and(|at| at.elapsed() < RETRY)
    }

    /// Note un échec, à retenter plus tard. Une connexion perdue reste une erreur.
    fn give_up(&mut self, key: LaneKey, error: anyhow::Error) -> Result<()> {
        self.failed.insert(key, Instant::now());
        self.complain(format!("{error:#}"));
        if error.chain().any(|e| e.is::<pulse::Refusal>()) {
            Ok(())
        } else {
            Err(error)
        }
    }

    /// Canaux à ouvrir, avec leurs réglages.
    fn wanted_lanes(&mut self) -> BTreeMap<LaneKey, (Route, Settings)> {
        let now = Instant::now();
        for stream in self.streams.values().filter(|s| !s.identity.is_system()) {
            let channel = self.rule(&stream.identity.key).channel;
            self.used.insert(channel.unwrap_or(ChannelId::MASTER), now);
        }
        self.used.retain(|_, at| now - *at < LINGER);

        let mut wanted = BTreeMap::new();
        self.treated.clear();
        for &channel in self.used.keys() {
            let effects = self.plan.effects(channel);
            let output = self.chosen_output(Some(channel));
            let Some(output) = output.or_else(|| self.output.clone()) else {
                continue;
            };
            // Avec des volumes liés, baisser une application baisserait toute la sortie : Memento
            // rejoue alors aussi les canaux sans effet.
            let is_flat = self.sink(&output).is_some_and(guard::is_flat);
            let whole = !effects.is_empty() || is_flat && channel != ChannelId::MASTER;
            if whole {
                self.treated.insert(channel);
            }
            if whole || self.streams.values().any(|s| s.placed == Some(channel)) {
                let source = format!("{}.monitor", name_of(channel));
                let volume = self.plan.gain(Some(channel));
                let settings = Settings { effects, volume };
                wanted.insert(
                    LaneKey::Channel(channel),
                    (Route { source, output }, settings),
                );
            }
        }

        let cable = self.plan.microphone.cable.as_deref();
        let known = |name: &&str| self.sink(name).is_some();
        let cable = cable.filter(|name| *name != OWN_MICROPHONE).filter(known);
        let own = self.mic_wanted.then_some(OWN_MICROPHONE).filter(known);
        let monitor = self.output.as_deref().filter(|_| self.plan.monitor);
        for (key, output) in [
            (LaneKey::Own, own),
            (LaneKey::Cable, cable),
            (LaneKey::Monitor, monitor),
        ] {
            if let (Some(output), Some(source)) = (output, self.real_microphone()) {
                let output = output.to_owned();
                let settings = Settings {
                    effects: self.plan.effects(ChannelId::MIC),
                    volume: 1.0,
                };
                wanted.insert(key, (Route { source, output }, settings));
            }
        }
        wanted
    }

    /// Micro à traiter.
    fn real_microphone(&self) -> Option<String> {
        let inputs = self.inputs();
        let named = |name: Option<&String>| {
            let found = inputs.iter().find(|d| Some(&d.id) == name);
            found.map(|d| d.id.clone())
        };
        let usual = |d: &&Device| !is_virtual(d);
        named(self.plan.microphone.source.as_ref())
            .or_else(|| named(self.input.as_ref()))
            .or_else(|| inputs.iter().find(usual).map(|d| d.id.clone()))
    }

    /// Ouvre et règle les canaux. Ceux qui ne servent plus attendent `close_lanes` : leurs
    /// applications doivent d'abord en sortir.
    fn direct_lanes(&mut self, wanted: &BTreeMap<LaneKey, (Route, Settings)>) -> Result<()> {
        let mut failures = Vec::new();
        self.slots.retain(|key, slot| {
            let failure = slot.lane.failure();
            if slot.lane.is_ready() {
                slot.leaving = None;
            }
            failure.map(|f| failures.push((*key, f))).is_none()
        });
        for (key, failure) in failures {
            self.failed.insert(key, Instant::now());
            self.complain(format!("Effets interrompus, nouvel essai : {failure}"));
        }
        self.failed.retain(|_, at| at.elapsed() < RETRY);

        for (key, (route, settings)) in wanted {
            if let Some(slot) = self.slots.get_mut(key)
                && slot.lane.route == *route
            {
                slot.lane.tune(settings.clone());
                continue;
            }
            if self.failed.contains_key(key) {
                continue;
            }
            let label = match key {
                LaneKey::Channel(id) => self.plan.channel(*id).map_or("Son", |c| &c.name),
                LaneKey::Own | LaneKey::Cable | LaneKey::Monitor => "Micro",
            };
            let label = format!("Memento {}", plain(label));
            if let LaneKey::Channel(id) = key
                && !self.open_channel(*id, label.clone())?
            {
                continue;
            }
            let channel = match key {
                LaneKey::Channel(id) => Some((*id, self.roster.clone())),
                LaneKey::Own | LaneKey::Cable | LaneKey::Monitor => None,
            };
            let lane = Lane::start(route.clone(), settings.clone(), &label, channel)?;
            // Des deux canaux précédents, garder celui qui s'entend.
            let leaving = self.slots.remove(key).map(|slot| match slot.leaving {
                Some(old) if !slot.lane.is_ready() => old,
                _ => slot.lane,
            });
            self.slots.insert(*key, Slot { lane, leaving });
        }
        Ok(())
    }

    /// Ferme les canaux qui ne servent plus, une fois leurs applications sorties.
    fn close_lanes(&mut self, wanted: &BTreeMap<LaneKey, (Route, Settings)>) -> Result<()> {
        self.slots.retain(|key, _| wanted.contains_key(key));
        let shown: BTreeSet<_> = self.plan.devices().map(|(id, _)| id).collect();
        let idle =
            |id: &ChannelId| !shown.contains(id) && !wanted.contains_key(&LaneKey::Channel(*id));
        let closing: Vec<_> = self.channels.keys().copied().filter(idle).collect();
        for id in closing {
            if let Some((module, _)) = self.channels.remove(&id) {
                tolerate(self.server.tell(protocol::Command::UnloadModule(module)))?;
                self.changed = true;
            }
        }
        Ok(())
    }

    /// Volume, sortie et muet de chaque application.
    fn apply_plan(&mut self, wanted: &BTreeMap<LaneKey, (Route, Settings)>) -> Result<()> {
        // Le garde d'abord : il doit savoir quoi rendre avant que Memento ne prenne le son.
        let returns = self.returns();
        if let Some(guard) = &mut self.guard
            && guard.tell(&returns).is_err()
        {
            // Il a disparu : un autre prend sa place.
            self.guard = None;
            self.watch()?;
        }
        for index in self.streams.keys().copied().collect::<Vec<_>>() {
            let stream = &self.streams[&index];
            let rule = self.rule(&stream.identity.key);
            let id = rule.channel.unwrap_or(ChannelId::MASTER);
            let key = LaneKey::Channel(id);
            let is_placed = stream.placed == Some(id);
            let slot = self.slots.get(&key).filter(|slot| {
                let heard = slot.lane.is_ready() || slot.leaving.is_some();
                let concerned = is_placed || self.treated.contains(&id);
                heard && concerned && wanted.contains_key(&key) && !stream.identity.is_system()
            });
            // Où l'utilisateur l'a mise, elle attend que le canal s'ouvre.
            let waits = is_placed && !self.failed.contains_key(&key);
            let treated = (slot.is_some() || waits).then(|| name_of(id));
            // Le volume d'un canal traité s'applique après ses effets.
            let level = if treated.is_some() {
                1.0
            } else {
                self.plan.gain(rule.channel)
            };
            let gain = (level * rule.trim).clamp(0.0, 1.0);
            let muted = self.plan.is_muted(rule.channel);
            let is_treated = treated.is_some();
            let target = treated.or_else(|| self.chosen_output(rule.channel));
            // La sortie par défaut est celle d'un canal : elle n'a pas à la suivre.
            let is_astray = target.is_none() && self.usual_channel().is_some();
            let target = target.or_else(|| self.output.clone().filter(|_| is_astray));
            // Le son ne doit pas s'entendre trop fort, même un instant : le volume monte après
            // l'entrée dans un canal à effets, et baisse avant d'en sortir.
            if is_treated {
                self.route(index, target)?;
                self.set_level(index, rule.channel, gain, muted)?;
            } else {
                self.set_level(index, rule.channel, gain, muted)?;
                self.route(index, target)?;
            }
        }
        Ok(())
    }

    fn set_level(
        &mut self,
        index: u32,
        channel: Option<ChannelId>,
        gain: f32,
        muted: bool,
    ) -> Result<()> {
        let Some(stream) = self.streams.get_mut(&index) else {
            return Ok(());
        };
        if channel.is_none() && stream.applied_gain.is_none() {
            // Sans canal, l'application reste telle que l'utilisateur l'a réglée tant qu'il n'y
            // touche pas depuis Memento.
            stream.applied_gain = Some(gain);
            stream.applied_mute = Some(false);
        }
        let is_new = |applied: f32| (applied - gain).abs() > 0.0005;
        if stream.applied_gain.is_none_or(is_new) {
            let mut sinks = self.sinks.iter();
            let sink = sinks.find(|s| s.index == stream.info.sink_index);
            guard::set_gain(&mut self.server, &stream.info, sink, gain)?;
            stream.applied_gain = Some(gain);
        }
        if stream.applied_mute != Some(muted) {
            if stream.info.muted != muted {
                let order = SetStreamMuteParams { index, mute: muted };
                tolerate(self.server.tell(protocol::Command::SetSinkInputMute(order)))?;
                stream.info.muted = muted;
            }
            stream.applied_mute = Some(muted);
        }
        Ok(())
    }

    /// Envoie une application sur `target`, ou la rend à la sortie par défaut. Une seule fois :
    /// si l'utilisateur la déplace ensuite depuis son bureau, Memento n'insiste pas.
    fn route(&mut self, index: u32, target: Option<String>) -> Result<()> {
        let Some(stream) = self.streams.get(&index) else {
            return Ok(());
        };
        let mut sinks = self.sinks.iter();
        let current = sinks.find(|s| s.index == stream.info.sink_index);
        // Le serveur a pu l'y remettre de lui-même, en souvenir de la dernière fois.
        let stray = target.is_none() && current.is_some_and(is_own);
        if stream.asked == target && !stray {
            return Ok(());
        }
        let name = target.as_ref().or(self.output.as_ref());
        let sink = name.and_then(|name| self.sink(name)).map(|s| s.index);
        let Some(sink) = sink else {
            return Ok(());
        };
        let elsewhere = stream.info.sink_index != sink;
        let is_flat = current.is_some_and(guard::is_flat);
        let refusal = if elsewhere {
            tolerate(guard::move_to(&mut self.server, index, sink))?
        } else {
            None
        };
        let Some(stream) = self.streams.get_mut(&index) else {
            return Ok(());
        };
        // De quoi reconnaître, plus tard, un souvenir du serveur.
        if let Some(name) = target.as_ref().filter(|name| channel_of(name).is_some()) {
            let key = &stream.identity.key;
            let known = self.plan.apps.get_mut(key);
            if let Some(rule) = known.or(self.discovered.get_mut(key)) {
                rule.routed = Some(name.clone());
            }
        }
        stream.asked = target;
        if elsewhere && refusal.is_none() {
            stream.info.sink_index = sink;
            if is_flat {
                // Le volume a changé en route.
                stream.applied_gain = None;
            }
        }
        if let Some(refusal) = refusal {
            let message = format!("{} reste sur sa sortie : {refusal}", stream.identity.name);
            self.complain(message);
        }
        Ok(())
    }

    /// Ce qu'il faudra rendre à chaque application si Memento s'arrête.
    fn returns(&self) -> Returns {
        let streams = self.streams.iter().map(|(index, stream)| {
            let rule = self.rule(&stream.identity.key);
            let gain = (self.plan.gain(rule.channel) * rule.trim).clamp(0.0, 1.0);
            let output = self.chosen_output(rule.channel);
            (*index, Return { gain, output })
        });
        streams.collect()
    }

    /// Écoute le niveau de chaque application qui joue, et du micro quand il sert déjà.
    fn measure(&mut self) -> Result<()> {
        for index in self.streams.keys().copied().collect::<Vec<_>>() {
            let stream = &self.streams[&index];
            let wanted = (!stream.info.corked).then_some(stream.info.sink_index);
            let current = stream.meter;
            if current.map(|(_, sink)| sink) == wanted {
                continue;
            }
            let recent = |at: Instant| at.elapsed() < RETRY;
            let waiting = stream.meter_failed.is_some_and(recent);
            if let Some((channel, _)) = current {
                self.stop_meter(channel)?;
            }
            let mut sinks = self.sinks.iter();
            let sink = wanted.and_then(|wanted| sinks.find(|s| s.index == wanted));
            let source = sink.and_then(|s| s.monitor_source_name.clone());
            let meter = match source {
                Some(source) if !waiting => self.start_meter(source, Some(index))?,
                _ => None,
            };
            if let Some(stream) = self.streams.get_mut(&index) {
                stream.meter = meter.zip(wanted);
                if meter.is_none() && wanted.is_some() && !waiting {
                    stream.meter_failed = Some(Instant::now());
                }
            }
        }
        // Écouter un micro au repos ferait croire que quelqu'un l'utilise.
        let source = self.default_source().filter(|_| self.mic_in_use);
        let source = source.map(|s| (s.index, s.name.clone()));
        if self.mic_meter.map(|(_, index)| index) != source.as_ref().map(|(index, _)| *index) {
            if let Some((channel, _)) = self.mic_meter.take() {
                self.stop_meter(channel)?;
            }
            if let Some((index, name)) = source {
                self.mic_meter = self.start_meter(name, None)?.map(|c| (c, index));
            }
        }
        Ok(())
    }

    fn start_meter(&mut self, source: CString, stream: Option<u32>) -> Result<Option<u32>> {
        let params = RecordStreamParams {
            sample_spec: SampleSpec {
                format: if cfg!(target_endian = "little") {
                    SampleFormat::Float32Le
                } else {
                    SampleFormat::Float32Be
                },
                channels: 1,
                sample_rate: METER_RATE,
            },
            channel_map: ChannelMap::mono(),
            source_name: Some(source),
            buffer_attr: BufferAttr {
                max_length: u32::MAX,
                fragment_size: 4,
                ..BufferAttr::default()
            },
            flags: StreamFlags {
                no_move: true,
                peak_detect: true,
                adjust_latency: true,
                no_inhibit_auto_suspend: true,
                ..StreamFlags::default()
            },
            direct_on_input_index: stream,
            ..RecordStreamParams::default()
        };
        let reply = self
            .server
            .ask(protocol::Command::CreateRecordStream(params));
        match reply {
            Ok(reply) => {
                let reply: CreateRecordStreamReply = reply;
                Ok(Some(reply.channel))
            }
            Err(e) => tolerate(Err(e)).map(|_| None),
        }
    }

    fn stop_meter(&mut self, channel: u32) -> Result<()> {
        let order = protocol::Command::DeleteRecordStream(channel);
        tolerate(self.server.tell(order)).map(drop)
    }

    /// Ce que l'enregistrement doit savoir pour séparer les pistes.
    fn roster(&self) -> RosterState {
        let channels = self.plan.channels.iter();
        let voices = self.streams.iter().map(|(index, stream)| Voice {
            pid: stream.identity.pid.unwrap_or(0),
            channel: self
                .rule(&stream.identity.key)
                .channel
                .unwrap_or(ChannelId::MASTER),
            stream: *index,
        });
        let treated = self.streams.iter().filter(|(_, stream)| {
            let mut sinks = self.sinks.iter();
            let sink = sinks.find(|s| s.index == stream.info.sink_index);
            sink.is_some_and(is_own)
        });
        RosterState {
            names: channels.map(|c| (c.id, c.name.clone())).collect(),
            voices: voices.collect(),
            lanes: treated.map(|(index, _)| *index).collect(),
            microphone: self.plan.effects(ChannelId::MIC).into_iter().next(),
        }
    }

    fn publish(&mut self, shared: &Shared) {
        *self.roster.lock() = self.roster();
        let mut apps: BTreeMap<&str, AudioApp> = BTreeMap::new();
        let mut levels: BTreeMap<ChannelId, f32> = BTreeMap::new();
        let mut loudest = 0.0f32;
        for stream in self.streams.values() {
            let rule = self.rule(&stream.identity.key);
            let mut sinks = self.sinks.iter();
            let sink = sinks.find(|s| s.index == stream.info.sink_index);
            let is_treated = sink.is_some_and(is_own);
            // Le niveau d'un canal traité se lit à la sortie de ses effets.
            let peak = if is_treated {
                stream.level() * self.plan.gain(rule.channel)
            } else {
                stream.level()
            };
            if !is_treated {
                loudest = loudest.max(peak);
                if let Some(channel) = rule.channel {
                    let level = levels.entry(channel).or_default();
                    *level = level.max(peak);
                }
            }
            let identity = &stream.identity;
            let app = apps.entry(&identity.key).or_insert_with(|| AudioApp {
                exe: identity.key.clone(),
                name: identity.name.clone(),
                path: identity.path.clone(),
                rule,
                peak: 0.0,
                active: false,
            });
            app.peak = app.peak.max(peak);
            app.active |= !stream.info.corked;
        }
        let mut voice = 0.0f32;
        for (key, slot) in &self.slots {
            let peak = slot.lane.peak();
            match key {
                LaneKey::Channel(channel) => {
                    loudest = loudest.max(peak);
                    if *channel != ChannelId::MASTER {
                        let level = levels.entry(*channel).or_default();
                        *level = level.max(peak);
                    }
                }
                LaneKey::Own | LaneKey::Cable | LaneKey::Monitor => voice = voice.max(peak),
            }
        }
        if self.mic_peak.1.is_some_and(|at| at.elapsed() < STALE) {
            voice = voice.max(self.mic_peak.0);
        }

        let output = self.output.as_deref().and_then(|name| self.sink(name));
        let master = output.map_or_else(Endpoint::default, |sink| Endpoint {
            device: Some(device(&sink.name, sink.description.as_ref())),
            volume: position(&sink.cvolume).min(1.0),
            muted: sink.muted,
            peak: loudest,
        });
        let source = self.default_source();
        let mic = source.map_or_else(Endpoint::default, |source| Endpoint {
            device: Some(device(&source.name, source.description.as_ref())),
            volume: position(&source.cvolume).min(1.0),
            muted: source.muted,
            peak: voice,
        });
        let gain = if master.muted {
            0.0
        } else {
            master.volume.powi(3)
        };
        levels.insert(ChannelId::MASTER, loudest * gain);
        levels.insert(ChannelId::MIC, if mic.muted { 0.0 } else { voice });

        let mut apps: Vec<_> = apps.into_values().collect();
        apps.sort_by_key(|a| a.name.to_lowercase());
        let error = self.action_error.as_ref();
        let error = error.filter(|(at, _)| at.elapsed() < ERROR_DISPLAY);
        *shared.snapshot.lock() = Snapshot {
            master,
            mic,
            mic_in_use: self.mic_in_use || self.mic_wanted,
            outputs: self.outputs(),
            inputs: self.inputs(),
            apps,
            levels,
            real: self.plan.real.clone(),
            game_by_default: self
                .channels
                .contains_key(&ChannelId::GAME)
                .then(|| self.usual_channel() == Some(ChannelId::GAME)),
            error: error.map(|(_, message)| message.clone()),
        };
    }
}

fn is_microphone(source: &SourceInfo) -> bool {
    let class = property(&source.props, c"device.class");
    let echo = source.monitor_of_sink_index.is_some() || class.as_deref() == Some("monitor");
    !echo && !source.name.to_bytes().starts_with(OWN.as_bytes())
}

fn device(name: &CString, description: Option<&CString>) -> Device {
    Device {
        id: lossy(name),
        name: lossy(description.unwrap_or(name)),
    }
}

/// Nom de canal sans rien qui ait un sens dans les arguments d'un module.
fn plain(name: &str) -> String {
    let kept = |c: char| !c.is_control() && !matches!(c, '\'' | '"' | '\\' | '=');
    name.chars().filter(|c| kept(*c)).collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Read;
    use std::process::{Child, Stdio};
    use std::sync::Arc;

    use parking_lot::Mutex;

    use super::*;
    use crate::audio::Mixer;
    use crate::config::{Channel, Config};
    use crate::effects::{Band, Effects};

    pub(crate) struct Running(Child);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn program(name: &str) -> std::process::Command {
        let mut command = std::process::Command::new(name);
        command.stdin(Stdio::null());
        command
    }

    /// Une note de 440 Hz jouée par un autre programme, qui se présente sous le nom `binary`.
    fn note(level: f32, binary: &str, output: Option<&str>) -> Running {
        note_at(440.0, level, binary, output)
    }

    pub(crate) fn note_at(
        frequency: f64,
        level: f32,
        binary: &str,
        output: Option<&str>,
    ) -> Running {
        let count = 48_000u32 * 90;
        let mut wave = Vec::new();
        for index in 0..count {
            let angle = std::f64::consts::TAU * frequency * f64::from(index) / 48_000.0;
            let sample = (angle.sin() as f32 * level).to_ne_bytes();
            wave.extend_from_slice(&sample);
            wave.extend_from_slice(&sample);
        }
        let own = std::process::id();
        let path = std::env::temp_dir().join(format!("memento-{own}-{binary}.f32"));
        std::fs::write(&path, wave).expect("note");
        // Le fichier disparaît avec le programme qui le lit.
        let sound = std::fs::File::open(&path).expect("note");
        std::fs::remove_file(&path).expect("note");
        let mut player = program("pacat");
        player
            .args(["--playback", "--raw", "--rate=48000", "--channels=2"])
            .args(["--format=float32ne", "--latency-msec=50"])
            .args(output.map(|name| format!("--device={name}")))
            .stdin(sound)
            .env("PULSE_PROP", format!("application.process.binary={binary}"));
        Running(player.spawn().expect("pacat"))
    }

    /// Ce qu'entendrait l'utilisateur sur une sortie, ou une application sur un micro : la crête
    /// de chaque bloc de 10 ms, avec l'heure de son arrivée.
    struct Listener {
        _recorder: Running,
        blocks: Arc<Mutex<Vec<(Instant, f32)>>>,
    }

    impl Listener {
        fn on(source: &str) -> Self {
            let mut recorder = program("pacat")
                .args(["--record", "--raw", "--rate=48000", "--channels=2"])
                .args(["--format=float32ne", "--latency-msec=20"])
                .arg(format!("--device={source}"))
                // PipeWire ne doit pas l'emmener vers une autre sortie.
                .args([
                    "--property=node.dont-reconnect=true",
                    "--property=node.dont-move=true",
                ])
                .stdout(Stdio::piped())
                .spawn()
                .expect("pacat");
            let mut sound = recorder.stdout.take().expect("sortie de pacat");
            let blocks = Arc::new(Mutex::new(Vec::new()));
            let kept = Arc::clone(&blocks);
            std::thread::spawn(move || {
                let mut block = [0; 480 * 8];
                while sound.read_exact(&mut block).is_ok() {
                    let samples = block.as_chunks::<4>().0.iter();
                    let peak = samples.map(|b| f32::from_ne_bytes(*b).abs());
                    let peak = peak.fold(0.0, f32::max);
                    kept.lock().push((Instant::now(), peak));
                }
            });
            Self {
                _recorder: Running(recorder),
                blocks,
            }
        }

        fn since(&self, start: Instant) -> Vec<(Instant, f32)> {
            let blocks = self.blocks.lock();
            blocks.iter().filter(|b| b.0 >= start).copied().collect()
        }

        /// Crête des 300 dernières millisecondes.
        fn level(&self) -> f32 {
            let start = Instant::now() - Duration::from_millis(300);
            self.since(start).iter().map(|b| b.1).fold(0.0, f32::max)
        }
    }

    fn wait(seconds: f32) {
        std::thread::sleep(Duration::from_secs_f32(seconds));
    }

    fn near(level: f32, expected: f32) -> bool {
        (level - expected).abs() < 0.01
    }

    fn config_with(trim: f32) -> Config {
        let mut config = Config::default();
        let rule = AppRule {
            channel: Some(ChannelId::MEDIA),
            trim,
            routed: None,
        };
        config.apps.insert("memento-essai".to_owned(), rule);
        config
    }

    fn change(mixer: &Mixer, config: &mut Config, change: impl FnOnce(&mut Channel)) {
        change(config.channel_mut(ChannelId::MEDIA).expect("canal"));
        mixer.apply(MixPlan::from_config(config));
        wait(1.5);
    }

    /// Demande un serveur de son avec les sorties virtuelles « casque », par défaut, « ecran » et
    /// « salle », et un micro « vrai_micro » qui écoute « salle ».
    #[test]
    #[ignore = "change la sortie par défaut ; demande un serveur de son préparé pour l'essai"]
    fn the_mixer_controls_what_is_heard() {
        let headset = Listener::on("casque.monitor");
        let screen = Listener::on("ecran.monitor");
        let _playing = note(0.2, "memento-essai", None);
        // Une sortie virtuelle de PulseAudio met deux secondes à s'éveiller.
        wait(3.0);
        let raw = headset.level();
        println!("sans Memento : {raw}");
        assert!(near(raw, 0.2), "la note doit s'entendre");

        let mut config = config_with(1.0);
        let mixer = Mixer::spawn(MixPlan::from_config(&config)).expect("mixeur");
        wait(1.5);
        let snapshot = mixer.snapshot();
        println!("mixeur : {snapshot:?}");
        assert_eq!(snapshot.error, None);
        let device = snapshot.master.device.as_ref();
        assert_eq!(device.map(|d| &*d.id), Some("casque"));
        assert_eq!(snapshot.outputs.len(), 3, "les trois sorties, sans plus");
        assert_eq!(snapshot.inputs.len(), 1, "le micro seul");
        let app = snapshot.apps.iter().find(|a| a.exe == "memento-essai");
        assert!(app.is_some_and(|a| a.active), "l'application est listée");
        let shown = snapshot.levels[&ChannelId::MEDIA];
        println!("niveau montré : {shown}, entendu : {}", headset.level());
        assert!(near(shown, 0.2), "niveau affiché");
        assert!(near(headset.level(), 0.2), "rien ne change sans réglage");

        let mut heard = |what: &str, expected: f32, set: &dyn Fn(&mut Channel)| {
            change(&mixer, &mut config, set);
            let (level, snapshot) = (headset.level(), mixer.snapshot());
            let shown = snapshot.levels[&ChannelId::MEDIA];
            println!("{what} : {level}, montré : {shown}, attendu : {expected}");
            assert_eq!(snapshot.error, None);
            assert!(near(level, expected), "{what}");
            assert!(near(shown, expected), "niveau affiché, {what}");
        };
        heard("volume à 25 %", 0.05, &|c| c.volume = 0.25);
        heard("canal muet", 0.0, &|c| c.muted = true);
        heard("boost de 6 dB", 0.4, &|c| {
            (c.muted, c.volume) = (false, 1.0);
            c.effects.boost = true;
            c.effects.boost_gain = 6.0;
        });
        heard("boost et volume à 50 %", 0.2, &|c| c.volume = 0.5);
        heard("effet éteint", 0.2, &|c| {
            c.volume = 1.0;
            c.effects.boost = false;
        });
        // 12 dB de moins, juste sur la note.
        let mut effects = Effects {
            equalizer: true,
            ..Effects::default()
        };
        effects.bands[1] = Band {
            frequency: 440.0,
            gain: -12.0,
            q: 1.0,
        };
        let curve = crate::audio::dsp::curve(&effects, &[440.0])[0];
        let expected = 0.2 * crate::audio::dsp::from_db(curve);
        heard("égaliseur", expected, &|c| c.effects = effects.clone());

        // Le son traité doit couler sans trou, et sans trop de retard.
        let entry = Listener::on(&format!("{}.monitor", name_of(ChannelId::MEDIA)));
        let start = Instant::now();
        wait(8.0);
        let blocks = headset.since(start);
        let holes = blocks.iter().filter(|b| b.1 < expected * 0.9).count();
        println!("trous : {holes} blocs sur {}", blocks.len());
        let step = Instant::now();
        config.apps.get_mut("memento-essai").expect("règle").trim = 0.25;
        mixer.apply(MixPlan::from_config(&config));
        wait(1.5);
        let quieter = |listener: &Listener, before: f32| {
            let blocks = listener.since(step);
            let first = blocks.iter().find(|b| b.1 < before * 0.5);
            first.expect("le volume doit baisser").0
        };
        let delay = quieter(&headset, expected).saturating_duration_since(quieter(&entry, 0.2));
        println!("retard des effets : {delay:?}");
        assert!(holes <= 3, "son traité haché");
        assert!(delay < Duration::from_millis(150), "effets en retard");
        drop(entry);
        config.apps.get_mut("memento-essai").expect("règle").trim = 1.0;
        mixer.apply(MixPlan::from_config(&config));

        // La sortie par défaut change : les canaux qui la suivent changent avec elle.
        mixer.set_default_output("ecran".to_owned());
        wait(1.5);
        let (left, joined) = (headset.level(), screen.level());
        println!("avec effets, casque : {left}, écran : {joined}");
        assert!(left < 0.001 && near(joined, expected), "effets déplacés");
        change(&mixer, &mut config, |c| c.effects.equalizer = false);
        let (left, joined) = (headset.level(), screen.level());
        println!("sans effet, casque : {left}, écran : {joined}");
        assert!(left < 0.001 && near(joined, 0.2), "sortie par défaut");
        let chosen = Some("casque".to_owned());
        change(&mixer, &mut config, |c| c.device = chosen);
        let (joined, left) = (headset.level(), screen.level());
        println!("sortie choisie, casque : {joined}, écran : {left}");
        assert!(left < 0.001 && near(joined, 0.2), "sortie du canal");
        change(&mixer, &mut config, |c| c.device = None);
        assert!(near(screen.level(), 0.2), "retour à la sortie par défaut");
        let chosen = Some("ecran".to_owned());
        change(&mixer, &mut config, |c| c.device = chosen);
        mixer.set_default_output("casque".to_owned());
        wait(1.5);
        let (left, kept) = (headset.level(), screen.level());
        println!("sortie choisie gardée, casque : {left}, écran : {kept}");
        assert!(left < 0.001 && near(kept, 0.2), "sortie du canal gardée");
        change(&mixer, &mut config, |c| c.device = None);
        wait(1.5);
        let back = headset.level();
        println!("retour au casque : {back}");
        assert!(near(back, 0.2), "l'application suit la sortie par défaut");

        mixer.set_master_volume(0.5);
        wait(1.0);
        let master = mixer.snapshot().master;
        println!("Master à 50 % : {master:?}, entendu : {}", headset.level());
        assert!(near(master.volume, 0.5), "volume de Master");
        change(&mixer, &mut config, |c| c.volume = 0.5);
        mixer.set_master_volume(1.0);
        wait(1.0);
        let level = headset.level();
        println!("canal réglé pendant que Master était à 50 % : {level}");
        assert!(near(level, 0.1), "Master et canal se multiplient");
        change(&mixer, &mut config, |c| c.volume = 1.0);

        drop(mixer);
        wait(0.5);
        let after = headset.level();
        println!("Memento fermé : {after}");
        assert!(near(after, 0.2), "Memento fermé, l'application s'entend");

        let mut other = program(
            &std::env::current_exe()
                .expect("programme")
                .to_string_lossy(),
        );
        let name = "audio::linux::tests::a_mixer_that_will_be_killed";
        let other = other.args(["--ignored", "--exact", name]).spawn();
        let mut other = Running(other.expect("second Memento"));
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(8) && !near(headset.level(), 0.1) {
            wait(0.2);
        }
        println!("second Memento prêt en {:?}", began.elapsed());
        wait(1.0);
        let held = headset.level();
        other.0.kill().expect("arrêt brutal");
        wait(1.5);
        let released = headset.level();
        println!("second Memento : {held}, puis arrêté brutalement : {released}");
        assert!(near(held, 0.1), "effets et volume du second Memento");
        assert!(
            near(released, 0.05),
            "arrêt brutal : reste le volume choisi"
        );
        let mut server = Connection::open().expect("serveur");
        let sinks: SinkInfoList = server
            .ask(protocol::Command::GetSinkInfoList)
            .expect("sorties");
        assert!(sinks.iter().all(|s| !is_own(s)), "rien ne reste");
    }

    /// Lancé, puis tué, par le test ci-dessus.
    #[test]
    #[ignore = "ne sert qu'à l'essai du mixeur"]
    fn a_mixer_that_will_be_killed() {
        let mut config = config_with(0.25);
        let channel = config.channel_mut(ChannelId::MEDIA).expect("canal");
        channel.effects.boost = true;
        channel.effects.boost_gain = 6.0;
        let _mixer = Mixer::spawn(MixPlan::from_config(&config)).expect("mixeur");
        wait(20.0);
    }

    #[test]
    #[ignore = "demande un serveur de son préparé pour l'essai"]
    fn other_applications_hear_the_treated_microphone() {
        // Ce qui sort dans « salle » entre dans le micro.
        let _voice = note(0.2, "memento-voix", Some("salle"));
        let mut config = Config::default();
        config.microphone.cable = Some(OWN_MICROPHONE.to_owned());
        let channel = config.channel_mut(ChannelId::MIC).expect("micro");
        channel.effects.boost = true;
        channel.effects.boost_gain = 6.0;
        let mixer = Mixer::spawn(MixPlan::from_config(&config)).expect("mixeur");
        wait(1.5);
        let snapshot = mixer.snapshot();
        assert_eq!(snapshot.error, None);
        assert!(!snapshot.mic_in_use, "personne n'écoute encore");
        let caller = Listener::on(&format!("{OWN_MICROPHONE}.source"));
        wait(3.5);
        let (heard, snapshot) = (caller.level(), mixer.snapshot());
        println!("micro virtuel : {heard}, {snapshot:?}");
        assert_eq!(snapshot.error, None);
        assert!(snapshot.mic_in_use, "le micro sert");
        assert!(near(heard, 0.4), "la voix est amplifiée");
        assert!(near(snapshot.levels[&ChannelId::MIC], 0.4), "niveau montré");
    }

    /// Donne à l'application une autre sortie, comme le ferait le mélangeur du bureau.
    fn send_to(binary: &str, output: &str) {
        let mut server = Connection::open().expect("serveur");
        let inputs: SinkInputInfoList = server
            .ask(protocol::Command::GetSinkInputInfoList)
            .expect("sons");
        let own = |i: &&SinkInputInfo| {
            property(&i.props, c"application.process.binary").as_deref() == Some(binary)
        };
        let index = inputs.iter().find(own).expect("application").index;
        let order = protocol::Command::MoveSinkInput(MoveStreamParams {
            index: Some(index),
            device_index: None,
            device_name: Some(CString::new(output).expect("nom")),
        });
        server.tell(order).expect("déplacement");
    }

    #[test]
    #[ignore = "demande un serveur de son préparé pour l'essai"]
    fn applications_choose_a_channel_from_the_system() {
        let headset = Listener::on("casque.monitor");
        let mut config = config_with(1.0);
        let mixer = Mixer::spawn(MixPlan::from_config(&config)).expect("mixeur");
        wait(2.0);
        let mut server = Connection::open().expect("serveur");
        let mut shown = || {
            let sinks: SinkInfoList = server
                .ask(protocol::Command::GetSinkInfoList)
                .expect("sorties");
            let own = sinks.iter().filter(|s| is_own(s));
            let names = own.map(|s| {
                (
                    lossy(&s.name),
                    s.description.as_ref().map_or_else(String::new, lossy),
                )
            });
            names.collect::<BTreeMap<_, _>>()
        };
        let sinks = shown();
        println!("{sinks:?}");
        for (id, name) in [(1, "Game"), (2, "Chat"), (3, "Media"), (4, "Aux")] {
            assert_eq!(sinks[&format!("memento.{id}")], format!("Memento {name}"));
        }

        let _player = note(0.2, "memento-essai", None);
        wait(1.5);
        assert!(near(headset.level(), 0.2), "sans rien changer");
        send_to("memento-essai", "memento.2");
        wait(1.5);
        assert!(near(headset.level(), 0.2), "le canal choisi s'entend");
        let moves = mixer.take_moves();
        println!("rangement : {moves:?}");
        assert_eq!(moves["memento-essai"], ChannelId::CHAT);
        let rule = config.apps.get_mut("memento-essai").expect("règle");
        rule.channel = Some(ChannelId::CHAT);
        config.channel_mut(ChannelId::CHAT).expect("canal").volume = 0.5;
        mixer.apply(MixPlan::from_config(&config));
        wait(1.5);
        let snapshot = mixer.snapshot();
        println!("{} {snapshot:?}", headset.level());
        assert_eq!(snapshot.error, None);
        assert!(near(headset.level(), 0.1), "volume du canal choisi");
        assert!(near(snapshot.levels[&ChannelId::CHAT], 0.1), "niveau");

        // Rangée ailleurs depuis Memento, elle quitte cette sortie.
        let rule = config.apps.get_mut("memento-essai").expect("règle");
        rule.channel = Some(ChannelId::GAME);
        mixer.apply(MixPlan::from_config(&config));
        wait(1.5);
        assert!(near(headset.level(), 0.2), "rangée depuis Memento");
        assert!(mixer.take_moves().is_empty(), "rien ne la ramène");

        // La sortie d'un canal devient celle du système : le son garde sa vraie sortie.
        let own = CString::new("memento.4").expect("nom");
        let mut server = Connection::open().expect("serveur");
        server
            .tell(protocol::Command::SetDefaultSink(own.clone()))
            .expect("sortie par défaut");
        wait(2.0);
        let snapshot = mixer.snapshot();
        println!("{} {:?}", headset.level(), snapshot.master);
        assert!(near(headset.level(), 0.2), "canal par défaut");
        assert!(mixer.take_moves().is_empty(), "un canal déjà choisi reste");
        let device = snapshot.master.device.map(|d| d.id);
        assert_eq!(device.as_deref(), Some("casque"));

        // Changer de sortie dans Memento déplace le son, sans toucher à celle du système.
        let screen = Listener::on("ecran.monitor");
        let mut switch = |output: &str| {
            mixer.set_default_output(output.to_owned());
            wait(2.0);
            let info: ServerInfo = server
                .ask(protocol::Command::GetServerInfo)
                .expect("serveur");
            assert_eq!(info.default_sink_name.as_ref(), Some(&own));
            let snapshot = mixer.snapshot();
            assert_eq!(snapshot.error, None);
            assert_eq!(snapshot.real.output.as_deref(), Some(output));
            let device = snapshot.master.device.map(|d| d.id);
            assert_eq!(device.as_deref(), Some(output));
            println!("{output} : {} {}", headset.level(), screen.level());
            (headset.level(), screen.level())
        };
        let (left, joined) = switch("ecran");
        assert!(left < 0.001 && near(joined, 0.2), "son déplacé");
        config.apps.get_mut("memento-essai").expect("règle").channel = Some(ChannelId::AUX);
        mixer.apply(MixPlan::from_config(&config));
        send_to("memento-essai", "memento.4");
        wait(2.0);
        assert!(near(screen.level(), 0.2), "dans le canal par défaut");
        let (joined, left) = switch("casque");
        assert!(left < 0.001 && near(joined, 0.2), "son du canal déplacé");

        // Proposé par Memento, « Memento Game » devient la sortie du système, et le redevient à
        // l'ouverture suivante.
        assert_eq!(mixer.snapshot().game_by_default, Some(false));
        mixer.put_game_by_default();
        let mut check = |mixer: &Mixer| {
            wait(2.0);
            let info: ServerInfo = server
                .ask(protocol::Command::GetServerInfo)
                .expect("serveur");
            let snapshot = mixer.snapshot();
            println!("{} {:?} {snapshot:?}", headset.level(), info);
            let default = info.default_sink_name.as_ref().map(lossy);
            assert_eq!(default.as_deref(), Some("memento.1"));
            assert_eq!(snapshot.error, None);
            assert_eq!(snapshot.game_by_default, Some(true));
            assert_eq!(snapshot.real.output.as_deref(), Some("casque"));
            assert!(near(headset.level(), 0.2), "le son garde sa vraie sortie");
            snapshot.real
        };
        config.real_devices = check(&mixer);
        drop(mixer);
        wait(1.0);
        assert!(shown().is_empty(), "rien ne reste");
        let mixer = Mixer::spawn(MixPlan::from_config(&config)).expect("mixeur");
        wait(2.0);
        check(&mixer);
    }
}
