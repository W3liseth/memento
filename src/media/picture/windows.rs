//! Décodage H.264 sur la carte graphique, et mise à l'échelle des images pour l'affichage.

use std::mem::ManuallyDrop;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BOOL, Interface};

use super::{Picture, fit, headers, to_annex_b};
use crate::media::aac::sample_from;
use crate::media::gpu::{create_device, nv12_desc};
use crate::media::mp4::{Kind, Movie, SampleReader, Track};

/// Image décodée, encore dans la mémoire de la carte graphique.
struct Decoded {
    texture: ID3D11Texture2D,
    slice: u32,
    /// Instant d'affichage dans le film.
    time: i64,
    /// Le décodeur ne réutilise pas la texture tant que l'échantillon vit.
    _sample: IMFSample,
}

/// Lit les images d'un fichier dans l'ordre d'affichage, à partir de n'importe quel instant.
pub(crate) struct Film {
    device: ID3D11Device,
    decoder: IMFTransform,
    _manager: IMFDXGIDeviceManager,
    reader: SampleReader,
    track: Track,
    /// En-têtes H.264 en Annex B, à placer devant chaque image clé.
    headers: Vec<u8>,
    width: u32,
    height: u32,
    /// Prochain échantillon à donner au décodeur.
    next: usize,
    drained: bool,
    current: Option<Decoded>,
    scaler: Option<Scaler>,
    raw: Vec<u8>,
    annex_b: Vec<u8>,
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
        let headers = headers(track.config(b"avcC").context("en-tête H.264 absent")?)?;
        let device = create_device(0)?;
        let (decoder, manager) = open_decoder(&device, track, width, height)?;
        Ok(Self {
            device,
            decoder,
            _manager: manager,
            reader: SampleReader::open(path)?,
            track: track.clone(),
            headers,
            width,
            height,
            next: 0,
            drained: false,
            current: None,
            scaler: None,
            raw: Vec::new(),
            annex_b: Vec::new(),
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
            // SAFETY: message sans argument.
            unsafe { self.decoder.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) }
                .context("décodeur vidéo")?;
            self.next = key;
            self.drained = false;
            self.current = None;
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
            if let Some(decoded) = self.pull()? {
                self.current = Some(decoded);
                return Ok(true);
            }
            if self.next < self.track.samples.len() {
                self.push()?;
            } else if !self.drained {
                self.drained = true;
                // SAFETY: messages sans argument.
                unsafe {
                    self.decoder
                        .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
                    self.decoder.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
                }
            } else {
                return Ok(false);
            }
        }
    }

    pub fn time(&self) -> Option<i64> {
        self.current.as_ref().map(|c| c.time)
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn push(&mut self) -> Result<()> {
        let sample = self.track.samples[self.next];
        self.reader.read(&sample, &mut self.raw)?;
        self.annex_b.clear();
        if sample.key {
            self.annex_b.extend_from_slice(&self.headers);
        }
        to_annex_b(&self.raw, &mut self.annex_b)?;
        let time = self.time_of(self.next);
        let input = sample_from(&self.annex_b, time, 0)?;
        // SAFETY: la sortie vient d'être vidée, le décodeur accepte donc une entrée.
        unsafe { self.decoder.ProcessInput(0, &input, 0) }.context("décodage de la vidéo")?;
        self.next += 1;
        Ok(())
    }

    fn pull(&mut self) -> Result<Option<Decoded>> {
        loop {
            // SAFETY: le décodeur fournit ses échantillons (vérifié à l'ouverture) ; les champs
            // ManuallyDrop sont repris avant toute sortie.
            unsafe {
                let mut output = MFT_OUTPUT_DATA_BUFFER::default();
                let mut status = 0;
                let result =
                    self.decoder
                        .ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
                let sample = ManuallyDrop::take(&mut output.pSample);
                drop(ManuallyDrop::take(&mut output.pEvents));
                match result {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        choose_nv12(&self.decoder)?;
                        continue;
                    }
                    Err(e) => return Err(e).context("décodage de la vidéo"),
                }
                let sample = sample.context("le décodeur n'a rendu aucune image")?;
                let time = sample.GetSampleTime()?;
                let buffer: IMFDXGIBuffer = sample
                    .GetBufferByIndex(0)?
                    .cast()
                    .context("la carte graphique ne décode pas cette vidéo")?;
                let mut texture: Option<ID3D11Texture2D> = None;
                buffer.GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())?;
                return Ok(Some(Decoded {
                    texture: texture.context("image décodée sans texture")?,
                    slice: buffer.GetSubresourceIndex()?,
                    time,
                    _sample: sample,
                }));
            }
        }
    }

    /// Copie l'image courante en mémoire centrale, réduite pour tenir dans `bounds`.
    pub fn picture(&mut self, bounds: (u32, u32)) -> Result<Picture> {
        let decoded = self.current.as_ref().context("aucune image décodée")?;
        let size = fit((self.width, self.height), bounds);
        if self.scaler.as_ref().is_none_or(|s| s.size != size) {
            self.scaler = Some(Scaler::new(&self.device, (self.width, self.height), size)?);
        }
        let scaler = self.scaler.as_ref().context("mise à l'échelle absente")?;
        scaler.draw(&decoded.texture, decoded.slice)
    }
}

