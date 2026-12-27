//! Capture sous Linux : fenêtres et écrans par X11, écrans Wayland par le portail du système.

mod encoder;
mod picture;
mod pipewire;
mod pod;
mod portal;
mod x11;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};

use anyhow::{Context, Result};
use parking_lot::Mutex;

use self::encoder::Encoder;
use self::picture::{Darkroom, Picture};
use self::portal::Share;
pub(crate) use self::portal::forget_choice;
use self::x11::{Camera, Look};
use super::Sink;
use crate::capture::sources::{PORTAL, Target};
use crate::capture::store::VideoFormat;
use crate::config::CaptureConfig;
use crate::overlay::Screening;

/// Rien n'est partagé entre la capture et l'encodage : les images passent par la mémoire.
pub(super) struct Studio;

impl Studio {
    pub fn open() -> Result<Self> {
        Ok(Self)
    }
}

pub(super) struct Recorder {
    encoder: Encoder,
    current: Option<Arc<Picture>>,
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

    pub fn load(&mut self, picture: Arc<Picture>) -> Result<()> {
        self.current = Some(picture);
        Ok(())
    }

    /// Encode l'image chargée en dernier.
    pub fn submit(&mut self, time: i64, duration: i64, sink: &mut Sink<'_>) -> Result<()> {
        let picture = self.current.as_ref().context("aucune image à encoder")?;
        self.encoder.submit(picture, time, duration)?;
        self.encoder.pump(sink)
    }
}

pub(super) struct Grabber {
    size: (u32, u32),
    way: Way,
    /// Un écran entier montrerait aussi les annonces de Memento.
    _screening: Option<Screening>,
}

enum Way {
    /// Fenêtre ou écran X11 qui n'a pas encore reçu sa taille.
    Ready(Box<Camera>),
    Filming(Filming),
    Shared(Box<Share>, Option<Box<Darkroom>>),
}

/// Caméra X11 sur son propre fil : lire l'écran prend du temps, que l'encodage n'attend pas.
struct Filming {
    /// Demande l'image suivante. La caméra s'arrête quand il disparaît.
    wanted: SyncSender<()>,
    results: Arc<Results>,
}

#[derive(Default)]
struct Results {
    newest: Mutex<Option<Result<Arc<Picture>>>>,
    closed: AtomicBool,
}

impl Grabber {
    /// `None` si `stopping` survient pendant que l'utilisateur choisit quoi partager.
    pub fn open(
        _studio: &Studio,
        target: Target,
        config: &CaptureConfig,
        stopping: &dyn Fn() -> bool,
    ) -> Result<Option<Self>> {
        if target == Target::Monitor(PORTAL) {
            let share = Share::open(config.show_cursor, config.fps, stopping)?;
            return share
                .map(|share| {
                    let size = share.stream.size()?.context("écran partagé sans image")?;
                    Ok(Self {
                        size,
                        way: Way::Shared(Box::new(share), None),
                        _screening: Some(Screening::start()),
                    })
                })
                .transpose();
        }
        let screening = matches!(target, Target::Monitor(_)).then(Screening::start);
        let mut camera = Camera::open(target, config.show_cursor)?;
        let size = camera.size()?.context("cette fenêtre est réduite")?;
        Ok(Some(Self {
            size,
            way: Way::Ready(Box::new(camera)),
            _screening: screening,
        }))
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Donne la taille des images à rendre, et commence à filmer.
    pub fn aim(&mut self, size: (u32, u32)) -> Result<()> {
        let darkroom = Darkroom::new(size);
        match &mut self.way {
            Way::Shared(_, room) => *room = Some(Box::new(darkroom)),
            Way::Ready(_) | Way::Filming(_) => {
                let (wanted, orders) = mpsc::sync_channel(1);
                let results = Arc::new(Results::default());
                let filming = Way::Filming(Filming {
                    wanted,
                    results: Arc::clone(&results),
                });
                if let Way::Ready(camera) = std::mem::replace(&mut self.way, filming) {
                    std::thread::Builder::new()
                        .name("capture-x11".into())
                        .spawn(move || film(*camera, darkroom, &orders, &results))?;
                }
            }
        }
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        match &self.way {
            Way::Filming(filming) => filming.results.closed.load(Ordering::Relaxed),
            Way::Ready(_) | Way::Shared(..) => false,
        }
    }

    /// Dernière image arrivée, et demande la suivante.
    pub fn latest(&mut self, _studio: &Studio) -> Result<Option<Arc<Picture>>> {
        match &mut self.way {
            Way::Ready(_) => Ok(None),
            Way::Filming(filming) => {
                let newest = filming.results.newest.lock().take();
                // Déjà demandée : la caméra a pris du retard.
                let _ = filming.wanted.try_send(());
                newest.transpose()
            }
            Way::Shared(share, room) => {
                share.check()?;
                let room = room.as_mut().context("taille des images inconnue")?;
                share.stream.newest(|shot| room.develop(shot))
            }
        }
    }
}

fn film(mut camera: Camera, mut darkroom: Darkroom, orders: &Receiver<()>, results: &Results) {
    while orders.recv().is_ok() {
        let picture = match camera.look() {
            Ok(Look::Shot(shot)) => darkroom.develop(&shot),
            Ok(Look::Hidden) => continue,
            Ok(Look::Closed) => {
                results.closed.store(true, Ordering::Relaxed);
                return;
            }
            Err(e) => Err(e),
        };
        let failed = picture.is_err();
        *results.newest.lock() = Some(picture);
        if failed {
            return;
        }
    }
}
