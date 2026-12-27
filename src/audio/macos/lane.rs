//! Son d'une application, capté, traité et rejoué. Le micro suit le même chemin.
//!
//! macOS n'a pas de volume par application. Memento crée donc un périphérique privé qui réunit
//! la sortie voulue et une prise sur l'application. macOS y ramène tout à la même horloge et
//! appelle `process` à chaque tampon : le son entre d'un côté et ressort traité de l'autre.
//!
//! La prise ne coupe l'application que tant que Memento la lit : s'il s'arrête, même
//! brutalement, l'application s'entend de nouveau.

use std::ffi::{CStr, c_void};
use std::mem::offset_of;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use objc2::AnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_core_audio::*;
use objc2_core_audio_types::{AudioBuffer, AudioBufferList, AudioTimeStamp};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};
use parking_lot::Mutex;

use super::hal::{self, GLOBAL, INPUT, OUTPUT, OWN, Object, Property, check};
use super::tape::{self, Press, Tape};
use crate::audio::Roster;
use crate::audio::dsp::{self, Frame, Processor};
use crate::audio::planes::{self, Plane};
use crate::config::ChannelId;
use crate::effects::Effects;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Source {
    /// `taken` : Memento rejoue le son à la place de l'application. Sinon il ne fait que le
    /// mesurer.
    App { process: Object, taken: bool },
    /// Identifiant du micro.
    Microphone(String),
}

/// Ce qui oblige à rouvrir les flux quand il change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Route {
    pub source: Source,
    pub output: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Settings {
    /// Canal sous lequel enregistrer ce son. Aucun pour le micro, enregistré à part.
    pub channel: Option<ChannelId>,
    /// Volume propre à l'application, avant les effets.
    pub trim: f32,
    pub effects: Vec<Effects>,
    pub volume: f32,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    /// Le flux doit tourner. À l'arrêt, le Mac peut se mettre en veille.
    wanted: AtomicBool,
    /// macOS appelle `process`.
    running: AtomicBool,
    /// Un son a été reçu. Sans autorisation, macOS ne donne que du silence, sans le dire.
    heard: AtomicBool,
    /// Appels de `process`.
    beats: AtomicU32,
    /// Crête depuis la dernière lecture, en bits de f32.
    peak: AtomicU32,
    settings: Mutex<Settings>,
    /// `process` n'a pas encore pris les derniers réglages.
    fresh: AtomicBool,
    failure: Mutex<Option<String>>,
    tape: Tape,
}

pub(super) struct Lane {
    pub route: Route,
    settings: Settings,
    shared: Arc<Shared>,
    thread: JoinHandle<()>,
}

impl Lane {
    /// Ouvre le flux sur son propre thread : la première fois, macOS y attend que l'utilisateur
    /// réponde à sa demande d'autorisation.
    pub fn start(route: Route, settings: Settings, roster: Roster) -> Result<Self> {
        let shared = Arc::new(Shared {
            settings: Mutex::new(settings.clone()),
            ..Shared::default()
        });
        let (inner, wanted) = (Arc::clone(&shared), route.clone());
        let thread = std::thread::Builder::new()
            .name("canal".into())
            .spawn(move || {
                let result = autoreleasepool(|_| run(&wanted, &inner, &roster));
                inner.running.store(false, Ordering::Release);
                if let Err(e) = result {
                    *inner.failure.lock() = Some(format!("{e:#}"));
                }
            })
            .context("ouverture d'un canal")?;
        Ok(Self {
            route,
            settings,
            shared,
            thread,
        })
    }

    pub fn run(&self, on: bool) {
        if self.shared.wanted.swap(on, Ordering::AcqRel) != on {
            self.thread.thread().unpark();
        }
    }

