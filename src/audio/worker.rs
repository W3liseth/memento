//! Thread du mixeur : relève les sessions, applique le plan et mesure les niveaux.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::S_OK;
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{
    AudioSessionStateActive, AudioSessionStateExpired, DEVICE_STATE_ACTIVE, EDataFlow, ERole,
    IAudioSessionControl2, IAudioSessionManager2, IChannelAudioVolume, IMMDevice,
    IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, eCapture, eCommunications,
    eConsole, eMultimedia, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, STGM_READ};
use windows::core::{HSTRING, Interface};

use super::cable::{channel_of, identifier};
use super::guard::{self, Guard};
use super::lane::{Lane, Route, Settings, Source, Target};
use super::outputs::{Forgetting, behind, followers, next_output};
use super::own::OwnDevices;
use super::policy::{AppRouter, set_default_role};
use super::processes::Family;
use super::{
    AudioApp, Command, Device, Endpoint, MixPlan, Moves, Roster, RosterState, Shared, Snapshot,
    Voice, classify, is_virtual,
};
use crate::config::{AppRule, ChannelId};
use crate::overlay::{self, Kind, Notice};
use crate::system::{self, ComGuard};

const TICK: Duration = Duration::from_millis(33);
const RESCAN: Duration = Duration::from_millis(1000);
const ERROR_DISPLAY: Duration = Duration::from_secs(8);
const SYSTEM_SOUNDS: &str = "sons-systeme";

