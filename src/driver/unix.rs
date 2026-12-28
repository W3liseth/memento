//! macOS et Linux : les périphériques se créent sans pilote.

use anyhow::Result;

use super::State;

pub(super) fn state() -> State {
    #[cfg(target_os = "macos")]
    if !crate::audio::is_mixing_supported() {
        return State::Unsupported(
            "Les canaux n'apparaissent dans macOS qu'à partir de macOS 14.2.",
        );
    }
    State::Ready
}

pub(super) fn install() -> Result<bool> {
    Ok(false)
}

pub(super) fn run_command() -> Option<i32> {
    None
}
