//! Traitement du son, sans rien savoir du système : stéréo, en virgule flottante. À 48 kHz sous
//! Windows, qui convertit lui-même ; à la fréquence de la sortie sous macOS.

use std::collections::VecDeque;
use std::f64::consts::TAU;

use nnnoiseless::DenoiseState;

use crate::effects::{BANDS, Band, Effects};

pub(crate) type Frame = [f32; 2];

const RATE: f64 = 48_000.0;

pub(crate) fn from_db(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Part du chemin parcourue à chaque trame pour rejoindre une cible en `seconds`.
fn pace(seconds: f32, rate: f64) -> f32 {
    1.0 - (-1.0 / (seconds * rate as f32)).exp()
}

#[derive(Clone, Copy)]
enum Shape {
    Peak,
    LowShelf,
    HighShelf,
    HighPass,
}

/// Coefficients d'un filtre du second ordre, d'après le formulaire de R. Bristow-Johnson.
#[derive(Clone, Copy)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
}

impl Biquad {
    fn new(shape: Shape, band: Band, rate: f64) -> Self {
        let w = TAU * f64::from(band.frequency).clamp(10.0, rate * 0.45) / rate;
        let (sin, cos) = w.sin_cos();
        let q = match shape {
            // Au-delà, un plateau ferait une bosse avant de monter.
            Shape::LowShelf | Shape::HighShelf => f64::from(band.q).min(1.2),
            _ => f64::from(band.q),
        };
        let alpha = sin / (2.0 * q);
        let a = 10f64.powf(f64::from(band.gain) / 40.0);
        let (b0, b1, b2, a0, a1, a2) = match shape {
            Shape::Peak => (
                1.0 + alpha * a,
                -2.0 * cos,
                1.0 - alpha * a,
                1.0 + alpha / a,
                -2.0 * cos,
                1.0 - alpha / a,
            ),
            Shape::LowShelf | Shape::HighShelf => {
                // Le plateau aigu est le miroir du plateau grave.
                let c = if matches!(shape, Shape::LowShelf) {
                    cos
                } else {
                    -cos
                };
                let sign = if matches!(shape, Shape::LowShelf) {
                    1.0
                } else {
                    -1.0
                };
                let k = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) - (a - 1.0) * c + k),
                    sign * 2.0 * a * ((a - 1.0) - (a + 1.0) * c),
                    a * ((a + 1.0) - (a - 1.0) * c - k),
                    (a + 1.0) + (a - 1.0) * c + k,
                    sign * -2.0 * ((a - 1.0) + (a + 1.0) * c),
                    (a + 1.0) + (a - 1.0) * c - k,
                )
            }
            Shape::HighPass => (
                (1.0 + cos) / 2.0,
                -(1.0 + cos),
                (1.0 + cos) / 2.0,
                1.0 + alpha,
                -2.0 * cos,
                1.0 - alpha,
            ),
        };
        Self {
            b: [b0 / a0, b1 / a0, b2 / a0],
            a: [a1 / a0, a2 / a0],
        }
    }

    /// Effet à une fréquence donnée, en décibels.
    fn response(&self, frequency: f32) -> f32 {
        let w = TAU * f64::from(frequency) / RATE;
        let power = |c0: f64, c1: f64, c2: f64| {
            let re = c0 + c1 * w.cos() + c2 * (2.0 * w).cos();
            let im = c1 * w.sin() + c2 * (2.0 * w).sin();
            re * re + im * im
        };
        let ratio = power(self.b[0], self.b[1], self.b[2]) / power(1.0, self.a[0], self.a[1]);
        (10.0 * ratio.max(1e-12).log10()) as f32
    }
}

#[derive(Clone, Copy, Default)]
struct Memory([f64; 2]);

impl Memory {
    fn run(&mut self, filter: &Biquad, input: f32) -> f32 {
        let x = f64::from(input);
        let y = filter.b[0] * x + self.0[0];
        self.0[0] = filter.b[1] * x - filter.a[0] * y + self.0[1];
        self.0[1] = filter.b[2] * x - filter.a[1] * y;
        y as f32
    }
}