fn open_decoder(
    device: &ID3D11Device,
    track: &Track,
    width: u32,
    height: u32,
) -> Result<(IMFTransform, IMFDXGIDeviceManager)> {
    // SAFETY: séquence de démarrage documentée d'une MFT ; tous les objets sont possédés.
    unsafe {
        let decoder: IMFTransform =
            CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                .context("décodeur H.264 de Windows absent")?;
        let mut token = 0;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager: IMFDXGIDeviceManager = manager.context("gestionnaire DXGI non créé")?;
        manager.ResetDevice(device, token)?;
        decoder
            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
            .context("décodage par la carte graphique")?;
        // Sans images B, chaque image peut sortir dès qu'elle est décodée.
        if track.samples.iter().all(|s| s.shift == 0)
            && let Ok(codec) = decoder.cast::<ICodecAPI>()
        {
            let _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
        }
        let input = MFCreateMediaType()?;
        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        input.SetUINT64(
            &MF_MT_FRAME_SIZE,
            u64::from(width) << 32 | u64::from(height),
        )?;
        input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        decoder
            .SetInputType(0, &input, 0)
            .context("format vidéo refusé")?;
        choose_nv12(&decoder)?;
        let info = decoder.GetOutputStreamInfo(0)?;
        ensure!(
            info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0,
            "la carte graphique ne décode pas cette vidéo"
        );
        decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        Ok((decoder, manager))
    }
}

/// # Safety
/// `decoder` doit avoir reçu son type d'entrée.
unsafe fn choose_nv12(decoder: &IMFTransform) -> Result<()> {
    for index in 0.. {
        // SAFETY: l'énumération se termine par une erreur, qui sort de la boucle.
        unsafe {
            let kind = decoder
                .GetOutputAvailableType(0, index)
                .context("aucune sortie NV12")?;
            if kind.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                return decoder
                    .SetOutputType(0, &kind, 0)
                    .context("sortie du décodeur");
            }
        }
    }
    Ok(())
}

/// Réduit une image NV12 et la convertit en RGB, sur la carte graphique.
struct Scaler {
    device: ID3D11VideoDevice,
    context: ID3D11DeviceContext,
    video: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    target: ID3D11Texture2D,
    view: ID3D11VideoProcessorOutputView,
    staging: ID3D11Texture2D,
    size: (u32, u32),
}

impl Scaler {
    fn new(device: &ID3D11Device, source: (u32, u32), size: (u32, u32)) -> Result<Self> {
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: source.0,
            InputHeight: source.1,
            OutputFrameRate: rate,
            OutputWidth: size.0,
            OutputHeight: size.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let target = D3D11_TEXTURE2D_DESC {
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            ..nv12_desc(size.0, size.1)
        };
        let staging = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..target
        };
        let missing = "texture d'affichage non créée";
        // SAFETY: descriptions valides, pointeurs de sortie locaux.
        unsafe {
            let video_device: ID3D11VideoDevice = device.cast()?;
            let context = device.GetImmediateContext()?;
            let video: ID3D11VideoContext = context.cast()?;
            let enumerator = video_device.CreateVideoProcessorEnumerator(&content)?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;
            let (mut target_out, mut staging_out) = (None, None);
            device.CreateTexture2D(&target, None, Some(&mut target_out))?;
            device.CreateTexture2D(&staging, None, Some(&mut staging_out))?;
            let target = target_out.context(missing)?;
            let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut view = None;
            video_device.CreateVideoProcessorOutputView(
                &target,
                &enumerator,
                &desc,
                Some(&mut view),
            )?;
            // Champs de bits : entrée BT.709 en plage 16-235, sortie RGB 0-255.
            video.VideoProcessorSetStreamColorSpace(
                &processor,
                0,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0x14 },
            );
            video.VideoProcessorSetOutputColorSpace(
                &processor,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0x20 },
            );
            video.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            // Les surfaces du décodeur sont alignées sur 16 lignes : on écarte le surplus.
            let from = RECT {
                left: 0,
                top: 0,
                right: source.0 as i32,
                bottom: source.1 as i32,
            };
            video.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&from));
            Ok(Self {
                device: video_device,
                context,
                video,
                enumerator,
                processor,
                target,
                view: view.context(missing)?,
                staging: staging_out.context(missing)?,
                size,
            })
        }
    }

    fn draw(&self, texture: &ID3D11Texture2D, slice: u32) -> Result<Picture> {
        let mut desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        desc.Anonymous.Texture2D.ArraySlice = slice;
        let (width, height) = self.size;
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        // SAFETY: les textures vivent pendant l'appel ; les lignes lues restent dans la surface
        // mappée, et le champ ManuallyDrop du flux est repris juste après l'appel.
        unsafe {
            let mut input = None;
            self.device.CreateVideoProcessorInputView(
                texture,
                &self.enumerator,
                &desc,
                Some(&mut input),
            )?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: BOOL(1),
                pInputSurface: ManuallyDrop::new(input),
                ..Default::default()
            };
            let result = self.video.VideoProcessorBlt(
                &self.processor,
                &self.view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result.context("affichage d'une image")?;

            self.context.CopyResource(&self.staging, &self.target);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let line = width as usize * 4;
            for (row, out) in rgba.chunks_exact_mut(line).enumerate() {
                let source = std::slice::from_raw_parts(
                    mapped
                        .pData
                        .cast::<u8>()
                        .add(row * mapped.RowPitch as usize),
                    line,
                );
                for (out, bgra) in out
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(source.as_chunks::<4>().0)
                {
                    *out = [bgra[2], bgra[1], bgra[0], 255];
                }
            }
            self.context.Unmap(&self.staging, 0);
        }
        Ok(Picture {
            width,
            height,
            rgba,
        })
    }
}
