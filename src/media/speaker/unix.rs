//! macOS et Linux : aucune sortie pour l'instant.

use anyhow::Result;

use crate::system::unavailable;

pub(in crate::media) fn play(
    _fill: &mut dyn FnMut(&mut [i16]) -> Result<()>,
    _follow: &dyn Fn(i64) -> bool,
    _is_wanted: &dyn Fn() -> bool,
) -> Result<()> {
    Err(unavailable("Sortie audio"))
}