    /// Provisoire.
    #[cfg(test)]
    pub fn describe(&self) -> String {
        format!(
            "{:?} tourne={} appels={} reçu={} crête={:.3} panne={:?}",
            self.route,
            self.is_running(),
            self.shared.beats.load(Ordering::Relaxed),
            self.has_heard(),
            f32::from_bits(self.shared.peak.load(Ordering::Relaxed)),
            self.failure()
        )
    }

    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Acquire)
    }

    pub fn has_heard(&self) -> bool {
        self.shared.heard.load(Ordering::Relaxed)
    }

    pub fn failure(&self) -> Option<String> {
        self.shared.failure.lock().clone()
    }

    pub fn tune(&mut self, settings: Settings) {
        if self.settings != settings {
            self.shared.settings.lock().clone_from(&settings);
            self.shared.fresh.store(true, Ordering::Release);
            self.settings = settings;
        }
    }

    pub fn peak(&self) -> f32 {
        f32::from_bits(self.shared.peak.swap(0, Ordering::Relaxed))
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.thread.thread().unpark();
    }

    /// Laisse à un flux qui se ferme le temps de rendre son son à l'application. Borné : une
    /// demande d'autorisation sans réponse retiendrait la fermeture de Memento.
    pub fn wait(&self, until: Instant) {
        while !self.thread.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Lane {
    /// Le thread ferme le flux et s'arrête seul, un instant plus tard.
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(route: &Route, shared: &Arc<Shared>, roster: &Roster) -> Result<()> {
    while !shared.stop.load(Ordering::Relaxed) {
        serve(route, shared, roster)?;
    }
    Ok(())
}

/// Ouvre le flux et le fait tourner jusqu'à l'arrêt demandé, ou jusqu'à ce qu'il soit à rouvrir.
fn serve(route: &Route, shared: &Arc<Shared>, roster: &Roster) -> Result<()> {
    /// Sans appel pendant ce temps, le flux est mort : mieux vaut rendre son son à
    /// l'application.
    const DEAD: Duration = Duration::from_secs(3);
    let mut stream = Stream::open(route, shared)?;
    let mut press = match &route.source {
        Source::App { process, .. } => {
            let pid = Property::new(*process, kAudioProcessPropertyPID, GLOBAL).get()?;
            Some(Press::new(roster.clone(), pid, stream.opened_at)?)
        }
        Source::Microphone(_) => None,
    };
    // Donne à l'enregistrement ce qui vient d'arriver, et dit s'il y en a un.
    let mut record = || -> Result<bool> {
        let channel = shared.settings.lock().channel;
        match (&mut press, channel) {
            (Some(press), Some(channel)) => press.run(&shared.tape, channel),
            _ => Ok(false),
        }
    };
    let mut last = (0, Instant::now());
    while !shared.stop.load(Ordering::Relaxed) {
        let wanted = shared.wanted.load(Ordering::Acquire);
        if wanted != stream.started {
            stream.switch(wanted)?;
            shared.running.store(false, Ordering::Release);
            last = (shared.beats.load(Ordering::Relaxed), Instant::now());
        }
        let mut pause = 200;
        if stream.started {
            let beats = shared.beats.load(Ordering::Relaxed);
            if beats != last.0 {
                last = (beats, Instant::now());
                shared.running.store(true, Ordering::Release);
            }
            ensure!(last.1.elapsed() < DEAD, "le son ne circule plus");
            pause = if shared.running.load(Ordering::Relaxed) {
                100
            } else {
                5
            };
        }
        if record()? {
            pause = pause.min(50);
        }
        // Un appel Bluetooth, par exemple, change la fréquence du casque.
        if stream.rate() != stream.opened_at {
            break;
        }
        std::thread::park_timeout(Duration::from_millis(pause));
    }
    // Une sortie débranchée ne répond plus : il n'y a alors rien à arrêter.
    let _ = stream.switch(false);
    record()?;
    Ok(())
}

/// Fonctions apparues avec macOS 14.2. Les chercher à l'exécution laisse Memento s'ouvrir sur
/// les versions plus anciennes.
struct Taps {
    create: CreateTap,
    destroy: DestroyTap,
}

type CreateTap = unsafe extern "C-unwind" fn(&CATapDescription, *mut Object) -> i32;
type DestroyTap = unsafe extern "C-unwind" fn(Object) -> i32;

fn taps() -> Option<&'static Taps> {
    static TAPS: OnceLock<Option<Taps>> = OnceLock::new();
    let found = TAPS.get_or_init(|| {
        let create = super::symbol(c"AudioHardwareCreateProcessTap")?;
        let destroy = super::symbol(c"AudioHardwareDestroyProcessTap")?;
        // SAFETY: signatures de AudioHardwareTapping.h.
        Some(unsafe {
            Taps {
                create: std::mem::transmute::<*mut c_void, CreateTap>(create),
                destroy: std::mem::transmute::<*mut c_void, DestroyTap>(destroy),
            }
        })
    });
    found.as_ref()
}

pub(crate) fn is_supported() -> bool {
    taps().is_some()
}

/// Prise sur une application.
struct Tap {
    object: Object,
    uid: String,
}

impl Tap {
    fn new(process: Object, taken: bool) -> Result<Self> {
        let taps = taps().context("macOS 14.2 nécessaire")?;
        let mut object = 0;
        // SAFETY: description complète et pointeur valide pendant l'appel.
        unsafe {
            let processes = NSArray::from_retained_slice(&[NSNumber::new_u32(process)]);
            let tap = CATapDescription::initStereoMixdownOfProcesses(
                CATapDescription::alloc(),
                &processes,
            );
            tap.setName(&NSString::from_str("Memento"));
            tap.setPrivate(true);
            tap.setMuteBehavior(if taken {
                CATapMuteBehavior::MutedWhenTapped
            } else {
                CATapMuteBehavior::Unmuted
            });
            check((taps.create)(&tap, &mut object), "capture de l'application")?;
            Ok(Self {
                object,
                uid: tap.UUID().UUIDString().to_string(),
            })
        }
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        if let Some(taps) = taps() {
            // SAFETY: prise créée par `new` et rendue une seule fois.
            unsafe { (taps.destroy)(self.object) };
        }
    }
}

/// Périphérique privé qui réunit la source et la sortie.
struct Aggregate(Object);

impl Aggregate {
    fn new(output: &str, tap: Option<&str>, microphone: Option<&str>) -> Result<Self> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let uid = format!("{OWN}{}-{count}", std::process::id());

        // La sortie donne l'horloge ; macOS y ajuste la source.
        let mut devices = vec![dictionary(&[(kAudioSubDeviceUIDKey, text(output))])];
        if let Some(microphone) = microphone.filter(|m| *m != output) {
            devices.push(dictionary(&[
                (kAudioSubDeviceUIDKey, text(microphone)),
                (kAudioSubDeviceDriftCompensationKey, number(1)),
            ]));
        }
        let taps: Vec<_> = tap
            .iter()
            .map(|uid| {
                dictionary(&[
                    (kAudioSubTapUIDKey, text(uid)),
                    (kAudioSubTapDriftCompensationKey, number(1)),
                ])
            })
            .collect();
        let mut entries = vec![
            (kAudioAggregateDeviceNameKey, text("Memento")),
            (kAudioAggregateDeviceUIDKey, text(&uid)),
            (kAudioAggregateDeviceMainSubDeviceKey, text(output)),
            (kAudioAggregateDeviceIsPrivateKey, number(1)),
            (kAudioAggregateDeviceIsStackedKey, number(0)),
            (kAudioAggregateDeviceSubDeviceListKey, list(&devices)),
        ];
        if !taps.is_empty() {
            // Memento ne démarre le flux que quand l'application joue : inutile d'attendre.
            entries.push((kAudioAggregateDeviceTapAutoStartKey, number(0)));
            entries.push((kAudioAggregateDeviceTapListKey, list(&taps)));
        }
        let description = dictionary(&entries);
        let mut object = 0;
        // SAFETY: NSDictionary et CFDictionary sont le même objet, de l'aveu d'Apple.
        let status = unsafe {
            AudioHardwareCreateAggregateDevice(
                &*Retained::as_ptr(&description).cast(),
                NonNull::from(&mut object),
            )
        };
        check(status, "création du canal")?;
        Ok(Self(object))
    }
}