pub(super) fn run(plan: MixPlan, commands: &Receiver<Command>, shared: &Shared) {
    let _com = match ComGuard::new(COINIT_MULTITHREADED) {
        Ok(guard) => guard,
        Err(e) => {
            shared.snapshot.lock().error = Some(format!("{e:#}"));
            return;
        }
    };
    let mut worker = match Worker::new(plan, shared) {
        Ok(worker) => worker,
        Err(e) => {
            shared.snapshot.lock().error = Some(format!("{e:#}"));
            return;
        }
    };

    let mut next_scan = Instant::now();
    loop {
        match commands.recv_timeout(TICK) {
            Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => return,
            Ok(command) => {
                // Un glissement de fader envoie des rafales : on les absorbe d'un bloc.
                let mut quit = false;
                for command in std::iter::once(command).chain(commands.try_iter()) {
                    quit |= matches!(command, Command::Quit);
                    worker.handle(command);
                }
                if quit {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if Instant::now() >= next_scan {
            if let Err(e) = worker.rescan() {
                worker.error = Some(format!("{e:#}"));
            }
            next_scan = Instant::now() + RESCAN;
        }
        worker.direct_lanes();
        worker.apply_plan();
        worker.publish(shared);
    }
}

struct Session {
    pid: u32,
    exe: String,
    /// Canal dans le périphérique duquel elle joue. Son son passe alors par un flux, et reste
    /// atténué dans ce périphérique : voir `own`.
    home: Option<ChannelId>,
    /// Elle jouait au dernier relevé.
    was_active: bool,
    control: IAudioSessionControl2,
    volume: ISimpleAudioVolume,
    channels: IChannelAudioVolume,
    meter: IAudioMeterInformation,
    /// Son repris par Memento. Vrai par prudence à la découverte : un arrêt brutal a pu laisser
    /// l'application atténuée.
    attenuated: bool,
    /// Dernières valeurs écrites. On ne réécrit que si la cible change, pour ne pas lutter
    /// contre un réglage fait ailleurs.
    applied_gain: Option<f32>,
    applied_mute: Option<bool>,
}

struct AppIdentity {
    name: String,
    path: Option<PathBuf>,
}

struct DefaultDevice {
    device: Device,
    volume: IAudioEndpointVolume,
    meter: IAudioMeterInformation,
}

/// Flux ouverts : un par application traitée, un par périphérique de canal dont on se sert, et
/// trois possibles pour le micro.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum LaneKey {
    App(u32),
    Line(ChannelId),
    /// Vers le micro de Memento.
    Own,
    Cable,
    Monitor,
}

/// Attente avant de rouvrir un flux en panne.
const LANE_RETRY: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Lanes {
    running: BTreeMap<LaneKey, Lane>,
    failed: HashMap<LaneKey, Instant>,
    /// Applications connues au dernier choix des processus à traiter.
    voices: Vec<Voice>,
    chosen: BTreeMap<u32, ChannelId>,
    /// Processus dont le son passe par un flux, et lequel.
    covered: HashMap<u32, u32>,
    guard: Option<Guard>,
}

impl Lanes {
    /// Flux qui rejoue déjà le son de ce processus.
    fn of(&self, pid: u32) -> Option<&Lane> {
        let root = self.covered.get(&pid)?;
        self.running
            .get(&LaneKey::App(*root))
            .filter(|lane| lane.is_ready())
    }
}

struct Worker {
    roster: Roster,
    moves: Moves,
    own: OwnDevices,
    /// Canal dont le périphérique est la sortie par défaut de Windows.
    usual: Option<ChannelId>,
    /// Le micro par défaut de Windows est celui de Memento.
    speaks_through_memento: bool,
    forgetting_output: Forgetting,
    forgetting_input: Forgetting,
    lanes: Lanes,
    enumerator: IMMDeviceEnumerator,
    router: Option<AppRouter>,
    plan: MixPlan,
    /// Règles des applications vues mais absentes du plan : classement automatique.
    discovered: BTreeMap<String, AppRule>,
    sessions: HashMap<String, Session>,
    identities: HashMap<String, AppIdentity>,
    exe_by_pid: HashMap<u32, Option<String>>,
    /// Sortie demandée à Windows pour chaque processus pendant cette exécution.
    routed: HashMap<u32, Option<String>>,
    outputs: Vec<Device>,
    inputs: Vec<Device>,
    output: Option<DefaultDevice>,
    input: Option<DefaultDevice>,
    mic_in_use: bool,
    /// Problème du dernier relevé, effacé au suivant.
    error: Option<String>,
    /// Échec d'une action demandée, montré quelques secondes.
    action_error: Option<(Instant, String)>,
}

impl Worker {
    fn new(plan: MixPlan, shared: &Shared) -> Result<Self> {
        // SAFETY: création standard d'un objet COM sur un thread initialisé.
        let enumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .context("service audio de Windows indisponible")?;
        Ok(Self {
            roster: shared.roster.clone(),
            moves: shared.moves.clone(),
            own: OwnDevices::default(),
            usual: None,
            speaks_through_memento: false,
            forgetting_output: Forgetting::default(),
            forgetting_input: Forgetting::default(),
            lanes: Lanes::default(),
            enumerator,
            router: AppRouter::new().ok(),
            plan,
            discovered: BTreeMap::new(),
            sessions: HashMap::new(),
            identities: HashMap::new(),
            exe_by_pid: HashMap::new(),
            routed: HashMap::new(),
            outputs: Vec::new(),
            inputs: Vec::new(),
            output: None,
            input: None,
            mic_in_use: false,
            error: None,
            action_error: None,
        })
    }

    fn handle(&mut self, command: Command) {
        let result = match command {
            Command::Plan(plan) => {
                self.plan.renew(plan);
                self.moves.replay(&mut self.plan);
                Ok(())
            }
            Command::MasterVolume(volume) => self.for_used_outputs(|endpoint| {
                // SAFETY: interface COM vivante, contexte d'événement absent.
                unsafe { endpoint.SetMasterVolumeLevelScalar(volume, std::ptr::null()) }
            }),
            Command::MasterMute(muted) => self.for_used_outputs(|endpoint| {
                // SAFETY: idem.
                unsafe { endpoint.SetMute(muted, std::ptr::null()) }
            }),
            Command::MicVolume(volume) => self.input.as_ref().map_or(Ok(()), |input| {
                // SAFETY: idem.
                unsafe {
                    input
                        .volume
                        .SetMasterVolumeLevelScalar(volume, std::ptr::null())
                }
                .context("volume du micro")
            }),
            Command::MicMute(muted) => self.input.as_ref().map_or(Ok(()), |input| {
                // SAFETY: idem.
                unsafe { input.volume.SetMute(muted, std::ptr::null()) }.context("coupure du micro")
            }),
            Command::DefaultOutput(id) => self.choose(eRender, &id).and_then(|()| self.rescan()),
            Command::DefaultInput(id) => self.choose(eCapture, &id).and_then(|()| self.rescan()),
            Command::NextOutput => self.next_output(),
            Command::GameByDefault => self.put_game_by_default(),
            Command::Quit => Ok(()),
        };
        if let Err(e) = result {
            self.action_error = Some((Instant::now(), format!("{e:#}")));
        }
    }

    /// Change de sortie ou de micro. Un canal que l'utilisateur a pris comme périphérique par
    /// défaut de Windows le reste : seul change le vrai périphérique derrière lui.
    fn choose(&mut self, flow: EDataFlow, id: &str) -> Result<()> {
        if !self.is_channel(flow, eConsole) {
            for role in [eConsole, eMultimedia, eCommunications] {
                if !self.is_channel(flow, role) {
                    set_default_role(id, role)?;
                }
            }
        }
        let real = &mut self.plan.real;
        let choice = match flow == eRender {
            true => &mut real.output,
            false => &mut real.input,
        };
        *choice = Some(id.to_owned());
        Ok(())
    }

    /// Le périphérique par défaut de Windows, pour cet usage, est celui d'un canal.
    fn is_channel(&self, flow: EDataFlow, role: ERole) -> bool {
        // SAFETY: appel COM standard ; l'absence de périphérique est une erreur ordinaire.
        let device = unsafe { self.enumerator.GetDefaultAudioEndpoint(flow, role) };
        device.is_ok_and(|device| channel_of(&device).is_some())
    }

    /// Un autre canal choisi pour les appels, « Memento Chat » par exemple, le reste.
    fn put_game_by_default(&mut self) -> Result<()> {
        let game = self.own.endpoint(&identifier(ChannelId::GAME));
        let game = game
            .context("« Memento Game » n'est pas encore dans Windows")?
            .to_owned();
        if let Some(output) = &self.output {
            self.plan.real.output = Some(output.device.id.clone());
        }
        for role in [eConsole, eMultimedia, eCommunications] {
            if role != eCommunications || !self.is_channel(eRender, role) {
                set_default_role(&game, role)?;
            }
        }
        self.rescan()
    }

    /// Passe Master à la sortie suivante, et le dit par-dessus le jeu.
    fn next_output(&mut self) -> Result<()> {
        // Un casque branché à l'instant doit déjà compter.
        self.rescan()?;
        let current = self.output.as_ref().map(|o| o.device.id.as_str());
        let next = next_output(&self.outputs, current, &self.plan.hidden).cloned();
        let (kind, title, detail) = match next {
            None => (
                Kind::Failed,
                "Aucune autre sortie".to_owned(),
                "Brancher ou réafficher un périphérique".to_owned(),
            ),
            Some(device) => match self.choose(eRender, &device.id) {
                Ok(()) => {
                    let channels = followers(&self.plan.channels, &self.outputs);
                    (Kind::Done, device.name, format!("Sortie de {channels}"))
                }
                Err(e) => (
                    Kind::Failed,
                    "Sortie inchangée".to_owned(),
                    format!("{e:#}"),
                ),
            },
        };
        if self.plan.overlay {
            overlay::show(Notice {
                kind,
                title: title.clone(),
                detail: detail.clone(),
                // Un échec s'affiche déjà dans l'application.
                over_memento: kind == Kind::Done,
            });
        }
        self.rescan()?;
        anyhow::ensure!(kind == Kind::Done, "{title}. {detail}");
        Ok(())
    }

    /// Master agit sur la sortie par défaut et sur celles que des canaux utilisent.
    fn for_used_outputs(
        &self,
        apply: impl Fn(&IAudioEndpointVolume) -> windows::core::Result<()>,
    ) -> Result<()> {
        let default_id = self.output.as_ref().map(|o| o.device.id.as_str());
        if let Some(output) = &self.output {
            apply(&output.volume).context("volume principal")?;
        }
        for id in self
            .plan
            .channels
            .iter()
            .filter_map(|c| c.device.as_deref())
        {
            if Some(id) == default_id || !self.outputs.iter().any(|o| o.id == id) {
                continue;
            }
            // SAFETY: identifiant issu de l'énumération des périphériques actifs.
            let endpoint: IAudioEndpointVolume = unsafe {
                self.enumerator
                    .GetDevice(&HSTRING::from(id))?
                    .Activate(CLSCTX_ALL, None)?
            };
            apply(&endpoint).context("volume d'une sortie de canal")?;
        }
        Ok(())
    }

    fn rescan(&mut self) -> Result<()> {
        self.error = None;
        if let Err(e) = self.own.tend(&self.plan) {
            self.action_error = Some((Instant::now(), format!("{e:#}")));
        }
        let outputs = self.devices(eRender)?;
        let (outputs, own) = self.own.sort(eRender, outputs);
        let inputs = self.devices(eCapture)?;
        let (inputs, _) = self.own.sort(eCapture, inputs);

        let mut alive = HashMap::with_capacity(self.sessions.len());
        let real = outputs.iter().map(|(_, device)| (None, device));
        let own = own.iter().map(|(channel, device)| (Some(*channel), device));
        for (home, device) in real.chain(own) {
            // Un périphérique débranché entre-temps ne doit pas masquer les autres.
            if let Err(e) = self.collect_sessions(home, device, &mut alive) {
                self.error = Some(format!("{e:#}"));
            }
        }
        // Windows retiendrait l'atténuation d'une application fermée pour son prochain lancement.
        for gone in std::mem::replace(&mut self.sessions, alive).into_values() {
            if gone.attenuated && gone.home.is_none() {
                self.hand_back(&gone);
            }
        }
        let live: HashSet<u32> = self.sessions.values().map(|s| s.pid).collect();
        self.exe_by_pid.retain(|pid, _| live.contains(pid));
        self.routed.retain(|pid, _| live.contains(pid));

        let previous = self.output.take();
        let chosen = self.plan.real.output.as_deref();
        (self.output, self.usual) = self.default_device(eRender, previous, &outputs, chosen);
        self.outputs = outputs.into_iter().map(|(d, _)| d).collect();
        let previous = self.input.take();
        let chosen = self.plan.real.input.as_deref();
        let (input, own) = self.default_device(eCapture, previous, &inputs, chosen);
        (self.input, self.speaks_through_memento) = (input, own.is_some());
        let (now, real) = (Instant::now(), &mut self.plan.real);
        let is_settled = self.own.is_present() && !self.own.is_arranging();
        let is_back = is_settled && self.output.is_some() && self.usual.is_none();
        self.forgetting_output.tend(&mut real.output, is_back, now);
        let is_back = is_settled && self.input.is_some() && !self.speaks_through_memento;
        self.forgetting_input.tend(&mut real.input, is_back, now);
        self.find_placed();
        let default_input = self.input.as_ref().map(|i| i.device.id.clone());
        self.mic_in_use = inputs
            .iter()
            .filter(|(d, _)| Some(&d.id) == default_input.as_ref())
            .any(|(_, device)| has_active_session(device).unwrap_or(false));
        self.inputs = inputs.into_iter().map(|(d, _)| d).collect();
        Ok(())
    }

    /// Une application qui se met à jouer dans le périphérique d'un canal, par ses réglages ou
    /// par ceux de Windows, est rangée dans ce canal.
    fn find_placed(&mut self) {
        // Windows peut avoir pris un périphérique tout neuf comme sortie : `own` y remédie.
        if self.own.is_arranging() {
            return;
        }
        for session in self.sessions.values_mut() {
            // SAFETY: interface COM vivante.
            let active = unsafe { session.control.GetState() } == Ok(AudioSessionStateActive);
            let starts = !std::mem::replace(&mut session.was_active, active) && active;
            let known = self.plan.apps.get_mut(&session.exe);
            let Some(rule) = known.or(self.discovered.get_mut(&session.exe)) else {
                continue;
            };
            if !starts || session.pid == 0 {
                continue;
            }
            let Some(home) = session.home else {
                // Elle a quitté d'elle-même le périphérique où on la croyait. Windows, lui, l'y
                // ramènera s'il en a gardé la consigne.
                let left = rule.channel.map(identifier);
                if left.is_some()
                    && rule.routed == left
                    && let Some(endpoint) = left.and_then(|name| self.own.endpoint(&name))
                    && let Some(router) = &self.router
                    && router
                        .current(session.pid)
                        .is_ok_and(|now| !now.contains(endpoint))
                {
                    rule.routed = None;
                    self.routed.remove(&session.pid);
                }
                continue;
            };
            let name = Some(identifier(home));
            let is_elsewhere = rule.channel.is_some_and(|channel| channel != home);
            // Windows l'y remet de lui-même, en souvenir de la dernière fois.
            let is_memory = is_elsewhere && rule.routed == name;
            // Elle ne fait que suivre la sortie par défaut, et son canal est déjà choisi.
            let follows = is_elsewhere && self.usual == Some(home);
            if is_memory || follows {
                continue;
            }
            if rule.channel != Some(home) {
                rule.channel = Some(home);
                self.moves.add(&session.exe, home);
            }
            if self.usual != Some(home) {
                rule.routed.clone_from(&name);
                self.routed.insert(session.pid, name);
            }
        }
    }

    fn devices(&self, flow: EDataFlow) -> Result<Vec<(Device, IMMDevice)>> {
        // SAFETY: énumération COM standard, indices bornés par GetCount.
        unsafe {
            let collection = self
                .enumerator
                .EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
            let count = collection.GetCount()?;
            let mut devices = Vec::with_capacity(count as usize);
            for index in 0..count {
                let item = collection.Item(index)?;
                if let Ok(device) = describe(&item) {
                    devices.push((device, item));
                }
            }
            Ok(devices)
        }
    }

    /// Réutilise les interfaces ouvertes tant que le périphérique par défaut ne change pas.
    /// Quand c'est un de ceux de Memento, rend aussi son canal, et le vrai à utiliser derrière.
    fn default_device(
        &self,
        flow: EDataFlow,
        previous: Option<DefaultDevice>,
        real: &[(Device, IMMDevice)],
        chosen: Option<&str>,
    ) -> (Option<DefaultDevice>, Option<ChannelId>) {
        // SAFETY: appel COM standard ; l'absence de périphérique est une erreur ordinaire.
        let item = unsafe { self.enumerator.GetDefaultAudioEndpoint(flow, eConsole) };
        let Ok(item) = item else {
            return (None, None);
        };
        let Some(channel) = channel_of(&item) else {
            return (Self::open_default(&item, previous), None);
        };
        let last = previous.as_ref().map(|p| p.device.id.as_str());
        let device = behind(real, |(device, _)| &device.id, chosen, last);
        let device = device.and_then(|(_, item)| Self::open_default(item, previous));
        (device, Some(channel))
    }

    fn open_default(item: &IMMDevice, previous: Option<DefaultDevice>) -> Option<DefaultDevice> {
        // SAFETY: appels COM standard sur un périphérique vivant.
        unsafe {
            let device = describe(item).ok()?;
            if let Some(previous) = previous
                && previous.device == device
            {
                return Some(previous);
            }
            Some(DefaultDevice {
                volume: item.Activate(CLSCTX_ALL, None).ok()?,
                meter: item.Activate(CLSCTX_ALL, None).ok()?,
                device,
            })
        }
    }

    fn collect_sessions(
        &mut self,
        home: Option<ChannelId>,
        device: &IMMDevice,
        alive: &mut HashMap<String, Session>,
    ) -> Result<()> {
        // SAFETY: énumération COM standard, indices bornés par GetCount.
        unsafe {
            let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
            let list = manager.GetSessionEnumerator()?;
            for index in 0..list.GetCount()? {
                let Ok(control) = list.GetSession(index) else {
                    continue;
                };
                let control: IAudioSessionControl2 = control.cast()?;
                if control.GetState()? == AudioSessionStateExpired {
                    continue;
                }
                let key = system::take_com_string(control.GetSessionInstanceIdentifier()?);
                if let Some(known) = self.sessions.remove(&key) {
                    alive.insert(key, known);
                    continue;
                }
                let pid = control.GetProcessId().unwrap_or(0);
                if pid == std::process::id() {
                    continue;
                }
                let exe = if control.IsSystemSoundsSession() == S_OK {
                    Some(self.identify_system_sounds())
                } else {
                    self.identify(pid)
                };
                // audiodg est le moteur audio de Windows, pas une application.
                let Some(exe) = exe.filter(|e| e != "audiodg.exe") else {
                    continue;
                };
                let session = Session {
                    pid,
                    exe,
                    home,
                    was_active: false,
                    volume: control.cast()?,
                    channels: control.cast()?,
                    meter: control.cast()?,
                    control,
                    // `own` l'a déjà fait, sauf si l'application est arrivée avant.
                    attenuated: home.is_none(),
                    applied_gain: None,
                    applied_mute: None,
                };
                alive.insert(key, self.adopt(session));
            }
        }
        Ok(())
    }

    fn identify_system_sounds(&mut self) -> String {
        self.identities
            .entry(SYSTEM_SOUNDS.to_owned())
            .or_insert_with(|| AppIdentity {
                name: "Sons système".to_owned(),
                path: None,
            });
        SYSTEM_SOUNDS.to_owned()
    }

    fn identify(&mut self, pid: u32) -> Option<String> {
        if let Some(known) = self.exe_by_pid.get(&pid) {
            return known.clone();
        }
        let path = system::process_path(pid);
        let exe = path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_lowercase());
        if let (Some(exe), Some(path)) = (&exe, path) {
            self.identities
                .entry(exe.clone())
                .or_insert_with(|| AppIdentity {
                    name: system::friendly_name(&path),
                    path: Some(path),
                });
        }
        self.exe_by_pid.insert(pid, exe.clone());
        exe
    }

    /// Une application jamais vue garde le volume que l'utilisateur lui avait donné dans
    /// Windows : il devient son volume propre, si bien que rien ne saute à l'oreille.
    fn adopt(&mut self, mut session: Session) -> Session {
        if self.plan.apps.contains_key(&session.exe) || self.discovered.contains_key(&session.exe) {
            return session;
        }
        // SAFETY: interface COM vivante.
        let (current, muted) = unsafe {
            (
                session.volume.GetMasterVolume().unwrap_or(1.0),
                session.volume.GetMute().is_ok_and(|m| m.as_bool()),
            )
        };
        let path = self
            .identities
            .get(&session.exe)
            .and_then(|i| i.path.as_deref());
        self.discovered.insert(
            session.exe.clone(),
            AppRule {
                channel: classify(&session.exe, path),
                trim: current,
                routed: None,
            },
        );
        if muted {
            session.applied_mute = Some(false);
        }
        session
    }

    fn rule(&self, exe: &str) -> Option<&AppRule> {
        self.plan.apps.get(exe).or_else(|| self.discovered.get(exe))
    }

    /// Volume que Windows applique à une application quand Memento ne rejoue pas son son.
    /// `None` pour une application sans canal : son volume n'a pas été touché.
    fn direct_gain(&self, session: &Session) -> Option<f32> {
        let rule = self.rule(&session.exe)?;
        rule.channel?;
        Some((self.plan.gain(rule.channel) * rule.trim).clamp(0.0, 1.0))
    }

    /// Rend son volume à une application fermée, que Windows retient pour la prochaine fois.
    fn hand_back(&self, session: &Session) {
        // Son volume porte déjà celui du canal, sauf si son son passait par un flux.
        if session.applied_gain.is_some()
            && let Some(gain) = self.direct_gain(session)
        {
            // SAFETY: interface COM vivante ; une session fermée accepte encore son volume.
            let _ = unsafe { session.volume.SetMasterVolume(gain, std::ptr::null()) };
        }
        let _ = guard::restore(&session.channels);
    }

    /// Dit au garde quoi remettre. Sans lui, aucune application n'est atténuée.
    fn inform_guard(&mut self) {
        let treated = self.sessions.values();
        let treated = treated.filter(|s| self.lanes.of(s.pid).is_some());
        let volumes: guard::Volumes = treated
            .filter_map(|s| Some((s.pid, self.direct_gain(s)?)))
            .collect();
        if let Some(guard) = &mut self.lanes.guard
            && guard.tell(volumes).is_err()
        {
            // Le garde a disparu : les flux s'arrêtent, et repartiront avec un nouveau.
            self.lanes.guard = None;
            self.lanes
                .running
                .retain(|key, _| !matches!(key, LaneKey::App(_)));
        }
    }

    fn apply_plan(&mut self) {
        self.inform_guard();
        // Processus, application, sortie posée par Memento, sortie voulue.
        let mut routes = Vec::new();
        let real = self.output.as_ref().map(|o| o.device.id.as_str());
        for session in self.sessions.values_mut() {
            let Some(rule) = self
                .plan
                .apps
                .get(&session.exe)
                .or_else(|| self.discovered.get(&session.exe))
            else {
                continue;
            };
            let lane = self.lanes.of(session.pid);
            if (lane.is_some() || session.home.is_some()) && !session.attenuated {
                session.attenuated = guard::attenuate(&session.channels).is_ok();
            }
            // Le volume d'un canal traité s'applique après ses effets.
            let level = if lane.is_some() || session.home.is_some() {
                1.0
            } else {
                self.plan.gain(rule.channel)
            };
            let gain = (level * rule.trim).clamp(0.0, 1.0);
            let muted = self.plan.is_muted(session.home.or(rule.channel));
            if rule.channel.is_none() && session.applied_gain.is_none() {
                // Sans canal, l'application reste telle que Windows l'a réglée tant que
                // l'utilisateur n'y touche pas depuis Memento.
                session.applied_gain = Some(gain);
                session.applied_mute = Some(false);
            }
            // SAFETY: interfaces COM vivantes ; une session fermée rend une erreur sans danger,
            // et disparaîtra au prochain relevé.
            unsafe {
                if session
                    .applied_gain
                    .is_none_or(|applied| (applied - gain).abs() > 0.001)
                {
                    let current = session.volume.GetMasterVolume().unwrap_or(-1.0);
                    if (current - gain).abs() > 0.001 {
                        let _ = session.volume.SetMasterVolume(gain, std::ptr::null());
                    }
                    session.applied_gain = Some(gain);
                }
                if session.applied_mute != Some(muted) {
                    let _ = session.volume.SetMute(muted, std::ptr::null());
                    session.applied_mute = Some(muted);
                }
            }
            if lane.is_none() && session.attenuated && session.home.is_none() {
                session.attenuated = guard::restore(&session.channels).is_err();
            }
            // Elle joue où l'utilisateur l'a mise.
            let is_placed = self.own.is_present()
                && rule
                    .channel
                    .is_some_and(|c| rule.routed == Some(identifier(c)));
            if session.pid != 0 && !is_placed {
                let chosen = self.plan.output(rule.channel);
                // La sortie par défaut est celle d'un autre canal : elle n'a pas à la suivre.
                let astray = self
                    .usual
                    .is_some_and(|usual| rule.channel.is_some_and(|channel| channel != usual));
                let wanted = chosen
                    .filter(|id| self.outputs.iter().any(|o| o.id == *id))
                    .or(real.filter(|_| astray));
                let current = match self.routed.get(&session.pid) {
                    Some(done) => done.as_deref(),
                    None => rule.routed.as_deref().filter(|_| wanted.is_none()),
                };
                if current != wanted {
                    routes.push((
                        session.pid,
                        session.exe.clone(),
                        current.map(str::to_owned),
                        wanted.map(str::to_owned),
                    ));
                }
            }
        }
        for (key, lane) in &self.lanes.running {
            if let LaneKey::App(root) = key {
                let mut sessions = self.sessions.values();
                let whole =
                    sessions.all(|s| s.attenuated || self.lanes.covered.get(&s.pid) != Some(root));
                lane.arm(whole && lane.is_ready());
            }
        }
        for (pid, exe, current, wanted) in routes {
            if self.routed.get(&pid) == Some(&wanted) {
                continue;
            }
            // Un autre logiciel a pu reprendre la main sur la sortie : on ne la lui efface pas.
            let taken_over = wanted.is_none()
                && self.router.as_ref().is_some_and(|router| {
                    router.current(pid).is_ok_and(|now| {
                        !current.is_some_and(|ours| {
                            now.contains(self.own.endpoint(&ours).unwrap_or(&ours))
                        })
                    })
                });
            if let Some(router) = &self.router
                && !taken_over
                && let Err(e) = router.route(pid, wanted.as_deref())
            {
                self.action_error = Some((Instant::now(), format!("{e:#}")));
            }
            // Mémorisé même en cas d'échec : inutile de réessayer 30 fois par seconde.
            self.routed.insert(pid, wanted.clone());
            if let Some(rule) = self.plan.apps.get_mut(&exe) {
                rule.routed = wanted;
            } else if let Some(rule) = self.discovered.get_mut(&exe) {
                rule.routed = wanted;
            }
        }
    }

    fn publish(&mut self, shared: &Shared) {
        let mut apps: BTreeMap<&str, AudioApp> = BTreeMap::new();
        let mut levels: BTreeMap<ChannelId, f32> = BTreeMap::new();
        for session in self.sessions.values() {
            let Some(rule) = self.rule(&session.exe) else {
                continue;
            };
            // Le niveau d'une session est mesuré avant son volume : on l'applique nous-mêmes.
            let gain = if session.applied_mute == Some(true) {
                0.0
            } else {
                session.applied_gain.unwrap_or(1.0)
            };
            // SAFETY: interfaces COM vivantes.
            let (peak, active) = unsafe {
                (
                    session.meter.GetPeakValue().unwrap_or(0.0) * gain,
                    session.control.GetState() == Ok(AudioSessionStateActive),
                )
            };
            let treated = session.home.is_some() || self.lanes.of(session.pid).is_some();
            // Le niveau d'un canal traité se lit à la sortie de ses effets.
            let peak = if treated {
                peak * self.plan.gain(session.home.or(rule.channel))
            } else {
                peak
            };
            if let Some(channel) = rule.channel
                && !treated
            {
                let level = levels.entry(channel).or_default();
                *level = level.max(peak);
            }
            let app = apps.entry(&session.exe).or_insert_with(|| {
                let identity = self.identities.get(&session.exe);
                let mut rule = rule.clone();
                if let Some(routed) = self.routed.get(&session.pid) {
                    rule.routed.clone_from(routed);
                }
                AudioApp {
                    exe: session.exe.clone(),
                    name: identity.map_or_else(|| session.exe.clone(), |i| i.name.clone()),
                    path: identity.and_then(|i| i.path.clone()),
                    rule,
                    peak: 0.0,
                    active: false,
                }
            });
            app.peak = app.peak.max(peak);
            app.active |= active;
        }
        for lane in self.lanes.running.values() {
            if let Source::App { channel, .. } | Source::Line { channel, .. } = lane.route.source {
                let level = levels.entry(channel).or_default();
                *level = level.max(lane.peak());
            }
        }
        *shared.roster.lock() = self.roster();
        let master = read_endpoint(self.output.as_ref());
        let mic = read_endpoint(self.input.as_ref());
        // Comme pour une session, Windows mesure avant le volume du périphérique.
        for (id, endpoint) in [(ChannelId::MASTER, &master), (ChannelId::MIC, &mic)] {
            let gain = if endpoint.muted { 0.0 } else { endpoint.volume };
            levels.insert(id, endpoint.peak * gain);
        }

        let mut apps: Vec<_> = apps.into_values().collect();
        apps.sort_by_key(|a| a.name.to_lowercase());
        *shared.snapshot.lock() = Snapshot {
            master,
            mic,
            mic_in_use: self.mic_in_use,
            outputs: self.outputs.clone(),
            inputs: self.inputs.clone(),
            apps,
            levels,
            real: self.plan.real.clone(),
            game_by_default: (!self.own.is_arranging())
                .then(|| self.own.endpoint(&identifier(ChannelId::GAME)))
                .flatten()
                .map(|_| self.usual == Some(ChannelId::GAME)),
            error: self
                .action_error
                .as_ref()
                .filter(|(at, _)| at.elapsed() < ERROR_DISPLAY)
                .map(|(_, message)| message)
                .or(self.error.as_ref())
                .cloned(),
        };
    }

    /// Applications qui jouent dans un vrai périphérique, avec leur canal.
    fn voices(&self) -> Vec<Voice> {
        let sessions = self.sessions.values();
        let at_home: HashSet<u32> = sessions
            .filter(|s| s.home.is_some() && s.was_active)
            .map(|s| s.pid)
            .collect();
        let mut voices: Vec<Voice> = self
            .sessions
            .values()
            .filter(|s| s.pid != 0 && s.home.is_none() && !at_home.contains(&s.pid))
            .map(|s| Voice {
                pid: s.pid,
                channel: self
                    .rule(&s.exe)
                    .and_then(|r| r.channel)
                    .unwrap_or(ChannelId::MASTER),
            })
            .collect();
        voices.sort_by_key(|v| v.pid);
        voices.dedup();
        voices
    }

    fn roster(&self) -> RosterState {
        let ready = |(key, lane): (&LaneKey, &Lane)| match key {
            LaneKey::App(pid) if lane.is_ready() => Some(*pid),
            _ => None,
        };
        // Si Windows utilise déjà le micro de Memento, ou la sortie du câble, comme micro, le son
        // enregistré est traité.
        let done = self.speaks_through_memento
            || self.plan.microphone.cable.is_some()
                && self.input.as_ref().is_some_and(|i| is_virtual(&i.device));
        RosterState {
            names: self
                .plan
                .channels
                .iter()
                .map(|c| (c.id, c.name.clone()))
                .collect(),
            voices: self.voices(),
            lanes: self.lanes.running.iter().filter_map(ready).collect(),
            microphone: self
                .plan
                .effects(ChannelId::MIC)
                .into_iter()
                .next()
                .filter(|_| !done),
        }
    }

    /// Flux que demandent les effets en cours, avec leurs réglages.
    fn wanted_lanes(&mut self) -> BTreeMap<LaneKey, (Route, Settings)> {
        let mut wanted = BTreeMap::new();
        let default = self.output.as_ref().map(|o| o.device.id.clone());
        let known = |id: &str| self.outputs.iter().any(|o| o.id == id);

        let active = self.plan.channels.iter().any(|c| c.effects.is_active());
        let voices = if active { self.voices() } else { Vec::new() };
        if voices != self.lanes.voices {
            let family = (!voices.is_empty()).then(Family::now);
            self.lanes.chosen = family
                .as_ref()
                .map(|f| f.select(&voices, std::process::id()))
                .unwrap_or_default();
            self.lanes.covered = voices
                .iter()
                .filter_map(|v| {
                    let mut line = family.as_ref()?.line(v.pid);
                    let root = line.find(|pid| self.lanes.chosen.contains_key(pid))?;
                    // Un lanceur écarté n'est couvert par personne.
                    (self.lanes.chosen[&root] == v.channel).then_some((v.pid, root))
                })
                .collect();
            self.lanes.voices = voices;
        }
        let output_of = |channel| {
            let chosen = self.plan.output(Some(channel)).filter(|id| known(id));
            let output = chosen.map(str::to_owned).or_else(|| default.clone());
            output.map(Target::Device)
        };
        for (&pid, &channel) in &self.lanes.chosen {
            let effects = self.plan.effects(channel);
            if let Some(output) = output_of(channel)
                && !effects.is_empty()
            {
                let route = Route {
                    source: Source::App { pid, channel },
                    output,
                };
                let volume = self.plan.gain(Some(channel));
                wanted.insert(LaneKey::App(pid), (route, Settings { effects, volume }));
            }
        }

        let mut speech = None;
        for (channel, pipe) in self.own.used() {
            let pipe = Arc::clone(pipe);
            if channel == ChannelId::MIC {
                speech = Some(Target::Pipe(pipe));
            } else if let Some(output) = output_of(channel) {
                let source = Source::Line { channel, pipe };
                let settings = Settings {
                    effects: self.plan.effects(channel),
                    volume: self.plan.gain(Some(channel)),
                };
                wanted.insert(LaneKey::Line(channel), (Route { source, output }, settings));
            }
        }

        let cable = self.plan.microphone.cable.clone().filter(|id| known(id));
        let monitor = default.clone().filter(|_| self.plan.monitor);
        let targets = [
            (LaneKey::Own, speech),
            (LaneKey::Cable, cable.map(Target::Device)),
            (LaneKey::Monitor, monitor.map(Target::Device)),
        ];
        for (key, output) in targets {
            if let (Some(output), Some(device)) = (output, self.real_microphone()) {
                let settings = Settings {
                    effects: self.plan.effects(ChannelId::MIC),
                    volume: 1.0,
                };
                let source = Source::Microphone { device };
                wanted.insert(key, (Route { source, output }, settings));
            }
        }
        wanted
    }

    /// Micro à traiter. Jamais la sortie d'un câble virtuel : elle rend ce que Memento y envoie.
    fn real_microphone(&self) -> Option<String> {
        let real = |d: &&Device| !is_virtual(d);
        let chosen = self.plan.microphone.source.as_ref();
        let default = self.input.as_ref().map(|i| &i.device).filter(real);
        self.inputs
            .iter()
            .filter(real)
            .find(|d| Some(&d.id) == chosen)
            .or(default)
            .or_else(|| self.inputs.iter().find(real))
            .map(|d| d.id.clone())
    }

    /// Ouvre, règle et ferme les flux des canaux à effets.
    fn direct_lanes(&mut self) {
        let mut wanted = self.wanted_lanes();
        self.lanes.running.retain(|key, lane| {
            if let Some(failure) = lane.failure() {
                self.lanes.failed.insert(*key, Instant::now());
                // Une application qui se ferme emporte son flux : ce n'est pas une panne.
                if self.sessions.values().any(|s| LaneKey::App(s.pid) == *key)
                    || !matches!(key, LaneKey::App(_))
                {
                    let message = format!("Effets interrompus, nouvel essai : {failure}");
                    self.action_error = Some((Instant::now(), message));
                }
                return false;
            }
            match wanted.remove(key) {
                Some((route, settings)) if route == lane.route => {
                    lane.tune(settings);
                    true
                }
                Some(changed) => {
                    wanted.insert(*key, changed);
                    false
                }
                None => false,
            }
        });
        self.lanes.failed.retain(|_, at| at.elapsed() < LANE_RETRY);
        for (key, (route, settings)) in wanted {
            if self.lanes.failed.contains_key(&key) {
                continue;
            }
            // Pas d'atténuation sans quelqu'un pour l'annuler si Memento s'arrête brutalement.
            if self.lanes.guard.is_none() && matches!(key, LaneKey::App(_)) {
                match Guard::spawn() {
                    Ok(guard) => self.lanes.guard = Some(guard),
                    Err(e) => {
                        self.action_error = Some((Instant::now(), format!("{e:#}")));
                        self.lanes.failed.insert(key, Instant::now());
                        continue;
                    }
                }
            }
            match Lane::start(route, settings, self.roster.clone()) {
                Ok(lane) => {
                    self.lanes.running.insert(key, lane);
                }
                Err(e) => {
                    self.action_error = Some((Instant::now(), format!("{e:#}")));
                    self.lanes.failed.insert(key, Instant::now());
                }
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Le volume du canal reprend sa place avant que l'application ne s'entende de nouveau.
        for lane in std::mem::take(&mut self.lanes.running).into_values() {
            lane.finish();
        }
        self.apply_plan();
        let sessions = self.sessions.values();
        for session in sessions.filter(|s| s.attenuated && s.home.is_none()) {
            let _ = guard::restore(&session.channels);
        }
        if let Some(guard) = self.lanes.guard.take() {
            guard.dismiss();
        }
    }
}

fn read_endpoint(source: Option<&DefaultDevice>) -> Endpoint {
    let Some(source) = source else {
        return Endpoint::default();
    };
    // SAFETY: interfaces COM vivantes ; un périphérique retiré rend une erreur sans danger.
    unsafe {
        Endpoint {
            device: Some(source.device.clone()),
            volume: source.volume.GetMasterVolumeLevelScalar().unwrap_or(0.0),
            muted: source.volume.GetMute().is_ok_and(|m| m.as_bool()),
            peak: source.meter.GetPeakValue().unwrap_or(0.0),
        }
    }
}

fn describe(item: &IMMDevice) -> Result<Device> {
    // SAFETY: appels COM standard ; la PROPVARIANT est libérée par son Drop.
    unsafe {
        let id = system::take_com_string(item.GetId()?);
        let name = item
            .OpenPropertyStore(STGM_READ)?
            .GetValue(&PKEY_Device_FriendlyName)?
            .to_string();
        Ok(Device { id, name })
    }
}

fn has_active_session(device: &IMMDevice) -> Result<bool> {
    // SAFETY: énumération COM standard, indices bornés par GetCount.
    unsafe {
        let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
        let list = manager.GetSessionEnumerator()?;
        for index in 0..list.GetCount()? {
            if list.GetSession(index)?.GetState()? == AudioSessionStateActive {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
