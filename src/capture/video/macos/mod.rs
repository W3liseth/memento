//! Capture sous macOS : ScreenCaptureKit filme et met à la bonne taille, VideoToolbox encode.

mod camera;
mod encoder;
mod urgency;

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use objc2::runtime::AnyClass;
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_core_video::CVImageBuffer;

use self::camera::{Camera, Subject};
use self::encoder::Encoder;
use self::urgency::Urgency;
use super::Sink;
use crate::capture::sources::Target;
use crate::capture::store::VideoFormat;
use crate::config::CaptureConfig;
use crate::overlay::Screening;

/// Temps laissé à macOS pour répondre à une demande.
const PATIENCE: Duration = Duration::from_secs(10);

/// L'utilisateur a arrêté l'enregistrement depuis la barre des menus.
#[derive(Debug)]
pub(crate) struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("enregistrement arrêté depuis la barre des menus")
    }
}

impl std::error::Error for Stopped {}

/// Image filmée, dans la mémoire du système.
#[derive(Clone)]
pub(super) struct Frame(CFRetained<CVImageBuffer>);

// SAFETY: Core Video compte ses références de façon atomique, et macOS n'écrit plus dans une
// image donnée tant que quelqu'un la tient.
unsafe impl Send for Frame {}

/// Preuve que macOS sait filmer et que l'utilisateur le permet.
pub(super) struct Studio {
    _urgency: Urgency,
}

impl Studio {
    pub fn open() -> Result<Self> {
        ensure!(
            AnyClass::get(c"SCStream").is_some(),
            "enregistrer l'écran demande macOS 12.3 ou plus récent"
        );
        // La seconde question affiche la demande de macOS, une seule fois.
        if !CGPreflightScreenCaptureAccess() && !CGRequestScreenCaptureAccess() {
            bail!(
                "macOS ne laisse pas Memento filmer l'écran. L'autoriser dans Réglages Système > Confidentialité et sécurité > Enregistrement de l'écran et de l'audio système, puis rouvrir Memento"
            );
        }
        Ok(Self {
            _urgency: Urgency::declare(),
        })
    }
}

pub(super) struct Grabber {
    subject: Subject,
    camera: Option<Camera>,
    fps: u32,
    show_cursor: bool,
    /// Quand macOS ne sait pas laisser les annonces hors de l'image.
    _screening: Option<Screening>,
}

impl Grabber {
    pub fn open(
        _studio: &Studio,
        target: Target,
        config: &CaptureConfig,
        _stopping: &dyn Fn() -> bool,
    ) -> Result<Option<Self>> {
        let subject = Subject::find(target)?;
        let screening = subject.shows_notices.then(Screening::start);
        Ok(Some(Self {
            subject,
            camera: None,
            fps: config.fps,
            show_cursor: config.show_cursor,
            _screening: screening,
        }))
    }

    pub fn size(&self) -> (u32, u32) {
        self.subject.size
    }

    /// Donne la taille des images à rendre, et commence à filmer.
    pub fn aim(&mut self, size: (u32, u32)) -> Result<()> {
        let camera = Camera::start(&self.subject, size, self.fps, self.show_cursor)?;
        self.camera = Some(camera);
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        self.camera.as_ref().is_some_and(Camera::is_closed)
    }

    /// Dernière image arrivée. Aucune tant que rien ne bouge.
    pub fn latest(&mut self, _studio: &Studio) -> Result<Option<Frame>> {
        self.camera.as_mut().map_or(Ok(None), Camera::latest)
    }
}

pub(super) struct Recorder {
    encoder: Encoder,
    current: Option<Frame>,
}

impl Recorder {
    pub fn open(_studio: &Studio, format: &VideoFormat) -> Result<Self> {
        Ok(Self {
            encoder: Encoder::open(format)?,
            current: None,
        })
    }

    pub fn name(&self) -> &str {
        self.encoder.name
    }

    pub fn pump(&mut self, sink: &mut Sink<'_>) -> Result<()> {
        self.encoder.pump(sink)
    }

    pub fn is_ready(&self) -> bool {
        self.encoder.is_ready()
    }

    pub fn load(&mut self, frame: Frame) -> Result<()> {
        self.current = Some(frame);
        Ok(())
    }

    /// Encode l'image chargée en dernier.
    pub fn submit(&mut self, time: i64, duration: i64, sink: &mut Sink<'_>) -> Result<()> {
        let frame = self.current.as_ref().context("aucune image à encoder")?;
        self.encoder.submit(&frame.0, time, duration)?;
        self.encoder.pump(sink)
    }
}
