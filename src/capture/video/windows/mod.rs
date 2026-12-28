//! Capture d'écran de Windows (Windows Graphics Capture), convertie en NV12 par la carte
//! graphique.

mod encoder;

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{BOOL, Interface, factory};

use self::encoder::Encoder;
use super::{Area, Encoded, Sink, letterbox};
use crate::capture::sources::{self, Target};
use crate::capture::store::VideoFormat;
use crate::config::CaptureConfig;
use crate::media::gpu::{create_device, nv12_desc};
use crate::system::TICKS_PER_SECOND;

/// Textures NV12 en rotation, et images que l'encodeur peut garder sans qu'on en réécrive une.
const SURFACES: usize = 12;
const MAX_IN_FLIGHT: u32 = 9;

/// Carte graphique partagée par la capture et l'encodage.
pub(super) struct Studio(ID3D11Device);

impl Studio {
    pub fn open() -> Result<Self> {
        // SAFETY: pseudo-handle du thread courant.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
        // Sans priorité, un jeu qui sature la carte graphique affame la capture.
        Ok(Self(create_device(7)?))
    }
}

/// Conversion et encodage sur la carte graphique.
pub(super) struct Recorder {
    encoder: Encoder,
    converter: Converter,
}

impl Recorder {
    pub fn open(studio: &Studio, format: &VideoFormat) -> Result<Self> {
        Ok(Self {
            encoder: Encoder::new(&studio.0, format.clone())?,
            converter: Converter::new(&studio.0, format.width, format.height)?,
        })
    }

    pub fn name(&self) -> &str {
        &self.encoder.name
    }

    pub fn pump(&mut self, sink: &mut Sink<'_>) -> Result<()> {
        self.encoder.pump(sink)
    }

    pub fn is_ready(&self) -> bool {
        self.encoder.is_ready(MAX_IN_FLIGHT)
    }

    pub fn load(&mut self, frame: Frame) -> Result<()> {
        self.converter.convert(&frame)
    }

    /// Encode l'image chargée en dernier.
    pub fn submit(&mut self, time: i64, duration: i64, sink: &mut Sink<'_>) -> Result<()> {
        self.encoder
            .submit(self.converter.current(), time, duration, sink)
    }
}

impl Area {
    /// Contenu d'une fenêtre sans sa barre de titre ni ses bords ; sinon toute l'image.
    fn of(target: Target, content: SizeInt32) -> Self {
        let whole = Self {
            left: 0,
            top: 0,
            width: content.Width.unsigned_abs(),
            height: content.Height.unsigned_abs(),
        };
        let Target::Window(handle) = target else {
            return whole;
        };
        sources::client_area(handle)
            .and_then(|client| Self::inside(client, content))
            .unwrap_or(whole)
    }

    fn inside(client: RECT, content: SizeInt32) -> Option<Self> {
        let left = client.left.max(0);
        let top = client.top.max(0);
        let width = client.right.min(content.Width) - left;
        let height = client.bottom.min(content.Height) - top;
        (width > 0 && height > 0).then(|| Self {
            left: left.unsigned_abs(),
            top: top.unsigned_abs(),
            width: width.unsigned_abs(),
            height: height.unsigned_abs(),
        })
    }
}

pub(super) struct Grabber {
    target: Target,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    closed: Arc<AtomicBool>,
    _item: GraphicsCaptureItem,
}

pub(super) struct Frame {
    texture: ID3D11Texture2D,
    /// Partie utile de la texture.
    area: Area,
    /// Rendue au pool à la destruction, une fois la conversion soumise.
    _owner: Direct3D11CaptureFrame,
}

impl Grabber {
    pub fn open(
        studio: &Studio,
        target: Target,
        config: &CaptureConfig,
        _stopping: &dyn Fn() -> bool,
    ) -> Result<Option<Self>> {
        Self::film(&studio.0, target, config).map(Some)
    }

    /// Windows filme à la taille de la source : la carte graphique fera le reste.
    pub fn aim(&mut self, _size: (u32, u32)) -> Result<()> {
        Ok(())
    }

