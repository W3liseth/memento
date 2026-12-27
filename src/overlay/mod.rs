//! Annonce affichée par-dessus le jeu : clip enregistré, sortie audio changée.
//!
//! Elle ne doit jamais se retrouver dans une vidéo. Windows et macOS l'excluent eux-mêmes de toute
//! capture d'écran ; si cette exclusion échoue, elle n'est pas montrée. Linux ne sait pas exclure
//! une fenêtre : l'annonce s'y retire tant que Memento filme un écran entier.

#[cfg(unix)]
mod drawing;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::{Screening, show};
#[cfg(all(test, target_os = "macos"))]
pub(crate) use self::macos::tests as macos_tests;
#[cfg(target_os = "macos")]
pub(crate) use self::macos::{Screening, show};
#[cfg(all(test, windows))]
pub(crate) use self::windows::preview;
#[cfg(windows)]
pub(crate) use self::windows::show;
use crate::config::DEFAULT_ACCENT;

const HEIGHT: f32 = 66.0;
const LINE: f32 = 19.0;
/// Au-delà, la dernière ligne du détail est coupée.
const MAX_LINES: usize = 4;
const MARGIN: f32 = 24.0;
const TEXT_LEFT: f32 = 66.0;
const MAX_TEXT: f32 = 340.0;
const ENTER: f32 = 0.22;
const LEAVE: f32 = 0.35;

// Mêmes teintes que l'interface.
const TEXT: [u8; 3] = [0xF4, 0xEA, 0xDC];
const DANGER: [u8; 3] = [0xFF, 0x7A, 0x6B];

/// Numéro de l'annonce la plus récente : les précédentes se retirent aussitôt.
static LATEST: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Reste affichée jusqu'à la suivante.
    Working,
    Done,
    Failed,
}

#[derive(Clone, Debug)]
pub(crate) struct Notice {
    pub kind: Kind,
    pub title: String,
    pub detail: String,
    /// S'affiche même quand Memento est la fenêtre active, pour ce que sa page ne dit pas.
    pub over_memento: bool,
}

/// Couleurs réglables. L'annonce part d'un autre thread que l'interface.
#[derive(Clone, Copy)]
pub(crate) struct Colors {
    pub accent: [u8; 3],
    pub surface: [u8; 3],
    pub muted: [u8; 3],
}

static COLORS: Mutex<Colors> = Mutex::new(Colors {
    accent: DEFAULT_ACCENT,
    surface: [0x2E, 0x1F, 0x32],
    muted: [0xBF, 0xAA, 0xBB],
});

pub(crate) fn set_colors(colors: Colors) {
    *COLORS.lock() = colors;
}

/// Fenêtre active, pour les systèmes où un programme ne sait pas de lui-même s'il est devant.
#[cfg(unix)]
static MEMENTO_IN_FRONT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
pub(crate) fn set_memento_in_front(front: bool) {
    MEMENTO_IN_FRONT.store(front, Ordering::Relaxed);
}

/// Temps que passe une annonce à l'écran, et son mouvement.
struct Life {
    number: u64,
    born: Instant,
    length: f32,
}

#[derive(Clone, Copy, PartialEq)]
struct State {
    opacity: u8,
    /// Décalage vers la droite, en pixels.
    shift: i32,
}

impl Life {
    fn new(kind: Kind) -> Self {
        Self {
            number: LATEST.fetch_add(1, Ordering::Relaxed) + 1,
            born: Instant::now(),
            length: match kind {
                Kind::Working => 120.0,
                Kind::Done => 3.6,
                Kind::Failed => 6.0,
            },
        }
    }

    /// `None` quand l'annonce a fait son temps, ou qu'une autre la remplace.
    fn state(&self, scale: f32) -> Option<State> {
        let age = self.born.elapsed().as_secs_f32();
        if age >= self.length || LATEST.load(Ordering::Relaxed) != self.number {
            return None;
        }
        let entering = 1.0 - (1.0 - (age / ENTER).min(1.0)).powi(3);
        let opacity = entering * ((self.length - age) / LEAVE).min(1.0);
        Some(State {
            opacity: (opacity * 255.0) as u8,
            shift: ((1.0 - entering) * 18.0 * scale) as i32,
        })
    }

    /// Immobile, l'annonce ne coûte plus rien au jeu.
    fn rest(&self) {
        let age = self.born.elapsed().as_secs_f32();
        let moving = age < ENTER || age > self.length - LEAVE;
        std::thread::sleep(Duration::from_millis(if moving { 12 } else { 50 }));
    }
}

/// Répartit un texte en lignes qui passent `fits`.
fn wrap(text: &str, fits: impl Fn(&str) -> bool) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let full = lines.len() == MAX_LINES;
        match lines.last_mut() {
            Some(line) if full || fits(&format!("{line} {word}")) => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_owned()),
        }
    }
    lines
}

/// Trace le logo : trois barres de son coupées par un trait. Rouge, le trait dit un échec.
fn logo(color: &mut [f32; 3], kind: Kind, (x, y): (f32, f32), height: f32, scale: f32) {
    let mark = if kind == Kind::Failed {
        DANGER
    } else {
        COLORS.lock().accent
    };
    let center = height / (2.0 * scale);
    for (left, half, bar, ink) in [
        (22.0, 7.0, 4.0, TEXT),
        (29.0, 13.0, 4.0, TEXT),
        (36.0, 5.0, 4.0, TEXT),
        (45.0, 17.0, 3.5, mark),
    ] {
        let bar = (left, center - half, left + bar, center + half);
        let cover = rounded(x / scale, y / scale, bar, 1.5, scale);
        blend(color, ink, cover);
    }
}

fn blend(under: &mut [f32; 3], ink: [u8; 3], cover: f32) {
    for (value, ink) in under.iter_mut().zip(ink) {
        *value += (f32::from(ink) - *value) * cover;
    }
}

/// Part d'un pixel couverte par un rectangle arrondi (gauche, haut, droite, bas).
fn rounded(x: f32, y: f32, area: (f32, f32, f32, f32), radius: f32, scale: f32) -> f32 {
    let (half_w, half_h) = ((area.2 - area.0) / 2.0, (area.3 - area.1) / 2.0);
    let dx = (x - area.0 - half_w).abs() - half_w + radius;
    let dy = (y - area.1 - half_h).abs() - half_h + radius;
    let distance = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
    (0.5 - distance * scale).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_detail_takes_several_lines() {
        let short = |text: &str| text.chars().count() <= 9;
        assert!(wrap("", short).is_empty());
        assert_eq!(wrap("Game et Chat", short), ["Game et", "Chat"]);
        let long = wrap(&"canal ".repeat(20), short);
        assert_eq!(long.len(), MAX_LINES);
        assert!(
            long[MAX_LINES - 1].len() > 9,
            "la fin ne doit pas se perdre"
        );
    }
}
