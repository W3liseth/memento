//! Périphériques de Memento vus par le mixeur de Windows : les créer sans déranger, les
//! reconnaître parmi les autres, et préparer le son qui y passe.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_DeviceDesc;
use windows::Win32::Media::Audio::{
    DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATEMASK_ALL, EDataFlow, IAudioSessionControl,
    IAudioSessionManager2, IAudioSessionNotification, IAudioSessionNotification_Impl,
    IChannelAudioVolume, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture,
    eCommunications, eConsole, eMultimedia, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, STGM_READ};
use windows::core::{Interface, Ref, implement};

use super::cable::{Cable, Pipe, Wanted, channel_of, identifier};
use super::guard;
use super::policy::{set_default_role, set_name, set_stereo};
use super::{Device, MixPlan};
use crate::config::ChannelId;
use crate::driver;
use crate::system::{ComGuard, take_com_string};

/// Un canal que l'on renomme garde l'ancien nom tant que l'utilisateur écrit.
const CALM: Duration = Duration::from_millis(1500);
const RETRY: Duration = Duration::from_secs(5);

/// Périphérique actif d'un canal.
struct Own {
    id: String,
    pipe: Arc<Pipe>,
    /// Absent pour le micro : personne n'y joue.
    _watch: Option<Watch>,
}

/// Périphériques de Memento, avec leur canal.
type Found = Vec<(ChannelId, IMMDevice)>;

#[derive(Default)]
pub(super) struct OwnDevices {
    cable: Option<Arc<Cable>>,
    /// Création en cours, sur son propre thread.
    arranging: Option<JoinHandle<Result<()>>>,
    /// Derniers périphériques demandés, et depuis quand.
    wanted: Vec<Wanted>,
    changed: Option<Instant>,
    /// Ceux que le pilote a créés.
    arranged: Vec<Wanted>,
    failed: Option<Instant>,
    present: BTreeMap<ChannelId, Own>,
}

impl OwnDevices {
    /// Crée, renomme ou retire ce qu'il faut. Rend l'échec de la dernière création, une fois.
    pub fn tend(&mut self, plan: &MixPlan) -> Result<()> {
        if self.arranging.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(done) = self.arranging.take()
        {
            let result = done
                .join()
                .unwrap_or_else(|_| anyhow::bail!("arrêt imprévu"));
            if let Err(e) = result {
                self.arranged.clear();
                self.failed = Some(Instant::now());
                return Err(e).context("Canaux absents de Windows");
            }
        }
        let wanted: Vec<Wanted> = plan
            .devices()
            .map(|(channel, name)| Wanted { channel, name })
            .collect();
        if wanted != self.wanted {
            let is_first = self.wanted.is_empty() || wanted.len() != self.wanted.len();
            self.changed = (!is_first).then(Instant::now);
            self.wanted = wanted;
        }
        let waits = |at: Option<Instant>, delay| at.is_some_and(|at| at.elapsed() < delay);
        if self.wanted == self.arranged
            || self.arranging.is_some()
            || waits(self.changed, CALM)
            || waits(self.failed, RETRY)
        {
            return Ok(());
        }
        if self.wanted.is_empty() {
            self.present.clear();
            self.cable = None;
            self.arranged.clear();
            return Ok(());
        }
        if driver::control_path().is_none() {
            self.failed = Some(Instant::now());
            return Ok(());
        }
        let cable = match &self.cable {
            Some(cable) => Arc::clone(cable),
            None => Arc::clone(self.cable.insert(Arc::new(Cable::new()?))),
        };
        let wanted = self.wanted.clone();
        let work = std::thread::Builder::new().name("périphériques".into());
        self.arranging = Some(work.spawn(move || arrange(&cable, &wanted))?);
        self.arranged.clone_from(&self.wanted);
        Ok(())
    }

