//! Atténuation des applications dont Memento rejoue le son.
//!
//! Baisser une application de 80 dB la rend inaudible sans rien perdre : Windows mélange en
//! virgule flottante, et Memento remonte d'autant ce qu'il capte. C'est le volume des voies qui
//! sert, pas celui de l'application : le curseur de Windows ne bouge pas.
//!
//! Windows retient ce volume d'un lancement à l'autre. Il faut donc toujours le rendre, même
//! quand l'application s'est fermée, et même si Memento s'arrête brutalement : un second
//! processus y veille.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};

use anyhow::{Context, Result};
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IAudioSessionControl, IAudioSessionControl2, IAudioSessionManager2,
    IChannelAudioVolume, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::core::Interface;

use crate::system::ComGuard;

const ARGUMENT: &str = "--garde";

/// Atténuation, et ce que Memento remet ensuite.
pub(super) const QUIET: f32 = 1e-4;
pub(super) const MAKEUP: f32 = 1e4;

fn scale(channels: &IChannelAudioVolume, change: impl Fn(&[f32]) -> Option<f32>) -> Result<()> {
    // SAFETY: interface COM vivante ; les tranches ont la taille annoncée par Windows.
    unsafe {
        let count = channels.GetChannelCount()? as usize;
        let mut volumes = vec![0.0; count];
        channels.GetAllVolumes(&mut volumes)?;
        let Some(factor) = change(&volumes) else {
            return Ok(());
        };
        for volume in &mut volumes {
            *volume = (*volume * factor).min(1.0);
            // 1e-4 n'est pas exact en binaire : on retombe sur un vrai 1.
            if *volume > 0.9999 {
                *volume = 1.0;
            }
        }
        channels.SetAllVolumes(&volumes, std::ptr::null())?;
    }
    Ok(())
}

fn is_quiet(volumes: &[f32]) -> bool {
    let loudest = volumes.iter().copied().fold(0.0, f32::max);
    loudest > 0.0 && loudest < QUIET * 1.01
}

pub(super) fn attenuate(channels: &IChannelAudioVolume) -> Result<()> {
    scale(channels, |volumes| (!is_quiet(volumes)).then_some(QUIET))
}

/// Sans effet sur une application que Memento n'a pas atténuée.
pub(super) fn restore(channels: &IChannelAudioVolume) -> Result<()> {
    scale(channels, |volumes| is_quiet(volumes).then_some(MAKEUP))
}

/// Volume à remettre à chaque processus dont Memento rejoue le son.
pub(super) type Volumes = BTreeMap<u32, f32>;

/// Processus qui rend leur volume aux applications si Memento s'arrête brutalement.
///
/// Il lit les volumes sur son entrée, une ligne à la fois. Windows ferme ce tuyau dès que
/// Memento disparaît, quelle que soit la raison : c'est le signal.
pub(super) struct Guard {
    child: Child,
    input: ChildStdin,
    told: Volumes,
}

impl Guard {
    pub fn spawn() -> Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .arg(ARGUMENT)
            .stdin(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()
            .context("lancement du garde des volumes")?;
        let input = child.stdin.take().context("garde des volumes sourd")?;
        Ok(Self {
            child,
            input,
            told: Volumes::new(),
        })
    }

    /// À appeler avant d'atténuer ou de changer un volume.
    pub fn tell(&mut self, volumes: Volumes) -> Result<()> {
        if volumes != self.told {
            let mut line = serde_json::to_string(&volumes)?;
            line.push('\n');
            self.input.write_all(line.as_bytes())?;
            self.told = volumes;
        }
        Ok(())
    }

    /// Memento a tout rendu lui-même.
    pub fn dismiss(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Corps de ce processus, si la ligne de commande le demande. Rend `true` une fois fini.
pub(crate) fn run() -> bool {
    if std::env::args().nth(1).as_deref() != Some(ARGUMENT) {
        return false;
    }
    let _ = restore_all(&last_told(std::io::stdin().lock()));
    true
}

/// Attend la fin de Memento. Une ligne coupée par son arrêt ne compte pas.
fn last_told(input: impl BufRead) -> Volumes {
    let mut last = Volumes::new();
    for line in input.lines().map_while(Result::ok) {
        if let Ok(volumes) = serde_json::from_str(&line) {
            last = volumes;
        }
    }
    last
}

fn restore_all(volumes: &Volumes) -> Result<()> {
    let _com = ComGuard::new(COINIT_MULTITHREADED)?;
    // SAFETY: énumération COM standard, indices bornés par GetCount.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        for index in 0..devices.GetCount()? {
            let manager: IAudioSessionManager2 = devices.Item(index)?.Activate(CLSCTX_ALL, None)?;
            let sessions = manager.GetSessionEnumerator()?;
            for index in 0..sessions.GetCount()? {
                if let Ok(session) = sessions.GetSession(index) {
                    let _ = restore_session(&session, volumes);
                }
            }
        }
    }
    Ok(())
}

fn restore_session(session: &IAudioSessionControl, volumes: &Volumes) -> Result<()> {
    // SAFETY: interfaces COM vivantes.
    unsafe {
        let pid = session.cast::<IAudioSessionControl2>()?.GetProcessId()?;
        // Le volume d'abord : l'application ne doit pas s'entendre trop fort, même un instant.
        if let Some(volume) = volumes.get(&pid) {
            let control: ISimpleAudioVolume = session.cast()?;
            control.SetMasterVolume(volume.clamp(0.0, 1.0), std::ptr::null())?;
        }
    }
    restore(&session.cast()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guard_keeps_the_last_complete_line() {
        let told = last_told("{\"7\":0.5}\n{\"7\":0.25,\"9\":1.0}\n{\"7\":0.".as_bytes());
        assert_eq!(told, Volumes::from([(7, 0.25), (9, 1.0)]));
        assert_eq!(last_told(&b""[..]), Volumes::new());
    }
}
