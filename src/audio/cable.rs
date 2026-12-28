//! Périphériques que Memento ajoute à Windows : une sortie par canal, et un micro.
//!
//! Le pilote (voir `crate::driver`) ne touche pas au son : il prête à Windows et à Memento un
//! même morceau de mémoire. Memento y tient le rôle de la carte son. Toutes les 10 ms, il prend
//! ce que Windows a écrit, dépose ce que Windows doit lire, avance la position et le signale.
//! Les périphériques disparaissent avec Memento, même s'il s'arrête brutalement.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering, fence};
use std::thread::JoinHandle;

use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
};
use windows::Win32::Media::Audio::IMMDevice;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Com::STGM_READ;
use windows::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, SetEvent, SetWaitableTimer,
    TIMER_ALL_ACCESS, WaitForMultipleObjects, WaitForSingleObject,
};

use windows::core::GUID;

use super::dsp::Frame;
use super::tap::{Priority, Ready};
use crate::config::ChannelId;
use crate::driver;
use crate::media::SAMPLE_RATE;
use crate::system::{self, TICKS_PER_SECOND};

/// Trames échangées à chaque tour : 10 ms, le rythme du moteur audio de Windows.
const PERIOD: usize = SAMPLE_RATE as usize / 100;
const PERIOD_TICKS: i64 = TICKS_PER_SECOND / 100;
const SAMPLE_BYTES: usize = size_of::<i32>();
/// Mémoire du pilote, rendue par blocs de 64 Ko à chaque ouverture d'un périphérique.
const MEMORY: u32 = 4 * 65_536;

/// Demandes du pilote, d'après son `docs/behavior.md`, annexe A.
const SET_LAYOUT: u32 = 0x0022_C007;
const CREATE_ENDPOINT: u32 = 0x0022_C00B;
const WAIT_EVENTS: u32 = 0x0022_C00C;

#[repr(C)]
struct LayoutRequest {
    buffer_size: u32,
    period_size: u32,
    sample_rate: u32,
    sample_size: u32,
    minimum_periods: u32,
}

#[repr(C)]
#[derive(Default)]
struct LayoutReply {
    address: u64,
    size: u32,
    registers: u32,
}

#[repr(C)]
struct EndpointRequest {
    kind: u32,
    index: u32,
    channels: u32,
    id: [u16; 64],
    name: [u16; 64],
}

/// Événement par lequel Windows veut être prévenu, et pour quelle ouverture du périphérique.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct EventRecord {
    handle: u64,
    generation: u32,
    index: u32,
}

/// État d'un périphérique, partagé avec le pilote et avec Windows.
#[repr(C)]
struct Register {
    /// Bit 0 : ouvert et en marche. Le reste change à chaque ouverture.
    generation: AtomicU32,
    position: AtomicU32,
    _reserved: u32,
    offset: AtomicU32,
    size: AtomicU32,
    notifications: AtomicU32,
    channels: AtomicU32,
}

const _: () = assert!(size_of::<Register>() == 28 && size_of::<EndpointRequest>() == 268);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Direction {
    /// Les applications y jouent, Memento écoute.
    Playback,
    /// Memento y parle, les applications écoutent.
    Recording,
}

/// Périphérique voulu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Wanted {
    pub channel: ChannelId,
    pub name: String,
}

impl Wanted {
    fn direction(&self) -> Direction {
        if self.channel == ChannelId::MIC {
            Direction::Recording
        } else {
            Direction::Playback
        }
    }
}

/// Identifiant sous lequel Windows range ce périphérique, d'un lancement à l'autre.
pub(super) fn identifier(channel: ChannelId) -> String {
    format!("{}.{}", system::instance_name().to_lowercase(), channel.0)
}

/// Canal auquel appartient un périphérique, si c'est l'un des nôtres.
pub(super) fn channel_of(device: &IMMDevice) -> Option<ChannelId> {
    /// Propriété où le pilote range l'identifiant.
    const IDENTIFIER: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xf4b15b6f_8c3f_48b6_a115_42fde19ef05b),
        pid: 0,
    };
    // SAFETY: appels COM standard ; la valeur rendue est libérée par son Drop.
    let value = unsafe {
        device
            .OpenPropertyStore(STGM_READ)
            .ok()?
            .GetValue(&IDENTIFIER)
    };
    let value = value.ok()?.to_string();
    let (instance, channel) = value.rsplit_once('.')?;
    let own = instance == system::instance_name().to_lowercase();
    own.then(|| channel.parse().ok().map(ChannelId))?
}

