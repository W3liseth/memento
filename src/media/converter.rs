//! Convertisseur de son de macOS : AAC dans les deux sens, et changement de fréquence.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use anyhow::{Context, Result, ensure};
use objc2_audio_toolbox::*;
use objc2_core_audio_types::*;

/// Réponse de `supply` quand il n'a plus rien pour l'instant : « vide ».
const EMPTY: i32 = i32::from_be_bytes(*b"vide");

pub(crate) struct Converter {
    handle: AudioConverterRef,
    feed: Box<Feed>,
    /// Voies à la sortie.
    channels: u32,
}

/// Ce que le convertisseur n'a pas encore pris.
struct Feed {
    waiting: Vec<u8>,
    /// Dernier morceau donné. macOS peut le relire jusqu'à sa demande suivante.
    held: Vec<u8>,
    /// Octets d'une trame ; zéro quand `waiting` est un seul paquet compressé.
    frame: usize,
    channels: u32,
    packet: AudioStreamPacketDescription,
    /// Plus rien ne viendra.
    finished: bool,
}

/// Son non compressé, voies entrelacées.
pub(crate) fn pcm(rate: f64, channels: u32, bits: u32) -> AudioStreamBasicDescription {
    let kind = if bits == 32 {
        kAudioFormatFlagIsFloat
    } else {
        kAudioFormatFlagIsSignedInteger
    };
    let frame = channels * bits / 8;
    AudioStreamBasicDescription {
        mSampleRate: rate,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kind | kAudioFormatFlagIsPacked,
        mBytesPerPacket: frame,
        mFramesPerPacket: 1,
        mBytesPerFrame: frame,
        mChannelsPerFrame: channels,
        mBitsPerChannel: bits,
        mReserved: 0,
    }
}

/// AAC-LC, par paquets de 1024 trames.
pub(crate) fn aac(rate: f64, channels: u32) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        mSampleRate: rate,
        mFormatID: kAudioFormatMPEG4AAC,
        mFormatFlags: 0,
        mBytesPerPacket: 0,
        mFramesPerPacket: super::AAC_FRAME as u32,
        mBytesPerFrame: 0,
        mChannelsPerFrame: channels,
        mBitsPerChannel: 0,
        mReserved: 0,
    }
}

impl Converter {
    pub fn new(
        mut from: AudioStreamBasicDescription,
        mut to: AudioStreamBasicDescription,
    ) -> Result<Self> {
        let mut handle = ptr::null_mut();
        // SAFETY: descriptions complètes et pointeurs valides pendant l'appel.
        let status = unsafe {
            AudioConverterNew(
                NonNull::from(&mut from),
                NonNull::from(&mut to),
                NonNull::from(&mut handle),
            )
        };
        ensure!(
            status == 0 && !handle.is_null(),
            "conversion du son refusée par macOS ({status})"
        );
        Ok(Self {
            handle,
            feed: Box::new(Feed {
                waiting: Vec::new(),
                held: Vec::new(),
                frame: from.mBytesPerFrame as usize,
                channels: from.mChannelsPerFrame,
                packet: AudioStreamPacketDescription {
                    mStartOffset: 0,
                    mVariableFramesInPacket: 0,
                    mDataByteSize: 0,
                },
                finished: false,
            }),
            channels: to.mChannelsPerFrame,
        })
    }

    pub fn set(&self, property: u32, value: u32) -> Result<()> {
        let mut value = value;
        // SAFETY: propriété d'un seul nombre, lu pendant l'appel.
        let status = unsafe {
            AudioConverterSetProperty(
                self.handle,
                property,
                size_of_val(&value) as u32,
                NonNull::from(&mut value).cast(),
            )
        };
        ensure!(status == 0, "réglage du son refusé par macOS ({status})");
        Ok(())
    }

