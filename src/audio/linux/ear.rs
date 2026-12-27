//! Écoute d'une application ou du micro, pour l'enregistrement. Chaque écoute a sa connexion.

use std::ffi::CString;
use std::time::Duration;

use anyhow::{Context, Result};
use pulseaudio::protocol::command::{SinkInfoList, SinkInputInfoList};
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{
    ChannelMap, Command, CreateRecordStreamReply, RecordStreamParams, ServerInfo,
};

use super::lane::{BLOCK, FRAME, bytes, format};
use super::pulse::{Connection, Event};
use crate::audio::OWN_MICROPHONE;
use crate::audio::dsp::Frame;
use crate::media::SAMPLE_RATE;
use crate::system::{TICKS_PER_SECOND, now_ticks};

pub(crate) struct Ear {
    server: Connection,
    channel: u32,
    source: CString,
    /// Octets d'une trame reçue à moitié.
    rest: Vec<u8>,
}

impl Ear {
    /// Écoute un seul son d'une application, avec le volume qu'elle a.
    pub fn application(stream: u32) -> Result<Self> {
        let mut server = Connection::open()?;
        let inputs: SinkInputInfoList = server.ask(Command::GetSinkInputInfoList)?;
        let sinks: SinkInfoList = server.ask(Command::GetSinkInfoList)?;
        let input = inputs.iter().find(|input| input.index == stream);
        let input = input.context("l'application s'est tue")?;
        let sink = sinks.into_iter().find(|s| s.index == input.sink_index);
        let source = sink.and_then(|sink| sink.monitor_source_name);
        Self::open(server, source.context("sortie sans écho")?, Some(stream))
    }

    /// Écoute le micro par défaut.
    pub fn microphone() -> Result<Self> {
        let mut server = Connection::open()?;
        let source = default_microphone(&mut server)?.context("aucun micro détecté")?;
        Self::open(server, source, None)
    }

    fn open(mut server: Connection, source: CString, stream: Option<u32>) -> Result<Self> {
        let reply: CreateRecordStreamReply = server
            .ask(Command::CreateRecordStream(RecordStreamParams {
                sample_spec: format(),
                channel_map: ChannelMap::stereo(),
                source_name: Some(source.clone()),
                buffer_attr: BufferAttr {
                    max_length: u32::MAX,
                    fragment_size: bytes(BLOCK),
                    ..BufferAttr::default()
                },
                flags: StreamFlags {
                    no_move: true,
                    adjust_latency: true,
                    start_muted: Some(false),
                    // Écouter une application en pause ne tient pas la sortie éveillée.
                    no_inhibit_auto_suspend: stream.is_some(),
                    ..StreamFlags::default()
                },
                direct_on_input_index: stream,
                ..RecordStreamParams::default()
            }))
            .context("ouverture du son")?;
        Ok(Self {
            server,
            channel: reply.channel,
            source,
            rest: Vec::new(),
        })
    }

    /// Son arrivé avant `timeout`, vide s'il n'y en a pas. `None` quand la source a disparu.
    pub fn listen(&mut self, timeout: Duration) -> Result<Option<Vec<Frame>>> {
        match self.server.next(timeout)? {
            Some(Event::Sound { channel, bytes }) if channel == self.channel => {
                self.rest.extend_from_slice(&bytes);
            }
            Some(Event::Message(message)) if matches!(*message, Command::RecordStreamKilled(_)) => {
                return Ok(None);
            }
            _ => return Ok(Some(Vec::new())),
        }
        let whole = self.rest.len() / FRAME * FRAME;
        let (samples, _) = self.rest[..whole].as_chunks::<4>();
        let (frames, _) = samples.as_chunks::<2>();
        let frames = frames.iter().map(|f| f.map(f32::from_ne_bytes)).collect();
        self.rest.drain(..whole);
        Ok(Some(frames))
    }

    /// Ce micro est celui de Memento, dont la voix est déjà traitée.
    pub fn is_treated(&self) -> bool {
        self.source
            .to_bytes()
            .starts_with(OWN_MICROPHONE.as_bytes())
    }

    /// Un autre micro est devenu celui par défaut.
    pub fn is_outdated(&mut self) -> Result<bool> {
        let current = default_microphone(&mut self.server)?;
        Ok(current.is_some_and(|current| current != self.source))
    }
}

/// Sans micro, le serveur propose l'écho d'une sortie : ce n'en est pas un.
fn default_microphone(server: &mut Connection) -> Result<Option<CString>> {
    let info: ServerInfo = server.ask(Command::GetServerInfo)?;
    let source = info.default_source_name;
    Ok(source.filter(|name| !name.is_empty() && !name.to_bytes().ends_with(b".monitor")))
}

/// Date un son qui arrive par à-coups : les blocs se suivent, et leur horloge n'est recalée que
/// peu à peu sur celle de l'ordinateur.
#[derive(Default)]
pub(crate) struct Clock {
    /// Début du bloc suivant si rien ne manque.
    next: Option<i64>,
}

impl Clock {
    /// Écart au-delà duquel du son a manqué : la source s'était tue.
    const GAP: i64 = TICKS_PER_SECOND * 60 / 1000;
    /// Part de l'écart corrigée à chaque bloc.
    const STEP: i64 = 64;

    /// Instant où a commencé un bloc de `frames` trames qui vient d'arriver.
    pub fn stamp(&mut self, frames: usize) -> i64 {
        self.place(now_ticks(), frames)
    }

    fn place(&mut self, now: i64, frames: usize) -> i64 {
        let duration = frames as i64 * TICKS_PER_SECOND / i64::from(SAMPLE_RATE);
        let arrived = now - duration;
        let start = match self.next {
            Some(next) if (arrived - next).abs() < Self::GAP => {
                next + (arrived - next) / Self::STEP
            }
            _ => arrived,
        };
        self.next = Some(start + duration);
        start
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = TICKS_PER_SECOND / 1000;

    #[test]
    fn jitter_does_not_shake_the_clock() {
        let mut clock = Clock::default();
        let first = clock.place(100 * MS, 480);
        assert_eq!(first, 90 * MS);
        // Blocs de 10 ms qui arrivent avec jusqu'à 20 ms de retard.
        for block in 1..200i64 {
            let late = [0, 20, 5, 12][block as usize % 4] * MS;
            let start = clock.place((100 + block * 10) * MS + late, 480);
            let ideal = (90 + block * 10) * MS;
            assert!((start - ideal).abs() < 15 * MS, "bloc {block}");
        }
    }

    #[test]
    fn a_silence_restarts_the_clock() {
        let mut clock = Clock::default();
        clock.place(100 * MS, 480);
        assert_eq!(clock.place(900 * MS, 480), 890 * MS);
    }
}
