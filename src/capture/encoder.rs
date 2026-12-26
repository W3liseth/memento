//! Encodeur H.264 de Media Foundation : NVENC, AMF ou Quick Sync, sinon logiciel.

use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, PWSTR};

use super::nal::contains_idr;
use super::store::VideoFormat;
use crate::system;

const DRAIN_GRACE: Duration = Duration::from_millis(50);
/// Au-delà, le pilote est bloqué : mieux vaut fermer que figer l'application.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct Encoded<'a> {
    pub data: &'a [u8],
    pub time: i64,
    pub duration: i64,
    pub key: bool,
}

enum Mode {
    /// Transformation asynchrone alimentée par des textures.
    Hardware { events: IMFMediaEventGenerator },
    /// Repli : les images repassent par la mémoire centrale.
    Software { staging: ID3D11Texture2D },
}

pub(super) struct Encoder {
    transform: IMFTransform,
    context: ID3D11DeviceContext,
    mode: Mode,
    format: VideoFormat,
    provides_samples: bool,
    output_size: u32,
    /// Images que l'encodeur est prêt à recevoir.
    wanted: u32,
    in_flight: u32,
    pub name: String,
}

impl Encoder {
    pub fn new(device: &ID3D11Device, format: VideoFormat) -> Result<Self> {
        let mut last_error = None;
        for hardware in [true, false] {
            for (activate, name) in enumerate(hardware)? {
                match Self::open(device, &format, &activate, &name, hardware) {
                    Ok(encoder) => return Ok(encoder),
                    Err(e) => last_error = Some(e.context(format!("encodeur {name}"))),
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("aucun encodeur H.264 sur cette machine")))
    }

    fn open(
        device: &ID3D11Device,
        format: &VideoFormat,
        activate: &IMFActivate,
        name: &str,
        hardware: bool,
    ) -> Result<Self> {
        // SAFETY: séquence de démarrage documentée d'une MFT ; tous les objets sont possédés.
        unsafe {
            let transform: IMFTransform = activate.ActivateObject()?;
            if hardware {
                transform
                    .GetAttributes()?
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                let mut token = 0;
                let mut manager = None;
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let manager: IMFDXGIDeviceManager =
                    manager.context("gestionnaire DXGI non créé")?;
                manager.ResetDevice(device, token)?;
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            }
            tune(&transform, format);
            transform
                .SetOutputType(0, &output_type(format)?, 0)
                .context("format de sortie refusé")?;
            transform
                .SetInputType(0, &input_type(format)?, 0)
                .context("format d'entrée refusé")?;
            let info = transform.GetOutputStreamInfo(0)?;
            let provided = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let mode = if hardware {
                Mode::Hardware {
                    events: transform.cast()?,
                }
            } else {
                Mode::Software {
                    staging: staging_texture(device, format)?,
                }
            };
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                context: device.GetImmediateContext()?,
                mode,
                format: format.clone(),
                provides_samples: info.dwFlags & provided != 0,
                output_size: info.cbSize.max(format.width * format.height * 3 / 2),
                wanted: 0,
                in_flight: 0,
                name: name.to_owned(),
                transform,
            })
        }
    }

    /// Relève les événements de l'encodeur et transmet les images terminées.
    pub fn pump(&mut self, sink: &mut dyn FnMut(Encoded<'_>) -> Result<()>) -> Result<()> {
        let Mode::Hardware { events } = &self.mode else {
            return Ok(());
        };
        let events = events.clone();
        loop {
            // SAFETY: lecture non bloquante de la file d'événements de la MFT.
            let kind = unsafe {
                match events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(event) => {
                        event.GetStatus()?.ok().context("erreur de l'encodeur")?;
                        event.GetType()? as i32
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                    Err(e) => return Err(e).context("événements de l'encodeur"),
                }
            };
            if kind == METransformNeedInput.0 {
                self.wanted += 1;
            } else if kind == METransformHaveOutput.0 {
                self.take_output(sink)?;
            }
        }
    }

    /// `limit` borne les images en vol, pour ne pas réutiliser une texture encore lue.
    pub fn is_ready(&self, limit: u32) -> bool {
        match self.mode {
            Mode::Hardware { .. } => self.wanted > 0 && self.in_flight < limit,
            Mode::Software { .. } => true,
        }
    }

    pub fn submit(
        &mut self,
        texture: &ID3D11Texture2D,
        time: i64,
        duration: i64,
        sink: &mut dyn FnMut(Encoded<'_>) -> Result<()>,
    ) -> Result<()> {
        // SAFETY: la texture reste vivante via le tampon, et n'est pas réécrite avant la sortie.
        unsafe {
            let buffer = match &self.mode {
                Mode::Hardware { .. } => {
                    let buffer =
                        MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
                    let length = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
                    buffer.SetCurrentLength(length)?;
                    buffer
                }
                Mode::Software { staging } => self.read_back(texture, staging)?,
            };
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration)?;
            self.transform
                .ProcessInput(0, &sample, 0)
                .context("envoi d'une image à l'encodeur")?;
        }
        self.in_flight += 1;
        self.wanted = self.wanted.saturating_sub(1);
        if matches!(self.mode, Mode::Software { .. }) {
            while self.take_output(sink)? {}
        }
        Ok(())
    }

    /// Rend `false` quand l'encodeur attend d'autres images.
    fn take_output(&mut self, sink: &mut dyn FnMut(Encoded<'_>) -> Result<()>) -> Result<bool> {
        // SAFETY: les champs ManuallyDrop sont repris dans tous les cas avant de sortir.
        unsafe {
            let mut output = MFT_OUTPUT_DATA_BUFFER::default();
            if !self.provides_samples {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                output.pSample = ManuallyDrop::new(Some(sample));
            }
            let mut status = 0;
            let result =
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
            let sample = ManuallyDrop::take(&mut output.pSample);
            drop(ManuallyDrop::take(&mut output.pEvents));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let renewed = self.transform.GetOutputAvailableType(0, 0)?;
                    self.transform.SetOutputType(0, &renewed, 0)?;
                    return Ok(true);
                }
                Err(e) => return Err(e).context("lecture de l'encodeur"),
            }
            self.in_flight = self.in_flight.saturating_sub(1);
            let sample = sample.context("l'encodeur n'a rendu aucune donnée")?;
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut data = std::ptr::null_mut();
            let mut length = 0;
            buffer.Lock(&mut data, None, Some(&mut length))?;
            let data = std::slice::from_raw_parts(data, length as usize);
            let outcome = sink(Encoded {
                data,
                time: sample.GetSampleTime()?,
                duration: sample.GetSampleDuration().unwrap_or(0),
                key: contains_idr(data),
            });
            buffer.Unlock()?;
            outcome?;
            Ok(true)
        }
    }

    /// Fait finir les images en cours et jette leur résultat.
    fn drain(&mut self) -> Result<()> {
        let Mode::Hardware { events } = &self.mode else {
            return Ok(());
        };
        let events = events.clone();
        // SAFETY: messages d'arrêt documentés, envoyés une seule fois à une MFT démarrée.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        while Instant::now() < deadline {
            // SAFETY: lecture non bloquante de la file d'événements de la MFT.
            match unsafe {
                events
                    .GetEvent(MF_EVENT_FLAG_NO_WAIT)
                    .and_then(|e| e.GetType())
            } {
                Ok(kind) if kind as i32 == METransformDrainComplete.0 => return Ok(()),
                Ok(kind) if kind as i32 == METransformHaveOutput.0 => {
                    self.take_output(&mut |_| Ok(()))?;
                }
                Ok(_) => {}
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e).context("arrêt de l'encodeur"),
            }
        }
        bail!("l'encodeur ne termine pas ses images")
    }

    /// Copie une texture NV12 vers un tampon Media Foundation en mémoire centrale.
    unsafe fn read_back(
        &self,
        texture: &ID3D11Texture2D,
        staging: &ID3D11Texture2D,
    ) -> Result<IMFMediaBuffer> {
        let (width, height) = (self.format.width as usize, self.format.height as usize);
        let total = width * height * 3 / 2;
        // SAFETY: les lignes lues restent dans la surface mappée (hauteur × 3/2, pas RowPitch) ;
        // les écritures restent dans le tampon alloué à `total` octets.
        unsafe {
            self.context.CopyResource(staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let buffer = MFCreateMemoryBuffer(total as u32)?;
            let mut target = std::ptr::null_mut();
            buffer.Lock(&mut target, None, None)?;
            for row in 0..height * 3 / 2 {
                std::ptr::copy_nonoverlapping(
                    mapped
                        .pData
                        .cast::<u8>()
                        .add(row * mapped.RowPitch as usize),
                    target.add(row * width),
                    width,
                );
            }
            buffer.Unlock()?;
            buffer.SetCurrentLength(total as u32)?;
            self.context.Unmap(staging, 0);
            Ok(buffer)
        }
    }
}