    /// Sépare les vrais périphériques de ceux de Memento, qu'il retient. Rend les seconds avec
    /// leur canal.
    pub fn sort(
        &mut self,
        flow: EDataFlow,
        devices: Vec<(Device, IMMDevice)>,
    ) -> (Vec<(Device, IMMDevice)>, Found) {
        let (mut real, mut own) = (Vec::new(), Vec::new());
        let mut seen = BTreeSet::new();
        for (device, item) in devices {
            let Some(channel) = channel_of(&item) else {
                real.push((device, item));
                continue;
            };
            let Some(pipe) = self.cable.as_ref().and_then(|c| c.pipe(channel)) else {
                continue;
            };
            seen.insert(channel);
            let same = |own: &Own| own.id == device.id && Arc::ptr_eq(&own.pipe, &pipe);
            if !self.present.get(&channel).is_some_and(same) {
                let watch = match flow == eRender {
                    true => match Watch::new(&item) {
                        Ok(watch) => Some(watch),
                        // Pas encore prêt : au prochain relevé.
                        Err(_) => continue,
                    },
                    false => None,
                };
                let entry = Own {
                    id: device.id,
                    pipe,
                    _watch: watch,
                };
                self.present.insert(channel, entry);
            }
            own.push((channel, item));
        }
        self.present
            .retain(|id, _| seen.contains(id) || (*id == ChannelId::MIC) != (flow == eCapture));
        (real, own)
    }

    pub fn is_arranging(&self) -> bool {
        self.arranging.is_some()
    }

    /// Les canaux ont leurs périphériques, ou vont les avoir.
    pub fn is_present(&self) -> bool {
        !self.arranged.is_empty()
    }

    /// Périphériques dont une application se sert.
    pub fn used(&self) -> impl Iterator<Item = (ChannelId, &Arc<Pipe>)> {
        let used = self.present.iter().filter(|(_, own)| own.pipe.is_used());
        used.map(|(channel, own)| (*channel, &own.pipe))
    }

    /// Nom que Windows donne au périphérique désigné par `identifier`.
    pub fn endpoint(&self, name: &str) -> Option<&str> {
        let mut present = self.present.iter();
        let (_, own) = present.find(|(id, _)| identifier(**id) == name)?;
        Some(own.id.as_str())
    }
}

impl Drop for OwnDevices {
    fn drop(&mut self) {
        if let Some(work) = self.arranging.take() {
            let _ = work.join();
        }
    }
}

/// Atténue dès leur ouverture les sons joués dans un périphérique de Memento. L'enregistrement
/// du son du PC les prend là, avant leur traitement : ils s'entendraient deux fois dans un clip.
/// Voir `guard` pour le principe. Rien n'est à rendre ici : ce volume ne vaut que pour ce
/// périphérique, qui n'existe pas sans Memento.
struct Watch {
    manager: IAudioSessionManager2,
    notification: IAudioSessionNotification,
}

#[implement(IAudioSessionNotification)]
struct Quieter;

impl IAudioSessionNotification_Impl for Quieter_Impl {
    fn OnSessionCreated(&self, session: Ref<IAudioSessionControl>) -> windows::core::Result<()> {
        if let Some(session) = session.as_ref() {
            quiet(session);
        }
        Ok(())
    }
}

fn quiet(session: &IAudioSessionControl) {
    // Un échec laisse le son trop fort, que le flux reconnaît et joue tel quel.
    if let Ok(channels) = session.cast::<IChannelAudioVolume>() {
        let _ = guard::attenuate(&channels);
    }
}

