//! Encodeur et décodeur AAC de Windows.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result, ensure};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::GUID;

use super::BITRATE;
use crate::media::{AAC_FRAME, CHANNELS, SAMPLE_RATE};
use crate::system::TICKS_PER_SECOND;

const BYTES_PER_SECOND: u32 = BITRATE / 8;
const PCM_FRAME_BYTES: usize = CHANNELS * 2;
/// Octets propres à HEAACWAVEINFO qui précèdent la configuration AAC.
const WAVE_INFO_TAIL: usize = 12;

struct Codec {
    transform: IMFTransform,
    output_size: u32,
    /// Trames déjà fournies, pour horodater la suite.
    position: i64,
}

impl Codec {
    fn new(class: &GUID, input: &IMFMediaType, output: &IMFMediaType) -> Result<Self> {
        // SAFETY: séquence de démarrage documentée d'une MFT synchrone.
        unsafe {
            let transform: IMFTransform = CoCreateInstance(class, None, CLSCTX_INPROC_SERVER)
                .context("codec AAC de Windows absent")?;
            transform.SetInputType(0, input, 0).context("entrée AAC")?;
            transform
                .SetOutputType(0, output, 0)
                .context("sortie AAC")?;
            let info = transform.GetOutputStreamInfo(0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                transform,
                output_size: info.cbSize.max(16_384),
                position: 0,
            })
        }
    }

    fn push(&mut self, data: &[u8], frames: usize, sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        let ticks = |frames: i64| frames * TICKS_PER_SECOND / i64::from(SAMPLE_RATE);
        let sample = sample_from(data, ticks(self.position), ticks(frames as i64))?;
        self.position += frames as i64;
        // SAFETY: l'entrée est vide : on vide toujours la sortie après chaque envoi.
        unsafe { self.transform.ProcessInput(0, &sample, 0) }.context("codec AAC")?;
        self.pull(sink)
    }

    fn finish(&mut self, sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        // SAFETY: messages sans argument.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        self.pull(sink)
    }

    fn pull(&mut self, sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        loop {
            // SAFETY: les champs ManuallyDrop sont repris avant toute sortie ; les octets lus
            // restent dans le tampon verrouillé.
            unsafe {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                let mut output = MFT_OUTPUT_DATA_BUFFER {
                    pSample: ManuallyDrop::new(Some(sample)),
                    ..Default::default()
                };
                let mut status = 0;
                let result =
                    self.transform
                        .ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
                let sample = ManuallyDrop::take(&mut output.pSample);
                drop(ManuallyDrop::take(&mut output.pEvents));
                match result {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        let renewed = self.transform.GetOutputAvailableType(0, 0)?;
                        self.transform.SetOutputType(0, &renewed, 0)?;
                        continue;
                    }
                    Err(e) => return Err(e).context("codec AAC"),
                }
                let buffer = sample
                    .context("sortie AAC vide")?
                    .ConvertToContiguousBuffer()?;
                let mut data = std::ptr::null_mut();
                let mut length = 0;
                buffer.Lock(&mut data, None, Some(&mut length))?;
                if length > 0 {
                    sink(std::slice::from_raw_parts(data, length as usize));
                }
                buffer.Unlock()?;
            }
        }
    }
}

pub(crate) struct Encoder {
    codec: Codec,
    pub config: Vec<u8>,
}

impl Encoder {
    pub fn new() -> Result<Self> {
        let output = audio_type(&MFAudioFormat_AAC)?;
        // SAFETY: attributs posés et relus sur des types locaux.
        unsafe {
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, BYTES_PER_SECOND)?;
            let codec = Codec::new(&AACMFTEncoder, &pcm_type()?, &output)?;
            let actual = codec.transform.GetOutputCurrentType(0)?;
            let mut blob = vec![0; actual.GetBlobSize(&MF_MT_USER_DATA)? as usize];
            actual.GetBlob(&MF_MT_USER_DATA, &mut blob, None)?;
            ensure!(blob.len() > WAVE_INFO_TAIL, "configuration AAC absente");
            Ok(Self {
                codec,
                config: blob.split_off(WAVE_INFO_TAIL),
            })
        }
    }

    /// `sink` reçoit un paquet AAC à la fois.
    pub fn push(&mut self, pcm: &[i16], sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        self.codec.push(&bytes, pcm.len() / CHANNELS, sink)
    }

    pub fn finish(&mut self, sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        self.codec.finish(sink)
    }
}

