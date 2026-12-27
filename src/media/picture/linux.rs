//! Décodage H.264 sous Linux : par la carte graphique si elle le peut, sinon par le processeur.
//! Les images sont réduites et converties par le processeur.

use std::collections::VecDeque;

use anyhow::{Context, Result, ensure};
use fast_image_resize as resize;
use kodecs_nvenc::{cuda, decode as nvdec};
use kodecs_vaapi::decode as vaapi;
use openh264::OpenH264API;
use openh264::decoder as soft;
use yuv::{YuvBiPlanarImage, YuvConversionMode, YuvRange, YuvStandardMatrix};

use super::{AnnexB, Picture};
use crate::media::mp4::Track;

/// Image décodée.
pub(super) struct Decoded {
    /// Instant d'affichage dans le film.
    pub time: i64,
    pixels: Pixels,
}

enum Pixels {
    /// Dans la mémoire de la carte graphique.
    Card(cuda::Buffer),
    /// NV12 sans remplissage.
    Plain {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
}

trait Engine {
    fn push(&mut self, unit: &[u8], time: i64) -> Result<()>;
    fn pull(&mut self) -> Result<Option<Decoded>>;
    fn drain(&mut self) -> Result<()>;
    fn flush(&mut self) -> Result<()>;
}

type Opener = fn() -> Result<Box<dyn Engine>>;

/// Du plus rapide au plus sûr : le dernier marche partout.
const ENGINES: [Opener; 3] = [Nvdec::open, Vaapi::open, Soft::open];

pub(super) struct Decoder {
    engine: Box<dyn Engine>,
    /// Décodeurs à essayer si celui-ci refuse la vidéo.
    others: &'static [Opener],
    /// Images données depuis le dernier saut, tant que le décodeur n'a encore rien rendu : le
    /// suivant les reprendra.
    pending: Option<Vec<(Vec<u8>, i64)>>,
    units: AnnexB,
    darkroom: Darkroom,
}

impl Decoder {
    pub fn open(track: &Track, _size: (u32, u32)) -> Result<Self> {
        let (engine, others) = first(&ENGINES)?;
        Ok(Self {
            engine,
            others,
            pending: Some(Vec::new()),
            units: AnnexB::new(track)?,
            darkroom: Darkroom::default(),
        })
    }

    pub fn push(&mut self, sample: &[u8], key: bool, time: i64) -> Result<()> {
        let unit = self.units.wrap(sample, key)?;
        if let Some(pending) = &mut self.pending {
            pending.push((unit.to_vec(), time));
        }
        match self.engine.push(unit, time) {
            Err(e) => self.replace(e),
            Ok(()) => Ok(()),
        }
    }

    pub fn pull(&mut self) -> Result<Option<Decoded>> {
        let decoded = match self.engine.pull() {
            Err(e) => {
                self.replace(e)?;
                self.engine.pull()?
            }
            Ok(decoded) => decoded,
        };
        if decoded.is_some() {
            self.pending = None;
        }
        Ok(decoded)
    }

    /// Passe au décodeur suivant, si celui-ci n'a jamais rien rendu.
    fn replace(&mut self, mut failure: anyhow::Error) -> Result<()> {
        let Some(pending) = &self.pending else {
            return Err(failure);
        };
        while let Ok((engine, others)) = first(self.others) {
            (self.engine, self.others) = (engine, others);
            let mut units = pending.iter();
            match units.try_for_each(|(unit, time)| self.engine.push(unit, *time)) {
                Ok(()) => return Ok(()),
                Err(e) => failure = e,
            }
        }
        Err(failure)
    }

    /// Plus rien ne viendra : fait sortir les dernières images.
    pub fn drain(&mut self) -> Result<()> {
        self.engine.drain()
    }

    /// Oublie tout ce qui n'est pas encore rendu.
    pub fn flush(&mut self) -> Result<()> {
        if let Some(pending) = &mut self.pending {
            pending.clear();
        }
        self.engine.flush()
    }

