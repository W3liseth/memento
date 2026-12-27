//! macOS : aucun raccourci global pour l'instant.

use anyhow::Result;

use super::{Action, Bindings};
use crate::system::unavailable;

/// N'existe jamais : `spawn` échoue toujours.
pub enum HotkeyListener {}

impl HotkeyListener {
    pub fn spawn(_bindings: Bindings, _on_press: impl Fn(Action) + Send + 'static) -> Result<Self> {
        Err(unavailable("Raccourcis globaux"))
    }

    pub fn set(&self, _bindings: Bindings) {
        match *self {}
    }

    pub fn error(&self, _action: Action) -> Option<String> {
        match *self {}
    }
}