const FILTERS: usize = BANDS + 3;
const SHAPES: [Shape; FILTERS] = [
    Shape::LowShelf,
    Shape::Peak,
    Shape::Peak,
    Shape::Peak,
    Shape::HighShelf,
    // Basses, voix, aigus.
    Shape::LowShelf,
    Shape::Peak,
    Shape::HighShelf,
];

fn bands_of(effects: &Effects) -> [Band; FILTERS] {
    let tone = |frequency, q, index: usize| Band {
        frequency,
        gain: effects.tone[index],
        q,
    };
    let [a, b, c, d, e] = effects.bands;
    let mut bands = [
        a,
        b,
        c,
        d,
        e,
        tone(120.0, 0.7, 0),
        tone(1800.0, 0.6, 1),
        tone(6000.0, 0.7, 2),
    ];
    if !effects.equalizer {
        for band in &mut bands {
            band.gain = 0.0;
        }
    }
    bands
}

/// Courbe de l'égaliseur, en décibels, aux fréquences demandées.
pub(crate) fn curve(effects: &Effects, frequencies: &[f32]) -> Vec<f32> {
    let effects = Effects {
        equalizer: true,
        ..effects.clone()
    };
    let filters: Vec<Biquad> = bands_of(&effects)
        .into_iter()
        .zip(SHAPES)
        .map(|(band, shape)| Biquad::new(shape, band, RATE))
        .collect();
    let total = |f: &f32| filters.iter().map(|b| b.response(*f)).sum();
    frequencies.iter().map(total).collect()
}

struct Equalizer {
    rate: f64,
    bands: [Band; FILTERS],
    filters: [Biquad; FILTERS],
    memory: [[Memory; 2]; FILTERS],
}

impl Equalizer {
    fn new(rate: f64) -> Self {
        let bands = bands_of(&Effects::default());
        Self {
            rate,
            bands,
            filters: std::array::from_fn(|i| Biquad::new(SHAPES[i], bands[i], rate)),
            memory: [[Memory::default(); 2]; FILTERS],
        }
    }

    /// Les réglages glissent vers leur cible d'un bloc à l'autre : un saut claquerait.
    fn run(&mut self, block: &mut [Frame], effects: &Effects) {
        const STEP: f32 = 0.3;
        for (index, target) in bands_of(effects).into_iter().enumerate() {
            let band = &mut self.bands[index];
            if *band != target {
                let near = |a: f32, b: f32| (a - b).abs() < 0.002 * b.abs().max(1.0);
                if near(band.gain, target.gain)
                    && near(band.frequency, target.frequency)
                    && near(band.q, target.q)
                    || band.gain == 0.0 && target.gain == 0.0
                {
                    *band = target;
                } else {
                    band.gain += (target.gain - band.gain) * STEP;
                    band.frequency *= (target.frequency / band.frequency).powf(STEP);
                    band.q += (target.q - band.q) * STEP;
                }
                self.filters[index] = Biquad::new(SHAPES[index], *band, self.rate);
            }
            if band.gain == 0.0 {
                self.memory[index] = Default::default();
                continue;
            }
            let filter = &self.filters[index];
            for frame in block.iter_mut() {
                for (sample, memory) in frame.iter_mut().zip(&mut self.memory[index]) {
                    *sample = memory.run(filter, *sample);
                }
            }
        }
    }
}

/// Garde un volume d'écoute régulier, sans pomper : il suit le niveau moyen, pas les crêtes.
struct Leveler {
    /// Trames de 2 ms, le pas auquel il se corrige.
    chunk: usize,
    power: f32,
    /// Correction actuelle, en décibels.
    gain: f32,
    applied: f32,
}

impl Leveler {
    const TARGET: f32 = -20.0;
    /// En dessous, ce n'est que du souffle : le remonter n'aurait aucun sens.
    const FLOOR: f32 = -52.0;
    const REACH: f32 = 15.0;

    fn new(rate: f64) -> Self {
        Self {
            chunk: ((rate * 0.002).round() as usize).max(1),
            power: 0.0,
            gain: 0.0,
            applied: 0.0,
        }
    }