    /// Trames de silence ajoutées au début.
    pub fn priming(&self) -> Result<u32> {
        let mut info = AudioConverterPrimeInfo {
            leadingFrames: 0,
            trailingFrames: 0,
        };
        let mut size = size_of_val(&info) as u32;
        // SAFETY: structure de la taille annoncée.
        let status = unsafe {
            AudioConverterGetProperty(
                self.handle,
                kAudioConverterPrimeInfo,
                NonNull::from(&mut size),
                NonNull::from(&mut info).cast(),
            )
        };
        ensure!(status == 0, "avance du son inconnue de macOS ({status})");
        Ok(info.leadingFrames)
    }

    /// Ajoute du son à convertir, ou un paquet compressé.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.feed.waiting.extend_from_slice(bytes);
    }

    pub fn finish(&mut self) {
        self.feed.finished = true;
    }

    /// Demande `count` paquets, écrits dans `out`. Rend leur nombre et leur taille : moins que
    /// demandé quand il n'y a plus rien à convertir.
    pub fn take(&mut self, count: u32, out: &mut [u8]) -> Result<(u32, usize)> {
        let mut count = count;
        let mut packet = self.feed.packet;
        let mut list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: self.channels,
                mDataByteSize: u32::try_from(out.len()).context("tampon trop grand")?,
                mData: out.as_mut_ptr().cast(),
            }],
        };
        // SAFETY: `supply` reçoit `feed`, que personne d'autre n'utilise pendant l'appel ;
        // `list` décrit `out` tel qu'il est. Une seule description suffit : un paquet compressé
        // n'est jamais demandé qu'à l'unité.
        let status = unsafe {
            AudioConverterFillComplexBuffer(
                self.handle,
                Some(supply),
                (&raw mut *self.feed).cast(),
                NonNull::from(&mut count),
                NonNull::from(&mut list),
                &raw mut packet,
            )
        };
        ensure!(
            status == 0 || status == EMPTY,
            "conversion du son impossible ({status})"
        );
        Ok((count, list.mBuffers[0].mDataByteSize as usize))
    }

    /// Oublie tout le son reçu.
    pub fn reset(&mut self) -> Result<()> {
        self.feed.waiting.clear();
        self.feed.finished = false;
        // SAFETY: convertisseur ouvert par `new`.
        let status = unsafe { AudioConverterReset(self.handle) };
        ensure!(status == 0, "remise à zéro du son ({status})");
        Ok(())
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        // SAFETY: convertisseur ouvert par `new` et fermé une seule fois.
        unsafe { AudioConverterDispose(self.handle) };
    }
}

// SAFETY: un convertisseur n'est lié à aucun fil, et `&mut self` en réserve l'usage à un seul.
unsafe impl Send for Converter {}

/// Appelée par macOS, pendant `take`, quand il lui faut du son.
unsafe extern "C-unwind" fn supply(
    _converter: AudioConverterRef,
    count: NonNull<u32>,
    list: NonNull<AudioBufferList>,
    packets: *mut *mut AudioStreamPacketDescription,
    feed: *mut c_void,
) -> i32 {
    // SAFETY: `take` donne un `Feed` vivant et à lui seul ; macOS, des pointeurs valides.
    let (feed, count, list) = unsafe {
        (
            &mut *feed.cast::<Feed>(),
            &mut *count.as_ptr(),
            &mut *list.as_ptr(),
        )
    };
    let size = if feed.frame == 0 {
        feed.waiting.len()
    } else {
        (*count as usize * feed.frame).min(feed.waiting.len() / feed.frame * feed.frame)
    };
    feed.held.clear();
    feed.held.extend(feed.waiting.drain(..size));
    *count = match (size, feed.frame) {
        (0, _) => 0,
        (_, 0) => 1,
        (size, frame) => (size / frame) as u32,
    };
    list.mNumberBuffers = 1;
    list.mBuffers[0] = AudioBuffer {
        mNumberChannels: feed.channels,
        mDataByteSize: size as u32,
        mData: feed.held.as_mut_ptr().cast(),
    };
    if !packets.is_null() {
        feed.packet.mDataByteSize = size as u32;
        // SAFETY: macOS attend ici l'adresse de la description, qui vit autant que `feed`.
        unsafe { *packets = &raw mut feed.packet };
    }
    if size == 0 && !feed.finished {
        EMPTY
    } else {
        0
    }
}
