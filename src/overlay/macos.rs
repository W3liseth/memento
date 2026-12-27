//! Panneau de l'annonce sous macOS.
//!
//! Le fil de l'annonce la dessine et rythme son mouvement ; seul celui de l'interface a le droit
//! de toucher au panneau.

use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};
use dispatch2::DispatchQueue;
use objc2::rc::{Retained, autoreleasepool};
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::{NSPoint, NSRect, NSSize};

use super::drawing::Picture;
use super::{Life, MARGIN, MEMENTO_IN_FRONT, Notice, State};

/// Assez pour les écrans Retina ; un écran ordinaire réduit l'image.
const SCALE: f32 = 2.0;

/// Prises en cours dont macOS ne sait pas exclure les annonces.
static SCREENS_FILMED: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Annonce affichée, et son numéro. Fil de l'interface seulement.
    static SHOWN: RefCell<Option<(u64, Panel)>> = const { RefCell::new(None) };
}

/// Tant qu'il existe, aucune annonce ne se montre.
pub(crate) struct Screening(());

impl Screening {
    pub fn start() -> Self {
        SCREENS_FILMED.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for Screening {
    fn drop(&mut self) {
        SCREENS_FILMED.fetch_sub(1, Ordering::SeqCst);
    }
}

fn is_filmed() -> bool {
    SCREENS_FILMED.load(Ordering::SeqCst) > 0
}

/// Montre l'annonce sur l'écran actif. Si Memento est devant, seules celles qui le demandent
/// s'affichent.
pub(crate) fn show(notice: Notice) {
    let life = Life::new(notice.kind);
    if is_filmed() || MEMENTO_IN_FRONT.load(Ordering::Relaxed) && !notice.over_memento {
        return;
    }
    // Une annonce manquée est sans gravité : le clip, lui, est enregistré.
    let _ = std::thread::Builder::new()
        .name("annonce".into())
        .spawn(move || {
            if let Ok(picture) = Picture::draw(&notice, SCALE) {
                present(picture, &life);
            }
        });
}

fn present(picture: Picture, life: &Life) {
    let number = life.number;
    on_main_thread(move |main| {
        let panel = Panel::open(&picture, main);
        // Une annonce plus récente a pu prendre la place.
        SHOWN.with_borrow_mut(|shown| {
            if shown.as_ref().is_none_or(|(other, _)| *other < number) {
                *shown = panel.ok().map(|panel| (number, panel));
            }
        });
    });
    let mut last = None;
    while let Some(state) = life.state(SCALE) {
        if is_filmed() {
            break;
        }
        if last != Some(state) {
            last = Some(state);
            on_main_thread(move |_| {
                SHOWN.with_borrow(|shown| {
                    if let Some((_, panel)) = shown.as_ref().filter(|(n, _)| *n == number) {
                        panel.settle(state);
                    }
                });
            });
        }
        life.rest();
    }
    on_main_thread(move |_| {
        SHOWN.with_borrow_mut(|shown| {
            shown.take_if(|(n, _)| *n == number);
        });
    });
}

/// N'attend jamais l'interface : elle peut être en train de fermer Memento.
fn on_main_thread(work: impl FnOnce(MainThreadMarker) + Send + 'static) {
    DispatchQueue::main().exec_async(move || {
        let main = MainThreadMarker::new().expect("file de l'interface");
        autoreleasepool(|_| work(main));
    });
}

struct Panel {
    window: Retained<NSPanel>,
    /// Coin bas gauche, en points.
    place: NSPoint,
}

impl Panel {
    fn open(picture: &Picture, main: MainThreadMarker) -> Result<Self> {
        let points = |pixels: f64| pixels / f64::from(SCALE);
        let size = NSSize::new(
            points(f64::from(picture.width)),
            points(f64::from(picture.height)),
        );
        let screen = NSScreen::mainScreen(main).context("aucun écran")?;
        let area = screen.visibleFrame();
        let margin = f64::from(MARGIN);
        let place = NSPoint::new(
            area.origin.x + area.size.width - margin - size.width,
            area.origin.y + area.size.height - margin - size.height,
        );
        let window = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(main),
            NSRect::new(place, size),
            // Ni cadre, ni prise du clavier.
            NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        );
        // SAFETY: `Retained` libère déjà le panneau.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setLevel(NSScreenSaverWindowLevel);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        // Exclue des captures d'écran, et invisible aux clics. Les essais, eux, doivent la voir à
        // l'écran avant de dire qu'un enregistrement l'écarte.
        if !cfg!(test) {
            window.setSharingType(NSWindowSharingType::None);
        }
        window.setIgnoresMouseEvents(true);
        window.setHidesOnDeactivate(false);
        window.setHasShadow(false);
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setAlphaValue(0.0);
        let image = image(picture, size)?;
        window.setContentView(Some(&NSImageView::imageViewWithImage(&image, main)));
        window.orderFrontRegardless();
        Ok(Self { window, place })
    }

    fn settle(&self, state: State) {
        let shift = f64::from(state.shift) / f64::from(SCALE);
        let place = NSPoint::new(self.place.x + shift, self.place.y);
        self.window.setFrameOrigin(place);
        self.window.setAlphaValue(f64::from(state.opacity) / 255.0);
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.window.orderOut(None);
        self.window.close();
    }
}

fn image(picture: &Picture, size: NSSize) -> Result<Retained<NSImage>> {
    let (width, height) = (picture.width as isize, picture.height as isize);
    // SAFETY: macOS alloue lui-même l'image, de quatre octets par pixel sans rien entre les
    // lignes ; on la remplit avant de la montrer.
    let pixels = unsafe {
        let pixels = NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            width,
            height,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            width * 4,
            32,
        )
        .context("image de l'annonce")?;
        let bytes = picture.pixels.as_flattened();
        let target = pixels.bitmapData();
        anyhow::ensure!(!target.is_null(), "mémoire de l'annonce");
        target.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        pixels
    };
    let image = NSImage::initWithSize(NSImage::alloc(), size);
    image.addRepresentation(&pixels);
    Ok(image)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::{Duration, Instant};

