//! Accès au son d'un processus, partagé par les effets et l'enregistrement.

use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::BLOB;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
    WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{IUnknown, Interface, Ref, implement, w};

use crate::media::SAMPLE_RATE;
use crate::system::TICKS_PER_SECOND;

/// Événement que WASAPI déclenche à chaque paquet.
pub(crate) struct Ready(HANDLE);

impl Ready {
    pub fn new() -> Result<Self> {
        // SAFETY: création sans pointeur ; le handle est fermé par Drop.
        Ok(Self(unsafe { CreateEventW(None, false, false, None) }?))
    }

    pub fn handle(&self) -> HANDLE {
        self.0
    }

    pub fn set(&self) {
        // SAFETY: handle valide tant que `self` vit.
        let _ = unsafe { SetEvent(self.0) };
    }

    pub fn wait(&self, milliseconds: u32) {
        // SAFETY: handle valide tant que `self` vit.
        unsafe { WaitForSingleObject(self.0, milliseconds) };
    }
}

// SAFETY: un événement se déclenche et s'attend depuis n'importe quel thread.
unsafe impl Send for Ready {}
// SAFETY: idem.
unsafe impl Sync for Ready {}

impl Drop for Ready {
    fn drop(&mut self) {
        // SAFETY: handle créé par CreateEventW et fermé une seule fois.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Priorité que Windows réserve au son : un jeu gourmand ne le fait pas craquer.
pub(crate) struct Priority(HANDLE);

impl Priority {
    pub fn raise() -> Option<Self> {
        let mut index = 0;
        // SAFETY: nom de tâche connu de Windows, index local.
        unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) }
            .ok()
            .map(Self)
    }
}

impl Drop for Priority {
    fn drop(&mut self) {
        // SAFETY: rendu sur le thread qui l'a pris.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

/// Repère un flux qui rattrape une longue pause.
///
/// Après une mise en veille, Windows livre tout le son du temps écoulé, heures comprises : chaque
/// prise occupe alors un cœur du processeur. Mieux vaut l'abandonner et en ouvrir une neuve.
#[derive(Default)]
pub(crate) struct Backlog {
    /// Début de la seconde en cours, et trames reçues depuis.
    since: i64,
    frames: i64,
}

impl Backlog {
    /// Retard qu'un flux peut encore rattraper sans gêner personne.
    const MOST: i64 = 5 * TICKS_PER_SECOND;

    /// `captured_at` : instant annoncé par Windows, ou zéro.
    pub fn is_hopeless(&mut self, now: i64, captured_at: u64, frames: u32) -> bool {
        if now - self.since >= TICKS_PER_SECOND {
            self.since = now;
            self.frames = 0;
        }
        self.frames += i64::from(frames);
        let received = self.frames * TICKS_PER_SECOND / i64::from(SAMPLE_RATE);
        let late = i64::try_from(captured_at).is_ok_and(|at| at > 0 && now - at > Self::MOST);
        late || received > Self::MOST
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(mpsc::Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

/// Capte un processus et ses enfants, ou tout sauf eux. Demande Windows 10 2004.
pub(crate) fn process_loopback(pid: u32, mode: PROCESS_LOOPBACK_MODE) -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: mode,
            },
        },
    };
    // Le blob vise la pile : ManuallyDrop empêche PropVariantClear de tenter de le libérer.
    let variant = std::mem::ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of_val(&params) as u32,
                        pBlobData: (&raw mut params).cast(),
                    },
                },
            }),
        },
    });
    let (sender, receiver) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(sender).into();
    // SAFETY: `params` et `variant` vivent jusqu'à la fin de l'activation, attendue ci-dessous.
    unsafe {
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*variant),
            &handler,
        )?;
        if receiver.recv_timeout(Duration::from_secs(5)).is_err() {
            bail!("activation de la capture audio sans réponse");
        }
        let mut result = windows::core::HRESULT(0);
        let mut client: Option<IUnknown> = None;
        operation.GetActivateResult(&mut result, &mut client)?;
        result.ok()?;
        Ok(client.context("capture audio non activée")?.cast()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = TICKS_PER_SECOND / 1000;

    #[test]
    fn a_short_hiccup_is_caught_up() {
        let mut backlog = Backlog::default();
        let now = 3_600_000 * MS;
        // Deux secondes livrées d'un coup, puis le cours normal.
        for packet in 0..200 {
            let at = now - 2000 * MS + packet * 10 * MS;
            assert!(!backlog.is_hopeless(now, at as u64, 480));
        }
        for packet in 1..500 {
            let now = now + packet * 10 * MS;
            assert!(!backlog.is_hopeless(now, (now - 10 * MS) as u64, 480));
        }
    }

    #[test]
    fn the_sound_of_a_night_is_dropped() {
        let now = 9 * 3_600_000 * MS;
        assert!(Backlog::default().is_hopeless(now, (now - 6000 * MS) as u64, 480));
        // Même si Windows date mal ce qu'il rattrape.
        let mut backlog = Backlog::default();
        let flood = (0..600).any(|_| backlog.is_hopeless(now, 0, 480));
        assert!(flood);
    }
}
