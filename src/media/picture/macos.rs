//! Décodage H.264 par VideoToolbox, qui se charge aussi de réduire et de convertir les images.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use objc2_core_foundation::{CFData, CFDictionary, CFRetained, CFString};
use objc2_core_media::*;
use objc2_core_video::*;
use objc2_video_toolbox::*;
use parking_lot::Mutex;

use super::Picture;
use crate::media::mp4::Track;
use crate::system::TICKS_PER_SECOND;

/// Image décodée, dans la mémoire du système.
pub(super) struct Decoded {
    /// Instant d'affichage dans le film.
    pub time: i64,
    image: Image,
}

struct Image(CFRetained<CVImageBuffer>);

// SAFETY: Core Video compte ses références de façon atomique, et personne n'écrit plus dans une
// image décodée.
unsafe impl Send for Image {}
// SAFETY: idem.
unsafe impl Sync for Image {}

type Received = Mutex<Vec<(i64, Image)>>;

pub(super) struct Decoder {
    session: Session,
    format: CFRetained<CMFormatDescription>,
    /// Images rendues par macOS dans l'ordre du fichier.
    received: Arc<Received>,
    /// Les mêmes, rangées par instant d'affichage.
    waiting: BTreeMap<i64, Image>,
    /// Pour chaque instant, le plus petit de ceux qui le suivent dans le fichier.
    floors: BTreeMap<i64, i64>,
    /// Aucune image à venir ne s'affiche avant cet instant.
    floor: i64,
    scaler: Option<Scaler>,
}

impl Decoder {
    pub fn open(track: &Track, size: (u32, u32)) -> Result<Self> {
        let format = describe(track.config(b"avcC").context("en-tête H.264 absent")?, size)?;
        let received = Arc::new(Received::default());
        let mut floors = BTreeMap::new();
        let mut floor = i64::MAX;
        for sample in track.samples.iter().rev() {
            let time = track.to_ticks(sample.time + i64::from(sample.shift));
            floors.insert(time, floor);
            floor = floor.min(time);
        }
        Ok(Self {
            session: Session::open(&format, &received)?,
            format,
            received,
            waiting: BTreeMap::new(),
            floors,
            floor: i64::MIN,
            scaler: None,
        })
    }

    pub fn push(&mut self, sample: &[u8], _key: bool, time: i64) -> Result<()> {
        let buffer = wrap(sample, time, &self.format)?;
        let mut status = self.session.decode(&buffer);
        // Une mise en veille ou un changement de carte graphique emporte le décodeur.
        if status == kVTInvalidSessionErr {
            self.session = Session::open(&self.format, &self.received)?;
            status = self.session.decode(&buffer);
        }
        // Une image abîmée manque, mais la suite se lit.
        ensure!(
            status == 0 || status == kVTVideoDecoderBadDataErr,
            "décodage de l'image ({status})"
        );
        if let Some(floor) = self.floors.get(&time) {
            self.floor = *floor;
        }
        Ok(())
    }

    pub fn pull(&mut self) -> Result<Option<Decoded>> {
        self.waiting.extend(self.received.lock().drain(..));
        let ready = self.waiting.first_key_value();
        if ready.is_none_or(|(time, _)| *time > self.floor) {
            return Ok(None);
        }
        let first = self.waiting.pop_first();
        Ok(first.map(|(time, image)| Decoded { time, image }))
    }

    /// Plus rien ne viendra : fait sortir les dernières images.
    pub fn drain(&mut self) -> Result<()> {
        self.session.wait();
        self.floor = i64::MAX;
        Ok(())
    }

    /// Oublie tout ce qui n'est pas encore rendu.
    pub fn flush(&mut self) -> Result<()> {
        self.session.wait();
        self.received.lock().clear();
        self.waiting.clear();
        self.floor = i64::MIN;
        Ok(())
    }

    pub fn picture(&mut self, decoded: &Decoded, size: (u32, u32)) -> Result<Picture> {
        if self.scaler.as_ref().is_none_or(|s| s.size != size) {
            self.scaler = Some(Scaler::new(size)?);
        }
        let scaler = self.scaler.as_ref().context("conversion absente")?;
        scaler.run(&decoded.image.0)
    }
}

