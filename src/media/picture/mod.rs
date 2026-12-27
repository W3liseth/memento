//! Images d'un clip, décodées par le système.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

#[cfg(target_os = "linux")]
use self::linux::{Decoded, Decoder};
#[cfg(target_os = "macos")]
use self::macos::{Decoded, Decoder};
#[cfg(windows)]
use self::windows::{Decoded, Decoder};
use super::mp4::{Kind, Movie, SampleReader, Track};

/// Image RGBA opaque, ligne par ligne.
pub(crate) struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Lit les images d'un fichier dans l'ordre d'affichage, à partir de n'importe quel instant.
pub(crate) struct Film {
    /// Libérée avant le décodeur dont elle vient.
    current: Option<Decoded>,
    decoder: Decoder,
    reader: SampleReader,
    track: Track,
    size: (u32, u32),
    /// Prochain échantillon à donner au décodeur.
    next: usize,
    drained: bool,
    raw: Vec<u8>,
}

impl Film {
    pub fn open(path: &Path, movie: &Movie) -> Result<Self> {
        let track = movie
            .video()
            .context("ce fichier ne contient pas d'image")?;
        ensure!(
            &track.format() == b"avc1",
            "format vidéo non pris en charge : {}",
            String::from_utf8_lossy(&track.format())
        );
        let Kind::Video { width, height } = track.kind else {
            bail!("piste vidéo inattendue");
        };
        Ok(Self {
            current: None,
            decoder: Decoder::open(track, (width, height))?,
            reader: SampleReader::open(path)?,
            track: track.clone(),
            size: (width, height),
            next: 0,
            drained: false,
            raw: Vec::new(),
        })
    }

    fn time_of(&self, index: usize) -> i64 {
        let sample = &self.track.samples[index];
        self.track.to_ticks(sample.time + i64::from(sample.shift))
    }

    /// Dernière image affichée à l'instant `ticks`, et son image clé de départ.
    fn locate(&self, ticks: i64) -> (usize, usize) {
        // Une demi-image de marge absorbe les arrondis d'échelle de temps.
        let count = self.track.samples.len();
        let mut best = 0;
        let mut best_time = i64::MIN;
        for index in 0..count {
            let time = self.time_of(index);
            if time <= ticks + 2 && time > best_time {
                best = index;
                best_time = time;
            }
        }
        let key = (0..=best)
            .rev()
            .find(|&i| self.track.samples[i].key)
            .unwrap_or(0);
        (best, key)
    }

    /// Avance jusqu'à l'image visible à l'instant `ticks`. Rend son instant.
    pub fn seek(&mut self, ticks: i64) -> Result<Option<i64>> {
        let (target, key) = self.locate(ticks);
        let target_time = self.time_of(target);
        if let Some(current) = &self.current
            && current.time == target_time
        {
            return Ok(Some(target_time));
        }
        // Continuer depuis la position actuelle évite de redécoder depuis l'image clé.
        let ahead = self
            .current
            .as_ref()
            .is_some_and(|c| c.time < target_time && self.next > key && !self.drained);
        if !ahead {
            self.current = None;
            self.decoder.flush()?;
            self.next = key;
            self.drained = false;
        }
        while self.advance()? {
            if self.current.as_ref().is_some_and(|c| c.time >= target_time) {
                break;
            }
        }
        Ok(self.time())
    }

    /// Montre la dernière image clé avant `ticks` : bien plus rapide qu'une image exacte.
    pub fn seek_key(&mut self, ticks: i64) -> Result<Option<i64>> {
        let (_, key) = self.locate(ticks);
        self.seek(self.time_of(key))
    }

    /// Passe à l'image suivante ; `false` à la fin du fichier.
    pub fn advance(&mut self) -> Result<bool> {
        loop {
            if let Some(decoded) = self.decoder.pull()? {
                self.current = Some(decoded);
                return Ok(true);
            }
            if let Some(&sample) = self.track.samples.get(self.next) {
                self.reader.read(&sample, &mut self.raw)?;
                let time = self.time_of(self.next);
                self.decoder.push(&self.raw, sample.key, time)?;
                self.next += 1;
            } else if !self.drained {
                self.drained = true;
                self.decoder.drain()?;
            } else {
                return Ok(false);
            }
        }
    }