    fn run(&mut self, block: &mut [Frame], amount: f32) {
        if amount == 0.0 && self.gain == 0.0 {
            (self.power, self.applied) = (0.0, 0.0);
            return;
        }
        for chunk in block.chunks_mut(self.chunk) {
            let mean =
                chunk.iter().map(|[l, r]| l * l + r * r).sum::<f32>() / (2.0 * chunk.len() as f32);
            // Un bruit soudain se corrige vite, un retour au calme lentement.
            let seconds = if mean > self.power { 0.08 } else { 0.6 };
            self.power += (mean - self.power) * (1.0 - (-0.002f32 / seconds).exp());
            let level = 10.0 * self.power.max(1e-12).log10();
            let wanted = if amount == 0.0 {
                0.0
            } else if level < Self::FLOOR {
                self.gain
            } else {
                ((Self::TARGET - level) * amount).clamp(-Self::REACH, Self::REACH)
            };
            let step = if wanted < self.gain { 0.16 } else { 0.016 };
            self.gain += (wanted - self.gain).clamp(-step, step);
            ramp(chunk, &mut self.applied, from_db(self.gain));
        }
    }
}

/// Multiplie un bloc en glissant de l'ancien volume au nouveau. Zéro veut dire « jamais posé ».
pub(crate) fn ramp(block: &mut [Frame], from: &mut f32, to: f32) {
    let start = if *from == 0.0 { to } else { *from };
    let step = (to - start) / block.len().max(1) as f32;
    for (index, frame) in block.iter_mut().enumerate() {
        let gain = start + step * (index + 1) as f32;
        frame[0] *= gain;
        frame[1] *= gain;
    }
    *from = to;
}

const LOOKAHEAD: usize = 96;

/// Empêche toute saturation. Il voit les crêtes 2 ms avant de les laisser sortir et baisse le
/// volume juste assez, sans déformer l'onde.
pub(crate) struct Limiter {
    release: f32,
    delay: VecDeque<Frame>,
    /// Minimum glissant de la réduction demandée : instant et valeur.
    lowest: VecDeque<(u64, f32)>,
    recent: VecDeque<f32>,
    sum: f64,
    envelope: f32,
    clock: u64,
}

impl Limiter {
    const CEILING: f32 = 0.97;
    /// Retard du son qui en sort, en trames.
    pub const LATENCY: usize = LOOKAHEAD - 1;

    pub fn new(rate: f64) -> Self {
        Self {
            release: pace(0.09, rate),
            delay: VecDeque::from(vec![[0.0; 2]; Self::LATENCY]),
            lowest: VecDeque::with_capacity(LOOKAHEAD + 1),
            recent: VecDeque::from(vec![1.0; LOOKAHEAD]),
            sum: LOOKAHEAD as f64,
            envelope: 1.0,
            clock: 0,
        }
    }

    pub fn run(&mut self, block: &mut [Frame]) {
        for frame in block {
            let peak = frame[0].abs().max(frame[1].abs());
            let wanted = if peak > Self::CEILING {
                Self::CEILING / peak
            } else {
                1.0
            };
            self.clock += 1;
            while self.lowest.back().is_some_and(|(_, g)| *g >= wanted) {
                self.lowest.pop_back();
            }
            self.lowest.push_back((self.clock, wanted));
            while self
                .lowest
                .front()
                .is_some_and(|(at, _)| at + LOOKAHEAD as u64 <= self.clock)
            {
                self.lowest.pop_front();
            }
            let floor = self.lowest.front().map_or(1.0, |(_, g)| *g);
            self.envelope = floor.min(self.envelope + (1.0 - self.envelope) * self.release);
            self.recent.push_back(self.envelope);
            self.sum += f64::from(self.envelope);
            self.sum -= f64::from(self.recent.pop_front().unwrap_or(1.0));
            self.delay.push_back(*frame);
            let [left, right] = self.delay.pop_front().unwrap_or_default();
            let gain = (self.sum / LOOKAHEAD as f64) as f32;
            let safe = |x: f32| (x * gain).clamp(-1.0, 1.0);
            *frame = [safe(left), safe(right)];
        }
    }
}

