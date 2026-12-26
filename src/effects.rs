//! Réglages de son d'un canal, et préréglages d'égaliseur.

use serde::{Deserialize, Serialize};

/// Un point de l'égaliseur.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Band {
    /// En hertz.
    pub frequency: f32,
    /// En décibels.
    pub gain: f32,
    /// Finesse : plus elle est haute, plus la bande est étroite.
    pub q: f32,
}

pub const BANDS: usize = 5;
pub const MAX_GAIN: f32 = 12.0;
pub const MAX_BOOST: f32 = 12.0;
pub const MIN_Q: f32 = 0.3;
pub const MAX_Q: f32 = 6.0;
pub const LOWEST: f32 = 20.0;
pub const HIGHEST: f32 = 20_000.0;

const fn band(frequency: f32, gain: f32, q: f32) -> Band {
    Band { frequency, gain, q }
}

/// Égaliseur plat. Les deux extrémités relèvent ou baissent tout ce qui les dépasse.
pub const FLAT: [Band; BANDS] = [
    band(70.0, 0.0, 0.7),
    band(250.0, 0.0, 1.0),
    band(1000.0, 0.0, 1.0),
    band(3500.0, 0.0, 1.0),
    band(10_000.0, 0.0, 0.7),
];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Effects {
    pub equalizer: bool,
    pub bands: [Band; BANDS],
    /// Basses, voix et aigus, ajoutés à l'égaliseur, en décibels.
    pub tone: [f32; 3],
    pub boost: bool,
    /// En décibels.
    pub boost_gain: f32,
    /// Rapproche les passages faibles et forts.
    pub leveler: bool,
    pub leveler_amount: f32,
    pub wide: bool,
    /// 1 : largeur d'origine.
    pub width: f32,
    /// Traitement de la voix, réservé au micro.
    pub studio: bool,
    pub studio_amount: f32,
    pub denoise: bool,
}

impl Default for Effects {
    fn default() -> Self {
        Self {
            equalizer: false,
            bands: FLAT,
            tone: [0.0; 3],
            boost: false,
            boost_gain: 6.0,
            leveler: false,
            leveler_amount: 0.5,
            wide: false,
            width: 1.4,
            studio: false,
            studio_amount: 0.7,
            denoise: true,
        }
    }
}

impl Effects {
    /// Au moins un traitement change le son.
    pub fn is_active(&self) -> bool {
        self.equalizer || self.boost || self.leveler || self.wide || self.studio
    }

    pub fn sanitize(&mut self) {
        let bound = |value: &mut f32, low: f32, high: f32, usual: f32| {
            *value = if value.is_finite() { *value } else { usual }.clamp(low, high);
        };
        for (band, usual) in self.bands.iter_mut().zip(FLAT) {
            bound(&mut band.frequency, LOWEST, HIGHEST, usual.frequency);
            bound(&mut band.gain, -MAX_GAIN, MAX_GAIN, 0.0);
            bound(&mut band.q, MIN_Q, MAX_Q, usual.q);
        }
        for gain in &mut self.tone {
            bound(gain, -MAX_GAIN, MAX_GAIN, 0.0);
        }
        bound(&mut self.boost_gain, 0.0, MAX_BOOST, 6.0);
        bound(&mut self.leveler_amount, 0.0, 1.0, 0.5);
        bound(&mut self.width, 0.0, 2.0, 1.4);
        bound(&mut self.studio_amount, 0.0, 1.0, 0.7);
    }
}

pub struct Preset {
    pub name: &'static str,
    pub detail: &'static str,
    pub bands: [Band; BANDS],
}

const fn preset(name: &'static str, detail: &'static str, bands: [Band; BANDS]) -> Preset {
    Preset {
        name,
        detail,
        bands,
    }
}