impl Watch {
    fn new(device: &IMMDevice) -> Result<Self> {
        let notification: IAudioSessionNotification = Quieter.into();
        // SAFETY: énumération COM standard, indices bornés par GetCount. Windows n'annonce les
        // nouvelles sessions qu'après une première énumération.
        unsafe {
            let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
            manager.RegisterSessionNotification(&notification)?;
            let watch = Self {
                manager,
                notification,
            };
            let list = watch.manager.GetSessionEnumerator()?;
            for index in 0..list.GetCount()? {
                if let Ok(session) = list.GetSession(index) {
                    quiet(&session);
                }
            }
            Ok(watch)
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: inscription faite par `new`.
        let _ = unsafe {
            self.manager
                .UnregisterSessionNotification(&self.notification)
        };
    }
}

/// Crée les périphériques, puis attend que Windows les montre pour finir de les régler.
fn arrange(cable: &Cable, wanted: &[Wanted]) -> Result<()> {
    let _com = ComGuard::new(COINIT_MULTITHREADED)?;
    // SAFETY: création standard d'un objet COM sur un thread initialisé.
    let all: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }?;
    let roles = [eConsole, eMultimedia, eCommunications];
    let sides = [eRender, eCapture];
    let usual = || {
        let pairs = sides
            .iter()
            .flat_map(|flow| roles.map(|role| (*flow, role)));
        // SAFETY: appels COM standard ; l'absence de périphérique est une erreur ordinaire.
        let id = |flow, role| unsafe {
            let device = all.GetDefaultAudioEndpoint(flow, role).ok()?;
            Some(take_com_string(device.GetId().ok()?))
        };
        pairs
            .map(|(flow, role)| (role, id(flow, role)))
            .collect::<Vec<_>>()
    };
    let before = usual();
    // Windows garde en mémoire ceux des lancements précédents.
    let known: BTreeSet<String> = sides
        .iter()
        .flat_map(|flow| list(&all, *flow, DEVICE_STATE(DEVICE_STATEMASK_ALL)))
        .map(|(id, _)| id)
        .collect();
    cable.arrange(wanted)?;

    let mut own: BTreeMap<ChannelId, String> = BTreeMap::new();
    let limit = Instant::now() + Duration::from_secs(5);
    while own.len() < wanted.len() && Instant::now() < limit {
        std::thread::sleep(Duration::from_millis(50));
        for (id, device) in sides
            .iter()
            .flat_map(|flow| list(&all, *flow, DEVICE_STATE_ACTIVE))
        {
            if let Some(channel) = channel_of(&device)
                && let std::collections::btree_map::Entry::Vacant(slot) = own.entry(channel)
            {
                // Refusé par ce Windows, le périphérique marche quand même.
                let _ = set_stereo(&id);
                let name = wanted.iter().find(|w| w.channel == channel);
                if let Some(name) = name.map(|w| &w.name).filter(|n| !is_named(&device, n)) {
                    let _ = set_name(&id, name);
                }
                slot.insert(id);
            }
        }
    }
    anyhow::ensure!(!own.is_empty(), "Windows ne montre pas les périphériques");
    // Windows peut prendre un périphérique tout neuf comme sortie par défaut : l'utilisateur ne
    // l'a pas demandé. Un périphérique déjà connu, lui, retrouve la place qu'il lui avait donnée.
    std::thread::sleep(Duration::from_secs(1));
    for ((role, old), (_, new)) in before.iter().zip(usual()) {
        let taken = |id: &String| own.values().any(|o| o == id) && !known.contains(id);
        if let Some(old) = old
            && new.as_ref().is_some_and(taken)
        {
            set_default_role(old, *role).context("retour à la sortie précédente")?;
        }
    }
    Ok(())
}

fn is_named(device: &IMMDevice, name: &str) -> bool {
    // SAFETY: appels COM standard ; la valeur rendue est libérée par son Drop.
    let shown = unsafe {
        device
            .OpenPropertyStore(STGM_READ)
            .and_then(|store| store.GetValue(&PKEY_Device_DeviceDesc))
    };
    shown.is_ok_and(|shown| shown.to_string() == name)
}