    fn film(device: &ID3D11Device, target: Target, config: &CaptureConfig) -> Result<Self> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("capture d'écran non prise en charge par ce Windows")?;
        // SAFETY: un handle périmé rend une erreur.
        let item: GraphicsCaptureItem = unsafe {
            match target {
                Target::Monitor(handle) => interop.CreateForMonitor(HMONITOR(handle as *mut _)),
                Target::Window(handle) => interop.CreateForWindow(HWND(handle as *mut _)),
            }
        }
        .context("cette source ne peut pas être capturée")?;
        let pool_size = at_least_one(item.Size()?);
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device(device)?,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            3,
            pool_size,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        session.SetIsCursorCaptureEnabled(config.show_cursor)?;
        // Absents des anciennes versions de Windows : cadre jaune, et limite à 60 i/s.
        let _ = session.SetIsBorderRequired(false);
        // Sans limite, Windows copie toutes les images du jeu, même celles qui ne servent pas.
        // Il attend l'image suivante une fois le délai passé : à 60 i/s, un écran de 144 Hz en
        // donnerait 48 avec un délai d'une image entière.
        let _ = session.SetMinUpdateInterval(TimeSpan {
            Duration: TICKS_PER_SECOND / i64::from(config.fps) * 6 / 10,
        });
        let closed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&closed);
        item.Closed(&TypedEventHandler::new(move |_, _| {
            flag.store(true, Ordering::Relaxed);
            Ok(())
        }))?;
        session.StartCapture()?;
        Ok(Self {
            target,
            pool,
            session,
            pool_size,
            closed,
            _item: item,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        let area = Area::of(self.target, self.pool_size);
        (area.width, area.height)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Image la plus récente, ou `None` si rien n'a changé à l'écran.
    pub fn latest(&mut self, studio: &Studio) -> Result<Option<Frame>> {
        let device = &studio.0;
        let mut newest = None;
        while let Ok(frame) = self.pool.TryGetNextFrame() {
            newest = Some(frame);
        }
        let Some(frame) = newest else { return Ok(None) };
        if let Target::Window(handle) = self.target
            && sources::window_minimized(handle)
        {
            return Ok(None);
        }
        let content = at_least_one(frame.ContentSize()?);
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        // SAFETY: la surface d'une image de capture D3D11 est toujours une ID3D11Texture2D.
        let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let picture = Frame {
            texture,
            area: Area::of(
                self.target,
                SizeInt32 {
                    Width: content.Width.min(self.pool_size.Width),
                    Height: content.Height.min(self.pool_size.Height),
                },
            ),
            _owner: frame,
        };
        if content != self.pool_size {
            self.pool_size = content;
            self.pool.Recreate(
                &winrt_device(device)?,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                3,
                content,
            )?;
        }
        Ok(Some(picture))
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        let _ = self._owner.Close();
    }
}

fn at_least_one(size: SizeInt32) -> SizeInt32 {
    SizeInt32 {
        Width: size.Width.max(1),
        Height: size.Height.max(1),
    }
}

fn winrt_device(device: &ID3D11Device) -> Result<IDirect3DDevice> {
    let dxgi: IDXGIDevice = device.cast()?;
    // SAFETY: périphérique DXGI valide.
    Ok(unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?.cast()?)
}

struct Surface {
    texture: ID3D11Texture2D,
    /// Dépend du processeur vidéo, donc recréée quand la taille de la source change.
    view: Option<ID3D11VideoProcessorOutputView>,
}

struct Processor {
    source: Area,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

/// Met à l'échelle et convertit BGRA vers NV12 sur la carte graphique, avec bandes noires si
/// les proportions diffèrent.
struct Converter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    width: u32,
    height: u32,
    surfaces: Vec<Surface>,
    current: usize,
    processor: Option<Processor>,
}

impl Converter {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
        let desc = nv12_desc(width, height);
        let mut surfaces = Vec::with_capacity(SURFACES);
        for _ in 0..SURFACES {
            let mut texture = None;
            // SAFETY: description valide, pointeur de sortie local.
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
                .context("textures d'encodage")?;
            surfaces.push(Surface {
                texture: texture.context("texture d'encodage non créée")?,
                view: None,
            });
        }
        Ok(Self {
            device: device
                .cast()
                .context("la carte graphique ne gère pas la vidéo")?,
            // SAFETY: périphérique valide.
            context: unsafe { device.GetImmediateContext()? }.cast()?,
            width,
            height,
            surfaces,
            current: 0,
            processor: None,
        })
    }

    fn current(&self) -> &ID3D11Texture2D {
        &self.surfaces[self.current].texture
    }

    fn prepare(&mut self, source: Area) -> Result<()> {
        if self.processor.as_ref().is_some_and(|p| p.source == source) {
            return Ok(());
        }
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: source.left + source.width,
            InputHeight: source.top + source.height,
            OutputFrameRate: rate,
            OutputWidth: self.width,
            OutputHeight: self.height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: descriptions valides, interfaces vivantes.
        unsafe {
            let enumerator = self.device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = self.device.CreateVideoProcessor(&enumerator, 0)?;
            // Champs de bits de D3D11_VIDEO_PROCESSOR_COLOR_SPACE : entrée RGB 0-255,
            // sortie BT.709 en plage 16-235.
            self.context.VideoProcessorSetStreamColorSpace(
                &processor,
                0,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0x20 },
            );
            self.context.VideoProcessorSetOutputColorSpace(
                &processor,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0x14 },
            );
            self.context
                .VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            self.context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            let from = RECT::from(source);
            self.context
                .VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&from));
            let size = (source.width, source.height);
            let to = RECT::from(letterbox(size, (self.width, self.height)));
            self.context
                .VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&to));
            for surface in &mut self.surfaces {
                surface.view = None;
            }
            self.processor = Some(Processor {
                source,
                enumerator,
                processor,
            });
        }
        Ok(())
    }

    fn convert(&mut self, frame: &Frame) -> Result<()> {
        self.prepare(frame.area)?;
        let Some(Processor {
            enumerator,
            processor,
            ..
        }) = &self.processor
        else {
            bail!("processeur vidéo absent");
        };
        let next = (self.current + 1) % self.surfaces.len();
        let surface = &mut self.surfaces[next];
        // SAFETY: les vues référencent des textures vivantes ; le champ ManuallyDrop du flux
        // est repris juste après l'appel.
        unsafe {
            if surface.view.is_none() {
                let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                self.device.CreateVideoProcessorOutputView(
                    &surface.texture,
                    enumerator,
                    &desc,
                    Some(&mut surface.view),
                )?;
            }
            let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut input = None;
            self.device.CreateVideoProcessorInputView(
                &frame.texture,
                enumerator,
                &desc,
                Some(&mut input),
            )?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: BOOL(1),
                pInputSurface: ManuallyDrop::new(input),
                ..Default::default()
            };
            let result = self.context.VideoProcessorBlt(
                processor,
                surface.view.as_ref(),
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result.context("conversion d'une image")?;
        }
        self.current = next;
        Ok(())
    }
}

