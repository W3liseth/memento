//! Prise de vue d'un écran ou d'une fenêtre par ScreenCaptureKit.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, define_class, msg_send, sel};
use objc2_core_foundation::{CFDictionary, CFNumber, CFString, CFType, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColor, kCGColorBlack, kCGColorSpaceSRGB};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::*;
use parking_lot::Mutex;

use super::{Frame, PATIENCE, Stopped};
use crate::capture::sources::{self, Target};

/// Ce que filme une caméra.
pub(super) struct Subject {
    filter: Retained<SCContentFilter>,
    /// En pixels.
    pub size: (u32, u32),
    /// Fenêtre filmée ; aucune pour un écran.
    window: Option<isize>,
    /// Les annonces de Memento se verraient dans l'image.
    pub shows_notices: bool,
}

impl Subject {
    pub fn find(target: Target) -> Result<Self> {
        autoreleasepool(|_| {
            let content = content()?;
            match target {
                Target::Window(handle) => Self::window(&content, handle),
                Target::Monitor(handle) => Self::monitor(&content, handle),
            }
        })
    }

    fn window(content: &SCShareableContent, handle: isize) -> Result<Self> {
        // SAFETY: lectures seules d'objets vivants.
        let filter = unsafe {
            let mut windows = content.windows().into_iter();
            let window = windows.find(|w| w.windowID() as isize == handle);
            let window = window.context("cette fenêtre est fermée")?;
            SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window)
        };
        Ok(Self {
            filter,
            size: sources::window_size(handle).context("cette fenêtre est réduite")?,
            window: Some(handle),
            shows_notices: false,
        })
    }

    fn monitor(content: &SCShareableContent, handle: isize) -> Result<Self> {
        let own = std::process::id() as i32;
        // SAFETY: lectures seules d'objets vivants.
        unsafe {
            let mut displays = content.displays().into_iter();
            let display = displays.find(|d| d.displayID() as isize == handle);
            let display = display.context("cet écran est débranché")?;
            let mut applications = content.applications().into_iter();
            let memento = applications.find(|a| a.processID() == own);
            let shows_notices = memento.is_none();
            // Memento reste dans l'image, sauf ses annonces, qui passent devant tout.
            let ordinary: Vec<_> = content
                .windows()
                .into_iter()
                .filter(|w| w.windowLayer() == 0)
                .filter(|w| w.owningApplication().is_some_and(|a| a.processID() == own))
                .collect();
            let filter = SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                SCContentFilter::alloc(),
                &display,
                &NSArray::from_retained_slice(&memento.into_iter().collect::<Vec<_>>()),
                &NSArray::from_retained_slice(&ordinary),
            );
            Ok(Self {
                filter,
                size: sources::monitor_size(handle).context("taille de l'écran inconnue")?,
                window: None,
                shows_notices,
            })
        }
    }
}

/// Ce que macOS permet de filmer en ce moment.
fn content() -> Result<Retained<SCShareableContent>> {
    let (sender, answer) = mpsc::channel();
    let block = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            // SAFETY: macOS donne l'un ou l'autre, valides pendant l'appel.
            let result = unsafe {
                match Retained::retain(content) {
                    Some(content) => Ok(Carried(content)),
                    None => Err(reason(error)),
                }
            };
            let _ = sender.send(result);
        },
    );
    // SAFETY: macOS garde le bloc jusqu'à sa réponse.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            false, false, &block,
        );
    }
    let answer = answer.recv_timeout(PATIENCE);
    let content = answer.context("macOS ne dit pas ce qui peut être filmé")?;
    Ok(content.context("macOS refuse de filmer")?.0)
}

/// Objet rendu par macOS sur un autre fil que celui qui l'attend.
struct Carried<T>(T);

// SAFETY: n'enveloppe que des objets immuables de ScreenCaptureKit, donnés à un seul fil.
unsafe impl<T> Send for Carried<T> {}

/// # Safety
/// `error` est nul ou désigne une erreur vivante.
unsafe fn reason(error: *mut NSError) -> anyhow::Error {
    // SAFETY: garanti par l'appelant.
    match unsafe { error.as_ref() } {
        Some(error) => anyhow!("{} ({})", error.localizedDescription(), error.code()),
        None => anyhow!("sans raison donnée"),
    }
}

