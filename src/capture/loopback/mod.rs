//! Prises de son : tout le son du PC, une application ou le micro, en PCM 48 kHz stéréo 16 bits.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use self::linux as os;
#[cfg(target_os = "macos")]
use self::macos as os;
#[cfg(windows)]
use self::windows as os;
use super::Session;
use super::store::Track;
use crate::audio::dsp::{Frame, Processor};
use crate::media::SAMPLE_RATE;
use crate::system::TICKS_PER_SECOND;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AudioInput {
    #[cfg(not(target_os = "linux"))]
    System,
    Microphone,
    /// Une application et les processus qu'elle a lancés ; sous Linux, un seul de ses sons, par
    /// son numéro chez le serveur de son.
    Process(u32),
}

/// Une prise de son : d'où elle vient, où elle va, et quand l'arrêter.
pub(super) struct Take {
    pub input: AudioInput,
    pub track: Track,
    /// Case de `audio_warnings` où signaler une panne ; `None` pour rester discret.
    pub warning: Option<usize>,
    pub stop: Arc<AtomicBool>,
}

impl Take {
    fn is_stopping(&self, session: &Session) -> bool {
        session.is_stopping() || self.stop.load(Ordering::Relaxed)
    }

    fn report(&self, session: &Session, problem: Option<&anyhow::Error>) {
        if let Some(slot) = self.warning {
            session.audio_warnings.lock()[slot] =
                problem.map(|e| format!("{} : {e:#}", self.input.label()));
        }
    }
}

impl AudioInput {
    fn label(self) -> &'static str {
        match self {
            #[cfg(not(target_os = "linux"))]
            Self::System => "Son du PC",
            Self::Microphone => "Micro",
            Self::Process(_) => "Son d'une application",
        }
    }
}

/// Relance la capture après chaque coupure (casque débranché, micro changé…).
pub(super) fn run(session: &Session, take: &Take) {
    let _ready = match os::prepare() {
        Ok(ready) => ready,
        Err(e) => {
            take.report(session, Some(&e));
            return;
        }
    };
    while !take.is_stopping(session) {
        if let Err(e) = os::capture(session, take) {
            take.report(session, Some(&e));
            let retry = Instant::now() + Duration::from_secs(1);
            while Instant::now() < retry && !take.is_stopping(session) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

pub(super) fn is_silent(pcm: &[u8]) -> bool {
    let samples = pcm.as_chunks::<2>().0.iter();
    samples
        .map(|b| i16::from_le_bytes(*b))
        .all(|s| (-4..=4).contains(&s))
}

/// Effets du canal Micro, appliqués à la piste enregistrée.
#[derive(Default)]
struct Studio {
    processor: Option<Processor>,
    #[cfg(windows)]
    frames: Vec<Frame>,
}

impl Studio {
    /// Son traité et retard qu'il a pris, ou `None` si le micro n'a pas d'effet.
    #[cfg(windows)]
    fn run(&mut self, session: &Session, pcm: &[u8]) -> Option<(Vec<u8>, i64)> {
        let mut frames = std::mem::take(&mut self.frames);
        frames.clear();
        frames.extend(pcm.as_chunks::<4>().0.iter().map(|b| {
            [[b[0], b[1]], [b[2], b[3]]].map(|b| f32::from(i16::from_le_bytes(b)) / 32768.0)
        }));
        let late = self.treat(session, &mut frames);
        let treated = late.map(|late| (to_pcm(&frames), late));
        self.frames = frames;
        treated
    }

    /// Traite le son sur place et rend le retard pris, ou `None` si le micro n'a pas d'effet.
    fn treat(&mut self, session: &Session, frames: &mut [Frame]) -> Option<i64> {
        let Some(effects) = session.roster.microphone() else {
            self.processor = None;
            return None;
        };
        let processor = self.processor.get_or_insert_with(Processor::new);
        processor.run(frames, std::iter::once(&effects), 1.0);
        Some(processor.latency() as i64 * TICKS_PER_SECOND / i64::from(SAMPLE_RATE))
    }
}

pub(crate) fn to_pcm(frames: &[Frame]) -> Vec<u8> {
    let samples = frames.iter().flatten();
    samples
        .flat_map(|s| ((s * 32767.0).round() as i16).to_le_bytes())
        .collect()
}
