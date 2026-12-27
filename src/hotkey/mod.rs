//! Raccourcis clavier globaux, actifs même quand un jeu a le focus.

#[cfg(unix)]
mod keys;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use std::fmt;

use serde::{Deserialize, Serialize};

#[cfg(unix)]
use self::keys::key_name;
#[cfg(unix)]
pub use self::keys::pressed_combination;
#[cfg(target_os = "linux")]
pub use self::linux::HotkeyListener;
#[cfg(target_os = "macos")]
pub use self::macos::HotkeyListener;
#[cfg(all(test, target_os = "macos"))]
pub(crate) use self::macos::tests as macos_tests;
#[cfg(windows)]
use self::windows::key_name;
#[cfg(windows)]
pub use self::windows::{HotkeyListener, pressed_combination};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub shift: bool,
    /// Code de touche virtuelle de Windows, quel que soit le système.
    pub vk: u32,
}

impl Default for Hotkey {
    /// Ctrl + F9.
    fn default() -> Self {
        Self {
            ctrl: true,
            alt: false,
            shift: false,
            vk: 0x78,
        }
    }
}

/// Nom écrit sur la touche.
const ALT: &str = if cfg!(target_os = "macos") {
    "Option"
} else {
    "Alt"
};

impl Hotkey {
    /// Libellés des touches, dans l'ordre d'affichage.
    pub fn keys(&self) -> Vec<String> {
        let mut keys = Vec::with_capacity(4);
        for (held, name) in [(self.ctrl, "Ctrl"), (self.alt, ALT), (self.shift, "Maj")] {
            if held {
                keys.push(name.to_owned());
            }
        }
        keys.push(match self.vk {
            0x70..=0x87 => format!("F{}", self.vk - 0x6F),
            vk => key_name(vk).unwrap_or_else(|| format!("Touche {vk:#04x}")),
        });
        keys
    }

    /// Une lettre ou un chiffre seul rendrait la touche inutilisable partout ailleurs.
    pub fn is_safe(&self) -> bool {
        let function_key = (0x70..=0x87).contains(&self.vk);
        function_key || self.ctrl || self.alt || matches!(self.vk, 0x13 | 0x2C | 0x91)
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.keys().join(" + "))
    }
}

/// Ce qu'un raccourci déclenche.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Clip,
    NextOutput,
}

impl Action {
    pub const ALL: [Self; 2] = [Self::Clip, Self::NextOutput];
}

/// Un raccourci par action, dans l'ordre de [`Action::ALL`]. `None` : aucun.
pub type Bindings = [Option<Hotkey>; Action::ALL.len()];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_letters_are_refused_but_function_keys_are_not() {
        let letter = Hotkey {
            ctrl: false,
            alt: false,
            shift: true,
            vk: 0x41,
        };
        assert!(!letter.is_safe());
        assert!(
            Hotkey {
                ctrl: true,
                ..letter
            }
            .is_safe()
        );
        assert!(
            Hotkey {
                shift: false,
                vk: 0x78,
                ..letter
            }
            .is_safe()
        );
        assert_eq!(Hotkey::default().to_string(), "Ctrl + F9");
    }
}