/// Traitement de la voix : coupe-bas, réduction de bruit, équilibre, sifflantes, compression.
struct Studio {
    rate: f64,
    rumble: [Memory; 2],
    denoiser: Option<Denoiser>,
    color: [Memory; 4],
    hiss: Memory,
    hiss_level: f32,
    voice_level: f32,
    power: f32,
}

/// RNNoise ne connaît que le 48 kHz : le son y est amené, puis rendu à sa fréquence.
struct Denoiser {
    state: Box<DenoiseState<'static>>,
    input: Vec<f32>,
    output: VecDeque<f32>,
    /// Aller et retour ; absents à 48 kHz.
    bridge: Option<[Resampler; 2]>,
}

/// Change la fréquence d'une voix, un échantillon à la fois.
struct Resampler {
    last: [f32; 4],
    /// Échantillons d'entrée par échantillon de sortie.
    step: f64,
    position: f64,
}

impl Resampler {
    fn new(from: f64, to: f64) -> Self {
        Self {
            last: [0.0; 4],
            step: from / to,
            position: 0.0,
        }
    }

    fn push(&mut self, sample: f32, mut out: impl FnMut(f32)) {
        self.last.rotate_left(1);
        self.last[3] = sample;
        while self.position < 1.0 {
            out(hermite(self.last, self.position as f32));
            self.position += self.step;
        }
        self.position -= 1.0;
    }
}

const NOISE_FRAME: usize = DenoiseState::FRAME_SIZE;

impl Denoiser {
    fn new(rate: f64) -> Self {
        // Les conversions rendent un échantillon de plus ou de moins selon le bloc : quelques-uns
        // d'avance évitent d'en manquer.
        let wait = match rate == RATE {
            true => NOISE_FRAME,
            false => (NOISE_FRAME as f64 * rate / RATE).ceil() as usize + 4,
        };
        Self {
            state: DenoiseState::new(),
            input: Vec::with_capacity(NOISE_FRAME),
            output: VecDeque::from(vec![0.0; wait]),
            bridge: (rate != RATE)
                .then(|| [Resampler::new(rate, RATE), Resampler::new(RATE, rate)]),
        }
    }

    fn run(&mut self, block: &mut [f32]) {
        let (state, input, output) = (&mut self.state, &mut self.input, &mut self.output);
        let mut clean = |sample: f32, out: &mut dyn FnMut(f32)| {
            input.push(sample * 32768.0);
            if input.len() == NOISE_FRAME {
                let mut cleaned = [0.0; NOISE_FRAME];
                state.process_frame(&mut cleaned, input);
                cleaned.iter().for_each(|s| out(s / 32768.0));
                input.clear();
            }
        };
        for sample in block {
            match &mut self.bridge {
                None => clean(*sample, &mut |s| output.push_back(s)),
                Some([there, back]) => there.push(*sample, |s| {
                    clean(s, &mut |s| back.push(s, |s| output.push_back(s)));
                }),
            }
            *sample = output.pop_front().unwrap_or_default();
        }
    }
}

impl Studio {
    fn new(rate: f64) -> Self {
        Self {
            rate,
            rumble: Default::default(),
            denoiser: None,
            color: Default::default(),
            hiss: Memory::default(),
            hiss_level: 0.0,
            voice_level: 0.0,
            power: 0.0,
        }
    }

