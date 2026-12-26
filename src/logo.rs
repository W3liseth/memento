//! Le logo de Memento. Sans dépendance : `build.rs` s'en sert aussi pour l'icône du programme.

const BACKGROUND: [u8; 3] = [0x3D, 0x2B, 0x42];
const BARS: [u8; 3] = [0xF4, 0xEA, 0xDC];
const LINE: [u8; 3] = [0xFF, 0xB2, 0x2E];

/// Trois barres de son coupées par un trait couleur souci, en RGBA non prémultiplié.
pub fn draw(side: usize) -> Vec<u8> {
    /// Taille de référence du dessin.
    const GRID: f32 = 64.0;
    /// Échantillons par pixel et par axe : lisse les bords aux petites tailles.
    const FINE: usize = 4;
    let color_at = |x: f32, y: f32| {
        let corner = |v: f32| (14.0 - v.min(GRID - v)).max(0.0);
        if corner(x).hypot(corner(y)) > 14.0 {
            return None;
        }
        let bar = |left: f32, right: f32, top: f32| {
            (left..right).contains(&x) && (top..GRID - top).contains(&y)
        };
        Some(
            if bar(12.0, 19.0, 22.0) || bar(22.0, 29.0, 14.0) || bar(32.0, 39.0, 25.0) {
                BARS
            } else if bar(45.0, 50.0, 8.0) {
                LINE
            } else {
                BACKGROUND
            },
        )
    };
    let step = GRID / (side * FINE) as f32;
    let mut rgba = Vec::with_capacity(side * side * 4);
    for y in 0..side {
        for x in 0..side {
            let mut sum = [0u32; 3];
            let mut inside = 0;
            for fine in 0..FINE * FINE {
                let at = |v: usize, f: usize| ((v * FINE + f) as f32 + 0.5) * step;
                if let Some(color) = color_at(at(x, fine % FINE), at(y, fine / FINE)) {
                    inside += 1;
                    for (sum, part) in sum.iter_mut().zip(color) {
                        *sum += u32::from(part);
                    }
                }
            }
            rgba.extend(sum.map(|s| (s / inside.max(1)) as u8));
            rgba.push((inside * 255 / (FINE * FINE) as u32) as u8);
        }
    }
    rgba
}