/// Son en route entre un périphérique et le flux qui le traite.
pub(super) struct Pipe {
    frames: Mutex<VecDeque<Frame>>,
    filled: Ready,
    /// Numéro du flux branché à l'autre bout, zéro s'il n'y en a pas.
    attached: AtomicU32,
    /// Dernier numéro donné.
    plugs: AtomicU32,
    /// Dernier instant où une application se servait du périphérique.
    used: AtomicI64,
}

impl Pipe {
    /// Au-delà, le plus ancien est perdu : 100 ms.
    pub const CAPACITY: usize = PERIOD * 10;
    /// Le flux reste ouvert un peu après la dernière application : un son suivi d'un autre
    /// n'attend pas.
    const LINGER: i64 = 3 * TICKS_PER_SECOND;

    fn new() -> Result<Self> {
        Ok(Self {
            frames: Mutex::new(VecDeque::with_capacity(Self::CAPACITY + PERIOD)),
            filled: Ready::new()?,
            attached: AtomicU32::new(0),
            plugs: AtomicU32::new(0),
            used: AtomicI64::new(i64::MIN / 2),
        })
    }

    pub fn is_used(&self) -> bool {
        system::now_ticks() - self.used.load(Ordering::Relaxed) < Self::LINGER
    }

    fn push(&self, block: &[Frame]) {
        let mut frames = self.frames.lock();
        frames.extend(block);
        let excess = frames.len().saturating_sub(Self::CAPACITY);
        frames.drain(..excess);
    }

    /// Remplit un tour complet, de silence s'il manque du son.
    fn fill(&self, block: &mut [Frame; PERIOD]) {
        let mut frames = self.frames.lock();
        for frame in block {
            *frame = frames.pop_front().unwrap_or_default();
        }
    }
}

impl std::fmt::Debug for Pipe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pipe").finish_non_exhaustive()
    }
}

/// Deux conduits ne sont égaux que s'il s'agit du même.
impl PartialEq for Pipe {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for Pipe {}

/// Bout du conduit tenu par un flux. Le dernier branché remplace le précédent, qui peut mettre
/// un moment à s'arrêter.
pub(super) struct Plug {
    pipe: Arc<Pipe>,
    number: u32,
}

impl Plug {
    pub fn new(pipe: Arc<Pipe>) -> Self {
        let number = pipe
            .plugs
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1)
            .max(1);
        pipe.frames.lock().clear();
        pipe.attached.store(number, Ordering::Release);
        Self { pipe, number }
    }

    fn is_current(&self) -> bool {
        self.pipe.attached.load(Ordering::Acquire) == self.number
    }

    pub fn len(&self) -> usize {
        self.pipe.frames.lock().len()
    }

    pub fn push(&self, block: &[Frame]) {
        if self.is_current() {
            self.pipe.push(block);
        }
    }

    /// Prend tout ce qui est arrivé, après l'avoir attendu au plus `milliseconds`.
    pub fn take(&self, block: &mut Vec<Frame>, milliseconds: u32) {
        self.pipe.filled.wait(milliseconds);
        block.clear();
        if self.is_current() {
            block.extend(self.pipe.frames.lock().drain(..));
        }
    }
}

