//! Encodage H.264 : carte NVIDIA, puis VA-API (AMD et Intel), puis processeur.
//!
//! Les pilotes sont chargés s'ils sont là : Memento démarre sans eux.

use std::collections::VecDeque;
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use kodecs_nvenc::{cuda, encode as nvenc};
use kodecs_vaapi::encode as vaapi;
use openh264_sys2 as openh264;
use openh264_sys2::source::APILoader;

use super::super::{Encoded, Sink};
use super::picture::Picture;
use crate::capture::nal::contains_idr;
use crate::capture::store::VideoFormat;

/// Images que la carte graphique peut avoir en chantier.
const QUEUE: usize = 4;

/// Encodeur d'une seule sorte. Les images ressortent dans l'ordre où elles entrent.
trait Engine {
    fn is_full(&self) -> bool;
    fn feed(&mut self, picture: &Picture) -> Result<()>;
    /// Ajoute à `out` la plus ancienne image si elle est prête.
    fn collect(&mut self, out: &mut Vec<u8>) -> Result<bool>;
}

pub(super) struct Encoder {
    pub name: &'static str,
    engine: Box<dyn Engine>,
    /// Temps et durée des images en chantier.
    times: VecDeque<(i64, i64)>,
    data: Vec<u8>,
}

impl Encoder {
    pub fn open(format: &VideoFormat) -> Result<Self> {
        Self::first(&ENGINES, format)
    }

