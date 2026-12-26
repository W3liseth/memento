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
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{IUnknown, Interface, Ref, implement};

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

    pub fn wait(&self, milliseconds: u32) {
        // SAFETY: handle valide tant que `self` vit.
        unsafe { WaitForSingleObject(self.0, milliseconds) };
    }
}

impl Drop for Ready {
    fn drop(&mut self) {
        // SAFETY: handle créé par CreateEventW et fermé une seule fois.
        let _ = unsafe { CloseHandle(self.0) };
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