impl Drop for Aggregate {
    fn drop(&mut self) {
        // SAFETY: périphérique créé par `new` et rendu une seule fois.
        unsafe { AudioHardwareDestroyAggregateDevice(self.0) };
    }
}

fn text(value: &str) -> Retained<AnyObject> {
    Retained::into_super(Retained::into_super(NSString::from_str(value)))
}

fn number(value: u32) -> Retained<AnyObject> {
    // SAFETY: tout NSNumber est un objet ordinaire.
    unsafe { Retained::cast_unchecked(NSNumber::new_u32(value)) }
}

fn list(items: &[Retained<AnyObject>]) -> Retained<AnyObject> {
    // SAFETY: tout NSArray est un objet ordinaire.
    unsafe { Retained::cast_unchecked(NSArray::from_retained_slice(items)) }
}

fn dictionary(entries: &[(&CStr, Retained<AnyObject>)]) -> Retained<AnyObject> {
    let keys: Vec<_> = entries
        .iter()
        .map(|(key, _)| NSString::from_str(&key.to_string_lossy()))
        .collect();
    let keys: Vec<&NSString> = keys.iter().map(|key| &**key).collect();
    let values: Vec<&AnyObject> = entries.iter().map(|(_, value)| &**value).collect();
    // SAFETY: tout NSDictionary est un objet ordinaire.
    unsafe { Retained::cast_unchecked(NSDictionary::from_slices(&keys, &values)) }
}