impl Drop for Plug {
    fn drop(&mut self) {
        let _ = self.pipe.attached.compare_exchange(
            self.number,
            0,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
    }
}

/// Fichier par lequel on parle au pilote.
struct Control(HANDLE);

// SAFETY: un handle de fichier s'utilise depuis n'importe quel thread.
unsafe impl Send for Control {}

impl Control {
    fn open() -> Result<Self> {
        let path = driver::control_path().context("pilote audio absent")?;
        // SAFETY: chemin terminé par zéro ; le handle est fermé par Drop.
        let handle = unsafe {
            CreateFileW(
                &path,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        };
        Ok(Self(handle.context("ouverture du pilote audio")?))
    }

    /// Envoie une demande et attend sa réponse.
    fn ask<I, O>(&self, code: u32, input: &I, output: Option<&mut O>) -> Result<()> {
        let done = Ready::new()?;
        let mut pending = OVERLAPPED {
            hEvent: done.handle(),
            ..Default::default()
        };
        let size = output.as_ref().map_or(0, |_| size_of::<O>() as u32);
        let output = output.map(|o| std::ptr::from_mut(o).cast::<c_void>());
        let mut written = 0;
        // SAFETY: les tampons ont la taille annoncée et vivent jusqu'à la réponse, attendue ici.
        unsafe {
            let sent = DeviceIoControl(
                self.0,
                code,
                Some(std::ptr::from_ref(input).cast()),
                size_of::<I>() as u32,
                output,
                size,
                None,
                Some(&mut pending),
            );
            match sent {
                Ok(()) => Ok(()),
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    GetOverlappedResult(self.0, &pending, &mut written, true)
                }
                Err(e) => Err(e),
            }
        }
        .context("réponse du pilote audio")
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        // SAFETY: handle ouvert par `open`. Le pilote retire alors le périphérique.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Attente des événements de Windows, toujours en cours tant que le périphérique existe.
struct Bell {
    /// Adresses fixes : le pilote y écrit quand il répond.
    state: Box<(OVERLAPPED, [EventRecord; 8])>,
    done: Arc<Ready>,
    waiting: bool,
}

// SAFETY: les pointeurs d'OVERLAPPED ne servent qu'au noyau ; un seul thread s'en sert à la fois.
unsafe impl Send for Bell {}

/// Un périphérique et la mémoire qu'il partage avec Windows.
struct Socket {
    wanted: Wanted,
    pipe: Arc<Pipe>,
    bell: Bell,
    /// Début de la mémoire partagée, valable tant que `control` est ouvert.
    memory: *mut u8,
    registers: usize,
    /// Événement à déclencher, et l'ouverture à laquelle il appartient.
    event: Option<(u32, HANDLE)>,
    /// Début de l'attente d'un flux prêt à l'autre bout.
    held: Option<i64>,
    // Fermé en dernier.
    control: Control,
}

// SAFETY: la mémoire partagée reste en place pendant toute la vie de `control`, et un seul thread
// se sert du périphérique à la fois.
unsafe impl Send for Socket {}

impl Socket {
    /// Attente au plus d'un flux prêt à jouer : le début d'un son n'est pas perdu.
    const HOLD: i64 = TICKS_PER_SECOND / 2;

    fn open(wanted: Wanted, id: &str) -> Result<Self> {
        let control = Control::open()?;
        let request = LayoutRequest {
            buffer_size: MEMORY,
            period_size: (PERIOD * SAMPLE_BYTES) as u32,
            sample_rate: SAMPLE_RATE,
            sample_size: SAMPLE_BYTES as u32,
            minimum_periods: 2,
        };
        let mut layout = LayoutReply::default();
        control.ask(SET_LAYOUT, &request, Some(&mut layout))?;
        ensure!(
            layout.address != 0 && layout.registers >= MEMORY && layout.size > layout.registers,
            "réponse inattendue du pilote audio"
        );
        let request = EndpointRequest {
            kind: match wanted.direction() {
                Direction::Recording => 1,
                Direction::Playback => 2,
            },
            index: 0,
            channels: 2,
            id: wide(id),
            name: wide(&wanted.name),
        };
        control.ask::<_, ()>(CREATE_ENDPOINT, &request, None)?;
        let mut socket = Self {
            wanted,
            pipe: Arc::new(Pipe::new()?),
            bell: Bell {
                state: Box::default(),
                done: Arc::new(Ready::new()?),
                waiting: false,
            },
            memory: layout.address as *mut u8,
            registers: layout.registers as usize,
            event: None,
            held: None,
            control,
        };
        socket.listen();
        Ok(socket)
    }

    fn register(&self) -> &Register {
        // SAFETY: le pilote place la fiche du périphérique 0 à cet endroit, aligné sur une page.
        unsafe { &*self.memory.add(self.registers).cast::<Register>() }
    }

    fn is_running(&self) -> bool {
        self.register().generation.load(Ordering::Acquire) & 1 != 0
    }

    /// Relève les événements arrivés, et redemande les suivants.
    fn listen(&mut self) {
        // Chaque réponse vide en annonce une pleine ; la borne évite de tourner sans fin.
        for _ in 0..16 {
            if self.bell.waiting {
                let mut bytes = 0;
                // SAFETY: demande lancée plus bas avec ce même OVERLAPPED, qui n'a pas bougé.
                let answer = unsafe {
                    GetOverlappedResultEx(self.control.0, &self.bell.state.0, &mut bytes, 0, false)
                };
                match answer {
                    Ok(()) => self.keep(bytes as usize / size_of::<EventRecord>()),
                    Err(e) if e.code() == ERROR_IO_INCOMPLETE.to_hresult() => return,
                    // Refus du pilote : la demande est terminée, une autre la remplace.
                    Err(_) => {}
                }
                self.bell.waiting = false;
            }
            self.bell.state.0 = OVERLAPPED {
                hEvent: self.bell.done.handle(),
                ..Default::default()
            };
            let (pending, records) = &mut *self.bell.state;
            // SAFETY: tampons à adresse fixe, gardés par `bell` jusqu'à la réponse ou l'annulation.
            let sent = unsafe {
                DeviceIoControl(
                    self.control.0,
                    WAIT_EVENTS,
                    None,
                    0,
                    Some(records.as_mut_ptr().cast()),
                    size_of_val(records) as u32,
                    None,
                    Some(pending),
                )
            };
            match sent {
                Ok(()) => self.bell.waiting = true,
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    self.bell.waiting = true;
                    return;
                }
                Err(_) => return,
            }
        }
    }

    fn keep(&mut self, count: usize) {
        let records = self.bell.state.1;
        for record in records.iter().take(count) {
            let handle = HANDLE(record.handle as *mut c_void);
            if let Some((_, old)) = self.event.replace((record.generation >> 1, handle)) {
                // SAFETY: handle reçu du pilote et fermé une seule fois.
                let _ = unsafe { CloseHandle(old) };
            }
        }
    }

    /// Un tour de 10 ms.
    fn turn(&mut self, now: i64) {
        let register = self.register();
        let generation = register.generation.load(Ordering::Acquire);
        if generation & 1 == 0 {
            self.held = None;
            return;
        }
        self.pipe.used.store(now, Ordering::Relaxed);
        let attached = self.pipe.attached.load(Ordering::Acquire) != 0;
        if !attached && now - *self.held.get_or_insert(now) < Self::HOLD {
            return;
        }
        let register = self.register();
        let position = register.position.load(Ordering::Relaxed) as usize;
        let offset = register.offset.load(Ordering::Relaxed) as usize;
        let size = register.size.load(Ordering::Relaxed) as usize;
        let halves = register.notifications.load(Ordering::Relaxed) == 2;
        let channels = register.channels.load(Ordering::Relaxed) as usize;
        fence(Ordering::Acquire);
        let still = |r: &Register| r.generation.load(Ordering::Relaxed) == generation;
        // Une application peut écrire dans cette mémoire : rien n'y est cru sur parole.
        let Some(span) = Span::check(position, offset, size, channels, self.registers) else {
            return;
        };
        if !still(register) {
            return;
        }
        let mut block = [Frame::default(); PERIOD];
        match self.wanted.direction() {
            Direction::Playback => {
                // SAFETY: `span` est contenu dans la zone de son de la mémoire partagée.
                unsafe { span.read(self.memory, &mut block) };
                fence(Ordering::Acquire);
                if !still(self.register()) {
                    return;
                }
                if attached {
                    self.pipe.push(&block);
                    self.pipe.filled.set();
                }
            }
            Direction::Recording => {
                self.pipe.fill(&mut block);
                // SAFETY: idem.
                unsafe { span.write(self.memory, &block) };
            }
        }
        let next = (position + span.bytes()) % size;
        self.register()
            .position
            .store(next as u32, Ordering::Release);
        let middle = halves && position < size / 2 && position + span.bytes() >= size / 2;
        if (next < position || next == 0 || middle)
            && let Some((owner, event)) = self.event
            && owner == generation >> 1
        {
            // SAFETY: handle reçu du pilote, encore ouvert.
            let _ = unsafe { SetEvent(event) };
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        // SAFETY: l'annulation est attendue : le pilote n'écrira plus dans `bell`.
        unsafe {
            if self.bell.waiting {
                let _ = CancelIoEx(self.control.0, Some(&self.bell.state.0));
                let mut bytes = 0;
                let _ = GetOverlappedResult(self.control.0, &self.bell.state.0, &mut bytes, true);
                self.bell.waiting = false;
                self.keep(bytes as usize / size_of::<EventRecord>());
            }
            if let Some((_, event)) = self.event.take() {
                let _ = CloseHandle(event);
            }
        }
    }
}

/// Texte terminé par zéro, coupé s'il ne tient pas.
fn wide(text: &str) -> [u16; 64] {
    let mut wide = [0; 64];
    let mut length = 0;
    for letter in text.chars() {
        let mut units = [0; 2];
        let units = letter.encode_utf16(&mut units);
        if length + units.len() > 63 {
            break;
        }
        wide[length..length + units.len()].copy_from_slice(units);
        length += units.len();
    }
    wide
}

/// Part du tampon de Windows à échanger pendant un tour.
#[derive(Debug, PartialEq, Eq)]
struct Span {
    offset: usize,
    size: usize,
    position: usize,
    channels: usize,
}

impl Span {
    /// Refuse ce qui sortirait de la zone de son, longue de `limit` octets.
    fn check(
        position: usize,
        offset: usize,
        size: usize,
        channels: usize,
        limit: usize,
    ) -> Option<Self> {
        let frame = channels * SAMPLE_BYTES;
        let valid = (1..=2).contains(&channels)
            && size >= PERIOD * frame
            && size.is_multiple_of(frame)
            && position < size
            && position.is_multiple_of(frame)
            && offset.is_multiple_of(SAMPLE_BYTES)
            && offset.checked_add(size).is_some_and(|end| end <= limit);
        valid.then_some(Self {
            offset,
            size,
            position,
            channels,
        })
    }

    fn bytes(&self) -> usize {
        PERIOD * self.channels * SAMPLE_BYTES
    }

    /// Emplacement de la trame `index` de ce tour.
    fn at(&self, index: usize) -> usize {
        self.offset + (self.position + index * self.channels * SAMPLE_BYTES) % self.size
    }

    /// # Safety
    /// `memory` doit être la mémoire partagée pour laquelle `check` a accepté ce passage.
    unsafe fn read(&self, memory: *const u8, block: &mut [Frame; PERIOD]) {
        for (index, frame) in block.iter_mut().enumerate() {
            // SAFETY: dans la zone vérifiée, et aligné sur un échantillon.
            unsafe {
                let samples = memory.add(self.at(index)).cast::<i32>();
                let left = to_float(samples.read_volatile());
                let right = match self.channels {
                    1 => left,
                    _ => to_float(samples.add(1).read_volatile()),
                };
                *frame = [left, right];
            }
        }
    }

    /// # Safety
    /// Comme `read`.
    unsafe fn write(&self, memory: *mut u8, block: &[Frame; PERIOD]) {
        for (index, [left, right]) in block.iter().enumerate() {
            // SAFETY: idem.
            unsafe {
                let samples = memory.add(self.at(index)).cast::<i32>();
                if self.channels == 1 {
                    samples.write_volatile(to_integer((left + right) / 2.0));
                } else {
                    samples.write_volatile(to_integer(*left));
                    samples.add(1).write_volatile(to_integer(*right));
                }
            }
        }
    }
}

fn to_float(sample: i32) -> f32 {
    (f64::from(sample) / 2_147_483_648.0) as f32
}

fn to_integer(sample: f32) -> i32 {
    // La conversion s'arrête d'elle-même aux bornes.
    (f64::from(sample) * 2_147_483_648.0) as i32
}

/// Minuterie précise au dixième de milliseconde, sans presser celle de tout Windows.
struct Timer(HANDLE);

// SAFETY: une minuterie s'utilise depuis n'importe quel thread.
unsafe impl Send for Timer {}

impl Timer {
    fn new() -> Result<Self> {
        // SAFETY: création sans nom ; le handle est fermé par Drop.
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        };
        Ok(Self(handle.context("minuterie du son")?))
    }

    fn sleep(&self, ticks: i64) {
        // Une durée négative part de maintenant.
        let due = -ticks.max(1);
        // SAFETY: handle valide, durée locale.
        unsafe {
            if SetWaitableTimer(self.0, &due, 0, None, None, false).is_ok() {
                WaitForSingleObject(self.0, 100);
            }
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        // SAFETY: handle créé par `new` et fermé une seule fois.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct Shared {
    /// Début des identifiants, propre à cette instance de Memento.
    instance: String,
    sockets: Mutex<Vec<Socket>>,
    /// La liste a changé, ou il faut s'arrêter.
    changed: Ready,
    stop: AtomicBool,
}

/// Les périphériques de Memento et le thread qui les anime.
pub(super) struct Cable {
    shared: Arc<Shared>,
    clock: Option<JoinHandle<()>>,
}

impl Cable {
    pub fn new() -> Result<Self> {
        Self::named(system::instance_name().to_lowercase())
    }

    pub fn named(instance: String) -> Result<Self> {
        let shared = Arc::new(Shared {
            instance,
            sockets: Mutex::new(Vec::new()),
            changed: Ready::new()?,
            stop: AtomicBool::new(false),
        });
        let inner = Arc::clone(&shared);
        let timer = Timer::new()?;
        let clock = std::thread::Builder::new()
            .name("câble".into())
            .spawn(move || turn_forever(&inner, &timer))
            .context("démarrage des périphériques")?;
        Ok(Self {
            shared,
            clock: Some(clock),
        })
    }

    /// Ajoute ce qui manque et retire ce qui est en trop. Un nom ne vaut qu'à la toute première
    /// création : `policy::set_name` le change ensuite. Prend jusqu'à une seconde par
    /// périphérique : à appeler hors du mixeur.
    pub fn arrange(&self, wanted: &[Wanted]) -> Result<()> {
        let gone: Vec<Socket> = {
            let mut sockets = self.shared.sockets.lock();
            let (kept, gone) = std::mem::take(&mut *sockets)
                .into_iter()
                .partition(|s| wanted.iter().any(|w| w.channel == s.wanted.channel));
            *sockets = kept;
            gone
        };
        drop(gone);
        for wanted in wanted {
            let exists = |s: &Socket| s.wanted.channel == wanted.channel;
            if self.shared.sockets.lock().iter().any(exists) {
                continue;
            }
            let id = format!("{}.{}", self.shared.instance, wanted.channel.0);
            let socket = Socket::open(wanted.clone(), &id)
                .with_context(|| format!("création de « {} »", wanted.name))?;
            self.shared.sockets.lock().push(socket);
            self.shared.changed.set();
        }
        Ok(())
    }

    pub fn pipe(&self, channel: ChannelId) -> Option<Arc<Pipe>> {
        let sockets = self.shared.sockets.lock();
        let socket = sockets.iter().find(|s| s.wanted.channel == channel)?;
        Some(Arc::clone(&socket.pipe))
    }
}

impl Drop for Cable {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.changed.set();
        if let Some(clock) = self.clock.take() {
            let _ = clock.join();
        }
    }
}

fn turn_forever(shared: &Shared, timer: &Timer) {
    let _priority = Priority::raise();
    let mut next = system::now_ticks();
    while !shared.stop.load(Ordering::Relaxed) {
        let running = {
            let mut sockets = shared.sockets.lock();
            for socket in sockets.iter_mut() {
                socket.listen();
            }
            sockets.iter().any(Socket::is_running)
        };
        if !running {
            rest(shared);
            next = system::now_ticks();
            continue;
        }
        let now = system::now_ticks();
        // Après une mise en veille ou un long blocage, le temps perdu ne se rattrape pas.
        if now - next > 10 * PERIOD_TICKS {
            next = now;
        }
        if now >= next {
            for socket in shared.sockets.lock().iter_mut() {
                socket.turn(now);
            }
            next += PERIOD_TICKS;
        }
        let left = next - system::now_ticks();
        if left > 0 {
            timer.sleep(left);
        }
    }
}

/// Dort tant que personne ne se sert des périphériques. Windows réveille le thread en en ouvrant
/// un ; le regard de temps en temps est pour les programmes qui s'en passent.
fn rest(shared: &Shared) {
    let bells: Vec<Arc<Ready>> = {
        let sockets = shared.sockets.lock();
        sockets.iter().map(|s| Arc::clone(&s.bell.done)).collect()
    };
    let changed = std::iter::once(shared.changed.handle());
    // Windows n'en attend pas plus de 64.
    let handles: Vec<HANDLE> = changed
        .chain(bells.iter().map(|b| b.handle()))
        .take(64)
        .collect();
    // SAFETY: `bells` et `shared` gardent ces événements ouverts pendant l'attente.
    unsafe { WaitForMultipleObjects(&handles, false, 100) };
}

#[cfg(test)]
pub(super) mod tests {
    use std::time::{Duration, Instant};

    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance};

    use super::*;
    use crate::audio::policy;
    use crate::audio::tap::process_loopback;
    use crate::system::ComGuard;

    const NOTE: f32 = 440.0;

    pub(in crate::audio) fn note(at: usize) -> Frame {
        [(at as f32 * NOTE * std::f32::consts::TAU / SAMPLE_RATE as f32).sin() * 0.5; 2]
    }

    /// Part du son qui est bien la note jouée, de 0 à 1, et son niveau.
    pub(in crate::audio) fn likeness(sound: &[Frame]) -> (f32, f32) {
        let (mut sine, mut cosine, mut power) = (0.0, 0.0, 0.0);
        for (at, [left, _]) in sound.iter().enumerate() {
            let turn = at as f64 * f64::from(NOTE) * std::f64::consts::TAU / f64::from(SAMPLE_RATE);
            let left = f64::from(*left);
            sine += left * turn.sin();
            cosine += left * turn.cos();
            power += left * left;
        }
        let count = sound.len() as f64;
        let level = 2.0 * (sine * sine + cosine * cosine).sqrt() / count;
        let share = level * level / 2.0 / (power / count).max(1e-12);
        (share as f32, level as f32)
    }

    /// Enregistre le son d'un processus, comme le font les clips.
    pub(in crate::audio) fn record(process: u32) -> IAudioClient {
        let mode = PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE;
        let client = process_loopback(process, mode).expect("capture");
        let format = crate::audio::lane::format();
        // SAFETY: séquence WASAPI documentée, format valide pendant l'appel.
        unsafe {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    TICKS_PER_SECOND,
                    0,
                    &format,
                    None,
                )
                .expect("capture");
            client.Start().expect("capture");
        }
        client
    }