    pub fn time(&self) -> Option<i64> {
        self.current.as_ref().map(|c| c.time)
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Copie l'image courante en mémoire centrale, réduite pour tenir dans `bounds`.
    pub fn picture(&mut self, bounds: (u32, u32)) -> Result<Picture> {
        let decoded = self.current.as_ref().context("aucune image décodée")?;
        self.decoder.picture(decoded, fit(self.size, bounds))
    }
}

/// Réécrit les images du MP4 comme les décodeurs les attendent.
#[cfg(not(target_os = "macos"))]
struct AnnexB {
    /// En-têtes H.264, à placer devant chaque image clé.
    headers: Vec<u8>,
    out: Vec<u8>,
}

#[cfg(not(target_os = "macos"))]
impl AnnexB {
    fn new(track: &Track) -> Result<Self> {
        let config = track.config(b"avcC").context("en-tête H.264 absent")?;
        Ok(Self {
            headers: headers(config)?,
            out: Vec::new(),
        })
    }

    fn wrap(&mut self, sample: &[u8], key: bool) -> Result<&[u8]> {
        self.out.clear();
        if key {
            self.out.extend_from_slice(&self.headers);
        }
        to_annex_b(sample, &mut self.out)?;
        Ok(&self.out)
    }
}

/// Plus grande taille aux mêmes proportions, sans agrandir l'image.
fn fit(source: (u32, u32), bounds: (u32, u32)) -> (u32, u32) {
    let ratio = (f64::from(bounds.0) / f64::from(source.0))
        .min(f64::from(bounds.1) / f64::from(source.1))
        .min(1.0);
    let scaled = |v: u32| ((f64::from(v) * ratio).round() as u32).max(16);
    (scaled(source.0), scaled(source.1))
}

#[cfg(not(target_os = "macos"))]
/// SPS et PPS de la boîte `avcC`, avec des codes de départ.
fn headers(config: &[u8]) -> Result<Vec<u8>> {
    let broken = "en-tête H.264 incomplet";
    ensure!(
        config.get(4).is_some_and(|b| b & 3 == 3),
        "longueurs d'unités H.264 inhabituelles"
    );
    let mut out = Vec::with_capacity(config.len() + 16);
    let mut rest = config.get(5..).context(broken)?;
    // D'abord les SPS (5 bits de compte), puis les PPS.
    for mask in [0x1F, 0xFF] {
        let (&count, mut after) = rest.split_first().context(broken)?;
        for _ in 0..count & mask {
            let (length, body) = after.split_first_chunk::<2>().context(broken)?;
            let length = usize::from(u16::from_be_bytes(*length));
            let unit = body.get(..length).context(broken)?;
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(unit);
            after = &body[length..];
        }
        rest = after;
    }
    Ok(out)
}

#[cfg(not(target_os = "macos"))]
/// Remplace les tailles du MP4 par des codes de départ.
fn to_annex_b(mut data: &[u8], out: &mut Vec<u8>) -> Result<()> {
    out.reserve(data.len() + 16);
    while let Some((length, rest)) = data.split_first_chunk::<4>() {
        let length = u32::from_be_bytes(*length) as usize;
        let unit = rest.get(..length).context("image H.264 abîmée")?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
        data = &rest[length..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_fit_without_being_enlarged() {
        assert_eq!(fit((2560, 1440), (1280, 1000)), (1280, 720));
        assert_eq!(fit((1280, 720), (2560, 1440)), (1280, 720));
        assert_eq!(fit((1920, 1080), (1920, 540)), (960, 540));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn h264_headers_and_units_get_start_codes() {
        let config = [
            1, 100, 0, 51, 0xFF, 0xE1, 0, 2, 0x67, 9, 1, 0, 1, 0x68, 0xFD,
        ];
        assert_eq!(
            headers(&config).expect("en-têtes"),
            [0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68]
        );
        assert!(headers(&config[..7]).is_err());
        let mut out = Vec::new();
        to_annex_b(&[0, 0, 0, 2, 0x65, 1, 0, 0, 0, 1, 0x41], &mut out).expect("unités");
        assert_eq!(out, [0, 0, 0, 1, 0x65, 1, 0, 0, 0, 1, 0x41]);
        assert!(to_annex_b(&[0, 0, 0, 9, 1], &mut out).is_err());
    }
}