/// Décrit la vidéo à macOS à partir de la boîte `avcC` du MP4.
fn describe(config: &[u8], (width, height): (u32, u32)) -> Result<CFRetained<CMFormatDescription>> {
    let atoms = CFDictionary::from_slices(
        &[&*CFString::from_static_str("avcC")],
        &[&*CFData::from_bytes(config)],
    );
    let mut format = ptr::null();
    // SAFETY: dictionnaires de la forme attendue, vivants pendant l'appel, qui rend un objet à
    // libérer.
    unsafe {
        let extensions = CFDictionary::from_slices(
            &[kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms],
            &[&*atoms],
        );
        let status = CMVideoFormatDescriptionCreate(
            None,
            kCMVideoCodecType_H264,
            width as i32,
            height as i32,
            Some(extensions.as_opaque()),
            NonNull::from(&mut format),
        );
        ensure!(status == 0, "en-tête H.264 refusé par macOS ({status})");
        let format = NonNull::new(format.cast_mut()).context("en-tête H.264 vide")?;
        Ok(CFRetained::from_raw(format))
    }
}

/// Présente à macOS un échantillon du MP4, tel quel.
fn wrap(
    sample: &[u8],
    time: i64,
    format: &CMFormatDescription,
) -> Result<CFRetained<CMSampleBuffer>> {
    ensure!(!sample.is_empty(), "image vide");
    let mut block = ptr::null_mut();
    let mut buffer = ptr::null_mut();
    // SAFETY: macOS alloue le bloc à la taille de `sample`, puis le remplit ; les pointeurs sont
    // valides pendant les appels, qui rendent des objets à libérer.
    unsafe {
        let status = CMBlockBuffer::create_with_memory_block(
            None,
            ptr::null_mut(),
            sample.len(),
            None,
            ptr::null(),
            0,
            sample.len(),
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::from(&mut block),
        );
        ensure!(status == 0, "mémoire de l'image ({status})");
        let block = CFRetained::from_raw(NonNull::new(block).context("mémoire de l'image")?);
        let status = CMBlockBuffer::replace_data_bytes(
            NonNull::from(sample).cast(),
            &block,
            0,
            sample.len(),
        );
        ensure!(status == 0, "copie de l'image ({status})");
        let timing = CMSampleTimingInfo {
            duration: kCMTimeInvalid,
            presentationTimeStamp: CMTime::new(time, TICKS_PER_SECOND as i32),
            decodeTimeStamp: kCMTimeInvalid,
        };
        let size = sample.len();
        let status = CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(format),
            1,
            1,
            &raw const timing,
            1,
            &raw const size,
            NonNull::from(&mut buffer),
        );
        ensure!(status == 0, "préparation de l'image ({status})");
        Ok(CFRetained::from_raw(
            NonNull::new(buffer).context("préparation de l'image")?,
        ))
    }
}

/// Session de décodage ouverte. Garde en vie la liste que `receive` remplit.
struct Session {
    session: CFRetained<VTDecompressionSession>,
    received: *const Received,
}