    /// Trames enregistrées depuis la dernière fois, et leur crête.
    pub(in crate::audio) fn recorded(recorder: &IAudioClient) -> (u32, f32) {
        let (mut frames, mut peak) = (0, 0.0f32);
        // SAFETY: les tampons lus sont bornés par le nombre de trames annoncé, puis rendus.
        unsafe {
            let reader: IAudioCaptureClient = recorder.GetService().expect("lecture");
            while reader.GetNextPacketSize().expect("paquet") > 0 {
                let mut data = std::ptr::null_mut();
                let (mut count, mut flags) = (0, 0);
                reader
                    .GetBuffer(&mut data, &mut count, &mut flags, None, None)
                    .expect("paquet");
                let block = std::slice::from_raw_parts(data.cast::<Frame>(), count as usize);
                peak = peak.max(crate::audio::dsp::peak(block));
                frames += count;
                reader.ReleaseBuffer(count).expect("rendu");
            }
        }
        (frames, peak)
    }

    /// Attend que Windows liste le périphérique.
    pub(in crate::audio) fn find(
        all: &IMMDeviceEnumerator,
        flow: EDataFlow,
        name: &str,
    ) -> IMMDevice {
        let limit = Instant::now() + Duration::from_secs(15);
        loop {
            let mut seen = Vec::new();
            // SAFETY: énumération COM standard, indices bornés par GetCount.
            unsafe {
                let list = all
                    .EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
                    .expect("liste");
                for index in 0..list.GetCount().expect("nombre") {
                    let device = list.Item(index).expect("périphérique");
                    let store = device.OpenPropertyStore(STGM_READ).expect("propriétés");
                    let shown = store
                        .GetValue(&PKEY_Device_FriendlyName)
                        .expect("nom")
                        .to_string();
                    if shown.starts_with(name) {
                        println!("{shown}");
                        return device;
                    }
                    seen.push(shown);
                }
            }
            assert!(Instant::now() < limit, "« {name} » absent de {seen:?}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn open(device: &IMMDevice) -> IAudioClient {
        // SAFETY: séquence WASAPI documentée ; le format rendu par Windows est libéré par COM.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).expect("client");
            let mix = client.GetMixFormat().expect("format");
            let extended = mix.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned();
            let (rate, channels, mask) = (
                (*mix).nSamplesPerSec,
                (*mix).nChannels,
                extended.dwChannelMask,
            );
            println!("{rate} Hz, {channels} voies, masque {mask:#x}");
            assert_eq!((rate, channels, mask), (SAMPLE_RATE, 2, 3));
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    0,
                    TICKS_PER_SECOND / 5,
                    0,
                    mix,
                    None,
                )
                .expect("ouverture");
            client
        }
    }