/// Flux ouvert. L'ordre des champs est celui de la fermeture : l'appel, le périphérique, puis la
/// prise, qui rend son son à l'application.
struct Stream {
    call: Call,
    device: Aggregate,
    _tap: Option<Tap>,
    started: bool,
    opened_at: f64,
}

impl Stream {
    fn open(route: &Route, shared: &Arc<Shared>) -> Result<Self> {
        let (tap, microphone) = match &route.source {
            Source::App { process, taken } => (Some(Tap::new(*process, *taken)?), None),
            Source::Microphone(id) => (None, Some(id.as_str())),
        };
        let uid = tap.as_ref().map(|tap| tap.uid.as_str());
        let device = Aggregate::new(&route.output, uid, microphone)?;
        let opened_at = ready(device.0)?;

        // Les entrées de la sortie viennent d'abord, celles de la source ensuite. Un casque a
        // souvent son micro : il ne faut ni l'écouter, ni même l'ouvrir.
        let inputs = Property::new(device.0, kAudioDevicePropertyStreams, INPUT);
        let inputs = inputs.objects()?.len();
        let useful = match microphone {
            None => 1,
            Some(id) => streams_of(id)?,
        };
        ensure!(useful > 0 && inputs >= useful, "source sans son");
        let outputs = hal::devices(OUTPUT)?;
        let output = outputs.iter().find(|(d, _)| d.id == route.output);
        let (_, output) = output.context("sortie débranchée")?;
        let stereo = hal::stereo_channels(*output, OUTPUT).map(|at| at.max(1) as usize - 1);
        let call = Call::new(
            device.0,
            Context {
                shared: Arc::clone(shared),
                settings: Settings::default(),
                trim: 0.0,
                processor: Processor::at(opened_at),
                rate: opened_at,
                block: Vec::with_capacity(8192),
                kept: tape::reel(),
                useful,
                stereo,
                plays: !matches!(route.source, Source::App { taken: false, .. }),
            },
        )?;
        call.use_last_inputs(inputs, useful)?;
        shared.fresh.store(true, Ordering::Release);
        Ok(Self {
            call,
            device,
            _tap: tap,
            started: false,
            opened_at,
        })
    }

    fn rate(&self) -> f64 {
        rate_of(self.device.0).unwrap_or(0.0)
    }

    fn switch(&mut self, on: bool) -> Result<()> {
        self.call.switch(on)?;
        self.started = on;
        Ok(())
    }
}

fn rate_of(device: Object) -> Result<f64> {
    Property::new(device, kAudioDevicePropertyNominalSampleRate, GLOBAL).get()
}

