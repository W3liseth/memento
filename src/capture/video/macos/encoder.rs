//! Encodage H.264 par VideoToolbox : la puce vidéo du Mac, ou son processeur à défaut.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::*;
use objc2_core_video::*;
use objc2_video_toolbox::*;
use parking_lot::Mutex;

use super::super::{Encoded, Sink};
use crate::capture::nal::contains_idr;
use crate::capture::store::VideoFormat;
use crate::media::picture::to_annex_b;
use crate::system::TICKS_PER_SECOND;

/// Images que l'encodeur peut avoir en chantier.
const QUEUE: usize = 4;

/// Images encodées, en Annex B, dans l'ordre où elles sont entrées. Vide : image abandonnée.
type Finished = Mutex<VecDeque<Result<Vec<u8>>>>;

pub(super) struct Encoder {
    pub name: &'static str,
    session: CFRetained<VTCompressionSession>,
    finished: Arc<Finished>,
    /// Compte que la session tient sur `finished`.
    held: *const Finished,
    /// Temps et durée des images en chantier.
    times: VecDeque<(i64, i64)>,
}

impl Encoder {
    pub fn open(format: &VideoFormat) -> Result<Self> {
        let finished = Arc::new(Finished::default());
        let held = Arc::into_raw(Arc::clone(&finished));
        let mut session = ptr::null_mut();
        // SAFETY: dictionnaire de la forme attendue ; `held` vit jusqu'à la fin de la session,
        // dans `Drop`.
        let session = unsafe {
            let wanted = CFDictionary::from_slices(
                &[kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder],
                &[CFBoolean::new(true)],
            );
            let status = VTCompressionSession::create(
                None,
                format.width as i32,
                format.height as i32,
                kCMVideoCodecType_H264,
                Some(wanted.as_opaque()),
                None,
                None,
                Some(receive),
                held.cast_mut().cast(),
                NonNull::from(&mut session),
            );
            let Some(session) = NonNull::new(session).filter(|_| status == 0) else {
                drop(Arc::from_raw(held));
                anyhow::bail!("ouverture de l'encodeur vidéo ({status})");
            };
            CFRetained::from_raw(session)
        };
        let mut encoder = Self {
            name: "Apple VideoToolbox",
            session,
            finished,
            held,
            times: VecDeque::new(),
        };
        encoder.configure(format)?;
        if !encoder.is_hardware() {
            encoder.name = "Apple VideoToolbox (processeur)";
        }
        Ok(encoder)
    }

    fn configure(&self, format: &VideoFormat) -> Result<()> {
        let (rate, fps) = (format.bitrate as i32, format.fps as i32);
        // Le double du débit moyen au plus, sur une seconde : octets, puis durée.
        let limits = CFArray::from_retained_objects(&[
            CFNumber::new_i64(i64::from(format.bitrate) * 2 / 8),
            CFNumber::new_i64(1),
        ]);
        let waiting = QUEUE as i32 - 1;
        let [rate, fps, group, seconds, waiting] =
            [rate, fps, fps * 2, 2, waiting].map(CFNumber::new_i32);
        // SAFETY: constantes de macOS, et valeurs du type que chacune attend.
        unsafe {
            for (key, value) in [
                (
                    kVTCompressionPropertyKey_RealTime,
                    CFBoolean::new(true).as_ref(),
                ),
                // Les images ressortent dans l'ordre où elles entrent.
                (
                    kVTCompressionPropertyKey_AllowFrameReordering,
                    CFBoolean::new(false).as_ref(),
                ),
                (kVTCompressionPropertyKey_AverageBitRate, rate.as_ref()),
            ] {
                self.set(key, value).with_context(|| key.to_string())?;
            }
            // Tout le reste améliore l'image, mais un encodeur peut ne pas le connaître.
            let optional: [(&CFString, &CFType); 9] = [
                (
                    kVTCompressionPropertyKey_ProfileLevel,
                    kVTProfileLevel_H264_High_AutoLevel.as_ref(),
                ),
                (kVTCompressionPropertyKey_DataRateLimits, limits.as_ref()),
                (kVTCompressionPropertyKey_ExpectedFrameRate, fps.as_ref()),
                (
                    kVTCompressionPropertyKey_MaxKeyFrameInterval,
                    group.as_ref(),
                ),
                (
                    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                    seconds.as_ref(),
                ),
                (
                    kVTCompressionPropertyKey_ColorPrimaries,
                    kCVImageBufferColorPrimaries_ITU_R_709_2.as_ref(),
                ),
                (
                    kVTCompressionPropertyKey_TransferFunction,
                    kCVImageBufferTransferFunction_ITU_R_709_2.as_ref(),
                ),
                (
                    kVTCompressionPropertyKey_YCbCrMatrix,
                    kCVImageBufferYCbCrMatrix_ITU_R_709_2.as_ref(),
                ),
                (
                    kVTCompressionPropertyKey_MaxFrameDelayCount,
                    waiting.as_ref(),
                ),
            ];
            for (key, value) in optional {
                let _ = self.set(key, value);
            }
            let status = self.session.prepare_to_encode_frames();
            ensure!(status == 0, "démarrage de l'encodeur vidéo ({status})");
        }
        Ok(())
    }

