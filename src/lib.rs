//! Memento : mixeur audio par canaux et replay vidéo instantané.
//!
//! Tout ce qui parle au système se trouve dans des fichiers `windows`, `macos`, `linux` et `unix`,
//! ce dernier servant à macOS et à Linux.

// Le code commun est compilé et testé partout, même là où un système se passe de lui : l'icône de
// la zone de notification, par exemple, n'existe que sous Windows.
#![cfg_attr(not(windows), allow(dead_code))]

pub mod audio;
mod autostart;
pub mod capture;
pub mod config;
mod driver;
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
