//! macOS et Linux : aucun moteur pour l'instant. Le thread le dit, puis attend la fermeture.

use std::sync::mpsc::Receiver;

use super::{Command, MixPlan, Shared};
use crate::system::unavailable;

pub(super) fn run(_plan: MixPlan, commands: &Receiver<Command>, shared: &Shared) {
    shared.snapshot.lock().error = Some(unavailable("Mixage").to_string());
    while commands.recv().is_ok_and(|c| !matches!(c, Command::Quit)) {}
}

/// Aucune application n'est atténuée : il n'y a pas de volume à rendre.
pub(crate) fn run_guard() -> bool {
    false
}