pub(crate) struct Decoder(Codec);

impl Decoder {
    pub fn new(config: &[u8]) -> Result<Self> {
        let input = audio_type(&MFAudioFormat_AAC)?;
        let mut blob = vec![0; WAVE_INFO_TAIL];
        blob.extend_from_slice(config);
        // SAFETY: attributs posés sur un type local.
        unsafe { input.SetBlob(&MF_MT_USER_DATA, &blob)? };
        Ok(Self(Codec::new(&CMSAACDecMFT, &input, &pcm_type()?)?))
    }

    /// Ajoute à `out` les échantillons décodés d'un paquet, voies entrelacées.
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<i16>) -> Result<()> {
        self.0
            .push(packet, AAC_FRAME, &mut |bytes| append(bytes, out))
    }

    pub fn finish(&mut self, out: &mut Vec<i16>) -> Result<()> {
        self.0.finish(&mut |bytes| append(bytes, out))
    }

    /// Oublie le passé avant un saut dans le fichier.
    pub fn reset(&mut self) -> Result<()> {
        self.0.position = 0;
        // SAFETY: message sans argument.
        unsafe {
            self.0
                .transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)
        }
        .context("codec AAC")
    }
}

fn append(bytes: &[u8], out: &mut Vec<i16>) {
    out.extend(
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b)),
    );
}

fn pcm_type() -> Result<IMFMediaType> {
    let kind = audio_type(&MFAudioFormat_PCM)?;
    // SAFETY: attributs posés sur un type local.
    unsafe {
        kind.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, PCM_FRAME_BYTES as u32)?;
        kind.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            SAMPLE_RATE * PCM_FRAME_BYTES as u32,
        )?;
    }
    Ok(kind)
}

fn audio_type(subtype: &GUID) -> Result<IMFMediaType> {
    // SAFETY: création et remplissage d'un type de média local.
    unsafe {
        let kind = MFCreateMediaType()?;
        kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        kind.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        kind.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        kind.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE)?;
        kind.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS as u32)?;
        Ok(kind)
    }
}

pub(crate) fn sample_from(data: &[u8], time: i64, duration: i64) -> Result<IMFSample> {
    let length = u32::try_from(data.len()).context("échantillon trop volumineux")?;
    // SAFETY: on copie `length` octets dans un tampon alloué à cette taille.
    unsafe {
        let buffer = MFCreateMemoryBuffer(length)?;
        let mut target = std::ptr::null_mut();
        buffer.Lock(&mut target, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(length)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(duration)?;
        Ok(sample)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::MediaSession;

    /// Un clic à l'instant 48 000 doit ressortir à ce même instant : aucun retard à compenser.
    #[test]
    fn a_click_keeps_its_place_through_the_codec() {
        let _codecs = MediaSession::start().expect("codecs");
        const CLICK: usize = 48_000;
        let mut pcm = vec![0i16; 2 * CLICK * 2];
        for frame in CLICK..CLICK + 8 {
            pcm[frame * 2] = 25_000;
            pcm[frame * 2 + 1] = 25_000;
        }
        let mut encoder = Encoder::new().expect("encodeur");
        let mut packets: Vec<Vec<u8>> = Vec::new();
        for part in pcm.chunks(4800 * 2) {
            encoder
                .push(part, &mut |p| packets.push(p.to_vec()))
                .expect("encodage");
        }
        encoder
            .finish(&mut |p| packets.push(p.to_vec()))
            .expect("fin");

        let mut decoder = Decoder::new(&encoder.config).expect("décodeur");
        let mut heard = Vec::new();
        for packet in &packets {
            decoder.decode(packet, &mut heard).expect("décodage");
        }
        decoder.finish(&mut heard).expect("fin");
        println!("{} paquets, {} trames", packets.len(), heard.len() / 2);
        let loudest = heard
            .iter()
            .step_by(2)
            .enumerate()
            .max_by_key(|(_, s)| s.unsigned_abs())
            .map(|(i, _)| i as i64)
            .expect("son");
        let offset = loudest - CLICK as i64;
        assert!((0..8).contains(&offset), "décalage de {offset} trames");
        assert_eq!(heard.len() / 2, packets.len() * AAC_FRAME);
    }
}