/// Un périphérique tout juste créé met un instant à trouver ses flux et son horloge.
fn ready(device: Object) -> Result<f64> {
    let streams = |scope| Property::new(device, kAudioDevicePropertyStreams, scope).objects();
    let start = Instant::now();
    loop {
        let complete = [INPUT, OUTPUT].map(|s| streams(s).is_ok_and(|list| !list.is_empty()));
        if let Ok(rate) = rate_of(device)
            && rate >= 8000.0
            && complete == [true; 2]
        {
            return Ok(rate);
        }
        ensure!(
            start.elapsed() < Duration::from_secs(2),
            "le canal ne s'ouvre pas"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn streams_of(microphone: &str) -> Result<usize> {
    let devices = hal::devices(INPUT)?;
    let device = devices.iter().find(|(device, _)| device.id == microphone);
    let (_, object) = device.context("micro débranché")?;
    let streams = Property::new(*object, kAudioDevicePropertyStreams, INPUT);
    Ok(streams.objects()?.len())
}

/// Inscription de `process` auprès d'un périphérique.
struct Call {
    device: Object,
    id: AudioDeviceIOProcID,
    context: *mut Context,
}

impl Call {
    fn new(device: Object, context: Context) -> Result<Self> {
        let context = Box::into_raw(Box::new(context));
        let mut id: AudioDeviceIOProcID = None;
        // SAFETY: `context` vit jusqu'à la désinscription, dans Drop.
        let status = unsafe {
            AudioDeviceCreateIOProcID(
                device,
                Some(process),
                context.cast(),
                NonNull::from(&mut id),
            )
        };
        let call = Self {
            device,
            id,
            context,
        };
        check(status, "ouverture du canal")?;
        Ok(call)
    }

    /// N'ouvre que les `useful` dernières entrées sur `count`.
    fn use_last_inputs(&self, count: usize, useful: usize) -> Result<()> {
        if count == useful {
            return Ok(());
        }
        let id = self.id.context("canal sans appel")?;
        // Structure de taille variable : un pointeur, un nombre, puis un nombre par flux.
        const COUNT: usize = offset_of!(AudioHardwareIOProcStreamUsage, mNumberStreams);
        const FLAGS: usize = offset_of!(AudioHardwareIOProcStreamUsage, mStreamIsOn);
        let size = FLAGS + count * size_of::<u32>();
        let mut usage = vec![0u64; size.div_ceil(size_of::<u64>())];
        let start = usage.as_mut_ptr().cast::<u8>();
        // SAFETY: tout est écrit dans `usage`, aligné sur 8 octets et assez grand.
        unsafe {
            start.cast::<*const c_void>().write(id as *const c_void);
            start.add(COUNT).cast::<u32>().write(count as u32);
            for index in 0..count {
                let on = u32::from(index >= count - useful);
                start.add(FLAGS).cast::<u32>().add(index).write(on);
            }
        }
        Property::new(self.device, kAudioDevicePropertyIOProcStreamUsage, INPUT)
            .set_raw(usage.as_slice(), size)
            .context("choix de l'entrée")
    }

    fn switch(&self, on: bool) -> Result<()> {
        // SAFETY: appel inscrit par `new` sur ce périphérique.
        let status = unsafe {
            if on {
                AudioDeviceStart(self.device, self.id)
            } else {
                AudioDeviceStop(self.device, self.id)
            }
        };
        check(status, "mise en route du canal")
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        // SAFETY: AudioDeviceStop attend la fin de l'appel en cours, et plus aucun ne vient
        // après la désinscription : `context` n'est alors plus à personne d'autre.
        unsafe {
            if self.id.is_some() {
                AudioDeviceStop(self.device, self.id);
                AudioDeviceDestroyIOProcID(self.device, self.id);
            }
            drop(Box::from_raw(self.context));
        }
    }
}

/// Ce dont `process` a besoin. Lui seul y touche.
struct Context {
    shared: Arc<Shared>,
    settings: Settings,
    /// Volume propre appliqué au dernier tampon.
    trim: f32,
    processor: Processor,
    rate: f64,
    block: Vec<Frame>,
    /// Son qui n'a pas encore pu être donné à l'enregistrement.
    kept: Vec<Frame>,
    /// Nombre d'entrées de la source : les dernières.
    useful: usize,
    stereo: [usize; 2],
    /// Le son traité ressort ; sinon il est seulement mesuré.
    plays: bool,
}

impl Context {
    fn run(
        &mut self,
        start: &AudioTimeStamp,
        inputs: &[Plane<&[f32]>],
        outputs: &mut [Plane<&mut [f32]>],
    ) {
        // Ne jamais attendre ici : un verrou pris ailleurs repousse les réglages d'un tampon.
        if self.shared.fresh.load(Ordering::Acquire)
            && let Some(settings) = self.shared.settings.try_lock()
        {
            self.settings.clone_from(&settings);
            self.shared.fresh.store(false, Ordering::Release);
        }
        let source = &inputs[inputs.len().saturating_sub(self.useful)..];
        planes::read(source, &mut self.block);
        if dsp::peak(&self.block) > 0.0 {
            self.shared.heard.store(true, Ordering::Relaxed);
        }
        let mut late = 0;
        if self.plays {
            // Zéro est réservé par `ramp` à un volume jamais posé.
            let trim = self.settings.trim.max(1e-7);
            dsp::ramp(&mut self.block, &mut self.trim, trim);
            let effects = self.settings.effects.iter();
            self.processor
                .run(&mut self.block, effects, self.settings.volume);
            planes::write(outputs, &self.block, self.stereo);
            late = self.processor.latency();
        } else {
            planes::write(outputs, &[], self.stereo);
        }
        let end = hal::end_of(start, self.block.len(), self.rate);
        let tape = &self.shared.tape;
        tape.record(&mut self.kept, &self.block, end, late);
        // Les bits de deux f32 positifs se rangent dans le même ordre que leurs valeurs.
        let peak = dsp::peak(&self.block).to_bits();
        self.shared.peak.fetch_max(peak, Ordering::Relaxed);
        self.shared.beats.fetch_add(1, Ordering::Relaxed);
    }
}

/// Appelée par macOS sur son thread audio, à chaque tampon.
unsafe extern "C-unwind" fn process(
    _device: Object,
    _now: NonNull<AudioTimeStamp>,
    input: NonNull<AudioBufferList>,
    input_time: NonNull<AudioTimeStamp>,
    output: NonNull<AudioBufferList>,
    _output_time: NonNull<AudioTimeStamp>,
    context: *mut c_void,
) -> i32 {
    /// Plus de flux qu'aucun périphérique n'en a : évite toute allocation ici.
    const MOST: usize = 64;
    // SAFETY: `context` est celui de `Call::new`, et macOS n'appelle qu'une fois à la fois. Les
    // tampons, en f32 entrelacés, ont la taille annoncée et sont à nous le temps de l'appel ; un
    // flux fermé a un pointeur nul.
    unsafe {
        let context = &mut *context.cast::<Context>();
        let mut inputs: [Plane<&[f32]>; MOST] = std::array::from_fn(|_| Plane::default());
        let mut heard = 0;
        for (plane, buffer) in inputs.iter_mut().zip(buffers(input)) {
            plane.channels = buffer.mNumberChannels as usize;
            if !buffer.mData.is_null() {
                plane.samples = std::slice::from_raw_parts(buffer.mData.cast(), samples(buffer));
            }
            heard += 1;
        }
        let mut outputs: [Plane<&mut [f32]>; MOST] = std::array::from_fn(|_| Plane::default());
        let mut played = 0;
        for (plane, buffer) in outputs.iter_mut().zip(buffers(output)) {
            plane.channels = buffer.mNumberChannels as usize;
            if !buffer.mData.is_null() {
                let count = samples(buffer);
                plane.samples = std::slice::from_raw_parts_mut(buffer.mData.cast(), count);
            }
            played += 1;
        }
        context.run(
            input_time.as_ref(),
            &inputs[..heard],
            &mut outputs[..played],
        );
    }
    0
}

fn samples(buffer: &AudioBuffer) -> usize {
    buffer.mDataByteSize as usize / size_of::<f32>()
}

/// # Safety
/// `list` doit venir de macOS : elle porte alors autant de tampons qu'elle en annonce.
unsafe fn buffers<'a>(list: NonNull<AudioBufferList>) -> &'a [AudioBuffer] {
    let list = list.as_ptr();
    // SAFETY: garanti par l'appelant. Le tableau dépasse la taille déclarée de la structure : il
    // faut passer par son adresse, pas par le champ.
    unsafe {
        let count = (*list).mNumberBuffers as usize;
        std::slice::from_raw_parts((&raw const (*list).mBuffers).cast(), count)
    }
}

/// Niveau reçu d'un périphérique d'entrée, sans rien rejouer.
#[cfg(test)]
pub(super) struct Meter {
    shared: Arc<Shared>,
    _call: Call,
}

#[cfg(test)]
impl Meter {
    pub fn open(device: Object) -> Result<Self> {
        let shared = Arc::new(Shared::default());
        let context = Context {
            shared: Arc::clone(&shared),
            settings: Settings::default(),
            trim: 0.0,
            processor: Processor::new(),
            rate: 48_000.0,
            block: Vec::new(),
            kept: Vec::new(),
            useful: 1,
            stereo: [0, 1],
            plays: false,
        };
        let call = Call::new(device, context)?;
        call.switch(true)?;
        Ok(Self {
            shared,
            _call: call,
        })
    }

    /// Provisoire : appels et crête en 400 ms.
    pub fn try_level(&self) -> (u32, f32) {
        let beats = self.shared.beats.load(Ordering::Relaxed);
        self.shared.peak.store(0, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(400));
        (
            self.shared.beats.load(Ordering::Relaxed) - beats,
            f32::from_bits(self.shared.peak.load(Ordering::Relaxed)),
        )
    }

    /// Crête des 400 ms qui viennent.
    pub fn level(&self) -> f32 {
        let beats = self.shared.beats.load(Ordering::Relaxed);
        self.shared.peak.store(0, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(400));
        // Un silence n'en est un que si macOS a bien donné du son à mesurer.
        assert_ne!(
            beats,
            self.shared.beats.load(Ordering::Relaxed),
            "écoute interrompue"
        );
        f32::from_bits(self.shared.peak.load(Ordering::Relaxed))
    }
}