/// Préréglages d'écoute.
pub const LISTENING: [Preset; 9] = [
    preset("Plat", "Le son d'origine", FLAT),
    preset(
        "Basses",
        "Du poids sans étouffer les voix",
        [
            band(75.0, 6.0, 0.7),
            band(220.0, 1.0, 0.8),
            band(600.0, -1.5, 0.9),
            band(3000.0, 1.0, 1.0),
            band(10_000.0, 1.5, 0.7),
        ],
    ),
    preset(
        "FPS compétitif",
        "Fait ressortir les pas et les rechargements",
        [
            band(90.0, -6.0, 0.7),
            band(220.0, -2.0, 0.9),
            band(900.0, 1.0, 0.8),
            band(3200.0, 6.0, 0.9),
            band(9000.0, 2.5, 0.7),
        ],
    ),
    preset(
        "Jeu immersif",
        "Explosions pleines, détails présents",
        [
            band(65.0, 5.0, 0.7),
            band(300.0, -1.5, 0.9),
            band(1000.0, -1.0, 0.8),
            band(4000.0, 2.5, 0.9),
            band(11_000.0, 3.0, 0.7),
        ],
    ),
    preset(
        "Voix claires",
        "Discussions et dialogues plus nets",
        [
            band(110.0, -5.0, 0.7),
            band(280.0, -2.5, 1.0),
            band(1500.0, 2.5, 0.7),
            band(3200.0, 4.0, 0.9),
            band(9000.0, -1.0, 0.7),
        ],
    ),
    preset(
        "Musique",
        "Grave et aigu relevés",
        [
            band(65.0, 4.0, 0.7),
            band(250.0, 0.5, 0.9),
            band(900.0, -1.5, 0.7),
            band(3500.0, 1.0, 1.0),
            band(10_000.0, 3.5, 0.7),
        ],
    ),
    preset(
        "Film",
        "Dialogues en avant, basses amples",
        [
            band(60.0, 4.0, 0.7),
            band(240.0, -1.0, 0.9),
            band(1400.0, 2.0, 0.7),
            band(3000.0, 2.5, 1.0),
            band(9500.0, 1.0, 0.7),
        ],
    ),
    preset(
        "Nuit",
        "Basses contenues pour ne pas réveiller la maison",
        [
            band(120.0, -8.0, 0.7),
            band(260.0, -3.0, 0.8),
            band(1200.0, 1.5, 0.7),
            band(3000.0, 2.0, 0.9),
            band(9000.0, -1.0, 0.7),
        ],
    ),
    preset(
        "Doux",
        "Aigus adoucis pour les longues sessions",
        [
            band(80.0, 1.5, 0.7),
            band(250.0, 1.0, 0.8),
            band(1000.0, 0.0, 1.0),
            band(4000.0, -3.0, 0.8),
            band(9000.0, -4.5, 0.7),
        ],
    ),
];

/// Préréglages de voix, pour le micro.
pub const SPEAKING: [Preset; 6] = [
    preset("Plat", "La voix telle quelle", FLAT),
    preset(
        "Voix chaude",
        "Grave et rond",
        [
            band(130.0, 3.5, 0.7),
            band(350.0, -1.5, 1.0),
            band(1000.0, 0.0, 1.0),
            band(3500.0, 1.5, 0.9),
            band(10_000.0, 1.0, 0.7),
        ],
    ),
    preset(
        "Voix claire",
        "Se détache du jeu",
        [
            band(120.0, -4.0, 0.7),
            band(300.0, -2.5, 1.0),
            band(1200.0, 0.5, 0.9),
            band(3800.0, 4.0, 0.9),
            band(10_000.0, 2.5, 0.7),
        ],
    ),
    preset(
        "Radio",
        "Présente et serrée",
        [
            band(110.0, 3.0, 0.7),
            band(400.0, -4.0, 0.9),
            band(1500.0, 1.5, 0.8),
            band(4200.0, 4.5, 0.8),
            band(9000.0, 1.0, 0.7),
        ],
    ),
    preset(
        "Micro-casque",
        "Compense un micro de casque nasillard",
        [
            band(140.0, 5.0, 0.7),
            band(350.0, 1.5, 0.9),
            band(1100.0, -4.0, 0.9),
            band(3000.0, -1.0, 1.0),
            band(8500.0, 4.0, 0.7),
        ],
    ),
    preset(
        "Moins de sifflantes",
        "Adoucit les S et les CH",
        [
            band(100.0, -2.0, 0.7),
            band(300.0, 0.0, 1.0),
            band(1500.0, 1.0, 0.8),
            band(6500.0, -5.0, 1.4),
            band(11_000.0, -2.0, 0.7),
        ],
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_stay_within_what_the_sliders_allow() {
        for preset in LISTENING.iter().chain(&SPEAKING) {
            let mut effects = Effects {
                bands: preset.bands,
                ..Effects::default()
            };
            effects.sanitize();
            assert_eq!(effects.bands, preset.bands, "{}", preset.name);
            let rising = |w: &[Band]| w[0].frequency < w[1].frequency;
            assert!(preset.bands.windows(2).all(rising), "{}", preset.name);
        }
    }
}
