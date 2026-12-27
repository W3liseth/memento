//! Dialogue avec le serveur de son : PulseAudio, ou PipeWire, qui parle la même langue.
//!
//! Tout passe par un seul fil : une question attend sa réponse, et ce qui arrive entre-temps
//! est gardé pour `next`.

use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use pulseaudio::protocol::{
    self, AuthParams, AuthReply, ChannelVolume, Command, CommandReply, CommandTag, Descriptor,
    LoadModuleParams, LookupReply, Prop, Props, PulseError, SetClientNameReply, TagStructReader,
    Volume,
};

/// Voie des messages qui ne sont pas du son.
const CONTROL: u32 = u32::MAX;
const PATIENCE: Duration = Duration::from_secs(4);
const COOKIE_SIZE: usize = 256;
/// Aucun message du serveur n'approche cette taille.
const LARGEST: usize = 16 << 20;

pub(super) enum Event {
    Sound { channel: u32, bytes: Vec<u8> },
    Message(Box<Command>),
}

pub(super) struct Connection {
    socket: UnixStream,
    version: u16,
    sequence: u32,
    incoming: Vec<u8>,
    waiting: VecDeque<Event>,
}

/// Prises du serveur, de la plus précise à la plus courante. Un serveur demandé exprès n'est
/// jamais remplacé par un autre.
fn sockets() -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Ok(servers) = std::env::var("PULSE_SERVER") {
        for server in servers.split_whitespace() {
            // « {identifiant de la machine}unix:/chemin » est permis aussi.
            let server = server.rsplit('}').next().unwrap_or(server);
            let path = server.strip_prefix("unix:").unwrap_or(server);
            if path.starts_with('/') {
                found.push(PathBuf::from(path));
            }
        }
        if !found.is_empty() {
            return found;
        }
    }
    if let Some(folder) = std::env::var_os("PULSE_RUNTIME_PATH") {
        found.push(PathBuf::from(folder).join("native"));
    }
    if let Some(folder) = std::env::var_os("XDG_RUNTIME_DIR") {
        found.push(PathBuf::from(folder).join("pulse/native"));
    }
    // SAFETY: ne lit que le numéro de l'utilisateur.
    let user = unsafe { libc::getuid() };
    found.push(PathBuf::from(format!("/run/user/{user}/pulse/native")));
    found
}

/// Mot de passe que le serveur dépose chez l'utilisateur.
fn cookie() -> Option<Vec<u8>> {
    let folder = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let home = folder("HOME");
    let places = [
        folder("PULSE_COOKIE"),
        folder("XDG_CONFIG_HOME").map(|f| f.join("pulse/cookie")),
        home.as_ref().map(|f| f.join(".config/pulse/cookie")),
        home.as_ref().map(|f| f.join(".pulse-cookie")),
    ];
    let mut places = places.into_iter().flatten();
    places.find_map(|path| std::fs::read(path).ok().filter(|c| c.len() == COOKIE_SIZE))
}

fn text(value: &str) -> CString {
    CString::new(value.replace('\0', "")).unwrap_or_default()
}

impl Connection {
    pub fn open() -> Result<Self> {
        let reached = sockets()
            .into_iter()
            .find_map(|path| UnixStream::connect(path).ok());
        let socket = reached.context(
            "Aucun serveur de son ne répond. Memento a besoin de PipeWire, avec pipewire-pulse, ou de PulseAudio.",
        )?;
        // Un serveur figé ne doit pas figer Memento.
        socket.set_write_timeout(Some(PATIENCE))?;
        let mut connection = Self {
            socket,
            version: protocol::MAX_VERSION,
            sequence: 0,
            incoming: Vec::new(),
            waiting: VecDeque::new(),
        };
        let reply: AuthReply = connection
            .ask(Command::Auth(AuthParams {
                version: protocol::MAX_VERSION,
                supports_shm: false,
                supports_memfd: false,
                // Sans lui, l'identité de l'utilisateur suffit.
                cookie: cookie().unwrap_or_else(|| vec![0; COOKIE_SIZE]),
            }))
            .context("connexion au serveur de son")?;
        connection.version = reply.version.min(protocol::MAX_VERSION);
        ensure!(
            connection.version >= protocol::MIN_VERSION,
            "serveur de son trop ancien"
        );
        let mut props = Props::new();
        for (prop, value) in [
            (Prop::ApplicationName, "Memento"),
            (Prop::ApplicationId, "memento"),
            (Prop::ApplicationIconName, "memento"),
            (Prop::ApplicationProcessBinary, "memento"),
        ] {
            props.set(prop, text(value));
        }
        let own = std::process::id().to_string();
        props.set(Prop::ApplicationProcessId, text(&own));
        let _: SetClientNameReply = connection.ask(Command::SetClientName(props))?;
        Ok(connection)
    }