impl Drop for Encoder {
    /// Un encodeur matériel travaille sur ses propres threads : le libérer sans l'arrêter
    /// d'abord les laisse utiliser une mémoire déjà rendue.
    fn drop(&mut self) {
        let _ = self.drain();
        // Le thread qui annonce la fin est encore dans l'encodeur : le temps qu'il en sorte.
        std::thread::sleep(DRAIN_GRACE);
        // SAFETY: la transformation ne sert plus à rien d'autre après ces appels.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
        }
    }
}

fn enumerate(hardware: bool) -> Result<Vec<(IMFActivate, String)>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let flags = if hardware {
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER
    } else {
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER
    };
    let mut list = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: le tableau rendu contient `count` interfaces possédées, reprises une à une avant
    // de libérer le tableau lui-même.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )
        .context("recherche des encodeurs")?;
        let mut found = Vec::with_capacity(count as usize);
        for index in 0..count as usize {
            if let Some(activate) = list.add(index).read() {
                let name = friendly_name(&activate);
                found.push((activate, name));
            }
        }
        CoTaskMemFree(Some(list.cast_const().cast()));
        Ok(found)
    }
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut text = PWSTR::null();
    let mut length = 0;
    // SAFETY: la chaîne rendue est possédée et libérée par take_com_string.
    let result = unsafe {
        activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut text, &mut length)
    };
    match result {
        Ok(()) => system::take_com_string(text),
        Err(_) => "H.264".to_owned(),
    }
}

