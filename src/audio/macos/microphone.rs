//! Micro par défaut, pour l'enregistrement.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use objc2_audio_toolbox::*;
use objc2_core_audio_types::{AudioStreamPacketDescription, AudioTimeStamp};

use super::hal::{self, INPUT, Object};
use crate::audio::dsp::Frame;
use crate::audio::is_virtual;
use crate::media::SAMPLE_RATE;
use crate::media::converter::pcm;

/// Trames reçues à la fois : 10 ms.
const BLOCK: u32 = 480;
const BLOCKS: usize = 8;

pub(crate) struct Microphone {
    device: Object,
    is_treated: bool,
    handle: AudioQueueRef,
    /// Reçoit le son. Libéré après la file, dans `Drop`.
    sender: *mut Sender<Sound>,
    sounds: Receiver<Sound>,
}

/// Un bloc de son, et l'instant où il finit.
type Sound = (i64, Vec<Frame>);

impl Microphone {
    pub fn open() -> Result<Self> {
        let device = current().context("aucun micro détecté")?;
        let inputs = hal::devices(INPUT)?;
        let known = inputs.iter().find(|(_, object)| *object == device);
        let (sender, sounds) = mpsc::channel();
        let mut microphone = Self {
            device,
            is_treated: known.is_some_and(|(device, _)| is_virtual(device)),
            handle: ptr::null_mut(),
            sender: Box::into_raw(Box::new(sender)),
            sounds,
        };
        // Une seule voie : la voix ira des deux côtés.
        let mut format = pcm(f64::from(SAMPLE_RATE), 1, 32);
        // SAFETY: description complète ; `sender` vit plus longtemps que la file, qui libère
        // elle-même ses blocs.
        unsafe {
            let status = AudioQueueNewInput(
                NonNull::from(&mut format),
                Some(receive),
                microphone.sender.cast(),
                None,
                None,
                0,
                NonNull::from(&mut microphone.handle),
            );
            ensure!(status == 0, "ouverture du micro ({status})");
            for _ in 0..BLOCKS {
                let mut buffer = ptr::null_mut();
                let size = BLOCK * size_of::<f32>() as u32;
                let status =
                    AudioQueueAllocateBuffer(microphone.handle, size, NonNull::from(&mut buffer));
                ensure!(status == 0, "mémoire du micro ({status})");
                let status = AudioQueueEnqueueBuffer(microphone.handle, buffer, 0, ptr::null());
                ensure!(status == 0, "préparation du micro ({status})");
            }
            let status = AudioQueueStart(microphone.handle, ptr::null());
            ensure!(status == 0, "démarrage du micro ({status})");
        }
        Ok(microphone)
    }

    /// Son arrivé avant `timeout`, s'il y en a.
    pub fn listen(&self, timeout: Duration) -> Result<Option<Sound>> {
        match self.sounds.recv_timeout(timeout) {
            Ok(sound) => Ok(Some(sound)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => bail!("micro perdu"),
        }
    }

    /// Ce micro est un câble virtuel, qui rend la voix que Memento a déjà traitée.
    pub fn is_treated(&self) -> bool {
        self.is_treated
    }

    /// Un autre micro est devenu celui par défaut.
    pub fn is_outdated(&self) -> bool {
        current() != Some(self.device)
    }
}

fn current() -> Option<Object> {
    let device = hal::default_device(INPUT).get().ok();
    device.filter(|device| *device != 0)
}

impl Drop for Microphone {
    fn drop(&mut self) {
        // SAFETY: fermée d'un coup, la file n'appelle plus `receive` ensuite : `sender` n'est
        // alors plus à personne d'autre.
        unsafe {
            if !self.handle.is_null() {
                AudioQueueDispose(self.handle, true);
            }
            drop(Box::from_raw(self.sender));
        }
    }
}

/// Appelée par macOS, sur son propre fil, quand un bloc est plein.
unsafe extern "C-unwind" fn receive(
    sender: *mut c_void,
    queue: AudioQueueRef,
    buffer: AudioQueueBufferRef,
    start: NonNull<AudioTimeStamp>,
    _count: u32,
    _packets: *const AudioStreamPacketDescription,
) {
    // SAFETY: `sender` vient de `Microphone::open` et vit jusqu'à la fermeture de la file ; le
    // bloc, en f32, a la taille annoncée et est à nous jusqu'à ce qu'on le rende.
    unsafe {
        let inside = &*buffer;
        let samples = std::slice::from_raw_parts(
            inside.mAudioData.cast::<f32>().as_ptr(),
            inside.mAudioDataByteSize as usize / size_of::<f32>(),
        );
        let end = hal::end_of(start.as_ref(), samples.len(), f64::from(SAMPLE_RATE));
        let frames = samples.iter().map(|sample| [*sample; 2]).collect();
        let _ = (*sender.cast::<Sender<Sound>>()).send((end, frames));
        AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null());
    }
}
