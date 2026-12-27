//! Dessin de l'annonce sur macOS et Linux, avec la police de l'interface.

use ab_glyph::{Font, FontRef, Glyph, PxScale, ScaleFont, point};
use anyhow::{Context, Result};

use super::{COLORS, HEIGHT, LINE, MAX_TEXT, Notice, TEXT, TEXT_LEFT, blend, logo, rounded, wrap};

/// Image dont les couleurs sont déjà multipliées par l'opacité : rouge, vert, bleu, opacité.
pub(super) struct Picture {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<[u8; 4]>,
}

impl Picture {
    pub fn draw(notice: &Notice, scale: f32) -> Result<Self> {
        let font = FontRef::try_from_slice(epaint_default_fonts::UBUNTU_LIGHT);
        let font = font.context("police de l'annonce")?;
        let colors = *COLORS.lock();
        let limit = MAX_TEXT * scale;
        // La police est maigre : le titre est repassé d'un léger décalage.
        let title = Writing::new(&font, 19.0 * scale, 0.45 * scale);
        let detail = Writing::new(&font, 14.0 * scale, 0.0);
        let details = wrap(&notice.detail, |text| detail.width(text) <= limit);

        let title_top = if details.is_empty() { 22.0 } else { 13.0 };
        let mut lines = vec![(&title, title.cut(&notice.title, limit), title_top, TEXT)];
        for (index, line) in details.iter().enumerate() {
            let top = 36.0 + LINE * index as f32;
            lines.push((&detail, detail.cut(line, limit), top, colors.muted));
        }
        let widest = lines.iter().map(|(w, text, _, _)| w.width(text));
        let widest = widest.fold(0.0, f32::max).ceil();
        let width = ((TEXT_LEFT + 22.0) * scale + widest) as usize;
        let extra = LINE * details.len().saturating_sub(1) as f32;
        let height = ((HEIGHT + extra) * scale) as usize;

        let mut colored = Vec::with_capacity(width * height);
        for index in 0..width * height {
            let at = ((index % width) as f32 + 0.5, (index / width) as f32 + 0.5);
            let mut color = colors.surface.map(f32::from);
            logo(&mut color, notice.kind, at, height as f32, scale);
            colored.push(color);
        }
        for (writing, text, top, ink) in &lines {
            writing.trace(text, (TEXT_LEFT * scale, top * scale), |x, y, cover| {
                if x < width && y < height {
                    blend(&mut colored[y * width + x], *ink, cover);
                }
            });
        }
        let area = (0.0, 0.0, width as f32, height as f32);
        let pixels = colored.iter().enumerate().map(|(index, color)| {
            let x = (index % width) as f32 + 0.5;
            let y = (index / width) as f32 + 0.5;
            let cover = rounded(x, y, area, 14.0 * scale, 1.0) * 0.96;
            let [r, g, b] = color.map(|c| (c * cover).round() as u8);
            [r, g, b, (cover * 255.0).round() as u8]
        });
        Ok(Self {
            width: width as u32,
            height: height as u32,
            pixels: pixels.collect(),
        })
    }
}

/// Une police à une taille donnée.
struct Writing<'a> {
    font: &'a FontRef<'a>,
    size: PxScale,
    /// Épaisseur ajoutée à chaque trait.
    weight: f32,
}

impl<'a> Writing<'a> {
    /// `size` est celle du corps, comme sur les pages web, et non la hauteur de ligne.
    fn new(font: &'a FontRef<'a>, size: f32, weight: f32) -> Self {
        let body = font.units_per_em().unwrap_or(1000.0);
        Self {
            font,
            size: PxScale::from(size * font.height_unscaled() / body),
            weight,
        }
    }

    /// Les lettres et leur place à partir de l'origine, puis la largeur du tout.
    fn layout(&self, text: &str) -> (Vec<Glyph>, f32) {
        let font = self.font.as_scaled(self.size);
        let mut pen = 0.0;
        let mut previous = None;
        let mut glyphs = Vec::new();
        for letter in text.chars() {
            let id = font.glyph_id(letter);
            if let Some(previous) = previous {
                pen += font.kern(previous, id);
            }
            glyphs.push(id.with_scale_and_position(self.size, point(pen, font.ascent())));
            pen += font.h_advance(id) + self.weight;
            previous = Some(id);
        }
        (glyphs, pen)
    }

    fn width(&self, text: &str) -> f32 {
        self.layout(text).1
    }

    /// Coupe un texte trop long et le dit par des points de suspension.
    fn cut(&self, text: &str, limit: f32) -> String {
        if self.width(text) <= limit {
            return text.to_owned();
        }
        let mut kept = text.to_owned();
        while kept.pop().is_some() {
            let short = format!("{}…", kept.trim_end());
            if self.width(&short) <= limit {
                return short;
            }
        }
        String::new()
    }

    /// Donne à `ink` la part couverte de chaque pixel, coin haut gauche du texte en `corner`.
    fn trace(&self, text: &str, corner: (f32, f32), mut ink: impl FnMut(usize, usize, f32)) {
        let passes: &[f32] = if self.weight > 0.0 {
            &[0.0, 1.0]
        } else {
            &[0.0]
        };
        for pass in passes {
            for mut glyph in self.layout(text).0 {
                glyph.position.x += corner.0 + pass * self.weight;
                glyph.position.y += corner.1;
                let Some(outline) = self.font.outline_glyph(glyph) else {
                    continue;
                };
                let place = outline.px_bounds().min;
                outline.draw(|x, y, cover| {
                    let (x, y) = (place.x as i32 + x as i32, place.y as i32 + y as i32);
                    if let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y)) {
                        ink(x, y, cover.min(1.0));
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::Kind;

    fn notice(title: &str, detail: &str) -> Notice {
        Notice {
            kind: Kind::Done,
            title: title.to_owned(),
            detail: detail.to_owned(),
            over_memento: false,
        }
    }

    #[test]
    fn a_notice_fits_its_text() {
        let plain = Picture::draw(&notice("Clip enregistré", ""), 1.0).expect("dessin");
        assert!(plain.width > TEXT_LEFT as u32 + 90, "{}", plain.width);
        assert_eq!(plain.height, HEIGHT as u32);
        assert_eq!(plain.pixels.len(), (plain.width * plain.height) as usize);
        assert_eq!(plain.pixels[0][3], 0, "coin arrondi");

        let long = Picture::draw(&notice("Sortie audio", &"canal ".repeat(60)), 1.5);
        let long = long.expect("dessin");
        assert_eq!(long.height, ((HEIGHT + 3.0 * LINE) * 1.5) as u32);
        assert!(long.width <= ((TEXT_LEFT + 22.0 + MAX_TEXT) * 1.5) as u32 + 1);
        assert!(Picture::draw(&notice("", ""), 1.0).is_ok());
    }
}
