//! Retour à la normale quand Memento s'arrête, même brutalement.
//!
//! Un canal à effets reçoit ses applications sur une sortie virtuelle, que seul Memento écoute.
//! Le serveur de son la garderait après lui, et ces applications resteraient muettes : un second
//! processus y veille.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};

use anyhow::{Context, Result};
use pulseaudio::protocol::command::{
    ModuleInfoList, MoveStreamParams, SetStreamVolumeParams, SinkInfoList, SinkInputInfoList,
};
use pulseaudio::protocol::{self, SinkFlags, SinkInfo, SinkInputInfo};
use serde::{Deserialize, Serialize};

use super::pulse::{Connection, moved, position, tolerate};

const ARGUMENT: &str = "--garde";
/// Le programme des tests a ses propres arguments : le garde y est l'un d'eux.
const ARGUMENTS: &[&str] = if cfg!(test) {
    &[
        "--ignored",
        "--exact",
        "audio::linux::guard::tests::the_guard",
    ]
} else {
    &[ARGUMENT]
};
/// Début du nom de tout ce que Memento ajoute au serveur de son.
pub(super) const OWN: &str = "memento.";

/// Ce qu'il faut rendre à une application dont Memento rejoue le son.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Return {
    pub gain: f32,
    /// `None` : la sortie par défaut.
    pub output: Option<String>,
}

/// Par numéro de son.
pub(super) type Returns = BTreeMap<u32, Return>;

pub(super) fn is_own(sink: &SinkInfo) -> bool {
    sink.name.to_bytes().starts_with(OWN.as_bytes())
}

/// Volumes liés, un réglage de PulseAudio : le volume d'une application compte celui de sa
/// sortie, et la sortie suit l'application la plus forte.
pub(super) fn is_flat(sink: &SinkInfo) -> bool {
    sink.flags.contains(SinkFlags::FLAT_VOLUME)
}

/// Position à laquelle un volume de 1 correspond.
pub(super) fn full(sink: Option<&SinkInfo>) -> f32 {
    sink.filter(|s| is_flat(s) && !is_own(s))
        .map_or(1.0, |s| position(&s.cvolume))
}

pub(super) fn set_gain(
    server: &mut Connection,
    input: &SinkInputInfo,
    sink: Option<&SinkInfo>,
    gain: f32,
) -> Result<()> {
    // Le serveur élève au cube la position du curseur.
    let position = gain.clamp(0.0, 1.0).cbrt() * full(sink);
    let order = protocol::Command::SetSinkInputVolume(SetStreamVolumeParams {
        index: input.index,
        volume: moved(&input.cvolume, position),
    });
    tolerate(server.tell(order)).map(drop)
}

pub(super) fn move_to(server: &mut Connection, index: u32, sink: u32) -> Result<()> {
    server.tell(protocol::Command::MoveSinkInput(MoveStreamParams {
        index: Some(index),
        device_index: Some(sink),
        device_name: None,
    }))
}

