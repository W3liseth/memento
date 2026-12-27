//! Décodage H.264 sur la carte graphique, et mise à l'échelle des images pour l'affichage.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result, ensure};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BOOL, Interface};

use super::{AnnexB, Picture};
use crate::media::aac::sample_from;
use crate::media::gpu::{create_device, nv12_desc};
use crate::media::mp4::Track;

/// Image décodée, encore dans la mémoire de la carte graphique.
pub(super) struct Decoded {
    /// Instant d'affichage dans le film.
    pub time: i64,
    texture: ID3D11Texture2D,
    slice: u32,
    /// Le décodeur ne réutilise pas la texture tant que l'échantillon vit.
    _sample: IMFSample,
}

pub(super) struct Decoder {
    device: ID3D11Device,
    transform: IMFTransform,
    _manager: IMFDXGIDeviceManager,
    units: AnnexB,
    size: (u32, u32),
    scaler: Option<Scaler>,
}

impl Decoder {
    pub fn open(track: &Track, size: (u32, u32)) -> Result<Self> {
        let units = AnnexB::new(track)?;
        let device = create_device(0)?;
        let (transform, manager) = open_decoder(&device, track, size.0, size.1)?;
        Ok(Self {
            device,
            transform,
            _manager: manager,
            units,
            size,
            scaler: None,
        })
    }

    /// Oublie tout ce qui n'est pas encore rendu.
    pub fn flush(&mut self) -> Result<()> {
        // SAFETY: message sans argument.
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) }
            .context("décodeur vidéo")
    }

    /// Plus rien ne viendra : fait sortir les dernières images.
    pub fn drain(&mut self) -> Result<()> {
        // SAFETY: messages sans argument.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        Ok(())
    }

    pub fn push(&mut self, sample: &[u8], key: bool, time: i64) -> Result<()> {
        let input = sample_from(self.units.wrap(sample, key)?, time, 0)?;
        // SAFETY: la sortie vient d'être vidée, le décodeur accepte donc une entrée.
        unsafe { self.transform.ProcessInput(0, &input, 0) }.context("décodage de la vidéo")
    }

    pub fn pull(&mut self) -> Result<Option<Decoded>> {
        loop {
            // SAFETY: le décodeur fournit ses échantillons (vérifié à l'ouverture) ; les champs
            // ManuallyDrop sont repris avant toute sortie.
            unsafe {
                let mut output = MFT_OUTPUT_DATA_BUFFER::default();
                let mut status = 0;
                let result =
                    self.transform
                        .ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
                let sample = ManuallyDrop::take(&mut output.pSample);
                drop(ManuallyDrop::take(&mut output.pEvents));
                match result {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        choose_nv12(&self.transform)?;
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

    /// Copie une image en mémoire centrale, à la taille voulue.
    pub fn picture(&mut self, decoded: &Decoded, size: (u32, u32)) -> Result<Picture> {
        if self.scaler.as_ref().is_none_or(|s| s.size != size) {
            self.scaler = Some(Scaler::new(&self.device, self.size, size)?);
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