    /// Pose une question et rend sa réponse.
    pub fn ask<R: CommandReply>(&mut self, command: Command) -> Result<R> {
        let answer = self.exchange(&command)?;
        let mut input = answer.as_slice();
        let mut reader = TagStructReader::new(&mut input, self.version);
        // Déjà lus par `exchange`.
        reader.read_u32()?;
        reader.read_u32()?;
        Ok(reader.read()?)
    }

    /// Donne un ordre et attend qu'il soit suivi.
    pub fn tell(&mut self, command: Command) -> Result<()> {
        self.exchange(&command).map(drop)
    }

    /// Charge un module du serveur et rend son numéro.
    pub fn load(&mut self, name: &CStr, arguments: &str) -> Result<u32> {
        let params = LoadModuleParams {
            name: name.to_owned(),
            arguments: Some(text(arguments)),
        };
        // La réponse a la même forme que celle d'une recherche : un numéro seul.
        let LookupReply(module) = self.ask(Command::LoadModule(params))?;
        Ok(module)
    }

    fn exchange(&mut self, command: &Command) -> Result<Vec<u8>> {
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        let mut message = Vec::new();
        protocol::write_command_message(&mut message, sequence, command, self.version)?;
        if matches!(command, Command::Auth(_)) {
            self.introduce(&message)?;
        } else {
            self.socket.write_all(&message)?;
        }
        let until = Instant::now() + PATIENCE;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let Some((channel, payload)) = self.receive(left)? else {
                bail!("le serveur de son ne répond plus");
            };
            if channel == CONTROL {
                let mut input = payload.as_slice();
                let mut reader = TagStructReader::new(&mut input, self.version);
                let (tag, answered) = (reader.read_u32()?, reader.read_u32()?);
                if answered == sequence && tag == CommandTag::Reply as u32 {
                    return Ok(payload);
                }
                if answered == sequence && tag == CommandTag::Error as u32 {
                    let reason: PulseError = reader.read_enum().unwrap_or(PulseError::Unknown);
                    bail!(Refusal(reason));
                }
            }
            self.keep(channel, payload);
        }
    }

    /// Envoie le premier message avec l'identité de l'utilisateur, garantie par le noyau. C'est
    /// ce qui ouvre PulseAudio quand son mot de passe est introuvable.
    fn introduce(&mut self, message: &[u8]) -> Result<()> {
        const SIZE: u32 = size_of::<libc::ucred>() as u32;
        // SAFETY: ces trois appels ne font que lire des numéros.
        let own = unsafe {
            libc::ucred {
                pid: libc::getpid(),
                uid: libc::getuid(),
                gid: libc::getgid(),
            }
        };
        let mut part = libc::iovec {
            iov_base: message.as_ptr().cast_mut().cast(),
            iov_len: message.len(),
        };
        // Des u64, pour l'alignement qu'attend l'en-tête.
        let mut control = [0u64; 8];
        // SAFETY: une structure C faite d'entiers et de pointeurs, valide à zéro.
        let mut head: libc::msghdr = unsafe { std::mem::zeroed() };
        head.msg_iov = &raw mut part;
        head.msg_iovlen = 1;
        head.msg_control = control.as_mut_ptr().cast();
        // SAFETY: `control` contient largement un en-tête et `ucred` ; `head` et ce qu'il désigne
        // vivent jusqu'à la fin de l'appel, qui ne modifie pas `message`.
        let sent = unsafe {
            head.msg_controllen = libc::CMSG_SPACE(SIZE) as _;
            let first = libc::CMSG_FIRSTHDR(&raw const head);
            (*first).cmsg_level = libc::SOL_SOCKET;
            (*first).cmsg_type = libc::SCM_CREDENTIALS;
            (*first).cmsg_len = libc::CMSG_LEN(SIZE) as _;
            libc::CMSG_DATA(first)
                .cast::<libc::ucred>()
                .write_unaligned(own);
            libc::sendmsg(self.socket.as_raw_fd(), &raw const head, libc::MSG_NOSIGNAL)
        };
        let sent = usize::try_from(sent).map_err(|_| std::io::Error::last_os_error())?;
        self.socket.write_all(&message[sent..])?;
        Ok(())
    }

    /// Range un message arrivé hors de toute question.
    fn keep(&mut self, channel: u32, payload: Vec<u8>) {
        if channel != CONTROL {
            let bytes = payload;
            self.waiting.push_back(Event::Sound { channel, bytes });
        } else if let Ok((_, command)) =
            Command::read_tag_prefixed(&mut payload.as_slice(), self.version)
        {
            // Un message que la bibliothèque ne connaît pas ne sert à rien ici.
            self.waiting.push_back(Event::Message(Box::new(command)));
        }
    }

    /// Prochain message, ou `None` si rien n'arrive à temps.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<Event>> {
        let until = Instant::now() + timeout;
        loop {
            if let Some(event) = self.waiting.pop_front() {
                return Ok(Some(event));
            }
            let left = until.saturating_duration_since(Instant::now());
            match self.receive(left)? {
                Some((channel, payload)) => self.keep(channel, payload),
                None => return Ok(None),
            }
        }
    }

    pub fn write(&mut self, channel: u32, bytes: &[u8]) -> Result<()> {
        let mut message = Vec::with_capacity(protocol::DESCRIPTOR_SIZE + bytes.len());
        protocol::write_memblock(&mut message, channel, bytes, 0)?;
        self.socket.write_all(&message)?;
        Ok(())
    }

    fn receive(&mut self, timeout: Duration) -> Result<Option<(u32, Vec<u8>)>> {
        let until = Instant::now() + timeout;
        loop {
            if let Some(message) = self.complete()? {
                return Ok(Some(message));
            }
            let left = until.saturating_duration_since(Instant::now());
            let mut ready = libc::pollfd {
                fd: self.socket.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // Arrondi au-dessus : attendre 0 ms en boucle occuperait le processeur.
            let wait = left.as_micros().div_ceil(1000).min(60_000) as i32;
            // SAFETY: un seul descripteur, ouvert et valide pendant l'appel.
            if unsafe { libc::poll(&mut ready, 1, wait) } <= 0 {
                if left.is_zero() {
                    return Ok(None);
                }
                continue;
            }
            let mut chunk = [0; 16 << 10];
            match self.socket.read(&mut chunk) {
                Ok(0) => bail!("le serveur de son s'est arrêté"),
                Ok(count) => self.incoming.extend_from_slice(&chunk[..count]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Retire un message entier de ce qui est arrivé.
    fn complete(&mut self) -> Result<Option<(u32, Vec<u8>)>> {
        const HEAD: usize = protocol::DESCRIPTOR_SIZE;
        if self.incoming.len() < HEAD {
            return Ok(None);
        }
        let head: Descriptor = protocol::read_descriptor(&mut &self.incoming[..HEAD])?;
        let length = head.length as usize;
        ensure!(length <= LARGEST, "message illisible du serveur de son");
        if self.incoming.len() < HEAD + length {
            return Ok(None);
        }
        let payload = self.incoming[HEAD..HEAD + length].to_vec();
        self.incoming.drain(..HEAD + length);
        Ok(Some((head.channel, payload)))
    }
}

/// Refus du serveur : la connexion, elle, marche toujours.
#[derive(Debug)]
pub(super) struct Refusal(pub PulseError);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refus du serveur de son ({})", self.0)
    }
}

impl std::error::Error for Refusal {}

/// Distingue un ordre refusé, sans gravité, d'une connexion perdue.
pub(super) fn tolerate(result: Result<()>) -> Result<Option<Refusal>> {
    match result {
        Ok(()) => Ok(None),
        Err(e) => e.downcast::<Refusal>().map(Some),
    }
}

/// Texte d'une propriété.
pub(super) fn property(props: &Props, key: &CStr) -> Option<String> {
    let value = props.get_bytes(key)?;
    let value = value.strip_suffix(b"\0").unwrap_or(value);
    let value = String::from_utf8_lossy(value).trim().to_owned();
    (!value.is_empty()).then_some(value)
}

/// Position du curseur, telle que la montre le bureau : 1 vaut 100 %.
pub(super) fn position(volume: &ChannelVolume) -> f32 {
    let loudest = volume.channels().iter().map(Volume::as_u32).max();
    loudest.unwrap_or(0) as f32 / Volume::NORM.as_u32() as f32
}

/// Le même équilibre entre les voies, avec le curseur à `position`.
pub(super) fn moved(volume: &ChannelVolume, position: f32) -> ChannelVolume {
    let wanted = position.clamp(0.0, 1.0) * Volume::NORM.as_u32() as f32;
    let channels = volume.channels();
    let loudest = channels.iter().map(Volume::as_u32).max().unwrap_or(0) as f32;
    let mut result = ChannelVolume::empty();
    for channel in channels {
        let share = if loudest > 0.0 {
            channel.as_u32() as f32 / loudest
        } else {
            1.0
        };
        result.push(Volume::from_u32_clamped((wanted * share).round() as u32));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(channels: &[u32]) -> ChannelVolume {
        let mut volume = ChannelVolume::empty();
        for raw in channels {
            volume.push(Volume::from_u32_clamped(*raw));
        }
        volume
    }

    #[test]
    fn moving_a_volume_keeps_its_balance() {
        let leaning = volume(&[0x8000, 0x4000]);
        assert_eq!(position(&leaning), 0.5);
        assert_eq!(moved(&leaning, 1.0), volume(&[0x10000, 0x8000]));
        assert_eq!(moved(&leaning, 0.0), volume(&[0, 0]));
        // Remonter d'un volume nul : l'équilibre est perdu, les deux voies repartent ensemble.
        assert_eq!(moved(&volume(&[0, 0]), 0.5), volume(&[0x8000, 0x8000]));
    }

    #[test]
    fn a_property_is_read_without_its_final_zero() {
        let mut props = Props::new();
        props.set(Prop::ApplicationName, c"Firefox");
        assert_eq!(
            property(&props, c"application.name").as_deref(),
            Some("Firefox")
        );
        assert_eq!(property(&props, c"media.name"), None);
    }
}
