//! Pilote audio qui fait des canaux de vrais périphériques de Windows.
//!
//! C'est le pilote de Synchronous Audio Router, signé par Microsoft et livré dans Memento : voir
//! `installeurs/pilote`. Lui seul demande les droits d'administrateur, une fois, à l'installation.
//! macOS et Linux savent créer ces périphériques sans pilote.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use anyhow::Result;

/// Licence du pilote, qui demande à l'accompagner partout.
pub const LICENSE: &str = include_str!("../../installeurs/pilote/LICENSE.txt");

#[cfg(windows)]
pub(crate) use windows::control_path;

#[cfg(unix)]
use unix as os;
#[cfg(windows)]
use windows as os;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Les canaux peuvent apparaître dans le système.
    Ready,
    /// À installer, ou plus ancien que celui de Memento.
    Missing,
    /// Ce système ne peut pas l'accueillir, et pourquoi.
    Unsupported(&'static str),
}

pub fn state() -> State {
    os::state()
}

/// Installe le pilote après l'accord de l'utilisateur, que le système demande. Attend la fin, et
/// rend `true` s'il faut redémarrer l'ordinateur.
pub fn install() -> Result<bool> {
    os::install()
}

/// Exécute une demande de la ligne de commande, et rend le code de sortie. `None` s'il n'y en a pas.
pub(crate) fn run_command() -> Option<i32> {
    os::run_command()
}