    /// Joue dans une sortie de Memento, puis écoute son micro, comme le ferait une application.
    #[test]
    #[ignore = "demande le pilote audio, et ajoute deux périphériques à Windows"]
    fn applications_play_into_memento_and_hear_its_microphone() {
        let _com = ComGuard::new(COINIT_MULTITHREADED).expect("COM");
        let cable = Cable::new().expect("câble");
        let wanted = [
            (ChannelId::AUX, "Essai Aux"),
            (ChannelId::MIC, "Essai Micro"),
        ];
        let wanted = wanted.map(|(channel, name)| Wanted {
            channel,
            name: name.to_owned(),
        });
        let began = Instant::now();
        cable.arrange(&wanted).expect("périphériques");
        println!("créés en {:?}", began.elapsed());
        // SAFETY: création standard d'un objet COM sur un thread initialisé.
        let all: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.expect("audio");

        let speaker = find(&all, eRender, "Essai Aux");
        assert_eq!(channel_of(&speaker), Some(ChannelId::AUX));
        let name = |device: &IMMDevice| {
            // SAFETY: appel COM standard.
            system::take_com_string(unsafe { device.GetId() }.expect("identifiant"))
        };
        policy::set_stereo(&name(&speaker)).expect("voies");
        let recorder = record(std::process::id());
        let pipe = cable.pipe(ChannelId::AUX).expect("sortie");
        assert!(!pipe.is_used());
        let plug = Plug::new(Arc::clone(&pipe));
        let client = open(&speaker);
        let mut heard = Vec::new();
        // SAFETY: on n'écrit que la place annoncée libre ; Windows mélange en stéréo flottante.
        unsafe {
            let writer: IAudioRenderClient = client.GetService().expect("écriture");
            let capacity = client.GetBufferSize().expect("taille");
            let (mut played, mut block) = (0, Vec::new());
            let end = Instant::now() + Duration::from_secs(4);
            let mut started = false;
            while Instant::now() < end {
                let room = capacity - client.GetCurrentPadding().expect("avance");
                let data = writer.GetBuffer(room).expect("tampon").cast::<Frame>();
                for index in 0..room as usize {
                    data.add(index).write(note(played + index));
                }
                played += room as usize;
                writer.ReleaseBuffer(room, 0).expect("envoi");
                if !std::mem::replace(&mut started, true) {
                    client.Start().expect("départ");
                }
                plug.take(&mut block, 20);
                heard.extend_from_slice(&block);
            }
            client.Stop().expect("arrêt");
        }
        assert!(pipe.is_used());
        let (share, level) = likeness(&heard[SAMPLE_RATE as usize..][..SAMPLE_RATE as usize * 2]);
        println!(
            "entendu : {} trames, note {share}, niveau {level}",
            heard.len()
        );
        assert!((3.5..4.5).contains(&(heard.len() as f32 / SAMPLE_RATE as f32)));
        assert!(share > 0.999 && (level - 0.5).abs() < 0.01);

        // Un clip prendrait ce son ici, avant tout traitement : `own` doit donc l'atténuer.
        let recorded = recorded(&recorder);
        println!("enregistrement : {recorded:?}");

        // Un canal renommé garde son périphérique.
        policy::set_name(&name(&speaker), "Essai Autre").expect("nouveau nom");
        assert_eq!(name(&find(&all, eRender, "Essai Autre")), name(&speaker));

        let microphone = find(&all, eCapture, "Essai Micro");
        policy::set_stereo(&name(&microphone)).expect("voies");
        let pipe = cable.pipe(ChannelId::MIC).expect("micro");
        let plug = Plug::new(pipe);
        let client = open(&microphone);
        let mut heard: Vec<Frame> = Vec::new();
        // SAFETY: les tampons lus sont bornés par le nombre de trames annoncé, puis rendus.
        unsafe {
            let reader: IAudioCaptureClient = client.GetService().expect("lecture");
            client.Start().expect("départ");
            let mut spoken = 0;
            let end = Instant::now() + Duration::from_secs(4);
            while Instant::now() < end {
                if plug.len() < PERIOD * 3 {
                    plug.push(&std::array::from_fn::<_, PERIOD, _>(|n| note(spoken + n)));
                    spoken += PERIOD;
                }
                while reader.GetNextPacketSize().expect("paquet") > 0 {
                    let mut data = std::ptr::null_mut();
                    let (mut count, mut flags) = (0, 0);
                    reader
                        .GetBuffer(&mut data, &mut count, &mut flags, None, None)
                        .expect("paquet");
                    heard.extend(std::slice::from_raw_parts(
                        data.cast::<Frame>(),
                        count as usize,
                    ));
                    reader.ReleaseBuffer(count).expect("rendu");
                }
                std::thread::sleep(Duration::from_millis(3));
            }
            client.Stop().expect("arrêt");
        }
        let (share, level) = likeness(&heard[SAMPLE_RATE as usize..][..SAMPLE_RATE as usize * 2]);
        println!(
            "micro : {} trames, note {share}, niveau {level}",
            heard.len()
        );
        assert!(share > 0.999 && (level - 0.5).abs() < 0.01);
    }

