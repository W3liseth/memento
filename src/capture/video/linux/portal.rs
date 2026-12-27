//! Écran d'un bureau Wayland : le système demande quoi partager, puis donne les images par
//! PipeWire.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use zbus::zvariant::{OwnedFd, OwnedValue};

use super::pipewire::Stream;
use crate::system;
use crate::system::portal::{Declined, Options, Portal};

const CURSOR_HIDDEN: u32 = 1;
const CURSOR_EMBEDDED: u32 = 2;
const SCREENS: u32 = 1;
const WINDOWS: u32 = 2;
/// L'accord vaut jusqu'à ce que l'utilisateur le retire.
const UNTIL_REVOKED: u32 = 2;
/// Une fois l'accord donné, les images arrivent vite.
const FIRST_IMAGE: Duration = Duration::from_secs(8);

/// Fichier qui garde l'accord déjà donné.
fn agreement() -> PathBuf {
    system::config_dir().join("partage")
}

/// Oublie le choix d'écran : le système redemandera.
pub(crate) fn forget_choice() {
    let _ = std::fs::remove_file(agreement());
}

pub(super) struct Share {
    pub stream: Stream,
    portal: Option<Portal>,
    ended: Arc<AtomicBool>,
}

struct Granted {
    remote: OwnedFd,
    node: u32,
    ended: Arc<AtomicBool>,
}

impl Share {
    /// Attend le choix de l'utilisateur. `None` si `stopping` survient avant.
    pub fn open(cursor: bool, fps: u32, stopping: &dyn Fn() -> bool) -> Result<Option<Self>> {
        let portal = Portal::open("org.freedesktop.portal.ScreenCast")?;
        let (sender, receiver) = mpsc::channel();
        let asking = portal.clone();
        std::thread::Builder::new()
            .name("partage".into())
            .spawn(move || {
                let _ = sender.send(ask(&asking, cursor));
            })?;
        let granted = loop {
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(granted) => break granted,
                Err(RecvTimeoutError::Timeout) if stopping() => {
                    // Referme aussi la fenêtre de choix.
                    portal.close();
                    return Ok(None);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => bail!("partage d'écran interrompu"),
            }
        };
        let granted = match granted {
            Ok(granted) => granted,
            Err(e) => {
                portal.close();
                return Err(match e.downcast::<Declined>() {
                    Ok(_) => Declined("partage de l'écran refusé").into(),
                    Err(e) => e.context("partage de l'écran"),
                });
            }
        };
        let mut share = Self {
            stream: Stream::open(granted.remote.into(), granted.node, fps)?,
            portal: Some(portal),
            ended: granted.ended,
        };
        let started = Instant::now();
        while share.stream.size()?.is_none() {
            if stopping() {
                return Ok(None);
            }
            share.check()?;
            if started.elapsed() > FIRST_IMAGE {
                bail!("aucune image reçue de l'écran partagé");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(Some(share))
    }

    /// Échoue si l'utilisateur a mis fin au partage depuis son bureau.
    pub fn check(&mut self) -> Result<()> {
        if self.ended.load(Ordering::Relaxed) {
            return Err(Declined("partage de l'écran arrêté depuis le bureau").into());
        }
        Ok(())
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        if let Some(portal) = self.portal.take() {
            portal.close();
        }
    }
}

fn ask(portal: &Portal, cursor: bool) -> Result<Granted> {
    let version = portal.number("version");
    if version == 0 {
        bail!(
            "ce bureau ne sait pas partager son écran : installer xdg-desktop-portal et sa partie \
             propre au bureau"
        );
    }
    let session = portal.session()?;
    let ended = Arc::new(AtomicBool::new(false));
    let mut closing = portal.closed(&session)?;
    let flag = Arc::clone(&ended);
    std::thread::Builder::new()
        .name("fin-du-partage".into())
        .spawn(move || {
            // Rend aussi la main, sans signal, quand Memento ferme la connexion.
            if closing.next().is_some() {
                flag.store(true, Ordering::Relaxed);
            }
        })?;

    let wanted = if cursor {
        CURSOR_EMBEDDED
    } else {
        CURSOR_HIDDEN
    };
    let modes = portal.number("AvailableCursorModes");
    let kinds = portal.number("AvailableSourceTypes") & (SCREENS | WINDOWS);
    let known = std::fs::read_to_string(agreement()).ok();
    portal.ask("SelectSources", |token| {
        let mut options = Options::from([
            ("handle_token", token.into()),
            ("types", kinds.max(SCREENS).into()),
            ("multiple", false.into()),
        ]);
        if modes & wanted != 0 {
            options.insert("cursor_mode", wanted.into());
        }
        if version >= 4 {
            options.insert("persist_mode", UNTIL_REVOKED.into());
            if let Some(known) = known {
                options.insert("restore_token", known.into());
            }
        }
        (&session, options)
    })?;
    let mut results = portal.ask("Start", |token| {
        (
            &session,
            "",
            Options::from([("handle_token", token.into())]),
        )
    })?;
    if let Some(token) = results.remove("restore_token")
        && let Ok(token) = String::try_from(token)
    {
        // Sans ce fichier, le système redemandera la prochaine fois.
        let _ = std::fs::create_dir_all(system::config_dir());
        let _ = std::fs::write(agreement(), token);
    }
    let streams = results.remove("streams").context("partage sans image")?;
    let streams: Vec<(u32, std::collections::HashMap<String, OwnedValue>)> = streams
        .try_into()
        .context("partage dans un format inconnu")?;
    let (node, _) = streams.first().context("partage sans image")?;
    let remote: OwnedFd = portal
        .main()?
        .call("OpenPipeWireRemote", &(&session, Options::new()))
        .context("ouverture de PipeWire")?;
    Ok(Granted {
        remote,
        node: *node,
        ended,
    })
}