    fn run(&mut self, block: &mut [f32], effects: &Effects) {
        let amount = effects.studio_amount;
        let band = |frequency, gain, q| Band { frequency, gain, q };
        let low = Biquad::new(Shape::HighPass, band(80.0, 0.0, 0.707), self.rate);
        for memory in &mut self.rumble {
            for sample in block.iter_mut() {
                *sample = memory.run(&low, *sample);
            }
        }
        if effects.denoise {
            let denoiser = self
                .denoiser
                .get_or_insert_with(|| Denoiser::new(self.rate));
            denoiser.run(block);
        } else {
            self.denoiser = None;
        }

        // Chaleur, moins de « boîte », présence, air.
        let color = [
            (Shape::LowShelf, band(160.0, 2.5 * amount, 0.7)),
            (Shape::Peak, band(380.0, -4.0 * amount, 0.9)),
            (Shape::Peak, band(4200.0, 4.0 * amount, 0.8)),
            (Shape::HighShelf, band(9500.0, 3.5 * amount, 0.7)),
        ]
        .map(|(shape, band)| Biquad::new(shape, band, self.rate));
        for (filter, memory) in color.iter().zip(&mut self.color) {
            for sample in block.iter_mut() {
                *sample = memory.run(filter, *sample);
            }
        }

        let sharp = Biquad::new(Shape::HighPass, band(5500.0, 0.0, 0.707), self.rate);
        let pace = |seconds| pace(seconds, self.rate);
        let (rise, fall) = (pace(0.001), pace(0.05));
        let (attack, release) = (pace(0.006), pace(0.16));
        for sample in block {
            let follow = |level: &mut f32, value: f32| {
                let k = if value > *level { rise } else { fall };
                *level += (value - *level) * k;
            };
            let hiss = self.hiss.run(&sharp, *sample);
            follow(&mut self.hiss_level, hiss.abs());
            follow(&mut self.voice_level, sample.abs());
            // Une sifflante, c'est quand presque toute la voix passe dans l'aigu.
            let excess = self.hiss_level / (self.voice_level * 0.45).max(1e-5);
            if excess > 1.0 {
                *sample -= hiss * (1.0 - 1.0 / excess) * amount;
            }

            let power = *sample * *sample;
            let k = if power > self.power { attack } else { release };
            self.power += (power - self.power) * k;
            *sample *= Self::compress(self.power, amount);
        }
    }

    /// Volume à appliquer pour une puissance donnée, compensation comprise.
    fn compress(power: f32, amount: f32) -> f32 {
        const THRESHOLD: f32 = -30.0;
        const KNEE: f32 = 10.0;
        let slope = 0.7 * amount;
        let over = 10.0 * power.max(1e-12).log10() - THRESHOLD;
        let reduction = if over <= -KNEE / 2.0 {
            0.0
        } else if over < KNEE / 2.0 {
            slope * (over + KNEE / 2.0).powi(2) / (2.0 * KNEE)
        } else {
            slope * over
        };
        from_db(9.0 * amount - reduction)
    }
}

/// Toute la chaîne d'un canal, dans l'ordre où le son la traverse.
pub(crate) struct Chain {
    rate: f64,
    studio: Option<Studio>,
    equalizer: Equalizer,
    leveler: Leveler,
    boost: f32,
    width: f32,
    mono: Vec<f32>,
}

impl Chain {
    fn new(rate: f64) -> Self {
        Self {
            rate,
            studio: None,
            equalizer: Equalizer::new(rate),
            leveler: Leveler::new(rate),
            boost: 0.0,
            width: 1.0,
            mono: Vec::new(),
        }
    }

    pub fn run(&mut self, block: &mut [Frame], effects: &Effects) {
        if effects.studio {
            // Une voix vient d'une seule bouche : les deux côtés sont réunis.
            self.mono.clear();
            self.mono.extend(block.iter().map(|[l, r]| (l + r) / 2.0));
            let studio = self.studio.get_or_insert_with(|| Studio::new(self.rate));
            studio.run(&mut self.mono, effects);
            for (frame, &sample) in block.iter_mut().zip(&self.mono) {
                *frame = [sample; 2];
            }
        } else {
            self.studio = None;
        }
        self.equalizer.run(block, effects);
        let amount = if effects.leveler {
            0.25 + 0.75 * effects.leveler_amount
        } else {
            0.0
        };
        self.leveler.run(block, amount);

        let width = if effects.wide { effects.width } else { 1.0 };
        if self.width != 1.0 || width != 1.0 {
            let step = (width - self.width) / block.len().max(1) as f32;
            for (index, frame) in block.iter_mut().enumerate() {
                let width = self.width + step * index as f32;
                let [left, right] = *frame;
                let (middle, side) = ((left + right) / 2.0, (left - right) / 2.0 * width);
                *frame = [middle + side, middle - side];
            }
            self.width = width;
        }
        let boost = if effects.boost {
            from_db(effects.boost_gain)
        } else {
            1.0
        };
        if boost != 1.0 || self.boost != 1.0 {
            ramp(block, &mut self.boost, boost);
        }
    }

