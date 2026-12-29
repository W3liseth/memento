//! Thread du mixeur sous macOS : relève les applications, ouvre leurs canaux et mesure les
//! niveaux.
//!
//! macOS n'offre de réglage que pour un périphérique entier. Dès qu'un canal change quelque
//! chose au son d'une application, Memento le rejoue lui-même : voir `lane`. Une application
//! laissée telle quelle est seulement écoutée, pour afficher son niveau.

mod apps;
mod hal;
mod lane;
mod microphone;
mod outlets;
mod tape;

use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, c_void};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use objc2::rc::autoreleasepool;

pub(crate) use apps::{Identity, is_game};
pub(crate) use lane::is_supported as is_mixing_supported;
pub(crate) use microphone::Microphone;

use hal::{INPUT, OUTPUT, Object};
use lane::{Lane, Route, Settings, Source};
use outlets::Outlet;

use super::outputs::{Forgetting, behind, next_output};
use super::{
    AudioApp, Command, Device, Endpoint, MixPlan, Moves, Roster, RosterState, Shared, Snapshot,
    Voice, is_virtual,
};
use crate::config::{AppRule, ChannelId};

const TICK: Duration = Duration::from_millis(33);
const RESCAN: Duration = Duration::from_millis(250);
const ERROR_DISPLAY: Duration = Duration::from_secs(8);
/// Attente avant de rouvrir un canal en panne.
const RETRY: Duration = Duration::from_secs(3);
/// Un canal reste ouvert après la fin d'un son : le suivant n'aura pas à attendre.
const LINGER: Duration = Duration::from_secs(5);
/// Attente avant de redemander une sortie que macOS a refusée.
const REFUSAL: Duration = Duration::from_secs(60);
/// Durée d'écoute sans aucun son qui fait soupçonner une autorisation refusée.
const DEAF: Duration = Duration::from_secs(8);

/// Une application muette se tait seule si Memento s'arrête : il n'y a rien à garder.
pub(crate) fn run_guard() -> bool {
    false
}

/// Fonction de macOS cherchée par son nom, absente de certaines versions.
fn symbol(name: &CStr) -> Option<*mut c_void> {
    // SAFETY: nom terminé par un zéro ; la recherche porte sur les bibliothèques déjà chargées.
    let address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    (!address.is_null()).then_some(address)
}

