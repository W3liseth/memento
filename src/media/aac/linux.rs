//! Encodeur et décodeur AAC de Fraunhofer, compris dans le programme.

use std::ptr;

use anyhow::{Context, Result, ensure};
use fdk_aac_sys as fdk;

use super::BITRATE;
use crate::media::{AAC_FRAME, CHANNELS, SAMPLE_RATE};

/// Bien plus que le plus gros paquet stéréo permis par la norme : 1536 octets.
const PACKET: usize = 8192;

pub(crate) struct Encoder {
    handle: fdk::HANDLE_AACENCODER,
    packet: Vec<u8>,
    pub config: Vec<u8>,
    /// Trames de silence que l'encodeur ajoute au début.
    pub delay: i64,
}

impl Encoder {
    pub fn new() -> Result<Self> {
        let mut encoder = Self {
            handle: ptr::null_mut(),
            packet: vec![0; PACKET],
            config: Vec::new(),
            delay: 0,
        };
        // SAFETY: l'ouverture remplit `handle`, que `Drop` referme ; `info` est une structure de
        // nombres et d'octets, valide à zéro.
        unsafe {
            let opened = fdk::aacEncOpen(&raw mut encoder.handle, 0, CHANNELS as u32);
            ensure!(opened == 0, "ouverture de l'encodeur AAC ({opened:#x})");
            for (name, value) in [
                // AAC-LC, par paquets nus, au meilleur de la qualité.
                (fdk::AACENC_PARAM_AACENC_AOT, 2),
                (fdk::AACENC_PARAM_AACENC_BITRATE, BITRATE),
                (fdk::AACENC_PARAM_AACENC_SAMPLERATE, SAMPLE_RATE),
                (fdk::AACENC_PARAM_AACENC_CHANNELMODE, CHANNELS as u32),
                (fdk::AACENC_PARAM_AACENC_TRANSMUX, 0),
                (fdk::AACENC_PARAM_AACENC_AFTERBURNER, 1),
            ] {
                let set = fdk::aacEncoder_SetParam(encoder.handle, name, value);
                ensure!(set == 0, "réglage de l'encodeur AAC ({set:#x})");
            }
            let ready = fdk::aacEncEncode(
                encoder.handle,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
            );
            ensure!(ready == 0, "démarrage de l'encodeur AAC ({ready:#x})");
            let mut info: fdk::AACENC_InfoStruct = std::mem::zeroed();
            let known = fdk::aacEncInfo(encoder.handle, &raw mut info);
            ensure!(known == 0, "description du son AAC ({known:#x})");
            let config = info.confBuf.get(..info.confSize as usize);
            encoder.config = config.context("configuration AAC absente")?.to_vec();
            encoder.delay = i64::from(info.nDelay);
        }
        Ok(encoder)
    }

    /// `sink` reçoit un paquet AAC à la fois.
    pub fn push(&mut self, mut pcm: &[i16], sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        while !pcm.is_empty() {
            let (used, _) = self.step(Some(pcm), sink)?;
            pcm = &pcm[used..];
        }
        Ok(())
    }

    pub fn finish(&mut self, sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        while !self.step(None, sink)?.1 {}
        Ok(())
    }

    /// Un pas de l'encodeur : échantillons pris, et vrai quand tout est rendu. Sans échantillons,
    /// il vide ce qu'il gardait.
    fn step(&mut self, pcm: Option<&[i16]>, sink: &mut dyn FnMut(&[u8])) -> Result<(usize, bool)> {
        let samples = pcm.unwrap_or_default();
        let count = i32::try_from(samples.len()).context("bloc de son trop long")?;
        let mut input = samples.as_ptr().cast_mut().cast();
        let mut output = self.packet.as_mut_ptr().cast();
        let (mut input_kind, mut input_size, mut input_unit) = (
            fdk::AACENC_BufferIdentifier_IN_AUDIO_DATA as i32,
            count * 2,
            2,
        );
        let (mut output_kind, mut output_size, mut output_unit) = (
            fdk::AACENC_BufferIdentifier_OUT_BITSTREAM_DATA as i32,
            PACKET as i32,
            1,
        );
        let source = fdk::AACENC_BufDesc {
            numBufs: 1,
            bufs: &raw mut input,
            bufferIdentifiers: &raw mut input_kind,
            bufSizes: &raw mut input_size,
            bufElSizes: &raw mut input_unit,
        };
        let target = fdk::AACENC_BufDesc {
            numBufs: 1,
            bufs: &raw mut output,
            bufferIdentifiers: &raw mut output_kind,
            bufSizes: &raw mut output_size,
            bufElSizes: &raw mut output_unit,
        };
        let order = fdk::AACENC_InArgs {
            // -1 : plus rien ne viendra.
            numInSamples: if pcm.is_some() { count } else { -1 },
            numAncBytes: 0,
        };
        // SAFETY: les descriptions pointent sur des variables et des tampons vivants pendant
        // l'appel, avec leur vraie taille ; l'encodeur ne fait que lire `samples`.
        let (code, done) = unsafe {
            let mut done: fdk::AACENC_OutArgs = std::mem::zeroed();
            let code = fdk::aacEncEncode(
                self.handle,
                &raw const source,
                &raw const target,
                &raw const order,
                &raw mut done,
            );
            (code, done)
        };
        if code == fdk::AACENC_ERROR_AACENC_ENCODE_EOF && pcm.is_none() {
            return Ok((0, true));
        }
        ensure!(code == 0, "encodage du son ({code:#x})");
        let (used, length) = (done.numInSamples.max(0), done.numOutBytes.max(0));
        ensure!(
            pcm.is_none() || used > 0 || length > 0,
            "encodeur AAC arrêté"
        );
        if length > 0 {
            sink(&self.packet[..length as usize]);
        }
        Ok((used as usize, false))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: referme ce que `new` a ouvert ; une poignée nulle est acceptée.
        unsafe { fdk::aacEncClose(&raw mut self.handle) };
    }
}