fn list(
    all: &IMMDeviceEnumerator,
    flow: EDataFlow,
    state: DEVICE_STATE,
) -> Vec<(String, IMMDevice)> {
    // SAFETY: énumération COM standard, indices bornés par GetCount.
    let read = || unsafe {
        let list = all.EnumAudioEndpoints(flow, state)?;
        let mut devices = Vec::new();
        for index in 0..list.GetCount()? {
            let device = list.Item(index)?;
            devices.push((take_com_string(device.GetId()?), device));
        }
        windows::core::Result::Ok(devices)
    };
    read().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::process::{Child, Command};

    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, IAudioClient,
        IAudioRenderClient,
    };

    use super::*;
    use crate::audio::Mixer;
    use crate::audio::cable::Plug;
    use crate::audio::cable::tests::{find, likeness, note, record, recorded};
    use crate::audio::dsp::Frame;
    use crate::config::{AppRule, Config};
    use crate::system::TICKS_PER_SECOND;

    struct Playing(Child);

    impl Drop for Playing {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Une copie de ce programme, sous un autre nom, joue une note de 0,5 dans cette sortie.
    fn play_in(output: &str) -> Playing {
        let program = std::env::temp_dir().join("essai-joueur.exe");
        std::fs::copy(std::env::current_exe().expect("programme"), &program).expect("copie");
        let mut player = Command::new(program);
        player
            .args(["--ignored", "--exact", "audio::own::tests::a_player"])
            .env("MEMENTO_TEST_OUTPUT", output);
        Playing(player.spawn().expect("joueur"))
    }

    fn enumerator() -> IMMDeviceEnumerator {
        // SAFETY: création standard d'un objet COM sur un thread initialisé.
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.expect("audio")
    }

    #[test]
    #[ignore = "lancé par play_in"]
    fn a_player() {
        let output = std::env::var("MEMENTO_TEST_OUTPUT").expect("MEMENTO_TEST_OUTPUT");
        let _com = ComGuard::new(COINIT_MULTITHREADED).expect("COM");
        let device = find(&enumerator(), eRender, &output);
        // SAFETY: séquence WASAPI documentée ; on n'écrit que la place annoncée libre.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).expect("client");
            let format = crate::audio::lane::format();
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    TICKS_PER_SECOND / 5,
                    0,
                    &format,
                    None,
                )
                .expect("ouverture");
            let writer: IAudioRenderClient = client.GetService().expect("écriture");
            let capacity = client.GetBufferSize().expect("taille");
            client.Start().expect("départ");
            let mut played = 0;
            for _ in 0..12_000 {
                let room = capacity - client.GetCurrentPadding().expect("avance");
                let data = writer.GetBuffer(room).expect("tampon").cast::<Frame>();
                for index in 0..room as usize {
                    data.add(index).write(note(played + index));
                }
                played += room as usize;
                writer.ReleaseBuffer(room, 0).expect("envoi");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// Ce qui sort vraiment, à la place d'un casque : part de la note, et niveau. Mesuré par
    /// petits bouts : l'écart entre deux horloges se rattrape en décalant peu à peu le son.
    fn hear(plug: &Plug) -> (f32, f32) {
        let (mut heard, mut block) = (Vec::new(), Vec::new());
        plug.take(&mut block, 0);
        let end = Instant::now() + Duration::from_secs(1);
        while Instant::now() < end {
            plug.take(&mut block, 20);
            heard.extend_from_slice(&block);
        }
        if heard.len() < 24_000 {
            return (0.0, 0.0);
        }
        let parts: Vec<_> = heard
            .as_chunks::<960>()
            .0
            .iter()
            .map(|part| likeness(part))
            .collect();
        let mean =
            |of: fn(&(f32, f32)) -> f32| parts.iter().map(of).sum::<f32>() / parts.len() as f32;
        println!(
            "{} bouts, le pire : {:?}",
            parts.len(),
            parts.iter().map(|p| p.0).reduce(f32::min)
        );
        (mean(|part| part.0), mean(|part| part.1))
    }

    fn near(level: f32, expected: f32) -> bool {
        (level - expected).abs() < 0.02
    }

    fn set_default(id: &str) {
        for role in [eConsole, eMultimedia, eCommunications] {
            set_default_role(id, role).expect("sortie par défaut");
        }
    }

    fn defaults(all: &IMMDeviceEnumerator) -> [String; 3] {
        [eConsole, eMultimedia, eCommunications].map(|role| {
            // SAFETY: appels COM standard.
            unsafe {
                let device = all.GetDefaultAudioEndpoint(eRender, role).expect("défaut");
                take_com_string(device.GetId().expect("identifiant"))
            }
        })
    }

    #[test]
    #[ignore = "demande le pilote audio, ajoute des périphériques et change la sortie par défaut"]
    fn applications_choose_a_channel_from_the_system() {
        let _com = ComGuard::new(COINIT_MULTITHREADED).expect("COM");
        // Un casque et des enceintes que ce test peut réécouter, étrangers à Memento.
        let real = Cable::named("essai-casque".to_owned()).expect("câble");
        let wanted = |channel, name: &str| Wanted {
            channel,
            name: name.to_owned(),
        };
        real.arrange(&[
            wanted(ChannelId::AUX, "Essai Casque"),
            wanted(ChannelId::MEDIA, "Essai Enceintes"),
        ])
        .expect("sorties");
        let all = enumerator();
        let id_of = |name: &str| {
            let device = find(&all, eRender, name);
            // SAFETY: appel COM standard.
            take_com_string(unsafe { device.GetId() }.expect("identifiant"))
        };
        let (id, speakers) = (id_of("Essai Casque"), id_of("Essai Enceintes"));
        set_default(&id);
        let plug = Plug::new(real.pipe(ChannelId::AUX).expect("casque"));
        let other = Plug::new(real.pipe(ChannelId::MEDIA).expect("enceintes"));

        let mut config = Config::default();
        let mixer = Mixer::spawn(MixPlan::from_config(&config)).expect("mixeur");
        let wait = |seconds| std::thread::sleep(Duration::from_secs_f32(seconds));
        for name in ["Game", "Chat", "Media", "Aux"] {
            find(&all, eRender, &format!("Memento {name}"));
        }
        find(&all, eCapture, "Memento Micro");
        wait(3.0);
        let snapshot = mixer.snapshot();
        println!("{:?} {:?}", snapshot.master, snapshot.error);
        assert_eq!(snapshot.master.device.map(|d| d.id), Some(id.clone()));
        assert!(
            snapshot
                .outputs
                .iter()
                .all(|d| !d.name.starts_with("Memento"))
        );

        let (sender, processed) = std::sync::mpsc::sync_channel(1000);
        mixer.roster().listen(Some(sender));
        let player = play_in("Memento Chat");
        let recorder = record(player.0.id());
        wait(4.0);
        let direct = hear(&plug);
        let snapshot = mixer.snapshot();
        let moves = mixer.take_moves();
        println!("par le canal : {direct:?}, {moves:?}, {snapshot:?}");
        assert_eq!(moves["essai-joueur.exe"], ChannelId::CHAT);
        assert_eq!(snapshot.error, None);
        assert!(direct.0 > 0.98 && near(direct.1, 0.5), "le canal s'entend");
        assert!(near(snapshot.levels[&ChannelId::CHAT], 0.5), "niveau");
        let recorded = recorded(&recorder);
        println!("son brut pour les clips : {recorded:?}");
        assert!(recorded.0 > 0 && recorded.1 < 0.001, "pas deux fois");
        let block = processed.try_iter().last().expect("son pour les clips");
        assert_eq!(block.channel, ChannelId::CHAT);
        assert!(near(crate::audio::dsp::peak(&block.frames), 0.5));

        let rule = AppRule {
            channel: Some(ChannelId::CHAT),
            trim: 1.0,
            routed: snapshot.apps[0].rule.routed.clone(),
        };
        config.apps.insert("essai-joueur.exe".to_owned(), rule);
        let mut heard = |change: &dyn Fn(&mut crate::config::Channel)| {
            change(config.channel_mut(ChannelId::CHAT).expect("canal"));
            mixer.apply(MixPlan::from_config(&config));
            wait(1.0);
            hear(&plug)
        };
        let halved = heard(&|c| c.volume = 0.5);
        let muted = heard(&|c| c.muted = true);
        let boosted = heard(&|c| {
            c.muted = false;
            c.effects.boost = true;
            c.effects.boost_gain = 6.0;
        });
        println!("50 % : {halved:?}, muet : {muted:?}, boost : {boosted:?}");
        assert!(near(halved.1, 0.25), "volume du canal");
        assert!(muted.1 < 0.001, "canal muet");
        assert!(boosted.0 > 0.98 && near(boosted.1, 0.5), "effet du canal");

        // Renommé pendant qu'on y joue, il garde le même périphérique.
        config.channel_mut(ChannelId::CHAT).expect("canal").name = "Voix".to_owned();
        mixer.apply(MixPlan::from_config(&config));
        wait(4.0);
        let renamed = hear(&plug);
        println!("renommé : {renamed:?}");
        assert!(near(renamed.1, 0.5), "le son continue");

        // Le canal devient la sortie de Windows : le son garde sa vraie sortie.
        let chat = id_of("Memento Voix");
        set_default(&chat);
        wait(2.0);
        let snapshot = mixer.snapshot();
        println!(
            "canal par défaut : {:?}, {:?}",
            hear(&plug),
            snapshot.master
        );
        assert_eq!(snapshot.master.device.map(|d| d.id), Some(id.clone()));
        assert!(near(hear(&plug).1, 0.5), "canal par défaut");

        // Changer de sortie dans Memento déplace le son, sans rien changer dans Windows.
        mixer.set_default_output(speakers.clone());
        wait(2.0);
        let (left, joined) = (hear(&plug), hear(&other));
        let snapshot = mixer.snapshot();
        println!("casque : {left:?}, enceintes : {joined:?}, {snapshot:?}");
        assert_eq!(defaults(&all), [&chat; 3].map(String::clone));
        assert_eq!(snapshot.master.device.map(|d| d.id), Some(speakers.clone()));
        assert_eq!(snapshot.real.output, Some(speakers.clone()));
        assert!(left.1 < 0.001 && near(joined.1, 0.5), "son déplacé");

        // Memento rouvert reprend cette sortie, quelle que soit celle que Windows a mise entre-temps.
        drop(player);
        drop(mixer);
        set_default(&id);
        config.real_devices = snapshot.real;
        let mixer = Mixer::spawn(MixPlan::from_config(&config)).expect("mixeur");
        find(&all, eRender, "Memento Voix");
        set_default(&id_of("Memento Voix"));
        wait(6.0);
        let master = mixer.snapshot().master;
        println!("rouvert : {master:?}");
        assert_eq!(master.device.map(|d| d.id), Some(speakers));

        // Une vraie sortie reprise dans les réglages de Windows décide de nouveau.
        set_default(&id);
        wait(5.0);
        let snapshot = mixer.snapshot();
        assert_eq!(snapshot.master.device.map(|d| d.id), Some(id.clone()));
        assert_eq!(snapshot.real.output, None);

        // Proposé par Memento, « Memento Game » devient la sortie de Windows, et le redevient à
        // l'ouverture suivante.
        assert_eq!(snapshot.game_by_default, Some(false));
        let game = id_of("Memento Game");
        let check = |mixer: &Mixer| {
            let snapshot = mixer.snapshot();
            println!("Memento Game par défaut : {snapshot:?}");
            assert_eq!(defaults(&all), [&game; 3].map(String::clone));
            assert_eq!(snapshot.error, None);
            assert_eq!(snapshot.game_by_default, Some(true));
            assert_eq!(snapshot.master.device.map(|d| d.id), Some(id.clone()));
            assert_eq!(snapshot.real.output, Some(id.clone()));
            snapshot.real
        };
        mixer.put_game_by_default();
        wait(2.0);
        config.real_devices = check(&mixer);
        drop(mixer);
        wait(1.0);
        let mixer = Mixer::spawn(MixPlan::from_config(&config)).expect("mixeur");
        find(&all, eRender, "Memento Game");
        wait(6.0);
        check(&mixer);
        drop(mixer);
        wait(1.0);
        let left = list(&all, eRender, DEVICE_STATE_ACTIVE);
        let left = left.iter().filter(|(_, d)| channel_of(d).is_some());
        assert_eq!(left.count(), 0, "rien ne reste");
    }
}
