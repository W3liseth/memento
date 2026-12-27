//! Un canal à effets : écoute une source du serveur de son, la traite et la rejoue sur une
//! sortie. Le micro suit le même chemin.
//!
//! Chaque canal a sa connexion et son fil : rien de ce que fait le mixeur ne peut l'interrompre.

use std::ffi::CString;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{
    ChannelMap, Command, CorkStreamParams, CreatePlaybackStreamReply, CreateRecordStreamReply,
    PlaybackStreamParams, Prop, Props, RecordStreamParams, SampleFormat, SampleSpec,
};

use super::pulse::{Connection, Event};
use crate::audio::clock::Clock;
use crate::audio::dsp::{self, Drift, Frame, Processor};
use crate::audio::{Processed, Roster};
use crate::config::ChannelId;
use crate::effects::Effects;
use crate::media::SAMPLE_RATE;
use crate::system::TICKS_PER_SECOND;

pub(super) const FRAME: usize = size_of::<Frame>();
/// Taille des blocs demandés à la source : 11 ms. PipeWire arrondit sa cadence à la puissance de
/// deux inférieure, et celle d'en dessous, 5 ms, perd du son dès que la machine est occupée.
const BLOCK: usize = 512;
/// Au bout de ce silence, la sortie est rendue et peut se mettre en veille.
const QUIET: Duration = Duration::from_secs(5);

/// Ce qui oblige à rouvrir le canal quand il change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Route {
    pub source: String,
    pub output: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Settings {
    pub effects: Vec<Effects>,
    pub volume: f32,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    ready: AtomicBool,
    /// Crête depuis la dernière lecture, en bits de f32.
    peak: AtomicU32,
    settings: Mutex<Settings>,
    failure: Mutex<Option<String>>,
}

