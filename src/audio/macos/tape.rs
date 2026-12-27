//! Son d'un canal, pris au passage pour l'enregistrement.
//!
//! Le thread audio de macOS ne doit jamais attendre : il dépose son son ici, et le thread du
//! canal le met en forme et le donne.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use parking_lot::Mutex;

use crate::audio::dsp::{self, Frame};
use crate::audio::{Clock, Processed, Roster};
use crate::config::ChannelId;
use crate::media::SAMPLE_RATE;
use crate::media::converter::{Converter, pcm};
use crate::system::TICKS_PER_SECOND;

/// Trames qui peuvent attendre : le thread du canal vient les chercher bien avant. La place est
/// prise d'avance, le thread audio ne devant rien allouer.
const ROOM: usize = 1 << 16;

#[derive(Default)]
pub(super) struct Tape {
    wanted: AtomicBool,
    reel: Mutex<Reel>,
}

pub(super) fn reel() -> Vec<Frame> {
    Vec::with_capacity(ROOM)
}

struct Reel {
    frames: Vec<Frame>,
    /// Instant où finit la dernière trame, et retard qu'elle avait pris.
    end: i64,
    late: usize,
}

impl Default for Reel {
    fn default() -> Self {
        Self {
            frames: reel(),
            end: 0,
            late: 0,
        }
    }
}

impl Tape {
    /// Dépose un bloc qui finit à l'instant `end`. `kept` garde ce qui n'a pas pu l'être, pour le bloc suivant.
    pub fn record(&self, kept: &mut Vec<Frame>, block: &[Frame], end: i64, late: usize) {
        if !self.wanted.load(Ordering::Relaxed) {
            kept.clear();
            return;
        }
        if kept.len() + block.len() <= kept.capacity() {
            kept.extend_from_slice(block);
        }
        if let Some(mut reel) = self.reel.try_lock() {
            if reel.frames.len() + kept.len() <= reel.frames.capacity() {
                reel.frames.append(kept);
            }
            kept.clear();
            (reel.end, reel.late) = (end, late);
        }
    }
}

/// Ce qui met le son en forme pour l'enregistrement : 48 kHz, daté.
pub(super) struct Press {
    roster: Roster,
    pid: u32,
    rate: f64,
    /// Absent quand le canal tourne déjà à 48 kHz.
    converter: Option<Converter>,
    clock: Clock,
    frames: Vec<Frame>,
}

impl Press {
    pub fn new(roster: Roster, pid: u32, rate: f64) -> Result<Self> {
        let target = f64::from(SAMPLE_RATE);
        let converter = (rate != target)
            .then(|| Converter::new(pcm(rate, 2, 32), pcm(target, 2, 32)))
            .transpose()?;
        Ok(Self {
            roster,
            pid,
            rate,
            converter,
            clock: Clock::default(),
            frames: reel(),
        })
    }

    /// Donne à l'enregistrement, s'il y en a un, ce que `tape` a reçu. Rend vrai s'il y en a un.
    pub fn run(&mut self, tape: &Tape, channel: ChannelId) -> Result<bool> {
        let wanted = self.roster.is_listened();
        tape.wanted.store(wanted, Ordering::Relaxed);
        self.frames.clear();
        let (end, late) = {
            let mut reel = tape.reel.lock();
            std::mem::swap(&mut reel.frames, &mut self.frames);
            (reel.end, reel.late)
        };
        if !wanted || self.frames.is_empty() {
            return Ok(wanted);
        }
        let mut frames = Vec::new();
        match &mut self.converter {
            None => frames.extend_from_slice(&self.frames),
            Some(converter) => convert(converter, &self.frames, &mut frames)?,
        }
        let time = self.clock.place(end, frames.len());
        let late = (late as f64 * TICKS_PER_SECOND as f64 / self.rate) as i64;
        if dsp::peak(&frames) > 0.0 {
            self.roster.hand_over(|| Processed {
                channel,
                pid: self.pid,
                time: time - late,
                frames,
            });
        }
        Ok(true)
    }
}

fn convert(converter: &mut Converter, source: &[Frame], out: &mut Vec<Frame>) -> Result<()> {
    const BLOCK: usize = 1024;
    let bytes: Vec<u8> = source
        .as_flattened()
        .iter()
        .flat_map(|s| s.to_ne_bytes())
        .collect();
    converter.feed(&bytes);
    let mut block = [0u8; BLOCK * size_of::<Frame>()];
    loop {
        let (count, size) = converter.take(BLOCK as u32, &mut block)?;
        if count == 0 {
            return Ok(());
        }
        let (samples, _) = block[..size].as_chunks::<4>();
        let (frames, _) = samples.as_chunks::<2>();
        out.extend(frames.iter().map(|frame| frame.map(f32::from_ne_bytes)));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    /// Une seconde à 44,1 kHz, donnée par morceaux, doit faire une seconde à 48 kHz, à la même
    /// hauteur et au même niveau.
    #[test]
    fn a_recording_is_always_at_48_khz() {
        let roster = Roster::default();
        let (sender, blocks) = mpsc::sync_channel(128);
        roster.listen(Some(sender));
        let tape = Tape::default();
        let mut press = Press::new(roster, 7, 44_100.0).expect("mise en forme");
        assert!(press.run(&tape, ChannelId::GAME).expect("rien encore"));
        let note: Vec<Frame> = (0..44_100)
            .map(|at| [(f64::from(at) * std::f64::consts::TAU / 100.0).sin() as f32 * 0.5; 2])
            .collect();
        let mut kept = reel();
        for block in note.chunks(441) {
            tape.record(&mut kept, block, crate::system::now_ticks(), 0);
            press.run(&tape, ChannelId::GAME).expect("bloc");
        }
        let heard: Vec<Frame> = blocks.try_iter().flat_map(|block| block.frames).collect();
        assert!((47_900..=48_000).contains(&heard.len()), "{}", heard.len());
        let steady = &heard[1000..heard.len() - 1000];
        assert!((dsp::peak(steady) - 0.5).abs() < 0.01);
        let rises = steady
            .windows(2)
            .filter(|w| w[0][0] < 0.0 && w[1][0] >= 0.0);
        let rises = rises.count() as f64 * 48_000.0 / steady.len() as f64;
        assert!((rises - 441.0).abs() < 2.0, "{rises} Hz");
    }
}
