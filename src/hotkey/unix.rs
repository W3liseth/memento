//! macOS et Linux : aucun raccourci global pour l'instant.

use anyhow::Result;

use super::{Action, Bindings, Hotkey};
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

/// Lettres et chiffres ont pour code leur propre caractère ; le reste n'a pas de nom ici.
pub(super) fn key_name(vk: u32) -> Option<String> {
    let key = char::from_u32(vk).filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit())?;
    Some(key.to_string())
}

pub fn pressed_combination() -> Option<Hotkey> {
    None
}