#[derive(Default)]
struct Film {
    newest: Mutex<Option<Frame>>,
    closed: AtomicBool,
    failure: Mutex<Option<anyhow::Error>>,
}

struct Eye {
    film: Arc<Film>,
    is_window: bool,
}

define_class!(
    // SAFETY: NSObject n'impose rien à ses descendants, et cette classe n'a pas de `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "MementoEye"]
    #[ivars = Eye]
    struct Watcher;

    unsafe impl NSObjectProtocol for Watcher {}

    unsafe impl SCStreamOutput for Watcher {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn receive(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Screen && is_complete(sample) {
                // SAFETY: lecture seule d'un échantillon vivant.
                if let Some(image) = unsafe { sample.image_buffer() } {
                    *self.ivars().film.newest.lock() = Some(Frame(image));
                }
            }
        }
    }

    unsafe impl SCStreamDelegate for Watcher {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, error: &NSError) {
            let Eye { film, is_window } = self.ivars();
            if error.code() == SCStreamErrorCode::UserStopped.0 {
                *film.failure.lock() = Some(Stopped.into());
            } else if !is_window {
                let why = error.localizedDescription();
                *film.failure.lock() = Some(anyhow!("macOS a cessé de filmer : {why}"));
            }
            film.closed.store(true, Ordering::Release);
        }
    }
);

/// macOS envoie aussi des échantillons sans image, quand rien n'a bougé.
fn is_complete(sample: &CMSampleBuffer) -> bool {
    // SAFETY: tableau de dictionnaires dont les clés sont des textes ; l'état de l'image est un
    // nombre.
    unsafe {
        let Some(attachments) = sample.sample_attachments_array(false) else {
            return false;
        };
        let attachments = attachments.cast_unchecked::<CFDictionary<CFString, CFType>>();
        let Some(first) = attachments.get(0) else {
            return false;
        };
        let key: *const SCStreamFrameInfo = SCStreamFrameInfoStatus;
        let status = first.get(&*key.cast::<CFString>());
        let status = status.and_then(|s| s.downcast::<CFNumber>().ok());
        status.and_then(|s| s.as_i64()) == Some(SCFrameStatus::Complete.0 as i64)
    }
}

/// Prise de vue en cours.
pub(super) struct Camera {
    stream: Retained<SCStream>,
    settings: Retained<SCStreamConfiguration>,
    window: Option<isize>,
    /// Taille de l'image rendue, et celle de la fenêtre qu'elle contient.
    size: (u32, u32),
    content: (u32, u32),
    /// Dernier regard sur la taille de la fenêtre.
    checked: Instant,
    film: Arc<Film>,
    watcher: Retained<Watcher>,
}