pub(super) struct Lane {
    pub route: Route,
    settings: Settings,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Lane {
    /// `name` est ce que montre le mélangeur du bureau. Le son traité de `channel` est aussi donné
    /// à l'enregistrement.
    pub fn start(
        route: Route,
        settings: Settings,
        name: &str,
        channel: Option<(ChannelId, Roster)>,
    ) -> Result<Self> {
        let shared = Arc::new(Shared {
            settings: Mutex::new(settings.clone()),
            ..Shared::default()
        });
        let (inner, wanted) = (Arc::clone(&shared), route.clone());
        let name = name.replace('\0', "");
        let thread = std::thread::Builder::new()
            .name("effets".into())
            .spawn(move || {
                let result = play(&wanted, &inner, &name, channel.as_ref());
                inner.ready.store(false, Ordering::Release);
                if let Err(e) = result {
                    *inner.failure.lock() = Some(format!("{e:#}"));
                }
            })
            .context("démarrage des effets")?;
        Ok(Self {
            route,
            settings,
            shared,
            thread: Some(thread),
        })
    }

    pub fn is_ready(&self) -> bool {
        self.shared.ready.load(Ordering::Acquire)
    }

    pub fn failure(&self) -> Option<String> {
        self.shared.failure.lock().clone()
    }

    pub fn tune(&mut self, settings: Settings) {
        if self.settings != settings {
            self.shared.settings.lock().clone_from(&settings);
            self.settings = settings;
        }
    }

    pub fn peak(&self) -> f32 {
        f32::from_bits(self.shared.peak.swap(0, Ordering::Relaxed))
    }

    /// Attend la fin du canal. Sans cet appel, son fil s'arrête seul un peu plus tard.
    pub fn finish(mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

/// Stéréo 48 kHz en virgule flottante : le format des effets.
pub(super) fn format() -> SampleSpec {
    SampleSpec {
        format: if cfg!(target_endian = "little") {
            SampleFormat::Float32Le
        } else {
            SampleFormat::Float32Be
        },
        channels: 2,
        sample_rate: SAMPLE_RATE,
    }
}

pub(super) fn bytes(frames: usize) -> u32 {
    (frames * FRAME) as u32
}

/// Passe avant les autres programmes si le système le permet à cet utilisateur.
fn raise_priority() {
    let wanted = libc::sched_param { sched_priority: 5 };
    // SAFETY: paramètre valide ; un refus laisse le fil comme il était.
    let _ = unsafe {
        libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_RR, &raw const wanted)
    };
}

fn play(
    route: &Route,
    shared: &Shared,
    name: &str,
    channel: Option<&(ChannelId, Roster)>,
) -> Result<()> {
    raise_priority();
    let mut server = Connection::open()?;
    let mut props = Props::new();
    props.set(Prop::MediaName, CString::new(name)?);
    let recording: CreateRecordStreamReply = server
        .ask(Command::CreateRecordStream(RecordStreamParams {
            sample_spec: format(),
            channel_map: ChannelMap::stereo(),
            source_name: Some(CString::new(route.source.as_str())?),
            buffer_attr: BufferAttr {
                max_length: u32::MAX,
                fragment_size: bytes(BLOCK),
                ..BufferAttr::default()
            },
            flags: StreamFlags {
                no_move: true,
                adjust_latency: true,
                start_muted: Some(false),
                ..StreamFlags::default()
            },
            props: props.clone(),
            ..RecordStreamParams::default()
        }))
        .context("ouverture du son à traiter")?;
    let mut speaker = Speaker::open(&mut server, &route.output, props)?;

    let mut processor = Processor::new();
    let mut clock = Clock::default();
    let mut received: Vec<u8> = Vec::new();
    let mut block: Vec<Frame> = Vec::with_capacity(BLOCK * 2);
    let mut sounded = Instant::now();
    while !shared.stop.load(Ordering::Relaxed) {
        match server.next(Duration::from_millis(100))? {
            Some(Event::Sound { channel, bytes }) if channel == recording.channel => {
                received.extend_from_slice(&bytes);
                // Une source qui s'éveille peut se taire deux secondes : les applications
                // n'arrivent qu'ensuite.
                shared.ready.store(true, Ordering::Release);
            }
            Some(Event::Message(message)) => {
                match *message {
                    Command::RecordStreamKilled(_) => bail!("la source a disparu"),
                    Command::PlaybackStreamKilled(_) => bail!("la sortie a disparu"),
                    _ => speaker.hear(&message),
                }
                continue;
            }
            _ => continue,
        }
        let whole = received.len() / FRAME * FRAME;
        block.clear();
        let (samples, _) = received[..whole].as_chunks::<4>();
        let (frames, _) = samples.as_chunks::<2>();
        block.extend(frames.iter().map(|frame| frame.map(f32::from_ne_bytes)));
        received.drain(..whole);
        if block.is_empty() {
            continue;
        }

        if dsp::peak(&block) > 0.0 {
            sounded = Instant::now();
        }
        let asleep = sounded.elapsed() > QUIET;
        speaker.rest(&mut server, asleep)?;
        if asleep {
            continue;
        }
        let settings = shared.settings.lock().clone();
        processor.run(&mut block, settings.effects.iter(), settings.volume);
        // Les bits de deux f32 positifs se rangent dans le même ordre que leurs valeurs.
        let peak = dsp::peak(&block);
        shared.peak.fetch_max(peak.to_bits(), Ordering::Relaxed);
        let time = clock.stamp(block.len());
        if let Some((channel, roster)) = channel
            && peak > 0.0
        {
            let late = processor.latency() as i64 * TICKS_PER_SECOND / i64::from(SAMPLE_RATE);
            roster.hand_over(|| Processed {
                channel: *channel,
                pid: 0,
                time: time - late,
                frames: block.clone(),
            });
        }
        speaker.play(&mut server, &block)?;
    }
    Ok(())
}

/// Sortie où rejouer le son, avec juste assez d'avance pour ne jamais manquer.
struct Speaker {
    channel: u32,
    resting: bool,
    cushion: Cushion,
    drift: Drift,
    /// Dernière écriture.
    last: Option<Instant>,
    ready: Vec<Frame>,
    raw: Vec<u8>,
}

impl Speaker {
    /// Retard demandé au serveur, et avance donnée avant le premier son.
    const TARGET: usize = 2400;
    const START: usize = 1920;

    fn open(server: &mut Connection, output: &str, props: Props) -> Result<Self> {
        let reply: CreatePlaybackStreamReply = server
            .ask(Command::CreatePlaybackStream(PlaybackStreamParams {
                sample_spec: format(),
                channel_map: ChannelMap::stereo(),
                sink_name: Some(CString::new(output)?),
                buffer_attr: BufferAttr {
                    max_length: u32::MAX,
                    target_length: bytes(Self::TARGET),
                    pre_buffering: bytes(Self::START),
                    minimum_request_length: bytes(BLOCK / 4),
                    ..BufferAttr::default()
                },
                flags: StreamFlags {
                    // Sans sa sortie, ce son ne doit pas aller ailleurs : peut-être ici même.
                    no_move: true,
                    adjust_latency: true,
                    start_muted: Some(false),
                    ..StreamFlags::default()
                },
                props,
                ..PlaybackStreamParams::default()
            }))
            .context("ouverture de la sortie des effets")?;
        let mut speaker = Self {
            channel: reply.channel,
            resting: false,
            cushion: Cushion::new(
                i64::from(reply.buffer_attr.target_length),
                i64::from(reply.requested_bytes),
            ),
            drift: Drift::new(),
            last: None,
            ready: Vec::with_capacity(BLOCK * 2),
            raw: Vec::with_capacity(BLOCK * 2 * FRAME),
        };
        speaker.ready.resize(Self::START, [0.0; 2]);
        speaker.write(server)?;
        Ok(speaker)
    }

    /// Ce que dit le serveur de l'avance prise.
    fn hear(&mut self, message: &Command) {
        match message {
            Command::Request(request) if request.channel == self.channel => {
                self.cushion.requested += i64::from(request.length);
            }
            Command::PlaybackBufferAttrChanged(change) if change.stream_index == self.channel => {
                self.cushion.target = i64::from(change.buffer_attr.target_length);
            }
            // Un vrai manque, pas une application qui reprend après un silence.
            Command::Underflow(lack)
                if lack.channel == self.channel
                    && self.last.is_some_and(|at| at.elapsed() < LATE) =>
            {
                self.cushion.widen();
            }
            _ => {}
        }
    }

    /// Suspend la sortie pendant un long silence, et la reprend dès qu'il y a du son.
    fn rest(&mut self, server: &mut Connection, rest: bool) -> Result<()> {
        if self.resting != rest {
            server.tell(Command::CorkPlaybackStream(CorkStreamParams {
                channel: self.channel,
                cork: rest,
            }))?;
            self.resting = rest;
            self.last = None;
        }
        Ok(())
    }

    fn play(&mut self, server: &mut Connection, block: &[Frame]) -> Result<()> {
        self.last = Some(Instant::now());
        match self.cushion.judge(Instant::now()) {
            Verdict::Skip => return Ok(()),
            Verdict::Faster => self.drift.aim(Some(true)),
            Verdict::Slower => self.drift.aim(Some(false)),
            Verdict::Settle if self.drift.is_correcting() => self.drift.aim(None),
            Verdict::Settle | Verdict::Keep => {}
        }
        self.ready.clear();
        self.ready.resize(self.cushion.refill(), [0.0; 2]);
        self.drift.run(block, &mut self.ready);
        self.write(server)
    }

    fn write(&mut self, server: &mut Connection) -> Result<()> {
        // La correction d'horloge peut tout garder pour plus tard, et PulseAudio coupe la
        // connexion à qui lui envoie un bloc vide.
        if self.ready.is_empty() {
            return Ok(());
        }
        self.raw.clear();
        let samples = self.ready.iter().flatten();
        self.raw.extend(samples.flat_map(|s| s.to_ne_bytes()));
        self.cushion.written += self.raw.len() as i64;
        server.write(self.channel, &self.raw)
    }
}

/// Écart entre deux blocs au-delà duquel un manque est normal.
const LATE: Duration = Duration::from_millis(60);

#[derive(Debug, PartialEq)]
enum Verdict {
    Keep,
    Settle,
    Faster,
    Slower,
    /// Bien trop d'avance, après un blocage de l'ordinateur : ce bloc ne sera pas joué.
    Skip,
}

/// Avance prise sur la sortie, en octets.
///
/// Le serveur réclame ce qui lui manque pour atteindre `target` : ce qu'il lui reste à jouer
/// s'en déduit, sans rien lui demander. Seul compte le plus bas niveau atteint, juste avant une
/// écriture : la source et la sortie avancent chacune par à-coups.
struct Cushion {
    target: i64,
    written: i64,
    requested: i64,
    /// Plus bas niveau voulu.
    margin: i64,
    lowest: i64,
    /// La sortie vient de manquer de son.
    starved: bool,
    since: Option<Instant>,
}

impl Cushion {
    const MILLISECOND: i64 = (SAMPLE_RATE as usize / 1000 * FRAME) as i64;
    const WATCH: Duration = Duration::from_secs(1);

    fn new(target: i64, requested: i64) -> Self {
        Self {
            target,
            written: 0,
            requested,
            margin: 8 * Self::MILLISECOND,
            lowest: i64::MAX,
            starved: false,
            since: None,
        }
    }

    fn widen(&mut self) {
        self.margin = (self.margin + 4 * Self::MILLISECOND).min(50 * Self::MILLISECOND);
        self.starved = true;
    }

    /// Trames de silence à glisser avant le prochain bloc. Après un manque, reprendre l'avance
    /// d'un coup allonge un peu ce trou-là, au lieu d'en laisser venir d'autres.
    fn refill(&mut self) -> usize {
        if !std::mem::take(&mut self.starved) {
            return 0;
        }
        let level = self.target + self.written - self.requested;
        let missing = (self.margin - level).clamp(0, self.margin);
        self.lowest = i64::MAX;
        self.since = None;
        missing as usize / FRAME
    }

    fn judge(&mut self, now: Instant) -> Verdict {
        let level = self.target + self.written - self.requested;
        if level > self.margin + 150 * Self::MILLISECOND {
            return Verdict::Skip;
        }
        self.lowest = self.lowest.min(level);
        let since = *self.since.get_or_insert(now);
        if now - since < Self::WATCH {
            return Verdict::Keep;
        }
        let lowest = std::mem::replace(&mut self.lowest, i64::MAX);
        self.since = Some(now);
        if lowest > self.margin + 10 * Self::MILLISECOND {
            Verdict::Faster
        } else if lowest < self.margin - 5 * Self::MILLISECOND {
            Verdict::Slower
        } else if (lowest - self.margin).abs() < 3 * Self::MILLISECOND {
            Verdict::Settle
        } else {
            Verdict::Keep
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = Cushion::MILLISECOND;

    /// Verdict après une seconde où le niveau est tombé à `lowest`.
    fn verdict(lowest: i64) -> Verdict {
        let mut cushion = Cushion::new(40 * MS, 40 * MS);
        let start = Instant::now();
        cushion.written = lowest;
        assert_eq!(cushion.judge(start), Verdict::Keep);
        cushion.written = 30 * MS;
        cushion.judge(start + Cushion::WATCH)
    }

    #[test]
    fn the_cushion_is_steered_by_its_lowest_level() {
        assert_eq!(verdict(8 * MS), Verdict::Settle);
        assert_eq!(verdict(12 * MS), Verdict::Keep);
        assert_eq!(verdict(25 * MS), Verdict::Faster);
        assert_eq!(verdict(MS), Verdict::Slower);
    }

    #[test]
    fn the_server_says_how_much_is_left() {
        let mut cushion = Cushion::new(40 * MS, 40 * MS);
        cushion.written = 200 * MS;
        assert_eq!(cushion.judge(Instant::now()), Verdict::Skip);
        cushion.requested += 180 * MS;
        assert_eq!(cushion.judge(Instant::now()), Verdict::Keep);
        assert_eq!(cushion.lowest, 20 * MS);
    }

    #[test]
    fn a_lack_is_made_up_for_at_once() {
        let mut cushion = Cushion::new(40 * MS, 40 * MS);
        cushion.written = 2 * MS;
        assert_eq!(cushion.refill(), 0);
        cushion.widen();
        assert_eq!(cushion.refill(), 480);
        assert_eq!(cushion.refill(), 0);
        // Assez d'avance malgré le manque : rien à ajouter.
        cushion.widen();
        cushion.written = 30 * MS;
        assert_eq!(cushion.refill(), 0);
    }
}
