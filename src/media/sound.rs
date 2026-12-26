//! Lecture simultanée des pistes audio d'un clip, avec un volume par piste.

use std::path::Path;

use anyhow::{Context, Result, ensure};

use super::mp4::{Movie, SampleReader, Track};
use super::{AAC_FRAME, CHANNELS, MIX_NAME, SAMPLE_RATE, aac};

/// Rôle des pistes audio d'un fichier.
pub(crate) struct Layout<'a> {
    /// Mixage complet, joué tant qu'aucun volume n'est touché.
    pub mix: Option<&'a Track>,
    /// Pistes réglables séparément.
    pub stems: Vec<&'a Track>,
}

impl<'a> Layout<'a> {
    pub fn of(movie: &'a Movie) -> Self {
        let mut stems: Vec<&Track> = movie.audio().filter(|t| is_supported(t)).collect();
        // Seuls les clips de Memento commencent par un mixage de leurs autres pistes.
        let mix = (stems.len() > 1 && stems[0].name == MIX_NAME).then(|| stems.remove(0));
        Self { mix, stems }
    }
}

fn is_supported(track: &Track) -> bool {
    // AAC-LC, 48 kHz (indice 3), stéréo : ce que produisent Memento et SteelSeries.
    let stereo_48k = |config: &[u8]| matches!(config, [a, b, ..] if a >> 3 == 2 && (a & 7) << 1 | b >> 7 == 3 && b >> 3 & 15 == 2);
    track.timescale == SAMPLE_RATE && track.aac_config().is_some_and(stereo_48k)
}

/// Vrai si le son à produire est exactement celui du fichier.
pub(crate) fn is_untouched(gains: &[f32]) -> bool {
    gains.iter().all(|&g| g == 1.0)
}

/// Une piste décodée au fil de l'eau.
pub(crate) struct Stream {
    reader: SampleReader,
    track: Track,
    decoder: aac::Decoder,
    next: usize,
    packet: Vec<u8>,
    pcm: Vec<i16>,
    /// Échantillons de `pcm` déjà rendus.
    used: usize,
    /// Trames décodées à jeter avant la position voulue.
    skip: usize,
    /// Trames de silence à rendre avant la piste.
    lead: usize,
    finished: bool,
}

impl Stream {
    pub fn open(path: &Path, track: &Track) -> Result<Self> {
        let config = track.aac_config().context("configuration AAC absente")?;
        ensure!(is_supported(track), "format audio non pris en charge");
        Ok(Self {
            reader: SampleReader::open(path)?,
            decoder: aac::Decoder::new(config)?,
            track: track.clone(),
            next: 0,
            packet: Vec::new(),
            pcm: Vec::new(),
            used: 0,
            skip: 0,
            lead: 0,
            finished: false,
        })
    }

    pub fn packets(&self) -> usize {
        self.track.samples.len()
    }

    pub fn seek(&mut self, ticks: i64) -> Result<()> {
        let wanted = self.track.scale_ticks(ticks);
        let index = self
            .track
            .samples
            .partition_point(|s| s.time <= wanted)
            .saturating_sub(1);
        // Un paquet AAC s'appuie sur le précédent : on part de celui d'avant.
        self.next = index.saturating_sub(1);
        let from = self.track.samples.get(self.next).map_or(0, |s| s.time);
        self.skip = usize::try_from(wanted - from).unwrap_or(0);
        self.lead = usize::try_from(from - wanted).unwrap_or(0);
        self.pcm.clear();
        self.used = 0;
        self.finished = false;
        self.decoder.reset()
    }

    /// Décode le paquet suivant à la fin de `pcm` ; `false` à la fin de la piste.
    fn decode_next(&mut self) -> Result<bool> {
        if let Some(&sample) = self.track.samples.get(self.next) {
            self.reader.read(&sample, &mut self.packet)?;
            self.decoder.decode(&self.packet, &mut self.pcm)?;
            self.next += 1;
            return Ok(true);
        }
        if self.finished {
            return Ok(false);
        }
        self.finished = true;
        self.decoder.finish(&mut self.pcm)?;
        Ok(true)
    }