    fn first(engines: &[(&'static str, Open)], format: &VideoFormat) -> Result<Self> {
        let mut refusals = Vec::new();
        for &(name, open) in engines {
            match open(format) {
                Ok(engine) => {
                    return Ok(Self {
                        name,
                        engine,
                        times: VecDeque::new(),
                        data: Vec::new(),
                    });
                }
                Err(e) => refusals.push(format!("{name} : {e:#}")),
            }
        }
        bail!("aucun encodeur vidéo ne marche. {}", refusals.join(" ; "))
    }

    pub fn is_ready(&self) -> bool {
        !self.engine.is_full()
    }

    pub fn submit(&mut self, picture: &Picture, time: i64, duration: i64) -> Result<()> {
        self.engine.feed(picture)?;
        self.times.push_back((time, duration));
        Ok(())
    }

    pub fn pump(&mut self, sink: &mut Sink<'_>) -> Result<()> {
        loop {
            self.data.clear();
            if self.times.is_empty() || !self.engine.collect(&mut self.data)? {
                return Ok(());
            }
            let (time, duration) = self.times.pop_front().context("image de trop")?;
            sink(Encoded {
                key: contains_idr(&self.data),
                data: &self.data,
                time,
                duration,
            })?;
        }
    }
}

type Open = fn(&VideoFormat) -> Result<Box<dyn Engine>>;

/// Du plus rapide au plus sûr : le dernier marche partout.
const ENGINES: [(&str, Open); 3] = [
    ("NVIDIA NVENC", Nvenc::open),
    ("VA-API", Vaapi::open),
    ("Processeur", Software::open),
];

/// Images laissées à la carte pendant que la suivante se prépare.
const AHEAD: usize = 1;

struct Nvenc {
    encoder: nvenc::Encoder,
    free: Vec<cuda::Buffer>,
}

impl Nvenc {
    fn open(format: &VideoFormat) -> Result<Box<dyn Engine>> {
        let card = cuda::open(0)?;
        let size = cuda::Size::new(format.width, format.height);
        let mut config = nvenc::Config::new(
            nvenc::Codec::H264(nvenc::Profile::High),
            size,
            nvenc::Framerate::new(format.fps, 1),
            // Deux secondes de réserve : une scène qui s'agite prend ce qu'une scène calme a
            // laissé.
            nvenc::Rate::Constant {
                bitrate: format.bitrate,
                buffer: format.bitrate.saturating_mul(2),
            },
            nvenc::Color::BT709,
        );
        config.gop = NonZeroU32::new(format.fps * 2);
        config.queue_depth = NonZeroUsize::new(QUEUE).context("file vide")?;
        let encoder = nvenc::Encoder::open(&card, &config)?;
        let free = std::iter::repeat_with(|| cuda::Buffer::new(&card, size))
            .take(QUEUE)
            .collect::<Result<_, _>>()?;
        Ok(Box::new(Self { encoder, free }))
    }
}

impl Engine for Nvenc {
    fn is_full(&self) -> bool {
        self.encoder.is_full() || self.free.is_empty()
    }

    fn feed(&mut self, picture: &Picture) -> Result<()> {
        let mut buffer = self.free.pop().context("encodeur plein")?;
        buffer.upload(&picture.data)?;
        self.encoder
            .submit(Arc::new(buffer), nvenc::Force::None)
            .context("encodage NVENC")
    }

    fn collect(&mut self, out: &mut Vec<u8>) -> Result<bool> {
        // Demander à la carte où elle en est rend parfois une image vide. Une image d'avance
        // suffit pour que la plus ancienne soit finie, ou presque.
        if self.free.len() + AHEAD >= QUEUE {
            return Ok(false);
        }
        let done = self.encoder.receive(out).context("encodage NVENC")?;
        let Some(done) = done else {
            return Ok(false);
        };
        ensure!(!out.is_empty(), "NVENC a rendu une image vide");
        self.free.extend(Arc::into_inner(done.input));
        Ok(true)
    }
}

struct Vaapi(vaapi::Encoder);

impl Vaapi {
    fn open(format: &VideoFormat) -> Result<Box<dyn Engine>> {
        let mut config = vaapi::Config::new(
            kodecs_vaapi::Codec::H264,
            format.width,
            format.height,
            format.fps,
            NonZeroU32::new(format.bitrate).context("débit nul")?,
            NonZeroU32::new(format.fps * 2).context("cadence nulle")?,
        );
        config.color = kodecs_vaapi::Color::BT709;
        // De lui-même, il s'interdit les images les plus fines.
        config.qp = Some(1..=51);
        config.queue_depth = NonZeroUsize::new(QUEUE).context("file vide")?;
        Ok(Box::new(Self(vaapi::Encoder::new(config)?)))
    }
}

impl Engine for Vaapi {
    fn is_full(&self) -> bool {
        self.0.is_full()
    }

    fn feed(&mut self, picture: &Picture) -> Result<()> {
        self.0
            .submit_nv12(&picture.data, false)
            .context("encodage VA-API")
    }

    fn collect(&mut self, out: &mut Vec<u8>) -> Result<bool> {
        let done = self.0.try_receive(out).context("encodage VA-API")?;
        Ok(done.is_some())
    }
}

/// OpenH264, livré avec Memento. L'enveloppe Rust ne découpe pas l'image entre plusieurs cœurs :
/// on parle à la bibliothèque directement.
struct Software {
    encoder: *mut openh264::ISVCEncoder,
    width: i32,
    height: i32,
    /// Plans bleu et rouge, qu'OpenH264 veut séparés.
    blue: Vec<u8>,
    red: Vec<u8>,
    done: Option<Vec<u8>>,
    frames: i64,
    fps: u32,
}

/// Au-delà, découper l'image coûte plus que cela ne rapporte.
const MOST_THREADS: usize = 6;

impl Software {
    fn open(format: &VideoFormat) -> Result<Box<dyn Engine>> {
        let cores = std::thread::available_parallelism().map_or(2, NonZeroUsize::get);
        // Le jeu a besoin de l'autre moitié.
        let threads = (cores / 2).clamp(1, MOST_THREADS);
        let width = i32::try_from(format.width)?;
        let height = i32::try_from(format.height)?;
        let bitrate = i32::try_from(format.bitrate)?;
        let chroma = (width * height / 4) as usize;
        let mut software = Self {
            encoder: std::ptr::null_mut(),
            width,
            height,
            blue: vec![0; chroma],
            red: vec![0; chroma],
            done: None,
            frames: 0,
            fps: format.fps,
        };
        // SAFETY: l'encodeur créé ici est libéré par Drop ; les réglages sont lus pendant l'appel.
        let status = unsafe {
            APILoader::WelsCreateSVCEncoder(&mut software.encoder);
            ensure!(!software.encoder.is_null(), "OpenH264 indisponible");
            let calls = &**software.encoder;
            let mut settings = openh264::SEncParamExt::default();
            let defaults = calls.GetDefaultParams.context("OpenH264 incomplet")?;
            defaults(software.encoder, &mut settings);
            settings.iUsageType = openh264::CAMERA_VIDEO_REAL_TIME;
            settings.iPicWidth = width;
            settings.iPicHeight = height;
            settings.iTargetBitrate = bitrate;
            settings.iMaxBitrate = bitrate.saturating_mul(2);
            settings.iRCMode = openh264::RC_BITRATE_MODE;
            settings.fMaxFrameRate = format.fps as f32;
            settings.iMultipleThreadIdc = threads as u16;
            settings.uiIntraPeriod = format.fps * 2;
            settings.iComplexityMode = openh264::LOW_COMPLEXITY;
            settings.bEnableFrameSkip = false;
            settings.iSpatialLayerNum = 1;
            settings.iTemporalLayerNum = 1;
            settings.iEntropyCodingModeFlag = 1;
            settings.eSpsPpsIdStrategy = openh264::CONSTANT_ID;
            settings.bEnableAdaptiveQuant = false;
            settings.bEnableBackgroundDetection = false;
            settings.bEnableSceneChangeDetect = false;
            let layer = &mut settings.sSpatialLayers[0];
            layer.iVideoWidth = width;
            layer.iVideoHeight = height;
            layer.fFrameRate = format.fps as f32;
            layer.iSpatialBitrate = bitrate;
            layer.iMaxSpatialBitrate = bitrate.saturating_mul(2);
            layer.uiProfileIdc = openh264::PRO_HIGH;
            layer.sSliceArgument.uiSliceMode = openh264::SM_FIXEDSLCNUM_SLICE;
            layer.sSliceArgument.uiSliceNum = threads as u32;
            layer.bVideoSignalTypePresent = true;
            layer.uiVideoFormat = openh264::VF_UNDEF as u8;
            layer.bFullRange = false;
            layer.bColorDescriptionPresent = true;
            layer.uiColorPrimaries = openh264::CP_BT709 as u8;
            layer.uiTransferCharacteristics = openh264::TRC_BT709 as u8;
            layer.uiColorMatrix = openh264::CM_BT709 as u8;
            // Il écrit sinon ses remarques dans le terminal.
            let mut quiet = openh264::WELS_LOG_QUIET;
            let set = calls.SetOption.context("OpenH264 incomplet")?;
            set(
                software.encoder,
                openh264::ENCODER_OPTION_TRACE_LEVEL,
                (&raw mut quiet).cast(),
            );
            let start = calls.InitializeExt.context("OpenH264 incomplet")?;
            start(software.encoder, &settings)
        };
        ensure!(status == 0, "OpenH264 refuse ce format ({status})");
        Ok(Box::new(software))
    }
}

impl Drop for Software {
    fn drop(&mut self) {
        if self.encoder.is_null() {
            return;
        }
        // SAFETY: créé par `open`, et plus rien ne s'en sert.
        unsafe {
            if let Some(stop) = (**self.encoder).Uninitialize {
                stop(self.encoder);
            }
            APILoader::WelsDestroySVCEncoder(self.encoder);
        }
    }
}

impl Engine for Software {
    fn is_full(&self) -> bool {
        self.done.is_some()
    }

    fn feed(&mut self, picture: &Picture) -> Result<()> {
        let luma = (picture.width * picture.height) as usize;
        let (bright, color) = picture.data.split_at(luma);
        let (pairs, _) = color.as_chunks::<2>();
        for ((pair, blue), red) in pairs.iter().zip(&mut self.blue).zip(&mut self.red) {
            [*blue, *red] = *pair;
        }
        let plane = |data: &[u8]| data.as_ptr().cast_mut().cast::<u8>();
        let source = openh264::SSourcePicture {
            iColorFormat: openh264::videoFormatI420,
            iStride: [self.width, self.width / 2, self.width / 2, 0],
            pData: [
                plane(bright),
                plane(&self.blue),
                plane(&self.red),
                std::ptr::null_mut(),
            ],
            iPicWidth: self.width,
            iPicHeight: self.height,
            uiTimeStamp: self.frames * 1000 / i64::from(self.fps),
            ..Default::default()
        };
        self.frames += 1;
        let mut info = openh264::SFrameBSInfo::default();
        let mut data = Vec::new();
        // SAFETY: l'encodeur lit les plans pendant l'appel ; les octets qu'il rend, décrits par
        // `info`, vivent jusqu'au prochain appel et sont copiés aussitôt.
        unsafe {
            let encode = (**self.encoder).EncodeFrame.context("OpenH264 incomplet")?;
            let status = encode(self.encoder, &source, &mut info);
            ensure!(status == 0, "encodage OpenH264 ({status})");
            for layer in &info.sLayerInfo[..info.iLayerNum as usize] {
                let count = layer.iNalCount as usize;
                let sizes = std::slice::from_raw_parts(layer.pNalLengthInByte, count);
                let length: i32 = sizes.iter().sum();
                data.extend_from_slice(std::slice::from_raw_parts(layer.pBsBuf, length as usize));
            }
        }
        self.done = Some(data);
        Ok(())
    }

    fn collect(&mut self, out: &mut Vec<u8>) -> Result<bool> {
        let done = self.done.take();
        out.extend(done.iter().flatten());
        Ok(done.is_some())
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    /// Une image grise dont la clarté change à chaque fois.
    fn picture(index: usize) -> Picture {
        let (width, height) = (640, 360);
        let luma = (width * height) as usize;
        let mut data = vec![16 + (index * 3 % 200) as u8; luma];
        data.resize(luma * 3 / 2, 128);
        Picture {
            width,
            height,
            data,
        }
    }

    /// Images encodées par un seul encodeur : instant, image clé ou non. `None` s'il est absent.
    fn encode(engine: (&'static str, Open), count: usize) -> Option<Vec<(i64, bool)>> {
        let format = VideoFormat {
            width: 640,
            height: 360,
            fps: 30,
            bitrate: 4_000_000,
        };
        let mut encoder = Encoder::first(&[engine], &format)
            .inspect_err(|e| println!("{e:#}"))
            .ok()?;
        let mut out = Vec::new();
        let limit = Instant::now() + Duration::from_secs(20);
        let mut given = 0;
        // Les dernières images peuvent rester à la carte.
        while out.len() < count {
            assert!(
                Instant::now() < limit,
                "{} : {} images",
                engine.0,
                out.len()
            );
            let mut sink = |frame: Encoded<'_>| {
                out.push((frame.time, frame.key));
                Ok(())
            };
            encoder.pump(&mut sink).expect("encodage");
            if encoder.is_ready() {
                let time = given as i64;
                encoder.submit(&picture(given), time, 1).expect("image");
                given += 1;
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Some(out)
    }

    #[test]
    fn every_encoder_gives_all_pictures_in_order() {
        let mut worked = Vec::new();
        for engine in ENGINES {
            let Some(frames) = encode(engine, 130) else {
                continue;
            };
            let times: Vec<_> = frames.iter().map(|f| f.0).collect();
            assert_eq!(
                times[..130],
                (0..130).collect::<Vec<_>>()[..],
                "{}",
                engine.0
            );
            let keys: Vec<_> = frames[..130].iter().filter(|f| f.1).map(|f| f.0).collect();
            assert_eq!(keys, [0, 60, 120], "{}", engine.0);
            worked.push(engine.0);
        }
        println!("{worked:?}");
        assert!(worked.contains(&"Processeur"));
    }
}
