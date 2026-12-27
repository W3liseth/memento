//! Sortie du lecteur et du signal sonore, sur la sortie par défaut du bureau.

use std::ffi::CString;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{
    ChannelMap, Command, CorkStreamParams, CreatePlaybackStreamReply, LatencyParams,
    PlaybackLatency, PlaybackStreamParams, Prop, Props, SampleFormat, SampleSpec,
};

use super::pulse::{Connection, Event};
use crate::media::{CHANNELS, FRAME_BYTES, SAMPLE_RATE};
use crate::system::TICKS_PER_SECOND;

/// Avance donnée au serveur : 80 ms.
const AHEAD: usize = SAMPLE_RATE as usize * 80 / 1000;

/// Son stéréo 16 bits, joué par la sortie que suit le bureau.
pub(crate) struct Loudspeaker {
    server: Connection,
    channel: u32,
    /// Octets que le serveur attend.
    wanted: i64,
    played: i64,
    raw: Vec<u8>,
}

impl Loudspeaker {
    /// Reste muet jusqu'à [`start`](Self::start).
    pub fn open(name: &str) -> Result<Self> {
        let mut server = Connection::open()?;
        let mut props = Props::new();
        props.set(Prop::MediaName, CString::new(name)?);
        let reply: CreatePlaybackStreamReply = server
            .ask(Command::CreatePlaybackStream(PlaybackStreamParams {
                sample_spec: SampleSpec {
                    format: if cfg!(target_endian = "little") {
                        SampleFormat::S16Le
                    } else {
                        SampleFormat::S16Be
                    },
                    channels: CHANNELS as u8,
                    sample_rate: SAMPLE_RATE,
                },
                channel_map: ChannelMap::stereo(),
                buffer_attr: BufferAttr {
                    max_length: u32::MAX,
                    target_length: (AHEAD * FRAME_BYTES) as u32,
                    // Un manque ne décale pas la suite : la position continue d'avancer.
                    pre_buffering: 0,
                    ..BufferAttr::default()
                },
                flags: StreamFlags {
                    start_corked: true,
                    start_muted: Some(false),
                    adjust_latency: true,
                    ..StreamFlags::default()
                },
                props,
                ..PlaybackStreamParams::default()
            }))
            .context("aucune sortie audio")?;
        Ok(Self {
            server,
            channel: reply.channel,
            wanted: i64::from(reply.requested_bytes),
            played: 0,
            raw: Vec::new(),
        })
    }

    pub fn start(&mut self) -> Result<()> {
        self.server
            .tell(Command::CorkPlaybackStream(CorkStreamParams {
                channel: self.channel,
                cork: false,
            }))
    }

    /// Trames que le serveur attend.
    pub fn room(&self) -> usize {
        usize::try_from(self.wanted).unwrap_or(0) / FRAME_BYTES
    }

    pub fn write(&mut self, samples: &[i16]) -> Result<()> {
        self.raw.clear();
        self.raw
            .extend(samples.iter().flat_map(|s| s.to_ne_bytes()));
        self.wanted -= self.raw.len() as i64;
        self.server.write(self.channel, &self.raw)
    }

    /// Attend les demandes du serveur, au plus `timeout`.
    pub fn wait(&mut self, timeout: Duration) -> Result<()> {
        let mut event = self.server.next(timeout)?;
        while let Some(Event::Message(message)) = event {
            match *message {
                Command::Request(request) if request.channel == self.channel => {
                    self.wanted += i64::from(request.length);
                }
                Command::PlaybackStreamKilled(_) => bail!("la sortie a disparu"),
                _ => {}
            }
            event = self.server.next(Duration::ZERO)?;
        }
        Ok(())
    }

    /// Durée réellement sortie des enceintes, en unités de 100 ns.
    pub fn played(&mut self) -> Result<i64> {
        let timing: PlaybackLatency =
            self.server.ask(Command::GetPlaybackLatency(LatencyParams {
                channel: self.channel,
                now: SystemTime::now(),
            }))?;
        let second = i64::from(SAMPLE_RATE) * FRAME_BYTES as i64;
        let read = i128::from(timing.read_offset) * i128::from(TICKS_PER_SECOND);
        // Ce que la sortie a pris et n'a pas encore fait entendre.
        let late = timing.sink_usec as i64 * (TICKS_PER_SECOND / 1_000_000);
        let heard = (read / i128::from(second)) as i64 - late;
        self.played = self.played.max(heard);
        Ok(self.played)
    }

    /// Joue tout, puis attend la fin.
    pub fn play(mut self, samples: &[i16]) -> Result<()> {
        let mut left = samples;
        let end = (samples.len() / CHANNELS) as i64 * TICKS_PER_SECOND / i64::from(SAMPLE_RATE);
        self.start()?;
        while !left.is_empty() || self.played()? < end {
            let count = (self.room() * CHANNELS).min(left.len());
            if count > 0 {
                let (now, after) = left.split_at(count);
                self.write(now)?;
                left = after;
            }
            self.wait(Duration::from_millis(20))?;
        }
        Ok(())
    }
}
