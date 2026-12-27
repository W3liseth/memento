//! Écoute d'une application ou du micro, pour l'enregistrement. Chaque écoute a sa connexion.

use std::ffi::CString;
use std::time::Duration;

use anyhow::{Context, Result};
use pulseaudio::protocol::command::{SinkInfoList, SinkInputInfoList};
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{
    ChannelMap, Command, CreateRecordStreamReply, RecordStreamParams, ServerInfo,
};

use super::lane::{FRAME, bytes, format};
use super::pulse::{Connection, Event};
use crate::audio::OWN_MICROPHONE;
use crate::audio::dsp::Frame;

/// Taille des blocs demandés au serveur : 21 ms, sa cadence habituelle. Un enregistrement n'est pas
/// pressé, et demander moins ferait courir tout le son de la machine.
const BLOCK: usize = 1024;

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
