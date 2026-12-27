//! macOS et Linux : aucune icône pour l'instant. Fermer la fenêtre quitte Memento.

use anyhow::Result;

use super::{Buffer, Image, Request};
use crate::system::unavailable;

/// N'existe jamais : `spawn` échoue toujours.
pub(crate) enum Tray {}

impl Tray {
    pub fn spawn(_image: Image, _wake: impl Fn() + Send + 'static) -> Result<Self> {
        Err(unavailable("Zone de notification"))
    }

    pub fn poll(&self) -> Option<Request> {
        match *self {}
    }

    pub fn update(&self, _visible: bool, _buffer: Buffer) {
        match *self {}
    }
}

pub(crate) fn icon_side() -> u32 {
    32
}

/// La première instance garde sa fenêtre visible : il n'y a rien à rouvrir.
pub(crate) fn reopen(_name: &str) {}