    /// Retard pris par la réduction de bruit, en trames.
    fn latency(&self) -> usize {
        let denoises = self.studio.as_ref().is_some_and(|s| s.denoiser.is_some());
        // Un bloc d'attente, un autre pour le recouvrement interne de RNNoise.
        if denoises { 2 * NOISE_FRAME } else { 0 }
    }
}

/// Une ou plusieurs chaînes à la suite, un volume, puis le limiteur.
pub(crate) struct Processor {
    rate: f64,
    chains: Vec<Chain>,
    volume: f32,
    limiter: Limiter,
}

impl Processor {
    pub fn new() -> Self {
        Self::at(RATE)
    }

    /// Pour un son qui n'est pas à 48 kHz.
    pub fn at(rate: f64) -> Self {
        Self {
            rate,
            chains: Vec::new(),
            volume: 0.0,
            limiter: Limiter::new(rate),
        }
    }

    pub fn run<'a>(
        &mut self,
        block: &mut [Frame],
        effects: impl Iterator<Item = &'a Effects>,
        volume: f32,
    ) {
        let mut used = 0;
        for effects in effects {
            if used == self.chains.len() {
                self.chains.push(Chain::new(self.rate));
            }
            self.chains[used].run(block, effects);
            used += 1;
        }
        self.chains.truncate(used);
        // Zéro est réservé par `ramp` ; à ce niveau, plus rien ne s'entend.
        ramp(block, &mut self.volume, volume.max(1e-7));
        self.limiter.run(block);
    }

    /// Retard total, en trames.
    pub fn latency(&self) -> usize {
        self.chains.iter().map(Chain::latency).sum::<usize>() + LOOKAHEAD - 1
    }
}

/// Rattrape l'écart entre deux horloges de 48 kHz : la sortie finirait sinon par manquer de son,
/// ou par prendre du retard. Le reste du temps, le son passe sans être touché.
pub(crate) struct Drift {
    last: [Frame; 3],
    position: f64,
    step: f64,
    settling: bool,
}

impl Drift {
    pub fn new() -> Self {
        Self {
            last: [[0.0; 2]; 3],
            position: 0.0,
            step: 1.0,
            settling: false,
        }
    }

    /// `faster` : consommer un peu plus vite, un peu moins vite, ou revenir à la normale.
    pub fn aim(&mut self, faster: Option<bool>) {
        match faster {
            Some(faster) => {
                self.step = if faster { 1.002 } else { 0.998 };
                self.settling = false;
            }
            None => self.settling = self.step != 1.0,
        }
    }

    pub fn is_correcting(&self) -> bool {
        self.step != 1.0 && !self.settling
    }

    pub fn run(&mut self, block: &[Frame], out: &mut Vec<Frame>) {
        let at = |index: usize| match self.last.get(index) {
            Some(frame) => *frame,
            None => block[index - 3],
        };
        while self.position < block.len() as f64 {
            let index = self.position as usize;
            let t = self.position.fract() as f32;
            if t == 0.0 {
                out.push(at(index + 1));
            } else {
                let points = [at(index), at(index + 1), at(index + 2), at(index + 3)];
                out.push([0, 1].map(|side| hermite(points.map(|p| p[side]), t)));
            }
            self.position += self.step;
            let off = self.position - self.position.round();
            if self.settling && off.abs() < 0.0021 {
                self.position = self.position.round();
                self.step = 1.0;
                self.settling = false;
            }
        }
        self.position -= block.len() as f64;
        let count = block.len();
        self.last = std::array::from_fn(|i| at(count + i));
    }
}

fn hermite([a, b, c, d]: [f32; 4], t: f32) -> f32 {
    let slope = (c - a) / 2.0;
    let bend = a - 2.5 * b + 2.0 * c - d / 2.0;
    let twist = (d - a) / 2.0 + 1.5 * (b - c);
    ((twist * t + bend) * t + slope) * t + b
}