// SAFETY: l'encodeur n'est lié à aucun fil, et `&mut self` en réserve l'usage à un seul à la fois.
unsafe impl Send for Encoder {}

pub(crate) struct Decoder {
    handle: fdk::HANDLE_AACDECODER,
    /// Le prochain paquet ne suit pas le précédent.
    jumped: bool,
    pcm: Vec<i16>,
}

impl Decoder {
    pub fn new(config: &[u8]) -> Result<Self> {
        // SAFETY: rend une poignée, que `Drop` referme.
        let handle = unsafe { fdk::aacDecoder_Open(fdk::TRANSPORT_TYPE_TT_MP4_RAW, 1) };
        ensure!(!handle.is_null(), "ouverture du décodeur AAC");
        let decoder = Self {
            handle,
            jumped: false,
            // De quoi recevoir un paquet du plus grand format permis.
            pcm: vec![0; 8 * 2 * AAC_FRAME],
        };
        let mut start = config.as_ptr().cast_mut();
        let length = u32::try_from(config.len()).context("configuration AAC trop longue")?;
        // SAFETY: `config` est seulement lu, sur la longueur donnée.
        let known = unsafe { fdk::aacDecoder_ConfigRaw(handle, &raw mut start, &raw const length) };
        ensure!(known == 0, "configuration AAC illisible ({known:#x})");
        // Le limiteur et le masquage d'erreurs retarderaient le son.
        decoder.set(fdk::AACDEC_PARAM_AAC_PCM_LIMITER_ENABLE, 0)?;
        decoder.set(fdk::AACDEC_PARAM_AAC_CONCEAL_METHOD, 1)?;
        decoder.set(
            fdk::AACDEC_PARAM_AAC_PCM_MIN_OUTPUT_CHANNELS,
            CHANNELS as i32,
        )?;
        decoder.set(
            fdk::AACDEC_PARAM_AAC_PCM_MAX_OUTPUT_CHANNELS,
            CHANNELS as i32,
        )?;
        Ok(decoder)
    }

    fn set(&self, name: fdk::AACDEC_PARAM, value: i32) -> Result<()> {
        // SAFETY: la poignée est ouverte ; un réglage inconnu est refusé sans effet.
        let set = unsafe { fdk::aacDecoder_SetParam(self.handle, name, value) };
        ensure!(set == 0, "réglage du décodeur AAC ({set:#x})");
        Ok(())
    }

    /// Ajoute à `out` les échantillons décodés d'un paquet, voies entrelacées.
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<i16>) -> Result<()> {
        /// Oublie le son d'avant.
        const CLEAR_HISTORY: u32 = 8;
        let mut start = packet.as_ptr().cast_mut();
        let length = u32::try_from(packet.len()).context("paquet AAC trop long")?;
        let mut left = length;
        let flags = if self.jumped { CLEAR_HISTORY } else { 0 };
        self.jumped = false;
        // SAFETY: `packet` est seulement lu, et `pcm` rempli dans la limite de sa taille.
        let code = unsafe {
            let filled = fdk::aacDecoder_Fill(
                self.handle,
                &raw mut start,
                &raw const length,
                &raw mut left,
            );
            ensure!(filled == 0 && left == 0, "paquet AAC refusé ({filled:#x})");
            fdk::aacDecoder_DecodeFrame(
                self.handle,
                self.pcm.as_mut_ptr(),
                self.pcm.len() as i32,
                flags,
            )
        };
        // Un paquet abîmé laisse un trou, et la suite reste à sa place.
        let whole = AAC_FRAME * CHANNELS;
        if code == 0 {
            out.extend_from_slice(&self.pcm[..whole]);
        } else {
            out.resize(out.len() + whole, 0);
            self.reset()?;
        }
        Ok(())
    }

    /// Chaque paquet est rendu aussitôt : il ne reste rien.
    pub fn finish(&mut self, _out: &mut Vec<i16>) -> Result<()> {
        Ok(())
    }

    /// Oublie le passé avant un saut dans le fichier.
    pub fn reset(&mut self) -> Result<()> {
        self.jumped = true;
        self.set(fdk::AACDEC_PARAM_AAC_TPDEC_CLEAR_BUFFER, 1)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: referme ce que `new` a ouvert.
        unsafe { fdk::aacDecoder_Close(self.handle) };
    }
}

// SAFETY: le décodeur n'est lié à aucun fil, et `&mut self` en réserve l'usage à un seul à la fois.
unsafe impl Send for Decoder {}