    /// Copie une image à la taille voulue.
    pub fn picture(&mut self, decoded: &Decoded, size: (u32, u32)) -> Result<Picture> {
        self.darkroom.develop(&decoded.pixels, size)
    }
}

/// Premier décodeur qui s'ouvre, et ceux d'après.
fn first(engines: &'static [Opener]) -> Result<(Box<dyn Engine>, &'static [Opener])> {
    let mut failure = anyhow::anyhow!("aucun décodeur ne lit cette vidéo");
    for (index, open) in engines.iter().enumerate() {
        match open() {
            Ok(engine) => return Ok((engine, &engines[index + 1..])),
            Err(e) => failure = e,
        }
    }
    Err(failure)
}

struct Nvdec(nvdec::Decoder);

impl Nvdec {
    fn open() -> Result<Box<dyn Engine>> {
        let config = nvdec::Config::new(nvdec::Codec::H264);
        let decoder = nvdec::Decoder::open(&cuda::open(0)?, &config)?;
        Ok(Box::new(Self(decoder)))
    }
}

impl Engine for Nvdec {
    fn push(&mut self, unit: &[u8], time: i64) -> Result<()> {
        // Une simple étiquette : un instant négatif la traverse sans perte.
        self.0
            .decode(unit, time as u64)
            .context("décodage par la carte NVIDIA")
    }

    fn pull(&mut self) -> Result<Option<Decoded>> {
        Ok(self.0.receive().map(|picture| Decoded {
            time: picture.timestamp as i64,
            pixels: Pixels::Card(picture.buffer),
        }))
    }

    fn drain(&mut self) -> Result<()> {
        self.0.flush().context("décodage par la carte NVIDIA")
    }

    fn flush(&mut self) -> Result<()> {
        self.drain()?;
        while self.0.receive().is_some() {}
        Ok(())
    }
}

struct Vaapi(vaapi::Decoder);

impl Vaapi {
    fn open() -> Result<Box<dyn Engine>> {
        Ok(Box::new(Self(vaapi::Decoder::new(vaapi::Config::new())?)))
    }
}

impl Engine for Vaapi {
    fn push(&mut self, unit: &[u8], time: i64) -> Result<()> {
        self.0
            .submit(unit, time as u64)
            .context("décodage par la carte graphique")
    }

    fn pull(&mut self) -> Result<Option<Decoded>> {
        let mut data = Vec::new();
        let done = self.0.receive(&mut data);
        let done = done.context("décodage par la carte graphique")?;
        Ok(done.map(|done| Decoded {
            time: done.timestamp as i64,
            pixels: Pixels::Plain {
                width: done.width,
                height: done.height,
                data,
            },
        }))
    }

    fn drain(&mut self) -> Result<()> {
        self.0.flush();
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.drain()?;
        while self.pull()?.is_some() {}
        Ok(())
    }
}

struct Soft {
    decoder: soft::Decoder,
    /// Instants des images données et pas encore rendues : elles sortent dans l'ordre d'affichage.
    times: Vec<i64>,
    ready: VecDeque<Decoded>,
}

impl Soft {
    fn open() -> Result<Box<dyn Engine>> {
        Ok(Box::new(Self {
            decoder: Self::decoder()?,
            times: Vec::new(),
            ready: VecDeque::new(),
        }))
    }

    fn decoder() -> Result<soft::Decoder> {
        let config = soft::DecoderConfig::new().flush_after_decode(soft::Flush::NoFlush);
        soft::Decoder::with_api_config(OpenH264API::from_source(), config).context("décodeur vidéo")
    }
}

/// La plus ancienne des images attendues.
fn earliest(times: &mut Vec<i64>) -> Option<i64> {
    let (index, _) = times.iter().enumerate().min_by_key(|(_, time)| **time)?;
    Some(times.swap_remove(index))
}

fn copy(image: &soft::DecodedYUV<'_>) -> Pixels {
    use openh264::formats::YUVSource;
    let (width, height) = image.dimensions();
    let (luma_stride, u_stride, v_stride) = image.strides();
    let mut data = Vec::with_capacity(width * height * 3 / 2);
    for line in image.y().chunks(luma_stride).take(height) {
        data.extend_from_slice(&line[..width]);
    }
    let blue = image.u().chunks(u_stride);
    let red = image.v().chunks(v_stride);
    for (u, v) in blue.zip(red).take(height / 2) {
        let pairs = u[..width / 2].iter().zip(&v[..width / 2]);
        data.extend(pairs.flat_map(|(u, v)| [*u, *v]));
    }
    Pixels::Plain {
        width: width as u32,
        height: height as u32,
        data,
    }
}

impl Engine for Soft {
    fn push(&mut self, unit: &[u8], time: i64) -> Result<()> {
        self.times.push(time);
        let image = self.decoder.decode(unit).context("décodage de la vidéo")?;
        if let Some(image) = image {
            let pixels = copy(&image);
            let time = earliest(&mut self.times).unwrap_or(time);
            self.ready.push_back(Decoded { time, pixels });
        }
        Ok(())
    }

    fn pull(&mut self) -> Result<Option<Decoded>> {
        Ok(self.ready.pop_front())
    }