    fn set(&self, key: &CFString, value: &CFType) -> Result<()> {
        // SAFETY: session ouverte ; un réglage inconnu est refusé sans effet.
        let status = unsafe { VTSessionSetProperty(&self.session, key, Some(value)) };
        ensure!(status == 0, "réglage de l'encodeur vidéo ({status})");
        Ok(())
    }

    fn is_hardware(&self) -> bool {
        let mut value: *const CFBoolean = ptr::null();
        // SAFETY: cette propriété rend un booléen, à libérer.
        unsafe {
            let status = VTSessionCopyProperty(
                &self.session,
                kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
                None,
                (&raw mut value).cast(),
            );
            NonNull::new(value.cast_mut())
                .filter(|_| status == 0)
                .is_some_and(|value| CFRetained::from_raw(value).as_bool())
        }
    }

    pub fn is_ready(&self) -> bool {
        self.times.len() < QUEUE
    }

    pub fn submit(&mut self, image: &CVImageBuffer, time: i64, duration: i64) -> Result<()> {
        let scale = TICKS_PER_SECOND as i32;
        // SAFETY: image vivante, que macOS retient lui-même le temps de l'encoder.
        let status = unsafe {
            self.session.encode_frame(
                image,
                CMTime::new(time, scale),
                CMTime::new(duration, scale),
                None,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        ensure!(status == 0, "encodage de l'image ({status})");
        self.times.push_back((time, duration));
        Ok(())
    }

    pub fn pump(&mut self, sink: &mut Sink<'_>) -> Result<()> {
        loop {
            let Some(data) = self.finished.lock().pop_front() else {
                return Ok(());
            };
            let data = data?;
            let (time, duration) = self.times.pop_front().context("image de trop")?;
            if !data.is_empty() {
                sink(Encoded {
                    key: contains_idr(&data),
                    data: &data,
                    time,
                    duration,
                })?;
            }
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: une session invalidée n'appelle plus `receive` : son compte sur la liste peut
        // être rendu.
        unsafe {
            self.session.complete_frames(kCMTimeInvalid);
            self.session.invalidate();
            drop(Arc::from_raw(self.held));
        }
    }
}

/// Appelée par macOS pour chaque image, réussie ou non.
unsafe extern "C-unwind" fn receive(
    finished: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    _info: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    // SAFETY: `finished` vit autant que la session, et macOS garde l'image pendant l'appel.
    let (finished, sample) = unsafe { (&*finished.cast::<Finished>(), sample.as_ref()) };
    let data = if status == 0 {
        sample.map_or(Ok(Vec::new()), unpack)
    } else {
        Err(anyhow::anyhow!("encodage de l'image ({status})"))
    };
    finished.lock().push_back(data);
}

/// Image encodée en Annex B, précédée de ses en-têtes si elle peut être la première.
fn unpack(sample: &CMSampleBuffer) -> Result<Vec<u8>> {
    // SAFETY: lectures seules d'un échantillon vivant, dans des tampons de la taille annoncée.
    let raw = unsafe {
        let block = sample.data_buffer().context("image encodée vide")?;
        let mut raw = vec![0u8; block.data_length()];
        let target = NonNull::from(raw.as_mut_slice()).cast();
        let status = block.copy_data_bytes(0, raw.len(), target);
        ensure!(status == 0, "lecture de l'image encodée ({status})");
        raw
    };
    let mut data = Vec::with_capacity(raw.len() + 128);
    to_annex_b(&raw, &mut data)?;
    if contains_idr(&data) {
        let mut whole = headers(sample)?;
        whole.append(&mut data);
        return Ok(whole);
    }
    Ok(data)
}

/// SPS et PPS, que macOS range à part de l'image.
fn headers(sample: &CMSampleBuffer) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    // SAFETY: lecture seule d'un échantillon vivant.
    let format = unsafe { sample.format_description() }.context("en-têtes H.264 absents")?;
    let (mut index, mut count) = (0, 1);
    while index < count {
        let (mut start, mut length, mut prefix) = (ptr::null(), 0, 0);
        // SAFETY: pointeurs valides ; l'en-tête rendu vit autant que `format`.
        let unit = unsafe {
            let status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                &format,
                index,
                &raw mut start,
                &raw mut length,
                &raw mut count,
                &raw mut prefix,
            );
            ensure!(
                status == 0 && !start.is_null() && prefix == 4,
                "en-têtes H.264 inattendus ({status})"
            );
            std::slice::from_raw_parts(start, length)
        };
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
        index += 1;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    /// Dit à quelle vitesse ce Mac encode, en 1080p.
    #[test]
    #[ignore = "mesure l'encodeur de cette machine"]
    fn every_picture_comes_back_in_order() {
        const PICTURES: i64 = 240;
        let format = VideoFormat {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate: 20_000_000,
        };
        let mut image = ptr::null_mut();
        // SAFETY: pointeur valide ; l'image rendue est à libérer.
        let image = unsafe {
            let status = CVPixelBufferCreate(
                None,
                1920,
                1080,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                None,
                NonNull::from(&mut image),
            );
            assert_eq!(status, 0);
            CFRetained::from_raw(NonNull::new(image).expect("image"))
        };
        let mut encoder = Encoder::open(&format).expect("encodeur");
        let step = TICKS_PER_SECOND / 60;
        let mut times = Vec::new();
        let mut slowest = Duration::ZERO;
        let start = Instant::now();
        for at in 0..PICTURES {
            let asked = Instant::now();
            while !encoder.is_ready() {
                assert!(asked.elapsed() < Duration::from_secs(5), "encodeur bloqué");
                std::thread::sleep(Duration::from_micros(200));
                let mut sink = |frame: Encoded<'_>| {
                    times.push(frame.time);
                    Ok(())
                };
                encoder.pump(&mut sink).expect("encodage");
            }
            slowest = slowest.max(asked.elapsed());
            encoder.submit(&image, at * step, step).expect("image");
        }
        let speed = PICTURES as f64 / start.elapsed().as_secs_f64();
        println!("{} : {speed:.0} i/s, au pire {slowest:?}", encoder.name);
        assert!(times.len() as i64 >= PICTURES - QUEUE as i64);
        assert!(
            times
                .iter()
                .enumerate()
                .all(|(n, time)| *time == n as i64 * step)
        );
    }

    /// Mesure provisoire : une image toutes les 16 ms, comme pendant un enregistrement.
    #[test]
    #[ignore = "mesure l'encodeur de cette machine"]
    fn pace() {
        use super::super::camera::{Camera, Subject};
        use crate::capture::sources::{Target, list_monitors};
        let screen = list_monitors()[0].clone();
        let subject = Subject::find(Target::Monitor(screen.handle)).expect("écran");
        let size = (screen.width & !1, screen.height & !1);
        let mut camera = Camera::start(&subject, size, 60, false).expect("caméra");
        let mut frame = None;
        while frame.is_none() {
            frame = camera.latest().expect("image");
        }
        let frame = frame.expect("image");
        drop(camera);
        let step = TICKS_PER_SECOND / 60;
        for (limit, delay, real_time) in [
            (4, 3, true),
            (4, 0, true),
            (4, 1, true),
            (8, 3, true),
            (8, 7, true),
            (8, 0, true),
            (4, 3, false),
            (8, 0, false),
        ] {
            let format = VideoFormat {
                width: size.0,
                height: size.1,
                fps: 60,
                bitrate: 20_000_000,
            };
            let mut encoder = Encoder::open(&format).expect("encodeur");
            // SAFETY: constantes de macOS.
            unsafe {
                let delay = CFNumber::new_i32(delay);
                let set = encoder.set(kVTCompressionPropertyKey_MaxFrameDelayCount, &delay);
                let quick = CFBoolean::new(real_time);
                let quick = encoder.set(kVTCompressionPropertyKey_RealTime, quick);
                print!("réglages {} {} ; ", set.is_ok(), quick.is_ok());
            }
            let start = Instant::now();
            let origin = crate::system::now_ticks();
            let (mut sent, mut refused) = (Vec::new(), 0);
            let (mut back, mut trips) = (0, Vec::new());
            let mut slowest = Duration::ZERO;
            for at in 0..180u32 {
                let due = start + Duration::from_secs(1) * at / 60;
                while Instant::now() < due {
                    encoder
                        .pump(&mut |_| {
                            trips.push(Instant::now().duration_since(sent[back]));
                            back += 1;
                            Ok(())
                        })
                        .expect("encodage");
                    std::thread::sleep(Duration::from_millis(1));
                }
                if encoder.times.len() < limit {
                    let asked = Instant::now();
                    sent.push(asked);
                    encoder
                        .submit(&frame.0, origin + i64::from(at) * step, step)
                        .expect("image");
                    slowest = slowest.max(asked.elapsed());
                } else {
                    refused += 1;
                }
            }
            trips.sort();
            println!(
                "{limit} en chantier, retard {delay}, direct {real_time} : {refused} refusées sur 180, aller-retour {:?} (pire {:?}), envoi au pire {slowest:?}",
                trips[trips.len() / 2],
                trips[trips.len() - 1],
            );
        }
    }
}
