//! Encodeur et décodeur AAC de macOS.

use anyhow::{Context, Result, ensure};
use objc2_audio_toolbox::kAudioConverterEncodeBitRate;

use super::BITRATE;
use crate::media::converter::{Converter, aac, pcm};
use crate::media::{AAC_FRAME, CHANNELS, FRAME_BYTES, SAMPLE_RATE};

/// AAC-LC, 48 kHz, stéréo, tel que l'écrit la norme.
const CONFIG: [u8; 2] = [0x11, 0x90];

const RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8000,
    7350,
];

pub(crate) struct Encoder {
    converter: Converter,
    packet: Vec<u8>,
    bytes: Vec<u8>,
    pub config: Vec<u8>,
    /// Trames de silence que l'encodeur ajoute au début.
    pub delay: i64,
}

impl Encoder {
    pub fn new() -> Result<Self> {
        let (rate, channels) = (f64::from(SAMPLE_RATE), CHANNELS as u32);
        let converter = Converter::new(pcm(rate, channels, 16), aac(rate, channels))
            .context("ouverture de l'encodeur AAC")?;
        converter.set(kAudioConverterEncodeBitRate, BITRATE)?;
        Ok(Self {
            delay: i64::from(converter.priming()?),
            converter,
            // Bien plus que le plus gros paquet stéréo permis par la norme : 1536 octets.
            packet: vec![0; 8192],
            bytes: Vec::new(),
            config: CONFIG.to_vec(),
        })
    }

    /// `sink` reçoit un paquet AAC à la fois.
    pub fn push(&mut self, pcm: &[i16], sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        self.bytes.clear();
        self.bytes.extend(pcm.iter().flat_map(|s| s.to_ne_bytes()));
        self.converter.feed(&self.bytes);
        self.pump(sink)
    }

    pub fn finish(&mut self, sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        self.converter.finish();
        self.pump(sink)
    }

    fn pump(&mut self, sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        loop {
            let (count, size) = self.converter.take(1, &mut self.packet)?;
            if count == 0 {
                return Ok(());
            }
            sink(&self.packet[..size]);
        }
    }
}

pub(crate) struct Decoder {
    converter: Converter,
    pcm: Vec<u8>,
}

impl Decoder {
    pub fn new(config: &[u8]) -> Result<Self> {
        let (rate, channels) = describe(config)?;
        let converter = Converter::new(aac(rate, channels), pcm(rate, CHANNELS as u32, 16))
            .context("ouverture du décodeur AAC")?;
        Ok(Self {
            converter,
            pcm: vec![0; AAC_FRAME * FRAME_BYTES],
        })
    }

    /// Ajoute à `out` les échantillons décodés d'un paquet, voies entrelacées.
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<i16>) -> Result<()> {
        let before = out.len();
        self.converter.feed(packet);
        if self.pump(out).is_err() {
            // Un paquet abîmé laisse un trou, et la suite reste à sa place.
            out.resize(before + AAC_FRAME * CHANNELS, 0);
            self.converter.reset()?;
        }
        Ok(())
    }

    pub fn finish(&mut self, out: &mut Vec<i16>) -> Result<()> {
        self.converter.finish();
        self.pump(out)
    }

    /// Oublie le passé avant un saut dans le fichier.
    pub fn reset(&mut self) -> Result<()> {
        self.converter.reset()
    }

    fn pump(&mut self, out: &mut Vec<i16>) -> Result<()> {
        loop {
            let (count, size) = self.converter.take(AAC_FRAME as u32, &mut self.pcm)?;
            if count == 0 {
                return Ok(());
            }
            let samples = self.pcm[..size].as_chunks::<2>().0.iter();
            out.extend(samples.map(|b| i16::from_ne_bytes(*b)));
        }
    }
}

/// Fréquence et nombre de voies d'une configuration AAC-LC.
fn describe(config: &[u8]) -> Result<(f64, u32)> {
    let [first, second, ..] = *config else {
        anyhow::bail!("configuration AAC absente");
    };
    let bits = u16::from_be_bytes([first, second]);
    ensure!(bits >> 11 == 2, "ce son AAC n'est pas pris en charge");
    let rate = RATES.get(usize::from(bits >> 7 & 0xF));
    let channels = u32::from(bits >> 3 & 0xF);
    ensure!(channels > 0, "nombre de voies inconnu");
    Ok((
        f64::from(*rate.context("fréquence AAC inconnue")?),
        channels,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configuration_is_understood() {
        assert_eq!(describe(&CONFIG).expect("la nôtre"), (48_000.0, 2));
        assert_eq!(describe(&[0x12, 0x08]).expect("mono"), (44_100.0, 1));
        assert!(describe(&[0x2B, 0x92]).is_err(), "HE-AAC");
    }
}