/// Réglages facultatifs : un encodeur qui en ignore un reste utilisable.
fn tune(transform: &IMFTransform, format: &VideoFormat) {
    let Ok(codec) = transform.cast::<ICodecAPI>() else {
        return;
    };
    let settings: [(GUID, VARIANT); 5] = [
        (
            CODECAPI_AVEncCommonRateControlMode,
            VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32),
        ),
        (
            CODECAPI_AVEncCommonMeanBitRate,
            VARIANT::from(format.bitrate),
        ),
        (
            CODECAPI_AVEncCommonMaxBitRate,
            VARIANT::from(format.bitrate.saturating_mul(2)),
        ),
        (CODECAPI_AVEncMPVGOPSize, VARIANT::from(format.fps * 2)),
        // Le tampon a tout son temps : la qualité passe avant la latence.
        (CODECAPI_AVLowLatencyMode, VARIANT::from(false)),
    ];
    for (key, value) in &settings {
        // SAFETY: les deux pointeurs sont valides le temps de l'appel.
        let _ = unsafe { codec.SetValue(key, value) };
    }
}

pub(super) fn pack(high: u32, low: u32) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

pub(super) fn output_type(format: &VideoFormat) -> Result<IMFMediaType> {
    // SAFETY: création et remplissage d'un type de média local.
    unsafe {
        let kind = base_type(format, &MFVideoFormat_H264)?;
        kind.SetUINT32(&MF_MT_AVG_BITRATE, format.bitrate)?;
        kind.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
        kind.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, format.fps * 2)?;
        Ok(kind)
    }
}

fn input_type(format: &VideoFormat) -> Result<IMFMediaType> {
    base_type(format, &MFVideoFormat_NV12)
}

fn base_type(format: &VideoFormat, subtype: &GUID) -> Result<IMFMediaType> {
    // SAFETY: création et remplissage d'un type de média local.
    unsafe {
        let kind = MFCreateMediaType()?;
        kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        kind.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        kind.SetUINT64(&MF_MT_FRAME_SIZE, pack(format.width, format.height))?;
        kind.SetUINT64(&MF_MT_FRAME_RATE, pack(format.fps, 1))?;
        kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        kind.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        kind.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        kind.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        kind.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(kind)
    }
}

fn staging_texture(device: &ID3D11Device, format: &VideoFormat) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..crate::media::gpu::nv12_desc(format.width, format.height)
    };
    let mut texture = None;
    // SAFETY: description valide, pointeur de sortie local.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture.context("texture de relecture non créée")
}

#[cfg(test)]
mod tests {
    use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_RENDER_TARGET, D3D11_USAGE_DEFAULT};
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

    use super::*;
    use crate::media::gpu::create_device;

    /// L'encodeur NVIDIA travaille sur ses propres threads : le détruire en pleine image faisait
    /// planter l'application, environ une fois sur dix.
    #[test]
    #[ignore = "a besoin d'un encodeur matériel"]
    fn an_encoder_can_be_dropped_while_it_works() {
        let _codecs = system::MediaSession::start().expect("codecs");
        let device = create_device(0).expect("carte graphique");
        let format = VideoFormat {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate: 20_000_000,
        };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: format.width,
            Height: format.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        // SAFETY: description complète, pas de données initiales.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.expect("texture");
        let texture = texture.expect("texture");
        for round in 0..150i64 {
            let mut encoder = Encoder::new(&device, format.clone()).expect("encodeur");
            let mut sent = 0;
            // Un nombre d'images variable, pour s'arrêter à des moments différents.
            while sent < 1 + round % 9 {
                encoder.pump(&mut |_| Ok(())).expect("sortie");
                if encoder.is_ready(9) {
                    let time = sent * 166_667;
                    encoder
                        .submit(&texture, time, 166_667, &mut |_| Ok(()))
                        .expect("image");
                    sent += 1;
                }
            }
        }
    }
}
