//! Mise à la taille et conversion des images, sur le processeur.

use std::sync::Arc;

use anyhow::{Context, Result};
use fast_image_resize as resize;
use yuv::{BufferStoreMut, YuvBiPlanarImageMut, YuvConversionMode, YuvRange, YuvStandardMatrix};

use super::super::letterbox;

/// Image prête à encoder : NV12, sans remplissage au bout des lignes.
pub(in crate::capture::video) struct Picture {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Image de l'écran : bleu, vert, rouge et un octet ignoré par pixel.
pub(super) struct Shot<'a> {
    pub width: u32,
    pub height: u32,
    /// Rouge avant bleu.
    pub swapped: bool,
    /// Octets d'une ligne.
    pub stride: usize,
    pub data: &'a [u8],
}

/// Images en rotation, pour ne pas réserver des mégaoctets à chacune.
const ROTATION: usize = 4;

pub(super) struct Darkroom {
    width: u32,
    height: u32,
    pictures: Vec<Arc<Picture>>,
    next: usize,
    resizer: resize::Resizer,
    /// Taille de la dernière image : les bords noirs ne se refont que si elle change.
    source: [(u32, u32); ROTATION],
    packed: Vec<u8>,
    small: Vec<u8>,
}

impl Darkroom {
    pub fn new((width, height): (u32, u32)) -> Self {
        Self {
            width,
            height,
            pictures: Vec::with_capacity(ROTATION),
            next: 0,
            resizer: resize::Resizer::new(),
            source: [(0, 0); ROTATION],
            packed: Vec::new(),
            small: Vec::new(),
        }
    }

    pub fn develop(&mut self, shot: &Shot<'_>) -> Result<Arc<Picture>> {
        let (width, height) = (self.width, self.height);
        let area = letterbox((shot.width, shot.height), (width, height));
        let fits = (area.width, area.height) == (shot.width, shot.height);
        if !fits {
            self.shrink(shot, area.width, area.height)?;
        }
        let luma = (width * height) as usize;
        let index = self.next;
        self.next = (index + 1) % ROTATION;
        let blank = || {
            Arc::new(Picture {
                width,
                height,
                data: vec![0; luma * 3 / 2],
            })
        };
        if self.pictures.len() <= index {
            self.pictures.push(blank());
        }
        // Encore chez l'encodeur : une autre la remplace.
        if Arc::get_mut(&mut self.pictures[index]).is_none() {
            self.pictures[index] = blank();
            self.source[index] = (0, 0);
        }
        let picture = Arc::get_mut(&mut self.pictures[index]).context("image déjà prise")?;

        let (bright, color) = picture.data.split_at_mut(luma);
        if self.source[index] != (shot.width, shot.height) {
            // Noir de la vidéo, qui n'est pas zéro.
            bright.fill(16);
            color.fill(128);
            self.source[index] = (shot.width, shot.height);
        }
        let (pixels, stride) = if fits {
            (shot.data, shot.stride)
        } else {
            (&self.small[..], area.width as usize * 4)
        };
        let row = width as usize;
        let start = area.top as usize * row + area.left as usize;
        let color_start = area.top as usize / 2 * row + area.left as usize;
        let mut planes = YuvBiPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(&mut bright[start..]),
            y_stride: width,
            uv_plane: BufferStoreMut::Borrowed(&mut color[color_start..]),
            uv_stride: width,
            width: area.width,
            height: area.height,
        };
        let convert = if shot.swapped {
            yuv::rgba_to_yuv_nv12
        } else {
            yuv::bgra_to_yuv_nv12
        };
        convert(
            &mut planes,
            pixels,
            stride as u32,
            YuvRange::Limited,
            YuvStandardMatrix::Bt709,
            YuvConversionMode::Balanced,
        )
        .context("conversion d'une image")?;
        Ok(Arc::clone(&self.pictures[index]))
    }

    /// Range dans `small` l'image réduite.
    fn shrink(&mut self, shot: &Shot<'_>, width: u32, height: u32) -> Result<()> {
        let row = shot.width as usize * 4;
        let pixels = if shot.stride == row {
            shot.data
        } else {
            self.packed.clear();
            let rows = shot.data.chunks(shot.stride).take(shot.height as usize);
            rows.for_each(|line| self.packed.extend_from_slice(&line[..row]));
            &self.packed
        };
        let kind = resize::PixelType::U8x4;
        let from = resize::images::ImageRef::new(shot.width, shot.height, pixels, kind)?;
        self.small.resize(width as usize * height as usize * 4, 0);
        let mut to =
            resize::images::Image::from_slice_u8(width, height, &mut self.small[..], kind)?;
        let options = resize::ResizeOptions::new()
            .resize_alg(resize::ResizeAlg::Convolution(resize::FilterType::Bilinear))
            .use_alpha(false);
        self.resizer
            .resize(&from, &mut to, &options)
            .context("réduction d'une image")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(width: u32, height: u32, pixel: [u8; 4]) -> Vec<u8> {
        pixel.repeat((width * height) as usize)
    }

    fn at(picture: &Picture, x: u32, y: u32) -> [u8; 3] {
        let luma = (y * picture.width + x) as usize;
        let color = (picture.width * picture.height + y / 2 * picture.width + x / 2 * 2) as usize;
        [
            picture.data[luma],
            picture.data[color],
            picture.data[color + 1],
        ]
    }

    #[test]
    fn a_red_window_keeps_its_color_and_gets_black_edges() {
        let mut darkroom = Darkroom::new((320, 180));
        let data = flat(400, 300, [0, 0, 255, 0]);
        let shot = Shot {
            width: 400,
            height: 300,
            swapped: false,
            stride: 1600,
            data: &data,
        };
        let picture = darkroom.develop(&shot).expect("image");
        let near = |a: [u8; 3], b: [u8; 3]| a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 2);
        // Rouge pur en BT.709, plage 16-235.
        assert!(near(at(&picture, 160, 90), [63, 102, 240]));
        assert_eq!(at(&picture, 4, 90), [16, 128, 128]);
        assert_eq!(at(&picture, 316, 90), [16, 128, 128]);
    }

    #[test]
    fn padded_lines_do_not_shift_the_picture() {
        let (width, height, stride) = (64u32, 32u32, 64 * 4 + 32);
        let mut data = vec![255u8; stride * height as usize];
        for line in data.chunks_mut(stride) {
            line[..width as usize * 4].fill(0);
        }
        for target in [(64, 32), (32, 16)] {
            let picture = Darkroom::new(target)
                .develop(&Shot {
                    width,
                    height,
                    swapped: false,
                    stride,
                    data: &data,
                })
                .expect("image");
            let luma = (target.0 * target.1) as usize;
            assert!(picture.data[..luma].iter().all(|y| *y == 16));
        }
    }

    #[test]
    fn a_picture_still_in_use_is_never_overwritten() {
        let mut darkroom = Darkroom::new((64, 32));
        let mut shoot = |value: u8| {
            let data = flat(64, 32, [value; 4]);
            let shot = Shot {
                width: 64,
                height: 32,
                swapped: false,
                stride: 256,
                data: &data,
            };
            darkroom.develop(&shot).expect("image")
        };
        let kept = shoot(255);
        for _ in 0..ROTATION * 2 {
            shoot(0);
        }
        assert_eq!(kept.data[0], 235);
    }
}