/// Remet les applications sur une vraie sortie, puis retire tout ce que Memento a ajouté.
pub(super) fn hand_back(server: &mut Connection, returns: &Returns) -> Result<()> {
    let sinks: SinkInfoList = server.ask(protocol::Command::GetSinkInfoList)?;
    let inputs: SinkInputInfoList = server.ask(protocol::Command::GetSinkInputInfoList)?;
    let info: protocol::ServerInfo = server.ask(protocol::Command::GetServerInfo)?;
    let named = |name: &[u8]| {
        let mut real = sinks.iter().filter(|s| !is_own(s));
        real.find(|s| s.name.to_bytes() == name)
    };
    let default = info.default_sink_name.as_ref();
    let default = default
        .and_then(|name| named(name.to_bytes()))
        .or_else(|| sinks.iter().find(|s| !is_own(s)));
    for input in &inputs {
        let sink = sinks.iter().find(|s| s.index == input.sink_index);
        if !sink.is_some_and(is_own) {
            continue;
        }
        let due = returns.get(&input.index);
        // Le volume d'abord : l'application ne doit pas s'entendre trop fort, même un instant.
        if let Some(due) = due {
            set_gain(server, input, sink, due.gain)?;
        }
        let output = due.and_then(|due| due.output.as_ref());
        let output = output.and_then(|name| named(name.as_bytes())).or(default);
        if let Some(output) = output {
            tolerate(move_to(server, input.index, output.index))?;
            // Lié à une autre sortie, le volume a changé en route.
            if let Some(due) = due.filter(|_| is_flat(output)) {
                set_gain(server, input, Some(output), due.gain)?;
            }
        }
    }
    let modules: ModuleInfoList = server.ask(protocol::Command::GetModuleInfoList)?;
    // Le dernier chargé d'abord : le micro virtuel s'appuie sur sa sortie.
    for module in modules.iter().rev() {
        let arguments = module.argument.as_ref().map(|a| a.to_string_lossy());
        let added = |key: &str| {
            let mark = format!("{key}={OWN}");
            arguments.as_ref().is_some_and(|a| a.contains(&mark))
        };
        if added("sink_name") || added("source_name") {
            tolerate(server.tell(protocol::Command::UnloadModule(module.index)))?;
        }
    }
    Ok(())
}

/// Le second processus. Il lit ce qu'il aura à rendre sur son entrée, une ligne à la fois ; ce
/// tuyau se ferme dès que Memento disparaît, quelle que soit la raison : c'est le signal.
pub(super) struct Guard {
    child: Child,
    input: ChildStdin,
    told: Returns,
}

impl Guard {
    pub fn spawn() -> Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .args(ARGUMENTS)
            .stdin(Stdio::piped())
            // Un Ctrl+C dans le terminal ne doit arrêter que Memento.
            .process_group(0)
            .spawn()
            .context("lancement du garde des volumes")?;
        let input = child.stdin.take().context("garde des volumes sourd")?;
        Ok(Self {
            child,
            input,
            told: Returns::new(),
        })
    }

    pub fn tell(&mut self, returns: &Returns) -> Result<()> {
        if *returns != self.told {
            let mut line = serde_json::to_string(returns)?;
            line.push('\n');
            self.input.write_all(line.as_bytes())?;
            self.told.clone_from(returns);
        }
        Ok(())
    }

    /// Memento a tout rendu lui-même.
    pub fn dismiss(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Memento a perdu le serveur de son : au garde de faire ce qui peut l'être.
    pub fn release(self) {
        let Self {
            mut child, input, ..
        } = self;
        drop(input);
        let _ = child.wait();
    }
}

/// Corps de ce processus, si la ligne de commande le demande. Rend `true` une fois fini.
pub(crate) fn run() -> bool {
    if std::env::args().nth(1).as_deref() != Some(ARGUMENT) {
        return false;
    }
    serve();
    true
}

fn serve() {
    let returns = last_told(std::io::stdin().lock());
    let _ = Connection::open().and_then(|mut server| hand_back(&mut server, &returns));
}

/// Attend la fin de Memento. Une ligne coupée par son arrêt ne compte pas.
fn last_told(input: impl BufRead) -> Returns {
    let mut last = Returns::new();
    for line in input.lines().map_while(Result::ok) {
        if let Ok(returns) = serde_json::from_str(&line) {
            last = returns;
        }
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "second processus de l'essai du mixeur"]
    fn the_guard() {
        serve();
    }

    #[test]
    fn the_guard_keeps_the_last_complete_line() {
        let due = |gain, output: Option<&str>| Return {
            gain,
            output: output.map(str::to_owned),
        };
        let returns = Returns::from([(7, due(0.25, None)), (9, due(1.0, Some("casque")))]);
        let mut said = serde_json::to_string(&returns).expect("ligne");
        said.push_str("\n{\"7\":{\"gain\":0.");
        assert_eq!(last_told(said.as_bytes()), returns);
        assert_eq!(last_told(&b""[..]), Returns::new());
    }
}