impl Camera {
    pub fn start(
        subject: &Subject,
        (width, height): (u32, u32),
        fps: u32,
        show_cursor: bool,
    ) -> Result<Self> {
        let film = Arc::new(Film::default());
        let watcher = Watcher::alloc().set_ivars(Eye {
            film: Arc::clone(&film),
            is_window: subject.window.is_some(),
        });
        // SAFETY: réglages présents dès macOS 12.3, sauf un, vérifié ; les objets donnés à la
        // caméra restent en vie avec elle.
        let camera = unsafe {
            let watcher: Retained<Watcher> = msg_send![super(watcher), init];
            let settings = SCStreamConfiguration::new();
            settings.setWidth(width as usize);
            settings.setHeight(height as usize);
            settings.setScalesToFit(true);
            if settings.respondsToSelector(sel!(setPreservesAspectRatio:)) {
                settings.setPreservesAspectRatio(true);
            }
            settings.setDestinationRect(centered(subject.size, (width, height)));
            settings.setMinimumFrameInterval(CMTime::new(1, fps as i32));
            settings.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            settings.setColorMatrix(kCVImageBufferYCbCrMatrix_ITU_R_709_2);
            settings.setColorSpaceName(kCGColorSpaceSRGB);
            if let Some(black) = CGColor::constant_color(Some(kCGColorBlack)) {
                settings.setBackgroundColor(&black);
            }
            settings.setShowsCursor(show_cursor);
            // L'encodeur en retient quelques-unes : macOS doit en avoir d'autres.
            settings.setQueueDepth(8);
            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &subject.filter,
                &settings,
                Some(ProtocolObject::from_ref(&*watcher)),
            );
            let queue = DispatchQueue::new("memento.capture", None);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*watcher),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|e| anyhow!("prise de vue refusée : {}", e.localizedDescription()))?;
            Self {
                stream,
                settings,
                window: subject.window,
                size: (width, height),
                content: subject.size,
                checked: Instant::now(),
                film,
                watcher,
            }
        };
        camera.order(|stream, done| {
            // SAFETY: macOS garde le bloc jusqu'à sa réponse.
            unsafe { stream.startCaptureWithCompletionHandler(Some(done)) }
        })?;
        Ok(camera)
    }

    /// Donne un ordre à la caméra et attend la réponse de macOS.
    fn order(
        &self,
        give: impl FnOnce(&SCStream, &block2::DynBlock<dyn Fn(*mut NSError)>),
    ) -> Result<()> {
        let (sender, answer) = mpsc::channel();
        let done = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: erreur nulle, ou valide pendant l'appel.
            let failure = (!error.is_null()).then(|| unsafe { reason(error) });
            let _ = sender.send(failure);
        });
        give(&self.stream, &done);
        match answer.recv_timeout(PATIENCE) {
            Ok(None) => Ok(()),
            Ok(Some(failure)) => Err(failure.context("macOS refuse de filmer")),
            Err(_) => bail!("macOS ne répond pas à la demande de filmer"),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.film.closed.load(Ordering::Acquire)
    }

    /// Garde au milieu une fenêtre qui a changé de forme.
    fn follow(&mut self) {
        if self.checked.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.checked = Instant::now();
        let size = self.window.and_then(sources::window_size);
        if let Some(size) = size.filter(|size| *size != self.content) {
            self.content = size;
            // SAFETY: réglages de cette caméra, que macOS relit pendant l'appel.
            unsafe {
                self.settings.setDestinationRect(centered(size, self.size));
                self.stream
                    .updateConfiguration_completionHandler(&self.settings, None);
            }
        }
    }

    pub fn latest(&mut self) -> Result<Option<Frame>> {
        self.follow();
        match self.film.failure.lock().take() {
            Some(failure) => Err(failure),
            None => Ok(self.film.newest.lock().take()),
        }
    }
}

/// Place, au milieu d'une image, de ce qui n'a pas la même forme qu'elle. macOS le mettrait en haut.
fn centered(content: (u32, u32), image: (u32, u32)) -> CGRect {
    let [width, height] = [content.0, content.1].map(f64::from);
    let [across, down] = [image.0, image.1].map(f64::from);
    let scale = (across / width).min(down / height);
    let (width, height) = ((width * scale).round(), (height * scale).round());
    CGRect::new(
        CGPoint::new(
            ((across - width) / 2.0).floor(),
            ((down - height) / 2.0).floor(),
        ),
        CGSize::new(width, height),
    )
}

impl Drop for Camera {
    fn drop(&mut self) {
        if !self.is_closed() {
            // Une caméra que macOS a déjà arrêtée le dit ici : c'est sans conséquence.
            let _ = self.order(|stream, done| {
                // SAFETY: macOS garde le bloc jusqu'à sa réponse.
                unsafe { stream.stopCaptureWithCompletionHandler(Some(done)) }
            });
        }
        // `watcher` doit vivre jusqu'ici : la caméra ne le retient pas.
        let _ = &self.watcher;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_stays_in_the_middle_of_the_picture() {
        let place =
            |x, y, width, height| CGRect::new(CGPoint::new(x, y), CGSize::new(width, height));
        assert_eq!(
            centered((1920, 1080), (1280, 720)),
            place(0.0, 0.0, 1280.0, 720.0)
        );
        assert_eq!(
            centered((1000, 500), (960, 720)),
            place(0.0, 120.0, 960.0, 480.0)
        );
        assert_eq!(
            centered((500, 1000), (960, 720)),
            place(300.0, 0.0, 360.0, 720.0)
        );
    }
}