    #[test]
    fn a_turn_never_leaves_the_shared_memory() {
        let good = Span::check(0, 65_536, 7680, 2, 262_144);
        assert!(good.is_some());
        for (position, offset, size, channels) in [
            (7680, 0, 7680, 2),
            (4, 0, 7680, 2),
            (0, 262_144 - 7672, 7680, 2),
            (0, usize::MAX - 3, 7680, 2),
            (0, 0, 7681, 2),
            (0, 0, 0, 2),
            (0, 0, 7680, 0),
            (0, 0, 7680, 3),
        ] {
            let span = Span::check(position, offset, size, channels, 262_144);
            assert_eq!(span, None, "{position} {offset} {size} {channels}");
        }
    }

    #[test]
    fn the_sound_goes_round_the_buffer() {
        let size = PERIOD * 8 * 3 / 2;
        let mut memory = vec![0i32; size / 4];
        let base = memory.as_mut_ptr().cast::<u8>();
        // Commence au milieu : la fin du tour revient au début.
        let span = Span::check(PERIOD * 8, 0, size, 2, size).expect("passage");
        let mut sent = [Frame::default(); PERIOD];
        for (n, frame) in sent.iter_mut().enumerate() {
            *frame = [n as f32 / 1000.0, -(n as f32) / 1000.0];
        }
        let mut heard = [Frame::default(); PERIOD];
        // SAFETY: `memory` a la taille donnée à `check`.
        unsafe {
            span.write(base, &sent);
            span.read(base, &mut heard);
        }
        for (a, b) in sent.iter().flatten().zip(heard.iter().flatten()) {
            assert!((a - b).abs() < 1e-6);
        }
        assert_eq!(to_float(memory[0]), heard[PERIOD / 2][0]);
    }

    #[test]
    fn a_long_name_is_cut_between_letters() {
        let name = wide(&"🎮".repeat(40));
        assert_eq!(name[63], 0);
        let end = name.iter().position(|c| *c == 0).expect("fin");
        assert!(String::from_utf16(&name[..end]).is_ok());
    }
}