impl Session {
    fn open(format: &CMFormatDescription, received: &Arc<Received>) -> Result<Self> {
        let received = Arc::into_raw(Arc::clone(received));
        let callback = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(receive),
            decompressionOutputRefCon: received.cast_mut().cast(),
        };
        let mut session = ptr::null_mut();
        // SAFETY: `received` vit jusqu'à la fin de la session, dans `Drop`.
        let opened = unsafe {
            let status = VTDecompressionSession::create(
                None,
                format,
                None,
                None,
                &raw const callback,
                NonNull::from(&mut session),
            );
            NonNull::new(session)
                .filter(|_| status == 0)
                .map(|session| CFRetained::from_raw(session))
                .with_context(|| format!("ouverture du décodeur vidéo ({status})"))
        };
        if opened.is_err() {
            // SAFETY: rend le compte pris plus haut, dont aucune session ne se sert.
            unsafe { drop(Arc::from_raw(received)) };
        }
        Ok(Self {
            session: opened?,
            received,
        })
    }

    fn decode(&self, buffer: &CMSampleBuffer) -> i32 {
        // SAFETY: échantillon complet ; aucune valeur n'accompagne l'image.
        unsafe {
            self.session.decode_frame(
                buffer,
                VTDecodeFrameFlags::empty(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        }
    }

    fn wait(&self) {
        // SAFETY: session ouverte. Un échec veut dire qu'il n'y avait plus rien à attendre.
        unsafe {
            self.session.finish_delayed_frames();
            self.session.wait_for_asynchronous_frames();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.wait();
        // SAFETY: une session invalidée n'appelle plus `receive` : son compte sur la liste peut
        // être rendu.
        unsafe {
            self.session.invalidate();
            drop(Arc::from_raw(self.received));
        }
    }
}

// SAFETY: une session peut changer de fil, et `received` n'est qu'un compte d'`Arc`.
unsafe impl Send for Session {}

/// Appelée par macOS pour chaque image, réussie ou non.
unsafe extern "C-unwind" fn receive(
    received: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    _info: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    time: CMTime,
    _duration: CMTime,
) {
    let Some(image) = NonNull::new(image).filter(|_| status == 0) else {
        return;
    };
    // SAFETY: `received` vit autant que la session, et macOS garde l'image pendant l'appel.
    let (received, image) = unsafe { (&*received.cast::<Received>(), CFRetained::retain(image)) };
    received.lock().push((time.value, Image(image)));
}

/// Réduit une image et la convertit en couleurs d'écran.
struct Scaler {
    session: CFRetained<VTPixelTransferSession>,
    /// Image réduite, réécrite à chaque fois.
    target: Image,
    size: (u32, u32),
}

impl Scaler {
    fn new(size: (u32, u32)) -> Result<Self> {
        let mut session = ptr::null_mut();
        let mut target = ptr::null_mut();
        // SAFETY: les deux appels rendent des objets à libérer.
        unsafe {
            let status = VTPixelTransferSession::create(None, NonNull::from(&mut session));
            let session = NonNull::new(session).filter(|_| status == 0);
            let session = session.with_context(|| format!("conversion d'images ({status})"))?;
            let session = CFRetained::from_raw(session);
            let status = CVPixelBufferCreate(
                None,
                size.0 as usize,
                size.1 as usize,
                kCVPixelFormatType_32BGRA,
                None,
                NonNull::from(&mut target),
            );
            let target = NonNull::new(target).filter(|_| status == 0);
            let target = target.with_context(|| format!("mémoire de l'image ({status})"))?;
            Ok(Self {
                session,
                target: Image(CFRetained::from_raw(target)),
                size,
            })
        }
    }

    fn run(&self, image: &CVImageBuffer) -> Result<Picture> {
        let target = &self.target.0;
        // SAFETY: deux images vivantes ; personne d'autre n'utilise `target`.
        let status = unsafe { self.session.transfer_image(image, target) };
        ensure!(status == 0, "conversion de l'image ({status})");
        let reading = CVPixelBufferLockFlags::ReadOnly;
        // SAFETY: la mémoire n'est lue qu'entre la prise et la remise du verrou, ligne par ligne,
        // sur la largeur de l'image.
        let rgba = unsafe {
            let status = CVPixelBufferLockBaseAddress(target, reading);
            ensure!(status == 0, "lecture de l'image ({status})");
            let start = CVPixelBufferGetBaseAddress(target)
                .cast::<u8>()
                .cast_const();
            let pitch = CVPixelBufferGetBytesPerRow(target);
            let (width, height) = (self.size.0 as usize, self.size.1 as usize);
            let mut rgba = Vec::with_capacity(width * height * 4);
            for line in 0..height {
                let line = std::slice::from_raw_parts(start.add(line * pitch), width * 4);
                let pixels = line.as_chunks::<4>().0.iter();
                rgba.extend(pixels.flat_map(|&[b, g, r, _]| [r, g, b, 255]));
            }
            CVPixelBufferUnlockBaseAddress(target, reading);
            rgba
        };
        Ok(Picture {
            width: self.size.0,
            height: self.size.1,
            rgba,
        })
    }
}

impl Drop for Scaler {
    fn drop(&mut self) {
        // SAFETY: session ouverte par `new`.
        unsafe { self.session.invalidate() };
    }
}

// SAFETY: une session de conversion peut changer de fil ; `&mut Decoder` en réserve l'usage.
unsafe impl Send for Scaler {}