    use objc2_foundation::{NSDate, NSDefaultRunLoopMode};

    use super::*;
    use crate::overlay::Kind;

    /// Tient le rôle de l'interface pendant `length`.
    pub(crate) fn pump(length: Duration) {
        let main = MainThreadMarker::new().expect("premier fil");
        let application = NSApplication::sharedApplication(main);
        let end = Instant::now() + length;
        while Instant::now() < end {
            autoreleasepool(|_| {
                let soon = NSDate::dateWithTimeIntervalSinceNow(0.01);
                // SAFETY: constante de macOS.
                let mode = unsafe { NSDefaultRunLoopMode };
                let any = NSEventMask::Any;
                let event = application.nextEventMatchingMask_untilDate_inMode_dequeue(
                    any,
                    Some(&soon),
                    mode,
                    true,
                );
                if let Some(event) = event {
                    application.sendEvent(&event);
                }
            });
        }
    }

    #[test]
    #[ignore = "demande un écran et le premier fil"]
    pub(crate) fn a_notice_replaces_the_previous_one_then_leaves() {
        let shown =
            || SHOWN.with_borrow(|s| s.as_ref().map(|(n, panel)| (*n, panel.window.alphaValue())));
        let announce = |title: &str| {
            show(Notice {
                kind: Kind::Done,
                title: title.to_owned(),
                detail: String::new(),
                over_memento: false,
            });
        };
        pump(Duration::from_millis(200));
        assert_eq!(shown(), None);
        announce("Clip enregistré");
        pump(Duration::from_millis(800));
        let (first, opacity) = shown().expect("annonce");
        assert!(opacity > 0.99, "{opacity}");
        announce("Tampon actif");
        pump(Duration::from_millis(800));
        assert!(shown().expect("annonce").0 > first);
        pump(Duration::from_secs(4));
        assert_eq!(shown(), None, "elle a fait son temps");
        let filming = Screening::start();
        announce("Clip enregistré");
        pump(Duration::from_millis(500));
        assert_eq!(shown(), None, "aucune annonce dans un écran filmé");
        drop(filming);
        crate::overlay::set_memento_in_front(true);
        announce("Clip enregistré");
        pump(Duration::from_millis(500));
        assert_eq!(shown(), None, "Memento est devant : sa page le dit déjà");
    }
}
