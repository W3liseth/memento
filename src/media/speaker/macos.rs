//! Sortie audio par une file d'attente de macOS, qui suit d'elle-même la sortie par défaut.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use objc2_audio_toolbox::*;
use objc2_core_audio_types::{AudioTimeStamp, AudioTimeStampFlags};

use crate::media::converter::pcm;
use crate::media::{CHANNELS, FRAME_BYTES, SAMPLE_RATE};
use crate::system::TICKS_PER_SECOND;

/// Trames demandées à la fois au lecteur : 10 ms.
const BLOCK: usize = 480;
/// Blocs en attente : assez pour ne jamais manquer, assez peu pour s'arrêter vite.
const BLOCKS: usize = 8;
/// Un Mac surchargé refuse parfois un départ, et l'accepte un instant plus tard.
const PATIENCE: Duration = Duration::from_secs(3);

/// Joue ce que `fill` écrit, voies entrelacées. `follow` reçoit la durée réellement sortie, en
/// unités de 100 ns, et rend `false` pour arrêter. `is_wanted` est relu juste avant le départ.
pub(in crate::media) fn play(
    fill: &mut dyn FnMut(&mut [i16]) -> Result<()>,
    follow: &dyn Fn(i64) -> bool,
    is_wanted: &dyn Fn() -> bool,
) -> Result<()> {
    let queue = Queue::open()?;
    let mut block = [0i16; BLOCK * CHANNELS];
    for buffer in queue.buffers()? {
        fill(&mut block)?;
        queue.give(buffer, &block)?;
    }
    let since = Instant::now();
    loop {
        if !is_wanted() {
            return Ok(());
        }
        match queue.start() {
            Ok(()) => break,
            Err(e) if since.elapsed() > PATIENCE => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    while follow(queue.played()) {
        let first = queue.empty.recv_timeout(Duration::from_millis(20));
        for buffer in first.into_iter().chain(queue.empty.try_iter()) {
            fill(&mut block)?;
            queue.give(buffer, &block)?;
        }
    }
    Ok(())
}

/// Joue un son bref jusqu'au bout.
pub(crate) fn play_once(samples: &[i16]) -> Result<()> {
    let mut rest = samples.iter();
    let frames = (samples.len() / CHANNELS) as i64;
    // Un peu plus long que le son : la fin attend encore dans la sortie.
    let length = frames * TICKS_PER_SECOND / i64::from(SAMPLE_RATE) + TICKS_PER_SECOND / 5;
    play(
        &mut |block| {
            block.fill_with(|| rest.next().copied().unwrap_or(0));
            Ok(())
        },
        &|played| played < length,
        &|| true,
    )
}

/// Bloc que macOS a fini de lire.
struct Buffer(AudioQueueBufferRef);

// SAFETY: simple adresse ; la file ne touche plus au bloc quand elle le rend.
unsafe impl Send for Buffer {}

struct Queue {
    handle: AudioQueueRef,
    /// Reçoit les blocs finis. Libéré après la file, dans `Drop`.
    sender: *mut Sender<Buffer>,
    empty: Receiver<Buffer>,
}

impl Queue {
    fn open() -> Result<Self> {
        let (sender, empty) = mpsc::channel();
        let mut queue = Self {
            handle: ptr::null_mut(),
            sender: Box::into_raw(Box::new(sender)),
            empty,
        };
        let mut format = pcm(f64::from(SAMPLE_RATE), CHANNELS as u32, 16);
        // SAFETY: description complète ; `sender` vit plus longtemps que la file.
        let status = unsafe {
            AudioQueueNewOutput(
                NonNull::from(&mut format),
                Some(done),
                queue.sender.cast(),
                None,
                None,
                0,
                NonNull::from(&mut queue.handle),
            )
        };
        ensure!(status == 0, "ouverture de la sortie audio ({status})");
        Ok(queue)
    }

    fn buffers(&self) -> Result<Vec<Buffer>> {
        let allocate = |_| {
            let mut buffer = ptr::null_mut();
            let size = (BLOCK * FRAME_BYTES) as u32;
            // SAFETY: file ouverte ; elle libère ses blocs en se fermant.
            let status =
                unsafe { AudioQueueAllocateBuffer(self.handle, size, NonNull::from(&mut buffer)) };
            ensure!(status == 0, "mémoire de la sortie audio ({status})");
            Ok(Buffer(buffer))
        };
        (0..BLOCKS).map(allocate).collect()
    }

    fn give(&self, buffer: Buffer, block: &[i16; BLOCK * CHANNELS]) -> Result<()> {
        // SAFETY: bloc de cette file, à la taille de `block`, et que macOS ne lit pas.
        let status = unsafe {
            let inside = &mut *buffer.0;
            inside
                .mAudioData
                .cast::<i16>()
                .copy_from_nonoverlapping(NonNull::from(block).cast(), block.len());
            inside.mAudioDataByteSize = (BLOCK * FRAME_BYTES) as u32;
            AudioQueueEnqueueBuffer(self.handle, buffer.0, 0, ptr::null())
        };
        ensure!(status == 0, "envoi du son ({status})");
        Ok(())
    }

    fn start(&self) -> Result<()> {
        // SAFETY: file ouverte ; sans date, elle part aussitôt.
        let status = unsafe { AudioQueueStart(self.handle, ptr::null()) };
        ensure!(status == 0, "démarrage de la sortie audio ({status})");
        Ok(())
    }

    /// Durée sortie depuis le départ, en unités de 100 ns.
    fn played(&self) -> i64 {
        // SAFETY: structure de nombres, valide à zéro ; macOS la remplit s'il connaît l'heure.
        let (status, time) = unsafe {
            let mut time: AudioTimeStamp = std::mem::zeroed();
            let status = AudioQueueGetCurrentTime(
                self.handle,
                ptr::null_mut(),
                &raw mut time,
                ptr::null_mut(),
            );
            (status, time)
        };
        if status != 0 || !time.mFlags.contains(AudioTimeStampFlags::SampleTimeValid) {
            return 0;
        }
        let ticks = TICKS_PER_SECOND as f64 / f64::from(SAMPLE_RATE);
        (time.mSampleTime.max(0.0) * ticks) as i64
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        // SAFETY: fermée d'un coup, la file n'appelle plus `done` ensuite : `sender` n'est alors
        // plus à personne d'autre.
        unsafe {
            if !self.handle.is_null() {
                AudioQueueDispose(self.handle, true);
            }
            drop(Box::from_raw(self.sender));
        }
    }
}

/// Appelée par macOS, sur son propre fil, quand un bloc est joué.
unsafe extern "C-unwind" fn done(
    sender: *mut c_void,
    _queue: AudioQueueRef,
    buffer: AudioQueueBufferRef,
) {
    // SAFETY: `sender` vient de `Queue::open` et vit jusqu'à la fermeture de la file.
    let sender = unsafe { &*sender.cast::<Sender<Buffer>>() };
    let _ = sender.send(Buffer(buffer));
}
