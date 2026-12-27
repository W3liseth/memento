//! Prises de son sous Linux, par le serveur de son.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::{AudioInput, Studio, Take, is_silent, to_pcm};
use crate::audio::{Clock, Ear};
use crate::capture::Session;
use crate::media::SAMPLE_RATE;
use crate::system::TICKS_PER_SECOND;

const CHECK: Duration = Duration::from_secs(2);

/// Chaque prise ouvre elle-même ce qu'il lui faut.
pub(super) struct Ready;

pub(super) fn prepare() -> Result<Ready> {
    Ok(Ready)
}

/// Rend `Ok` à l'arrêt demandé, quand le micro par défaut change ou quand l'application passe
/// sur une autre sortie.
pub(super) fn capture(session: &Session, take: &Take) -> Result<()> {
    let microphone = take.input == AudioInput::Microphone;
    let mut ear = match take.input {
        AudioInput::Process(stream) => Ear::application(stream)?,
        AudioInput::Microphone => Ear::microphone()?,
    };
    take.report(session, None);
    let mut studio = Studio::default();
    let mut clock = Clock::default();
    let mut next_check = Instant::now() + CHECK;
    while !take.is_stopping(session) {
        let Some(mut frames) = ear.listen(Duration::from_millis(200))? else {
            return Ok(());
        };
        if !frames.is_empty() {
            let time = clock.stamp(frames.len());
            let duration = frames.len() as i64 * TICKS_PER_SECOND / i64::from(SAMPLE_RATE);
            // Le micro que crée Memento est déjà traité.
            let late = if microphone && !ear.is_treated() {
                studio.treat(session, &mut frames).unwrap_or(0)
            } else {
                0
            };
            let bytes = to_pcm(&frames);
            // Un silence n'est pas stocké : l'export comble les trous.
            if !is_silent(&bytes) {
                session
                    .store
                    .push(take.track, time - late, duration, false, &bytes)
                    .context("écriture du son")?;
            }
        }
        if microphone && Instant::now() >= next_check {
            next_check = Instant::now() + CHECK;
            if ear.is_outdated()? {
                return Ok(());
            }
        }
    }
    Ok(())
}