    /// Remplit `out` (voies entrelacées), avec du silence au-delà de la piste.
    pub fn read(&mut self, out: &mut [i16]) -> Result<()> {
        let mut written = 0;
        while written < out.len() {
            let room = out.len() - written;
            if self.lead > 0 {
                let count = (self.lead * CHANNELS).min(room);
                out[written..written + count].fill(0);
                self.lead -= count / CHANNELS;
                written += count;
                continue;
            }
            let ready = self.pcm.len() - self.used;
            if ready == 0 {
                self.pcm.clear();
                self.used = 0;
                if !self.decode_next()? {
                    out[written..].fill(0);
                    return Ok(());
                }
                continue;
            }
            if self.skip > 0 {
                let count = (self.skip * CHANNELS).min(ready);
                self.skip -= count / CHANNELS;
                self.used += count;
                continue;
            }
            let count = ready.min(room);
            out[written..written + count].copy_from_slice(&self.pcm[self.used..self.used + count]);
            self.used += count;
            written += count;
        }
        Ok(())
    }

    /// Niveau de crête du paquet suivant ; `None` à la fin de la piste.
    pub fn next_peak(&mut self) -> Result<Option<f32>> {
        self.pcm.clear();
        self.used = 0;
        if !self.decode_next()? {
            return Ok(None);
        }
        let peak = self.pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        Ok(Some(f32::from(peak) / 32768.0))
    }
}

/// Toutes les pistes d'un clip, additionnées selon leur volume.
pub(crate) struct Mixdown {
    /// Le mixage du fichier, s'il existe, puis les pistes séparées.
    streams: Vec<Stream>,
    has_mix: bool,
    /// Volumes appliqués à la fin du bloc précédent.
    applied: Vec<f32>,
    block: Vec<i16>,
    sum: Vec<f32>,
}

impl Mixdown {
    pub fn open(path: &Path, movie: &Movie) -> Result<Self> {
        let layout = Layout::of(movie);
        let streams = layout
            .mix
            .iter()
            .chain(&layout.stems)
            .map(|track| Stream::open(path, track))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            applied: Vec::new(),
            has_mix: layout.mix.is_some(),
            streams,
            block: Vec::new(),
            sum: Vec::new(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }

    pub fn seek(&mut self, ticks: i64) -> Result<()> {
        self.applied.clear();
        self.streams.iter_mut().try_for_each(|s| s.seek(ticks))
    }

    /// Volume de chaque flux : le mixage tel quel, ou les pistes séparées, jamais les deux.
    fn targets(&self, gains: &[f32], volume: f32) -> Vec<f32> {
        let as_recorded = self.has_mix && is_untouched(gains);
        let stems = gains.iter().copied().chain(std::iter::repeat(1.0));
        let stems = stems.map(|g| if as_recorded { 0.0 } else { g * volume });
        let mix = self
            .has_mix
            .then_some(if as_recorded { volume } else { 0.0 });
        mix.into_iter()
            .chain(stems)
            .take(self.streams.len())
            .collect()
    }

    pub fn read(&mut self, gains: &[f32], volume: f32, out: &mut [i16]) -> Result<()> {
        let targets = self.targets(gains, volume);
        if self.applied.len() != targets.len() {
            self.applied.clone_from(&targets);
        }
        self.block.resize(out.len(), 0);
        self.sum.clear();
        self.sum.resize(out.len(), 0.0);
        let frames = (out.len() / CHANNELS).max(1) as f32;
        for ((stream, &to), from) in self.streams.iter_mut().zip(&targets).zip(&mut self.applied) {
            // Même muette, une piste avance : la rouvrir ne la décale pas.
            stream.read(&mut self.block)?;
            if *from == 0.0 && to == 0.0 {
                continue;
            }
            let step = (to - *from) / frames;
            for (index, (sum, &sample)) in self.sum.iter_mut().zip(&self.block).enumerate() {
                let gain = *from + step * (index / CHANNELS) as f32;
                *sum += f32::from(sample) * gain;
            }
            *from = to;
        }
        for (out, &sum) in out.iter_mut().zip(&self.sum) {
            *out = sum.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        }
        Ok(())
    }
}

/// Trames contenues dans un paquet, pour convertir un indice de crête en instant.
pub(crate) const PEAK_FRAMES: usize = AAC_FRAME;