    fn drain(&mut self) -> Result<()> {
        let images = self.decoder.flush_remaining();
        for image in &images.context("décodage de la vidéo")? {
            let Some(time) = earliest(&mut self.times) else {
                break;
            };
            let pixels = copy(image);
            self.ready.push_back(Decoded { time, pixels });
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        // Un décodeur neuf n'a pas de passé.
        self.decoder = Self::decoder()?;
        self.times.clear();
        self.ready.clear();
        Ok(())
    }
}

/// Réduit une image NV12 et la convertit en RGBA.
#[derive(Default)]
struct Darkroom {
    resizer: resize::Resizer,
    whole: Vec<u8>,
    small: Vec<u8>,
}

impl Darkroom {
    fn develop(&mut self, pixels: &Pixels, size: (u32, u32)) -> Result<Picture> {
        let (width, height, data) = match pixels {
            Pixels::Card(buffer) => {
                buffer
                    .download(&mut self.whole)
                    .context("copie d'une image")?;
                let size = buffer.size();
                (size.width, size.height, &self.whole)
            }
            Pixels::Plain {
                width,
                height,
                data,
            } => (*width, *height, data),
        };
        let luma = (width * height) as usize;
        ensure!(
            luma > 0 && width % 2 == 0 && height % 2 == 0 && data.len() >= luma * 3 / 2,
            "image décodée incomplète"
        );
        let mut planes = data.split_at(luma);
        // Les couleurs vont par deux pixels : la taille réduite est arrondie vers le haut.
        let half = (size.0.div_ceil(2), size.1.div_ceil(2));
        if size != (width, height) {
            let bright = (size.0 * size.1) as usize;
            self.small
                .resize(bright + (half.0 * half.1 * 2) as usize, 0);
            let (top, bottom) = self.small.split_at_mut(bright);
            let options = resize::ResizeOptions::new()
                .resize_alg(resize::ResizeAlg::Convolution(resize::FilterType::Bilinear))
                .use_alpha(false);
            for (source, from, target, to, kind) in [
                (planes.0, (width, height), top, size, resize::PixelType::U8),
                (
                    &planes.1[..luma / 2],
                    (width / 2, height / 2),
                    bottom,
                    half,
                    resize::PixelType::U8x2,
                ),
            ] {
                let source = resize::images::ImageRef::new(from.0, from.1, source, kind)?;
                let mut target = resize::images::Image::from_slice_u8(to.0, to.1, target, kind)?;
                self.resizer
                    .resize(&source, &mut target, &options)
                    .context("réduction d'une image")?;
            }
            planes = self.small.split_at(bright);
        }
        let image = YuvBiPlanarImage {
            y_plane: planes.0,
            y_stride: size.0,
            uv_plane: planes.1,
            uv_stride: half.0 * 2,
            width: size.0,
            height: size.1,
        };
        let mut rgba = vec![0; (size.0 * size.1 * 4) as usize];
        yuv::yuv_nv12_to_rgba(
            &image,
            &mut rgba,
            size.0 * 4,
            YuvRange::Limited,
            YuvStandardMatrix::Bt709,
            YuvConversionMode::Balanced,
        )
        .context("conversion d'une image")?;
        Ok(Picture {
            width: size.0,
            height: size.1,
            rgba,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Moitié haute rouge, moitié basse grise, en BT.709 16-235.
    fn sample(width: u32, height: u32) -> Pixels {
        let count = (width * height) as usize;
        let mut data = vec![63; count / 2];
        data.resize(count, 126);
        data.extend([102, 240].repeat(count / 8));
        data.extend([128, 128].repeat(count / 8));
        Pixels::Plain {
            width,
            height,
            data,
        }
    }

    #[test]
    fn colors_survive_at_any_size() {
        let mut darkroom = Darkroom::default();
        for size in [(640, 360), (320, 180), (213, 121)] {
            let picture = darkroom.develop(&sample(640, 360), size).expect("image");
            assert_eq!((picture.width, picture.height), size);
            let at = |x: u32, y: u32| {
                let start = ((y * size.0 + x) * 4) as usize;
                &picture.rgba[start..start + 4]
            };
            let near = |a: &[u8], b: [u8; 4]| a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 4);
            assert!(near(at(size.0 / 2, size.1 / 4), [255, 0, 0, 255]));
            assert!(near(at(size.0 - 1, size.1 - 1), [128, 128, 128, 255]));
        }
    }

    #[test]
    fn pictures_come_out_in_display_order() {
        let mut times = vec![0, 30, 10, 20];
        let order: Vec<_> = std::iter::from_fn(|| earliest(&mut times)).collect();
        assert_eq!(order, [0, 10, 20, 30]);
    }
}