pub(super) fn run(plan: MixPlan, commands: &Receiver<Command>, shared: &Shared) {
    let mut worker = Worker::new(plan, shared);
    outlets::clear();
    let mut next_scan = Instant::now();
    loop {
        match commands.recv_timeout(TICK) {
            Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => return,
            Ok(command) => {
                // Un glissement de fader envoie des rafales : on les absorbe d'un bloc.
                let mut quit = false;
                for command in std::iter::once(command).chain(commands.try_iter()) {
                    quit |= matches!(command, Command::Quit);
                    autoreleasepool(|_| worker.handle(command));
                }
                if quit {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        autoreleasepool(|_| {
            if Instant::now() >= next_scan {
                worker.error = worker.rescan().err().map(|e| format!("{e:#}"));
                next_scan = Instant::now() + RESCAN;
            }
            worker.direct_lanes();
            worker.publish(shared);
        });
    }
}

/// Processus qui joue, ou a joué, du son.
struct Player {
    identity: Identity,
    playing: bool,
    /// Depuis quand il joue.
    since: Option<Instant>,
    /// Dernier instant où il jouait.
    played: Option<Instant>,
    /// Dernier instant où son canal changeait quelque chose à son son.
    changed: Option<Instant>,
    /// Sortie que l'application utilise d'elle-même.
    output: Option<String>,
    /// Canal dont elle utilise la sortie, pour ce que Memento a pu en voir.
    placed: Option<ChannelId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum LaneKey {
    App(Object),
    Cable,
    Monitor,
}

/// Un canal ouvert, et celui qu'il remplace tant qu'il ne tourne pas encore : fermer l'ancien
/// d'abord ferait entendre l'application sans ses réglages.
struct Slot {
    lane: Lane,
    leaving: Option<Lane>,
}

struct Worker {
    plan: MixPlan,
    roster: Roster,
    moves: Moves,
    /// Sorties des canaux, montrées par macOS.
    outlets: BTreeMap<ChannelId, Outlet>,
    /// Sortie que macOS a refusée à un canal, et quand.
    refused: HashMap<ChannelId, (String, Instant)>,
    forgetting: Forgetting,
    /// Règles des applications vues mais absentes du plan : classement automatique.
    discovered: BTreeMap<String, AppRule>,
    players: BTreeMap<Object, Player>,
    /// Memento lui-même, et ce qui n'a pas de nom.
    ignored: Vec<Object>,
    slots: BTreeMap<LaneKey, Slot>,
    failed: HashMap<LaneKey, Instant>,
    /// macOS a donné du son au moins une fois. Avant cela, Memento ne coupe aucune
    /// application : sans autorisation, il n'aurait que du silence à rejouer.
    trusted: bool,
    /// Depuis quand Memento écoute sans rien recevoir.
    deaf_since: Option<Instant>,
    outputs: Vec<(Device, Object)>,
    inputs: Vec<(Device, Object)>,
    output: Option<(Device, Object)>,
    input: Option<(Device, Object)>,
    mic_in_use: bool,
    /// Problème du dernier relevé, effacé au suivant.
    error: Option<String>,
    /// Échec d'une action demandée, montré quelques secondes.
    action_error: Option<(Instant, String)>,
}

impl Worker {
    fn new(plan: MixPlan, shared: &Shared) -> Self {
        Self {
            plan,
            roster: shared.roster.clone(),
            moves: shared.moves.clone(),
            outlets: BTreeMap::new(),
            refused: HashMap::new(),
            forgetting: Forgetting::default(),
            discovered: BTreeMap::new(),
            players: BTreeMap::new(),
            ignored: Vec::new(),
            slots: BTreeMap::new(),
            failed: HashMap::new(),
            trusted: false,
            deaf_since: None,
            outputs: Vec::new(),
            inputs: Vec::new(),
            output: None,
            input: None,
            mic_in_use: false,
            error: None,
            action_error: None,
        }
    }

    fn handle(&mut self, command: Command) {
        let microphone = self.input.as_ref().map(|(_, object)| *object);
        let result = match command {
            Command::Plan(plan) => {
                self.plan.renew(plan);
                self.moves.replay(&mut self.plan);
                Ok(())
            }
            Command::MasterVolume(volume) => {
                self.for_used_outputs(|device| hal::set_volume(device, OUTPUT, volume))
            }
            Command::MasterMute(muted) => {
                self.for_used_outputs(|device| hal::set_mute(device, OUTPUT, muted))
            }
            Command::MicVolume(volume) => {
                microphone.map_or(Ok(()), |m| hal::set_volume(m, INPUT, volume))
            }
            Command::MicMute(muted) => {
                microphone.map_or(Ok(()), |m| hal::set_mute(m, INPUT, muted))
            }
            Command::DefaultOutput(id) => self.set_default(OUTPUT, &id),
            Command::DefaultInput(id) => self.set_default(INPUT, &id),
            Command::NextOutput => self.next_output(),
            Command::GameByDefault => self.put_game_by_default(),
            Command::Quit => Ok(()),
        };
        if let Err(e) = result {
            self.action_error = Some((Instant::now(), format!("{e:#}")));
        }
    }

    /// Un canal que l'utilisateur a pris comme sortie par défaut le reste : seule change la vraie
    /// sortie derrière lui.
    fn set_default(&mut self, scope: u32, id: &str) -> Result<()> {
        let devices = if scope == INPUT {
            &self.inputs
        } else {
            &self.outputs
        };
        let found = devices.iter().find(|(device, _)| device.id == id);
        let (_, object) = found.context("périphérique débranché")?;
        if scope == INPUT || self.usual_channel().is_none() {
            hal::default_device(scope).set(*object)?;
        }
        if scope == OUTPUT {
            self.plan.real.output = Some(id.to_owned());
        }
        self.rescan()
    }

    fn put_game_by_default(&mut self) -> Result<()> {
        let game = self.outlets.get(&ChannelId::GAME);
        let game = game.context("« Memento Game » n'est pas encore dans macOS")?;
        self.plan.real.output = self.output.as_ref().map(|(device, _)| device.id.clone());
        hal::default_device(OUTPUT).set(game.object)?;
        self.rescan()
    }

    fn next_output(&mut self) -> Result<()> {
        self.rescan()?;
        let outputs: Vec<Device> = self.outputs.iter().map(|(d, _)| d.clone()).collect();
        let current = self.output.as_ref().map(|(d, _)| d.id.as_str());
        let next = next_output(&outputs, current, &self.plan.hidden);
        let next = next.context("aucune autre sortie")?.id.clone();
        self.set_default(OUTPUT, &next)
    }

    /// Master agit sur la sortie par défaut et sur celles que des canaux utilisent.
    fn for_used_outputs(&self, apply: impl Fn(Object) -> Result<()>) -> Result<()> {
        let default = self.output.as_ref().map(|(_, object)| *object);
        if let Some(object) = default {
            apply(object)?;
        }
        for (device, object) in &self.outputs {
            let mut channels = self.plan.channels.iter();
            let used = channels.any(|c| c.device.as_deref() == Some(&device.id));
            if used && Some(*object) != default {
                apply(*object).with_context(|| device.name.clone())?;
            }
        }
        Ok(())
    }

    fn rescan(&mut self) -> Result<()> {
        self.outputs = hal::devices(OUTPUT)?;
        self.inputs = hal::devices(INPUT)?;
        let default = |scope, devices: &[(Device, Object)]| {
            let object: Object = hal::default_device(scope).get().ok()?;
            devices.iter().find(|(_, o)| *o == object).cloned()
        };
        let usual = self.usual_channel();
        let last = self.output.take();
        self.output = if usual.is_some() {
            let last = last.as_ref().map(|(device, _)| device.id.as_str());
            let chosen = self.plan.real.output.as_deref();
            behind(&self.outputs, |(device, _)| &device.id, chosen, last).cloned()
        } else {
            default(OUTPUT, &self.outputs)
        };
        let is_back = !self.outlets.is_empty() && self.output.is_some() && usual.is_none();
        let choice = &mut self.plan.real.output;
        self.forgetting.tend(choice, is_back, Instant::now());
        self.input = default(INPUT, &self.inputs);
        if !lane::is_supported() {
            anyhow::bail!(
                "Le mixage par application demande macOS 14.2 ou plus récent. Ici, seuls le volume général, le micro et le choix de la sortie fonctionnent."
            );
        }

        self.arrange_outlets();
        let processes = apps::processes()?;
        self.players
            .retain(|process, _| processes.contains(process));
        self.ignored.retain(|process| processes.contains(process));
        self.mic_in_use = false;
        for process in processes {
            if self.ignored.contains(&process) {
                continue;
            }
            self.mic_in_use |= apps::listens(process);
            if !self.players.contains_key(&process) {
                let Some(identity) = Identity::of(process) else {
                    self.ignored.push(process);
                    continue;
                };
                self.adopt(&identity);
                let player = Player {
                    identity,
                    playing: false,
                    since: None,
                    played: None,
                    changed: None,
                    output: None,
                    placed: None,
                };
                self.players.insert(process, player);
            }
            // Aucune tant que l'application ne joue pas : elle prendra celle par défaut.
            let used = apps::outputs(process);
            let used = self.outputs.iter().find(|(_, o)| used.contains(o));
            if let Some(player) = self.players.get_mut(&process) {
                player.output = used.map(|(device, _)| device.id.clone());
            }
        }
        self.find_takers(usual);
        Ok(())
    }

    /// Canal dont la sortie est celle par défaut de macOS.
    fn usual_channel(&self) -> Option<ChannelId> {
        let object: Object = hal::default_device(OUTPUT).get().ok()?;
        let mut outlets = self.outlets.iter();
        let (channel, _) = outlets.find(|(_, outlet)| outlet.object == object)?;
        Some(*channel)
    }

    /// Cherche les applications qui jouent dans la sortie d'un canal : voir `outlets::taker`.
    fn find_takers(&mut self, usual: Option<ChannelId>) {
        self.outlets.values_mut().for_each(Outlet::look);
        let settled = |at: Option<Instant>| at.is_some_and(|at| at.elapsed() > outlets::SETTLING);
        let mut placed = Vec::new();
        for (process, player) in &mut self.players {
            let is_open = |id: &ChannelId| self.outlets.get(id).is_some_and(|o| o.opened.is_some());
            player.placed = player.placed.filter(|id| player.playing && is_open(id));
            let channel = self.plan.apps.get(&player.identity.key);
            let channel = channel.or(self.discovered.get(&player.identity.key));
            let Some(rule) = channel.filter(|_| settled(player.since)) else {
                continue;
            };
            let mut outlets = self.outlets.keys();
            let last = outlets.find(|id| rule.routed == Some(outlets::identifier(**id)));
            if last.is_some_and(|id| !is_open(id)) {
                // Elle joue, mais plus là où on l'avait vue.
                placed.push((*process, None));
            }
            // Ce qui n'a pas encore de canal prend celui de la sortie par défaut.
            let follows = usual.filter(|id| player.placed.is_none() && is_open(id));
            if rule.channel.is_none()
                && follows
                    .and_then(|id| self.outlets.get(&id))
                    .is_some_and(|o| player.output.as_ref() == Some(&o.output))
            {
                placed.push((*process, follows));
            }
        }
        for (id, outlet) in &mut self.outlets {
            let Some(opened) = outlet.opened.filter(|_| !outlet.judged) else {
                continue;
            };
            if !settled(Some(opened)) {
                continue;
            }
            outlet.judged = true;
            let near = self.players.iter().filter(|(_, player)| {
                player.placed.is_none() && player.output.as_ref() == Some(&outlet.output)
            });
            let near: Vec<_> = near
                .filter_map(|(process, player)| {
                    Some(outlets::Candidate {
                        process: *process,
                        since: player.since?,
                        is_system: player.identity.is_system(),
                    })
                })
                .collect();
            placed.extend(outlets::taker(opened, &near).map(|process| (process, Some(*id))));
        }
        for (process, now) in placed {
            self.find_placed(process, now, usual);
        }
    }

    /// Une application qui prend la sortie d'un canal, dans ses réglages ou par ceux de macOS,
    /// est rangée dans ce canal.
    fn find_placed(&mut self, process: Object, now: Option<ChannelId>, usual: Option<ChannelId>) {
        let Some(player) = self.players.get_mut(&process) else {
            return;
        };
        let is_system = player.identity.is_system();
        if std::mem::replace(&mut player.placed, now) == now && now.is_some() || is_system {
            return;
        }
        let key = player.identity.key.clone();
        let rule = self.rule(&key);
        let name = now.map(outlets::identifier);
        // Déjà vue là, puis rangée ailleurs depuis Memento.
        let is_memory = now.is_some() && rule.routed == name;
        // Elle ne fait que suivre la sortie par défaut, et son canal est déjà choisi.
        let follows = now == usual && rule.channel.is_some() && rule.channel != now;
        if is_memory || now.is_some() && follows || now.is_none() && rule.routed.is_none() {
            return;
        }
        let known = self.plan.apps.get_mut(&key);
        if let Some(rule) = known.or(self.discovered.get_mut(&key)) {
            rule.routed = name;
            rule.channel = now.or(rule.channel);
        }
        if let Some(channel) = now.filter(|_| now != rule.channel) {
            self.moves.add(&key, channel);
        }
    }

    /// Ajoute, renomme ou retire les sorties des canaux, et les relie à la vraie sortie.
    fn arrange_outlets(&mut self) {
        let wanted: BTreeMap<ChannelId, String> = self
            .plan
            .devices()
            .filter(|(id, _)| id.holds_apps())
            .collect();
        // Un canal renommé attend que plus personne ne joue par sa sortie.
        self.outlets.retain(|id, outlet| {
            let name = wanted.get(id);
            name.is_some_and(|name| *name == outlet.name || outlet.opened.is_some())
        });
        let default = self.output.as_ref().map(|(device, _)| device.id.clone());
        for (id, name) in wanted {
            let Some(output) = self.chosen_output(Some(id)).or_else(|| default.clone()) else {
                continue;
            };
            let refused = self.refused.get(&id);
            if refused.is_some_and(|(o, at)| *o == output && at.elapsed() < REFUSAL) {
                continue;
            }
            let result = match self.outlets.get_mut(&id) {
                Some(outlet) if outlet.output == output => continue,
                Some(outlet) => outlet.lead_to(&output),
                None => Outlet::new(id, &name, &output).map(|outlet| {
                    self.outlets.insert(id, outlet);
                }),
            };
            match result {
                Ok(()) => {
                    self.refused.remove(&id);
                }
                Err(e) => {
                    // Une sortie faite de plusieurs autres n'entre pas dans un périphérique.
                    self.outlets.remove(&id);
                    self.refused.insert(id, (output, Instant::now()));
                    let message = format!("« {name} » n'apparaît pas dans macOS : {e:#}");
                    self.action_error = Some((Instant::now(), message));
                }
            }
        }
    }

    fn adopt(&mut self, identity: &Identity) {
        let key = &identity.key;
        if !self.plan.apps.contains_key(key) && !self.discovered.contains_key(key) {
            let rule = AppRule {
                channel: identity.channel(),
                trim: 1.0,
                routed: None,
            };
            self.discovered.insert(key.clone(), rule);
        }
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
        let id = self.plan.output(channel)?;
        let known = self.outputs.iter().any(|(device, _)| device.id == id);
        known.then(|| id.to_owned())
    }

    /// Canaux à ouvrir, avec leurs réglages, et s'ils doivent tourner maintenant.
    fn wanted_lanes(&mut self) -> BTreeMap<LaneKey, (Route, Settings, bool)> {
        let mut wanted = BTreeMap::new();
        let now = Instant::now();
        let default = self.output.as_ref().map(|(device, _)| device.id.clone());
        let recorded = self.roster.is_listened();
        for process in self.players.keys().copied().collect::<Vec<_>>() {
            let identity = &self.players[&process].identity;
            let rule = self.rule(&identity.key);
            let (is_app, is_system) = (identity.is_app(), identity.is_system());
            let chosen = self.chosen_output(rule.channel);
            let settings = Settings {
                channel: Some(rule.channel.unwrap_or(ChannelId::MASTER)),
                trim: rule.trim,
                effects: if is_system {
                    Vec::new()
                } else {
                    self.plan.effects(rule.channel.unwrap_or(ChannelId::MASTER))
                },
                volume: if self.plan.is_muted(rule.channel) {
                    0.0
                } else {
                    self.plan.gain(rule.channel)
                },
            };
            let Some(player) = self.players.get_mut(&process) else {
                continue;
            };
            player.playing = apps::plays(process);
            player.since = player.playing.then(|| player.since.unwrap_or(now));
            if player.playing {
                player.played = Some(now);
            }
            let usual = player.output.clone().or_else(|| default.clone());
            if changes_something(&settings) || chosen.is_some() && chosen != usual {
                player.changed = Some(now);
            }
            let recent = |at: Option<Instant>| at.is_some_and(|at| now - at < LINGER);
            let Some(output) = chosen.or(usual) else {
                continue;
            };
            // Passer par 100 % en réglant un volume ne doit pas ouvrir et fermer le canal.
            let taken = self.trusted && recent(player.changed);
            // Un canal prêt d'avance n'a plus qu'à démarrer au premier son de l'application : elle
            // ne s'entend pas sans ses réglages, et rien ne manque au clip.
            let prepared = (taken || recorded) && (is_app || player.played.is_some());
            if prepared || recent(player.played) {
                let source = Source::App { process, taken };
                let route = Route { source, output };
                wanted.insert(
                    LaneKey::App(process),
                    (route, settings, recent(player.played)),
                );
            }
        }

        let cable = self.plan.microphone.cable.clone();
        let cable = cable.filter(|id| self.outputs.iter().any(|(d, _)| d.id == *id));
        let monitor = default.filter(|_| self.plan.monitor);
        for (key, output) in [(LaneKey::Cable, cable), (LaneKey::Monitor, monitor)] {
            if let (Some(output), Some(microphone)) = (output, self.real_microphone()) {
                let source = Source::Microphone(microphone);
                let settings = Settings {
                    channel: None,
                    trim: 1.0,
                    effects: self.plan.effects(ChannelId::MIC),
                    volume: 1.0,
                };
                wanted.insert(key, (Route { source, output }, settings, true));
            }
        }
        wanted
    }

    /// Micro à traiter. Jamais la sortie d'un câble virtuel : elle rend ce que Memento y envoie.
    fn real_microphone(&self) -> Option<String> {
        let real = |d: &&Device| !is_virtual(d);
        let inputs = || self.inputs.iter().map(|(device, _)| device).filter(real);
        let chosen = self.plan.microphone.source.as_ref();
        let default = self.input.as_ref().map(|(device, _)| device).filter(real);
        inputs()
            .find(|d| Some(&d.id) == chosen)
            .or(default)
            .or_else(|| inputs().next())
            .map(|d| d.id.clone())
    }

    /// Ouvre, règle et ferme les canaux.
    fn direct_lanes(&mut self) {
        if !lane::is_supported() {
            return;
        }
        let mut wanted = self.wanted_lanes();
        let mut failures = Vec::new();
        self.slots.retain(|key, slot| {
            if let Some(failure) = slot.lane.failure() {
                failures.push((*key, failure));
                return false;
            }
            let Some((route, settings, on)) = wanted.remove(key) else {
                return false;
            };
            if route == slot.lane.route {
                slot.lane.tune(settings);
                slot.lane.run(on);
                // Un canal au repos ne tourne pas : rien ne joue, l'ancien peut partir.
                if slot.lane.is_running() || !on {
                    slot.leaving = None;
                }
            } else {
                wanted.insert(*key, (route, settings, on));
            }
            true
        });
        for (key, failure) in failures {
            self.failed.insert(key, Instant::now());
            // Une application qui se ferme emporte son canal : ce n'est pas une panne.
            let gone = |process: Object| apps::processes().is_ok_and(|p| !p.contains(&process));
            if !matches!(key, LaneKey::App(process) if gone(process)) {
                let message = format!("Son interrompu, nouvel essai : {failure}");
                self.action_error = Some((Instant::now(), message));
            }
        }
        self.failed.retain(|_, at| at.elapsed() < RETRY);
        for (key, (route, settings, on)) in wanted {
            if self.failed.contains_key(&key) {
                continue;
            }
            match Lane::start(route, settings, self.roster.clone()) {
                Ok(lane) => {
                    lane.run(on);
                    // Des deux canaux précédents, garder celui qui s'entend.
                    let leaving = self.slots.remove(&key).map(|slot| match slot.leaving {
                        Some(old) if !slot.lane.is_running() => old,
                        _ => slot.lane,
                    });
                    self.slots.insert(key, Slot { lane, leaving });
                }
                Err(e) => {
                    self.action_error = Some((Instant::now(), format!("{e:#}")));
                    self.failed.insert(key, Instant::now());
                }
            }
        }
        self.check_permission();
    }

    fn check_permission(&mut self) {
        let mut listening = false;
        for (key, slot) in &self.slots {
            if matches!(key, LaneKey::App(_)) {
                self.trusted |= slot.lane.has_heard();
                listening |= slot.lane.is_running();
            }
        }
        if self.trusted || !listening {
            self.deaf_since = None;
        } else {
            self.deaf_since.get_or_insert_with(Instant::now);
        }
    }

    /// Ce que l'enregistrement doit savoir. Le son de chaque application, lui, vient des canaux.
    fn roster(&self) -> RosterState {
        let channels = self.plan.channels.iter();
        let heard = self.players.values().filter(|p| p.played.is_some());
        let voices = heard.map(|player| Voice {
            pid: player.identity.pid,
            channel: self
                .rule(&player.identity.key)
                .channel
                .unwrap_or(ChannelId::MASTER),
        });
        RosterState {
            names: channels.map(|c| (c.id, c.name.clone())).collect(),
            voices: voices.collect(),
            lanes: Default::default(),
            microphone: self.plan.effects(ChannelId::MIC).into_iter().next(),
        }
    }

    fn publish(&mut self, shared: &Shared) {
        *self.roster.lock() = self.roster();
        let mut apps: BTreeMap<&str, AudioApp> = BTreeMap::new();
        let mut levels: BTreeMap<ChannelId, f32> = BTreeMap::new();
        let mut loudest = 0.0f32;
        for (process, player) in &self.players {
            let slot = self.slots.get(&LaneKey::App(*process));
            let peak = slot.map_or(0.0, |slot| slot.lane.peak());
            loudest = loudest.max(peak);
            let rule = self.rule(&player.identity.key);
            if let Some(channel) = rule.channel {
                let level = levels.entry(channel).or_default();
                *level = level.max(peak);
            }
            // Bien des services de macOS sont prêts à jouer sans jamais le faire.
            if player.played.is_none() {
                continue;
            }
            let identity = &player.identity;
            let app = apps.entry(&identity.key).or_insert_with(|| AudioApp {
                exe: identity.key.clone(),
                name: identity.name.clone(),
                path: Some(identity.path.clone()),
                rule,
                peak: 0.0,
                active: false,
            });
            app.peak = app.peak.max(peak);
            app.active |= player.playing;
        }
        // Lire le niveau du micro demanderait de l'ouvrir : il n'est connu que quand il sert.
        let voice = [LaneKey::Cable, LaneKey::Monitor]
            .iter()
            .filter_map(|key| self.slots.get(key))
            .map(|slot| slot.lane.peak())
            .fold(0.0, f32::max);
        let master = endpoint(self.output.as_ref(), OUTPUT, loudest);
        let mic = endpoint(self.input.as_ref(), INPUT, voice);
        let gain = if master.muted { 0.0 } else { master.volume };
        levels.insert(ChannelId::MASTER, loudest * gain);
        levels.insert(ChannelId::MIC, voice);

        let mut apps: Vec<_> = apps.into_values().collect();
        apps.sort_by_key(|a| a.name.to_lowercase());
        let deaf = self.deaf_since.is_some_and(|at| at.elapsed() > DEAF);
        let error = self
            .action_error
            .as_ref()
            .filter(|(at, _)| at.elapsed() < ERROR_DISPLAY)
            .map(|(_, message)| message.clone())
            .or_else(|| self.error.clone())
            .or_else(|| {
                deaf.then(|| "macOS ne donne aucun son à Memento. Si une application joue, l'autoriser dans Réglages Système > Confidentialité et sécurité > Enregistrement de l'écran et de l'audio système, puis rouvrir Memento.".to_owned())
            });
        let names = |devices: &[(Device, Object)]| devices.iter().map(|(d, _)| d.clone()).collect();
        *shared.snapshot.lock() = Snapshot {
            master,
            mic,
            mic_in_use: self.mic_in_use,
            outputs: names(&self.outputs),
            inputs: names(&self.inputs),
            apps,
            levels,
            real: self.plan.real.clone(),
            game_by_default: self
                .outlets
                .contains_key(&ChannelId::GAME)
                .then(|| self.usual_channel() == Some(ChannelId::GAME)),
            error,
        };
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let lanes = || {
            self.slots
                .values()
                .flat_map(|s| s.leaving.iter().chain([&s.lane]))
        };
        lanes().for_each(Lane::stop);
        let until = Instant::now() + Duration::from_secs(1);
        lanes().for_each(|lane| lane.wait(until));
    }
}

/// Le son de l'application ne peut pas rester tel quel.
fn changes_something(settings: &Settings) -> bool {
    let full = |volume: f32| (volume - 1.0).abs() < 0.001;
    !settings.effects.is_empty() || !full(settings.trim) || !full(settings.volume)
}

fn endpoint(source: Option<&(Device, Object)>, scope: u32, peak: f32) -> Endpoint {
    let Some((device, object)) = source else {
        return Endpoint::default();
    };
    Endpoint {
        device: Some(device.clone()),
        volume: hal::volume(*object, scope),
        muted: hal::is_muted(*object, scope),
        peak,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use objc2_core_audio::{kAudioHardwarePropertyDevices, kAudioObjectPropertyName};

    use super::hal::Property;
    use super::*;
    use crate::audio::Mixer;
    use crate::config::Config;
    use crate::effects::{Band, Effects};

    #[test]
    fn an_untouched_application_plays_by_itself() {
        let same = Settings {
            channel: None,
            trim: 1.0,
            effects: Vec::new(),
            volume: 1.0,
        };
        assert!(!changes_something(&same));
        let quieter = Settings {
            volume: 0.9,
            ..same.clone()
        };
        assert!(changes_something(&quieter));
        let boosted = Settings {
            effects: vec![Effects::default()],
            ..same
        };
        assert!(changes_something(&boosted));
    }

    #[test]
    fn core_audio_answers() {
        for scope in [INPUT, OUTPUT] {
            for (device, object) in hal::devices(scope).expect("périphériques") {
                assert!(!device.id.is_empty() && !device.name.is_empty());
                assert!((0.0..=1.0).contains(&hal::volume(object, scope)));
                hal::is_muted(object, scope);
            }
        }
        if lane::is_supported() {
            apps::processes().expect("processus");
        }
    }

    pub(crate) struct Playing(std::process::Child);

    impl Drop for Playing {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Une note de `level` jouée par un autre programme.
    fn note(level: f32) -> Playing {
        let count = 48_000u32 * 60;
        let mut wave = Vec::new();
        wave.extend_from_slice(b"RIFF");
        wave.extend_from_slice(&(36 + count * 2).to_le_bytes());
        wave.extend_from_slice(b"WAVEfmt ");
        wave.extend_from_slice(&16u32.to_le_bytes());
        for value in [1u16, 1] {
            wave.extend_from_slice(&value.to_le_bytes());
        }
        wave.extend_from_slice(&48_000u32.to_le_bytes());
        wave.extend_from_slice(&96_000u32.to_le_bytes());
        for value in [2u16, 16] {
            wave.extend_from_slice(&value.to_le_bytes());
        }
        wave.extend_from_slice(b"data");
        wave.extend_from_slice(&(count * 2).to_le_bytes());
        for index in 0..count {
            let angle = std::f64::consts::TAU * 440.0 * f64::from(index) / 48_000.0;
            let sample = (angle.sin() as f32 * level * 32767.0) as i16;
            wave.extend_from_slice(&sample.to_le_bytes());
        }
        let path = std::env::temp_dir().join("memento-note.wav");
        std::fs::write(&path, wave).expect("note");
        let mut player = std::process::Command::new("/usr/bin/afplay");
        Playing(player.arg(path).spawn().expect("afplay"))
    }

    /// Une note jouée par une copie de ce programme, sous un autre nom.
    pub(crate) fn note_at(
        frequency: f64,
        level: f32,
        name: &str,
        folder: &std::path::Path,
    ) -> Playing {
        let program = folder.join(name);
        std::fs::copy(std::env::current_exe().expect("programme"), &program).expect("copie");
        let mut player = std::process::Command::new(program);
        player
            .args(["--ignored", "--exact", "audio::macos::tests::a_note"])
            .env("MEMENTO_TEST_NOTE", format!("{frequency} {level}"));
        Playing(player.spawn().expect("note"))
    }

    #[test]
    #[ignore = "lancé par note_at"]
    fn a_note() {
        let note = std::env::var("MEMENTO_TEST_NOTE").expect("MEMENTO_TEST_NOTE");
        let (frequency, level) = note.split_once(' ').expect("deux nombres");
        let frequency: f64 = frequency.parse().expect("fréquence");
        let level: f64 = level.parse().expect("niveau");
        let samples: Vec<i16> = (0..48_000 * 60)
            .flat_map(|index| {
                let angle = std::f64::consts::TAU * frequency * f64::from(index) / 48_000.0;
                [(angle.sin() * level * 32767.0) as i16; 2]
            })
            .collect();
        crate::media::play_once(&samples).expect("sortie");
    }

    /// Les canaux sont des sorties de macOS : une application qui en prend une y est rangée.
    #[test]
    #[ignore = "change la sortie par défaut ; demande BlackHole et les autorisations de macOS"]
    fn applications_choose_a_channel_from_the_system() {
        use_blackhole();
        let blackhole: Object = hal::default_device(OUTPUT).get().expect("sortie");
        let meter = lane::Meter::open(blackhole).expect("écoute");
        let mut config = Config::default();
        let mixer = Mixer::spawn(MixPlan::from_config(&config)).expect("mixeur");
        std::thread::sleep(Duration::from_secs(2));
        let shown = || -> BTreeMap<String, Object> {
            let all = Property::new(hal::SYSTEM, kAudioHardwarePropertyDevices, hal::GLOBAL);
            let all = all.objects().expect("périphériques").into_iter();
            let name = |o| Property::new(o, kAudioObjectPropertyName, hal::GLOBAL).text();
            all.filter_map(|o| Some((name(o).ok()?, o))).collect()
        };
        let devices = shown();
        println!("{devices:?}");
        for name in [
            "Memento Game",
            "Memento Chat",
            "Memento Media",
            "Memento Aux",
        ] {
            assert!(devices.contains_key(name), "{name}");
        }
        assert!(
            mixer
                .snapshot()
                .outputs
                .iter()
                .all(|d| !d.name.starts_with("Memento"))
        );

        let chat = devices["Memento Chat"];
        hal::default_device(OUTPUT)
            .set(chat)
            .expect("canal par défaut");
        std::thread::sleep(Duration::from_secs(1));
        let _playing = note(0.2);
        std::thread::sleep(Duration::from_secs(3));
        let (direct, snapshot) = (meter.level(), mixer.snapshot());
        println!("par le canal : {direct}, {snapshot:?}");
        let moves = mixer.take_moves();
        println!("rangement : {moves:?}");
        assert_eq!(moves["afplay"], ChannelId::CHAT);
        assert_eq!(snapshot.error, None);
        assert_eq!(
            snapshot.master.device.map(|d| d.name.contains("BlackHole")),
            Some(true)
        );
        assert!((direct - 0.2).abs() < 0.01, "le canal s'entend");

        // Changer de sortie dans Memento déplace le son, sans toucher à celle de macOS.
        let outputs = hal::devices(OUTPUT).expect("sorties");
        let real = |other: bool| {
            let mut found = outputs.iter().filter(|(_, o)| (*o != blackhole) == other);
            found.next().expect("une seconde sortie").0.id.clone()
        };
        let switch = |output: String| {
            mixer.set_default_output(output.clone());
            std::thread::sleep(Duration::from_secs(2));
            let snapshot = mixer.snapshot();
            assert_eq!(hal::default_device(OUTPUT).get().ok(), Some(chat));
            assert_eq!(snapshot.master.device.map(|d| d.id), Some(output.clone()));
            assert_eq!(snapshot.real.output, Some(output));
            meter.level()
        };
        let left = switch(real(true));
        let back = switch(real(false));
        println!("ailleurs : {left}, de retour : {back}");
        assert!(left < 0.001, "son déplacé");
        assert!((back - 0.2).abs() < 0.01, "son revenu");
        mixer.take_moves();

        let mut rule = AppRule {
            channel: Some(ChannelId::CHAT),
            trim: 1.0,
            routed: Some(outlets::identifier(ChannelId::CHAT)),
        };
        config.apps.insert("afplay".to_owned(), rule.clone());
        config.channel_mut(ChannelId::CHAT).expect("canal").volume = 0.5;
        mixer.apply(MixPlan::from_config(&config));
        std::thread::sleep(Duration::from_secs(2));
        let halved = meter.level();
        rule.channel = Some(ChannelId::GAME);
        config.apps.insert("afplay".to_owned(), rule);
        mixer.apply(MixPlan::from_config(&config));
        std::thread::sleep(Duration::from_secs(8));
        let elsewhere = meter.level();
        println!("canal à 50 % : {halved}, rangée ailleurs : {elsewhere}");
        assert!((halved - 0.1).abs() < 0.01, "volume du canal");
        assert!((elsewhere - 0.2).abs() < 0.01, "rangée depuis Memento");
        assert!(mixer.take_moves().is_empty(), "rien ne la ramène");

        // Proposé par Memento, « Memento Game » devient la sortie de macOS, et le redevient à
        // l'ouverture suivante.
        assert_eq!(mixer.snapshot().game_by_default, Some(false));
        let check = |mixer: &Mixer| {
            let snapshot = mixer.snapshot();
            let default: Object = hal::default_device(OUTPUT).get().expect("sortie");
            println!("Memento Game par défaut : {} {snapshot:?}", meter.level());
            assert_eq!(shown().get("Memento Game"), Some(&default));
            assert_eq!(snapshot.game_by_default, Some(true));
            assert_eq!(snapshot.real.output, Some(real(false)));
            assert!((meter.level() - 0.2).abs() < 0.01, "le son reste");
            snapshot.real
        };
        mixer.put_game_by_default();
        std::thread::sleep(Duration::from_secs(3));
        config.real_devices = check(&mixer);
        drop(mixer);
        std::thread::sleep(Duration::from_secs(1));
        let mixer = Mixer::spawn(MixPlan::from_config(&config)).expect("mixeur");
        std::thread::sleep(Duration::from_secs(4));
        check(&mixer);
        drop(mixer);
        std::thread::sleep(Duration::from_secs(1));
        assert!(
            shown().keys().all(|name| !name.starts_with("Memento")),
            "rien ne reste"
        );
    }

    /// BlackHole devient la sortie et le micro par défaut : ce qui en sort y revient.
    pub(crate) fn use_blackhole() {
        for scope in [OUTPUT, INPUT] {
            let devices = hal::devices(scope).expect("périphériques").into_iter();
            let mut devices = devices.filter(|(device, _)| device.name.contains("BlackHole"));
            let (_, object) = devices.next().expect("BlackHole");
            hal::default_device(scope).set(object).expect("défaut");
            hal::set_volume(object, scope, 1.0).expect("volume");
        }
    }

    /// Écoute la sortie elle-même, que BlackHole rend comme un micro : c'est ce qu'entendrait
    /// l'utilisateur.
    #[test]
    #[ignore = "change la sortie par défaut ; demande BlackHole et les autorisations de macOS"]
    fn the_mixer_controls_what_is_heard() {
        let (device, object) = hal::devices(OUTPUT)
            .expect("sorties")
            .into_iter()
            .find(|(device, _)| device.name.contains("BlackHole"))
            .expect("BlackHole");
        hal::default_device(OUTPUT).set(object).expect("sortie");
        hal::set_volume(object, OUTPUT, 1.0).expect("volume");
        let meter = lane::Meter::open(object).expect("écoute");
        let _playing = note(0.2);
        std::thread::sleep(Duration::from_secs(2));
        let raw = meter.level();
        println!("sans Memento : {raw}");
        assert!((raw - 0.2).abs() < 0.03, "la note doit s'entendre");

        let mut config = Config::default();
        let rule = AppRule {
            channel: Some(ChannelId::MEDIA),
            trim: 1.0,
            routed: None,
        };
        config.apps.insert("afplay".to_owned(), rule);
        let mixer = Mixer::spawn(MixPlan::from_config(&config)).expect("mixeur");
        std::thread::sleep(Duration::from_secs(3));
        let snapshot = mixer.snapshot();
        println!("mixeur : {snapshot:?}");
        assert_eq!(snapshot.error, None);
        assert_eq!(snapshot.master.device.as_ref(), Some(&device));
        let app = snapshot.apps.iter().find(|a| a.exe == "afplay");
        assert!(app.is_some_and(|a| a.active), "l'application est listée");
        let shown = snapshot.levels[&ChannelId::MEDIA];
        let untouched = meter.level();

        let mut heard = |change: &dyn Fn(&mut crate::config::Channel)| {
            change(config.channel_mut(ChannelId::MEDIA).expect("canal"));
            mixer.apply(MixPlan::from_config(&config));
            std::thread::sleep(Duration::from_secs(2));
            let level = meter.level();
            println!("entendu : {level}, erreur : {:?}", mixer.snapshot().error);
            level
        };
        let quarter = heard(&|c| c.volume = 0.25);
        let muted = heard(&|c| c.muted = true);
        let boosted = heard(&|c| {
            (c.muted, c.volume) = (false, 1.0);
            c.effects.boost = true;
            c.effects.boost_gain = 6.0;
        });
        let direct = heard(&|c| c.effects.boost = false);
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
        let equalized = heard(&|c| c.effects = effects.clone());
        let curve = crate::audio::dsp::curve(&effects, &[440.0])[0];
        // La sortie par défaut change : seul un canal qui a choisi BlackHole s'y entend encore.
        let (elsewhere, _) = hal::devices(OUTPUT)
            .expect("sorties")
            .into_iter()
            .find(|(d, _)| *d != device)
            .expect("une seconde sortie");
        mixer.set_default_output(elsewhere.id);
        let left = heard(&|c| c.effects.equalizer = false);
        let id = device.id.clone();
        let routed = heard(&|c| c.device = Some(id.clone()));
        mixer.set_default_output(device.id.clone());
        let lowered = heard(&|c| c.volume = 0.5);
        drop(mixer);
        std::thread::sleep(Duration::from_millis(500));
        let after = meter.level();
        println!("niveau montré : {shown}, laissé tel quel : {untouched}, après : {after}");

        let mut other = std::process::Command::new(std::env::current_exe().expect("programme"));
        let name = "audio::macos::tests::a_mixer_that_will_be_killed";
        let other = other.args(["--ignored", "--exact", "--nocapture", name]);
        let mut other = Playing(other.spawn().expect("second Memento"));
        let start: Vec<f32> = (0..12).map(|_| meter.level()).collect();
        println!("démarrage du second Memento : {start:.3?}");
        let held = start[start.len() - 1];
        other.0.kill().expect("arrêt brutal");
        std::thread::sleep(Duration::from_secs(1));
        let released = meter.level();
        println!("second Memento : {held}, puis arrêté brutalement : {released}");

        let near = |level: f32, expected: f32| (level - expected).abs() < 0.01;
        assert!(near(shown, 0.2), "niveau affiché");
        assert!(near(untouched, 0.2), "rien ne change sans réglage");
        assert!(near(quarter, 0.05), "volume du canal");
        assert!(muted < 0.001, "canal muet");
        assert!(near(boosted, 0.4), "boost de 6 dB");
        assert!(near(direct, 0.2), "effet éteint");
        let expected = 0.2 * crate::audio::dsp::from_db(curve);
        assert!(expected < 0.06 && near(equalized, expected), "égaliseur");
        assert!(left < 0.001, "le canal suit la sortie par défaut");
        assert!(near(routed, 0.2), "sortie choisie pour le canal");
        assert!(near(lowered, 0.1), "volume du canal, de nouveau");
        assert!(near(after, 0.2), "Memento fermé, l'application s'entend");
        assert!(near(held, 0.05), "volume tenu par le second Memento");
        assert!(near(released, 0.2), "arrêt brutal, l'application s'entend");
    }

    /// Lancé, puis tué, par le test ci-dessus.
    #[test]
    #[ignore = "ne sert qu'à l'essai du mixeur"]
    fn a_mixer_that_will_be_killed() {
        let mut config = Config::default();
        let rule = AppRule {
            channel: Some(ChannelId::MEDIA),
            trim: 0.25,
            routed: None,
        };
        config.apps.insert("afplay".to_owned(), rule);
        let mixer = Mixer::spawn(MixPlan::from_config(&config)).expect("mixeur");
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(500));
            let snapshot = mixer.snapshot();
            let level = snapshot.levels.get(&ChannelId::MEDIA);
            println!(
                "  second Memento : {level:?}, erreur : {:?}",
                snapshot.error
            );
        }
    }
}
