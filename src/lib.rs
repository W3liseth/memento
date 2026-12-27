//! Memento : mixeur audio par canaux et replay vidéo instantané.
//!
//! Tout ce qui parle au système se trouve dans des fichiers `windows.rs` et `unix.rs`, le second
//! servant à macOS et à Linux. Le mixage, l'enregistrement et le lecteur n'existent encore que
//! pour Windows : ailleurs, ils répondent par une erreur que l'interface affiche.

// Le code commun à ces trois moteurs reste compilé et testé partout, même sans rien qui l'appelle.
#![cfg_attr(not(windows), allow(dead_code))]

pub mod audio;
mod autostart;
pub mod capture;
pub mod config;
pub mod effects;
#[cfg(all(test, target_os = "macos"))]
mod first_thread;
pub mod hotkey;
pub mod library;
mod logo;
mod media;
mod overlay;
pub mod sound;
pub mod system;
mod tray;
pub mod ui;
mod update;
mod window;