impl From<Area> for RECT {
    fn from(area: Area) -> Self {
        Self {
            left: area.left as i32,
            top: area.top as i32,
            right: (area.left + area.width) as i32,
            bottom: (area.top + area.height) as i32,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    use super::*;
    use crate::system::MediaSession;

    /// Lit le coin haut droit de l'écran tel que la capture le voit, en mémoire seulement.
    fn corner(studio: &Studio, grabber: &mut Grabber, width: u32, height: u32) -> Vec<u8> {
        let device = &studio.0;
        let mut frame = None;
        let started = Instant::now();
        // Une seconde d'images : la dernière date d'après l'apparition de l'annonce.
        while started.elapsed() < Duration::from_secs(1) {
            frame = grabber.latest(studio).expect("capture").or(frame);
            std::thread::sleep(Duration::from_millis(10));
        }
        let frame = frame.expect("une image récente");
        let desc = D3D11_TEXTURE2D_DESC {
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..nv12_desc(width, height)
        };
        // SAFETY: la zone copiée tient dans les deux textures, et les lignes lues dans la zone.
        unsafe {
            let mut staging = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .expect("texture");
            let staging = staging.expect("texture");
            let context = device.GetImmediateContext().expect("contexte");
            let left = frame.area.left + frame.area.width - width;
            let area = D3D11_BOX {
                left,
                top: 0,
                front: 0,
                right: left + width,
                bottom: height,
                back: 1,
            };
            context.CopySubresourceRegion(&staging, 0, 0, 0, 0, &frame.texture, 0, Some(&area));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("lecture");
            let mut pixels = Vec::with_capacity((width * height * 4) as usize);
            for row in 0..height {
                let line = mapped
                    .pData
                    .cast::<u8>()
                    .add((row * mapped.RowPitch) as usize);
                pixels.extend_from_slice(std::slice::from_raw_parts(line, width as usize * 4));
            }
            pixels
        }
    }

    #[test]
    #[ignore = "demande un écran secondaire couvert par une fenêtre unie (MEMENTO_TEST_SCREEN)"]
    fn overlay_never_reaches_a_screen_capture() {
        use crate::overlay::{Kind, Notice, preview};
        let _com = MediaSession::start().expect("codecs");
        let name = std::env::var("MEMENTO_TEST_SCREEN").expect("nom de l'écran");
        let monitor = sources::list_monitors()
            .into_iter()
            .find(|m| m.device == name)
            .expect("écran");
        let studio = Studio::open().expect("carte graphique");
        let target = Target::Monitor(monitor.handle);
        let config = CaptureConfig {
            show_cursor: false,
            ..CaptureConfig::default()
        };
        let mut grabber = Grabber::film(&studio.0, target, &config).expect("capture");
        let notice = || Notice {
            kind: Kind::Done,
            title: "Clip enregistré".into(),
            detail: "Hunt Showdown 1896 · 5:00".into(),
            over_memento: false,
        };
        let mut look = || corner(&studio, &mut grabber, 480, 120);
        let bare = look();
        preview(notice(), monitor.handle, true);
        let hidden = look();
        preview(notice(), monitor.handle, false);
        let visible = look();
        if let Ok(path) = std::env::var("MEMENTO_TEST_OUT") {
            std::fs::write(path, &visible).expect("aperçu");
        }
        assert_eq!(bare, hidden, "l'annonce est visible dans la capture");
        assert_ne!(
            bare, visible,
            "l'annonce ne s'affiche pas : le test ne prouve rien"
        );
    }

    #[test]
    fn window_area_excludes_the_title_bar_and_stays_in_the_picture() {
        let content = SizeInt32 {
            Width: 1282,
            Height: 752,
        };
        let client = |left, top, right, bottom| RECT {
            left,
            top,
            right,
            bottom,
        };
        let area = Area::inside(client(1, 31, 1281, 751), content).expect("zone visible");
        assert_eq!(
            (area.left, area.top, area.width, area.height),
            (1, 31, 1280, 720)
        );
        let area = Area::inside(client(-8, 0, 2000, 900), content).expect("zone visible");
        assert_eq!(
            (area.left, area.top, area.width, area.height),
            (0, 0, 1282, 752)
        );
        assert_eq!(Area::inside(client(1, 800, 1281, 900), content), None);
    }
}
