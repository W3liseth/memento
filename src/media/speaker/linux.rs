//! Sortie audio par le serveur de son.

use std::time::Duration;

use anyhow::Result;

use crate::audio::Loudspeaker;
use crate::media::CHANNELS;

/// Trames demandées à la fois au lecteur : 10 ms.
const BLOCK: usize = 480;

/// Joue ce que `fill` écrit, voies entrelacées. `follow` reçoit la durée réellement sortie, en
/// unités de 100 ns, et rend `false` pour arrêter. `is_wanted` est relu juste avant le départ.
pub(in crate::media) fn play(
    fill: &mut dyn FnMut(&mut [i16]) -> Result<()>,
    follow: &dyn Fn(i64) -> bool,
    is_wanted: &dyn Fn() -> bool,
) -> Result<()> {
    let mut speaker = Loudspeaker::open("Lecteur de clips")?;
    let mut block = [0i16; BLOCK * CHANNELS];
    let mut feed = |speaker: &mut Loudspeaker| -> Result<()> {
        while speaker.room() >= BLOCK {
            fill(&mut block)?;
            speaker.write(&block)?;
        }
        Ok(())
    };
    feed(&mut speaker)?;
    if !is_wanted() {
        return Ok(());
    }
    speaker.start()?;
    while follow(speaker.played()?) {
        speaker.wait(Duration::from_millis(20))?;
        feed(&mut speaker)?;
    }
    Ok(())
}
