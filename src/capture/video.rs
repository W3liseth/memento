//! Capture d'écran (Windows Graphics Capture) convertie en NV12 puis encodée à cadence fixe.

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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

use super::encoder::{Encoded, Encoder};
use super::sources::{self, Resolved, Target};
use super::store::{Track, VideoFormat};
use super::{LiveInfo, Session, sleep_until};
use crate::config::Source;
use crate::media::gpu::{create_device, nv12_desc};
use crate::system::{MediaSession, TICKS_PER_SECOND, now_ticks};

/// Textures NV12 en rotation, et images que l'encodeur peut garder sans qu'on en réécrive une.
const SURFACES: usize = 12;
const MAX_IN_FLIGHT: u32 = 9;
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(8);
/// Un jeu fermé laisse le temps de clipper sa fin, ou de rouvrir sa fenêtre s'il change
/// d'affichage.
const FAREWELL: Duration = Duration::from_secs(10);

pub(super) fn run(session: &Session) -> Result<()> {
    let _codecs = MediaSession::start()?;
    // SAFETY: pseudo-handle du thread courant.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };

    let config = &session.config;
    // Sans priorité, un jeu qui sature la carte graphique affame la capture.
    let device = create_device(7)?;
    let follows_game = config.source == Source::Auto;
    let known = session.game.lock().clone();
    let mut resolved = match sources::resolve(&config.source, known.as_ref(), &session.roster) {
        Ok(resolved) => resolved,
        // Fermé pendant le démarrage : le superviseur attend le suivant.
        Err(_) if follows_game => {
            session.game_over.store(true, Ordering::Relaxed);
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let mut grabber = Grabber::open(&device, resolved.target, config.show_cursor)?;

    // Un jeu s'ouvre souvent dans une petite fenêtre avant de prendre tout l'écran.
    let screen = match resolved.target {
        Target::Window(handle) if follows_game => sources::screen_size(handle),
        _ => None,
    };
    let source_size = screen.unwrap_or_else(|| grabber.size());
    let (width, height) = config.resolution.output_size(source_size);
    let format = VideoFormat {
        width,
        height,
        fps: config.fps,
        bitrate: config.quality.bitrate(width, height, config.fps),
    };
    let mut encoder = Encoder::new(&device, format.clone())?;
    session.store.set_format(format);
    let mut converter = Converter::new(&device, width, height)?;

    let mut live = LiveInfo {
        source: resolved.label.clone(),
        process: resolved.process.clone(),
        encoder: encoder.name.clone(),
        width,
        height,
        fps: config.fps,
    };
    let mut subject = Subject::default();
    subject.update(session, &resolved);
    if follows_game {
        *session.game.lock() = Some(resolved.clone());
    }
    let mut closed_since = None;

    let interval = Duration::from_secs(1) / config.fps;
    let frame_ticks = TICKS_PER_SECOND / i64::from(config.fps);
    let started = Instant::now();
    let origin = now_ticks();
    let mut frame_index = 0u64;
    let mut has_picture = false;
    let mut second = Instant::now();
    let mut encoded = 0u32;

    while !session.is_stopping() {
        let due = started + Duration::from_secs(frame_index) / config.fps;
        sleep_until(due);
        // En retard de plus d'une image : on saute les échéances passées au lieu d'accélérer.
        let behind = due.elapsed().as_nanos() / interval.as_nanos();
        frame_index += behind as u64;
        let time = origin + (frame_index as i64) * TICKS_PER_SECOND / i64::from(config.fps);
        frame_index += 1;

        let mut store = |frame: Encoded<'_>| {
            encoded += 1;
            session.store.push(
                Track::Video,
                frame.time,
                frame.duration,
                frame.key,
                frame.data,
            )
        };
        encoder.pump(&mut store)?;

        if encoder.is_ready(MAX_IN_FLIGHT)
            && let Some(frame) = grabber.latest(&device)?
        {
            converter.convert(&frame)?;
            has_picture = true;
        }
        if has_picture {
            // L'encodeur vient parfois de libérer une place : on lui laisse une demi-image.
            let patience = Instant::now() + interval / 2;
            while !encoder.is_ready(MAX_IN_FLIGHT) && Instant::now() < patience {
                std::thread::sleep(Duration::from_millis(1));
                encoder.pump(&mut store)?;
            }
            if encoder.is_ready(MAX_IN_FLIGHT) {
                encoder.submit(converter.current(), time, frame_ticks, &mut store)?;
            }
            if session.live.lock().is_none() {
                *session.live.lock() = Some(live.clone());
            }
        } else if started.elapsed() > FIRST_FRAME_TIMEOUT {
            bail!("aucune image reçue de « {} »", resolved.label);
        }

        if second.elapsed() >= Duration::from_secs(1) {
            let rate = f64::from(encoded) / second.elapsed().as_secs_f64();
            session
                .fps_milli
                .store((rate * 1000.0) as u32, Ordering::Relaxed);
            encoded = 0;
            second = Instant::now();

            let next = sources::resolve(&config.source, Some(&resolved), &session.roster);
            if next.is_ok() {
                closed_since = None;
            } else if follows_game
                && closed_since.get_or_insert_with(Instant::now).elapsed() >= FAREWELL
            {
                session.game_over.store(true, Ordering::Relaxed);
                return Ok(());
            }
            if let Ok(next) = next {
                let lost = grabber.is_closed();
                if next.target != resolved.target || lost {
                    // La fenêtre peut se fermer pendant l'ouverture : on réessaiera.
                    if let Ok(opened) = Grabber::open(&device, next.target, config.show_cursor) {
                        grabber = opened;
                        resolved = next;
                        live.source.clone_from(&resolved.label);
                        live.process.clone_from(&resolved.process);
                        if follows_game {
                            *session.game.lock() = Some(resolved.clone());
                        }
                        *session.live.lock() = Some(live.clone());
                    }
                }
            }
            subject.update(session, &resolved);
        }
    }
    Ok(())
}

/// Nom sous lequel ranger un clip : le dernier jeu vu plein écran tant qu'il tourne encore.
#[derive(Default)]
struct Subject {
    window: Option<isize>,
}

impl Subject {
    fn update(&mut self, session: &Session, resolved: &Resolved) {
        let name = if let Target::Window(_) = resolved.target {
            Some(resolved.label.clone())
        } else if let Some(game) = sources::foreground_game(&session.roster) {
            if let Target::Window(window) = game.target {
                self.window = Some(window);
            }
            Some(game.label)
        } else if self.window.is_some_and(sources::window_exists) {
            return;
        } else {
            self.window = None;
            None
        };
        *session.subject.lock() = name;
    }
}

/// Rectangle non vide, en pixels de la texture capturée.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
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

struct Grabber {
    target: Target,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    closed: Arc<AtomicBool>,
    _item: GraphicsCaptureItem,
}

struct Frame {
    texture: ID3D11Texture2D,
    /// Partie utile de la texture.
    area: Area,
    /// Rendue au pool à la destruction, une fois la conversion soumise.
    _owner: Direct3D11CaptureFrame,
}

impl Grabber {
    fn open(device: &ID3D11Device, target: Target, cursor: bool) -> Result<Self> {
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
        session.SetIsCursorCaptureEnabled(cursor)?;
        // Absents des anciennes versions de Windows : cadre jaune, et limite à 60 i/s.
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 });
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

    fn size(&self) -> (u32, u32) {
        let area = Area::of(self.target, self.pool_size);
        (area.width, area.height)
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Image la plus récente, ou `None` si rien n'a changé à l'écran.
    fn latest(&mut self, device: &ID3D11Device) -> Result<Option<Frame>> {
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
            let from = RECT {
                left: source.left as i32,
                top: source.top as i32,
                right: (source.left + source.width) as i32,
                bottom: (source.top + source.height) as i32,
            };
            self.context
                .VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&from));
            let to = letterbox((source.width, source.height), (self.width, self.height));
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

/// Plus grand rectangle centré qui garde les proportions, aligné sur des pixels pairs (NV12).
fn letterbox(source: (u32, u32), target: (u32, u32)) -> RECT {
    let scale =
        (f64::from(target.0) / f64::from(source.0)).min(f64::from(target.1) / f64::from(source.1));
    let fit = |length: u32, limit: u32| {
        let scaled = (f64::from(length) * scale).round() as u32;
        // Un écart d'un ou deux pixels vient de l'arrondi : on remplit plutôt que de border.
        if limit.saturating_sub(scaled) <= 2 {
            limit
        } else {
            scaled.max(2) & !1
        }
    };
    let (width, height) = (fit(source.0, target.0), fit(source.1, target.1));
    let left = ((target.0 - width) / 2) & !1;
    let top = ((target.1 - height) / 2) & !1;
    RECT {
        left: left as i32,
        top: top as i32,
        right: (left + width) as i32,
        bottom: (top + height) as i32,
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    use super::*;

    /// Lit le coin haut droit de l'écran tel que la capture le voit, en mémoire seulement.
    fn corner(device: &ID3D11Device, grabber: &mut Grabber, width: u32, height: u32) -> Vec<u8> {
        let mut frame = None;
        let started = Instant::now();
        // Une seconde d'images : la dernière date d'après l'apparition de l'annonce.
        while started.elapsed() < Duration::from_secs(1) {
            frame = grabber.latest(device).expect("capture").or(frame);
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
        let device = create_device(7).expect("carte graphique");
        let mut grabber =
            Grabber::open(&device, Target::Monitor(monitor.handle), false).expect("capture");
        let notice = || Notice {
            kind: Kind::Done,
            title: "Clip enregistré".into(),
            detail: "Hunt Showdown 1896 · 5:00".into(),
            over_memento: false,
        };
        let mut look = || corner(&device, &mut grabber, 480, 120);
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

    fn edges(r: RECT) -> [i32; 4] {
        [r.left, r.top, r.right, r.bottom]
    }

    #[test]
    fn same_aspect_ratio_fills_the_picture() {
        assert_eq!(
            edges(letterbox((2560, 1440), (1920, 1080))),
            [0, 0, 1920, 1080]
        );
        assert_eq!(
            edges(letterbox((1367, 769), (1366, 768))),
            [0, 0, 1366, 768]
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

    #[test]
    fn other_aspect_ratios_are_centered() {
        assert_eq!(
            edges(letterbox((1440, 1080), (1920, 1080))),
            [240, 0, 1680, 1080]
        );
        assert_eq!(
            edges(letterbox((3440, 1440), (1920, 1080))),
            [0, 138, 1920, 942]
        );
    }
}