pub(crate) fn peak(block: &[Frame]) -> f32 {
    block
        .iter()
        .flatten()
        .fold(0.0, |peak, sample| peak.max(sample.abs()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effects::{FLAT, LISTENING};

    fn to_db(level: f32) -> f32 {
        20.0 * level.max(1e-9).log10()
    }

    fn tone(frequency: f64, level: f32, seconds: f64) -> Vec<Frame> {
        (0..(seconds * RATE) as usize)
            .map(|i| [(TAU * frequency * i as f64 / RATE).sin() as f32 * level; 2])
            .collect()
    }

    fn run(chain: &mut Processor, effects: &Effects, mut sound: Vec<Frame>) -> Vec<Frame> {
        for block in sound.chunks_mut(480) {
            chain.run(block, std::iter::once(effects), 1.0);
        }
        sound
    }

    fn level(sound: &[Frame]) -> f32 {
        let tail = &sound[sound.len() / 2..];
        let power = tail.iter().map(|[l, _]| l * l).sum::<f32>() / tail.len() as f32;
        10.0 * (2.0 * power).log10()
    }

    #[test]
    fn without_effect_the_sound_is_only_delayed() {
        let sound = tone(1000.0, 0.8, 0.2);
        let mut chain = Processor::new();
        let out = run(&mut chain, &Effects::default(), sound.clone());
        let late = chain.latency();
        for (a, b) in sound.iter().zip(&out[late..]) {
            assert!((a[0] - b[0]).abs() < 1e-5, "{a:?} {b:?}");
        }
    }

    /// Ce que l'écran dessine est bien ce que l'oreille entend.
    #[test]
    fn the_curve_matches_what_is_heard() {
        for preset in &LISTENING {
            let effects = Effects {
                equalizer: true,
                bands: preset.bands,
                tone: [3.0, -2.0, 1.0],
                ..Effects::default()
            };
            for frequency in [50.0, 200.0, 1000.0, 3200.0, 12_000.0] {
                let heard = level(&run(
                    &mut Processor::new(),
                    &effects,
                    tone(frequency, 0.05, 1.0),
                )) - to_db(0.05);
                let drawn = curve(&effects, &[frequency as f32])[0];
                assert!(
                    (heard - drawn).abs() < 0.2,
                    "{} à {frequency} Hz : {heard} entendu, {drawn} dessiné",
                    preset.name
                );
            }
        }
    }

    #[test]
    fn a_band_does_what_it_says() {
        let mut bands = FLAT;
        bands[2].gain = 6.0;
        bands[0].gain = -9.0;
        let effects = Effects {
            bands,
            ..Effects::default()
        };
        let [low, middle, high] = curve(&effects, &[20.0, 1000.0, 18_000.0])[..] else {
            panic!("trois valeurs");
        };
        assert!((low + 9.0).abs() < 1.0, "{low}");
        assert!((middle - 6.0).abs() < 0.3, "{middle}");
        assert!(high.abs() < 0.2, "{high}");
    }

    #[test]
    fn boost_is_louder_and_never_clips() {
        let effects = Effects {
            boost: true,
            boost_gain: 12.0,
            ..Effects::default()
        };
        let quiet = run(&mut Processor::new(), &effects, tone(300.0, 0.05, 0.5));
        assert!((level(&quiet) - to_db(0.05) - 12.0).abs() < 0.1);
        let loud = run(&mut Processor::new(), &effects, tone(300.0, 0.9, 0.5));
        assert!(peak(&loud) <= Limiter::CEILING + 1e-4, "{}", peak(&loud));
        // Ramenée au plafond, l'onde garde sa forme : une onde écrêtée serait bien plus forte.
        assert!((level(&loud) - to_db(Limiter::CEILING)).abs() < 0.5);
    }

    #[test]
    fn the_leveler_brings_loud_and_quiet_closer() {
        let effects = Effects {
            leveler: true,
            leveler_amount: 1.0,
            ..Effects::default()
        };
        let heard = |input| {
            level(&run(
                &mut Processor::new(),
                &effects,
                tone(500.0, input, 8.0),
            ))
        };
        let (quiet, loud) = (heard(0.03), heard(0.8));
        assert!(loud - quiet < 6.0, "{quiet} et {loud}");
        let hiss = level(&run(
            &mut Processor::new(),
            &effects,
            tone(500.0, 0.0005, 4.0),
        ));
        assert!(hiss < -64.0, "souffle remonté à {hiss} dB");
    }

    #[test]
    fn studio_removes_noise_and_rumble() {
        let mut seed = 1u32;
        let mut noise = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / 8_388_608.0 - 1.0
        };
        let sound: Vec<Frame> = tone(35.0, 0.05, 4.0)
            .into_iter()
            .map(|[l, _]| [l + noise() * 0.01; 2])
            .collect();
        let effects = Effects {
            studio: true,
            ..Effects::default()
        };
        let before = level(&sound);
        let after = level(&run(&mut Processor::new(), &effects, sound));
        assert!(after < before - 25.0, "{before} puis {after}");
    }

    /// macOS donne le son à la fréquence de la sortie : le réglage doit rester le même.
    #[test]
    fn effects_do_not_depend_on_the_sample_rate() {
        let mut effects = Effects {
            equalizer: true,
            studio: true,
            denoise: false,
            studio_amount: 0.0,
            ..Effects::default()
        };
        effects.tone = [0.0, 9.0, 0.0];
        for rate in [44_100.0, 96_000.0] {
            for frequency in [300.0, 1800.0, 6000.0] {
                let heard = |rate: f64| {
                    // Même note, vue par une horloge différente.
                    let sound = tone(frequency * RATE / rate, 0.05, 1.0);
                    level(&run(&mut Processor::at(rate), &effects, sound))
                };
                let gap = to_db(heard(rate)) - to_db(heard(RATE));
                assert!(
                    gap.abs() < 0.5,
                    "{rate} Hz, note de {frequency} Hz : {gap} dB"
                );
            }
        }
    }

    #[test]
    fn the_denoiser_keeps_its_pace_at_any_rate() {
        for rate in [16_000.0, 44_100.0, 48_000.0, 96_000.0] {
            let mut denoiser = Denoiser::new(rate);
            let waiting = denoiser.output.len();
            for _ in 0..200 {
                denoiser.run(&mut [0.1; 512]);
                let left = denoiser.output.len();
                assert!((1..=2 * waiting).contains(&left), "{rate} Hz : {left}");
            }
        }
    }

    #[test]
    fn effects_are_far_faster_than_real_time() {
        let effects = Effects {
            equalizer: true,
            bands: LISTENING[2].bands,
            tone: [1.0; 3],
            boost: true,
            leveler: true,
            wide: true,
            studio: true,
            ..Effects::default()
        };
        let sound = tone(220.0, 0.2, 5.0);
        let start = std::time::Instant::now();
        run(&mut Processor::new(), &effects, sound);
        let share = start.elapsed().as_secs_f64() / 5.0;
        println!("{:.2} % d'un cœur", share * 100.0);
        assert!(share < 0.2, "{share}");
    }

    #[test]
    fn drift_correction_is_smooth_and_changes_the_length() {
        let sound = tone(440.0, 0.5, 2.0);
        let mut drift = Drift::new();
        let mut out = Vec::new();
        for (index, block) in sound.chunks(480).enumerate() {
            match index {
                20 => drift.aim(Some(true)),
                120 => drift.aim(None),
                _ => {}
            }
            drift.run(block, &mut out);
        }
        let saved = sound.len() as i64 - out.len() as i64;
        assert!((80..=110).contains(&saved), "{saved} trames gagnées");
        assert_eq!((drift.step, drift.position), (1.0, 0.0));
        // Un la à 440 Hz ne bouge jamais plus que ça d'une trame à l'autre.
        let limit = 0.5 * (TAU * 440.0 / RATE) as f32 * 1.01;
        for pair in out[8..].windows(2) {
            assert!((pair[1][0] - pair[0][0]).abs() < limit);
        }
    }
}
