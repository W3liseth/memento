//! Prises de son sous macOS. Le mixeur, qui écoute déjà chaque application, donne leur son : il
//! ne reste que le micro.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};

use super::{AudioInput, Studio, Take, is_silent, to_pcm};
use crate::audio::{Clock, Microphone, is_mixing_supported};
use crate::capture::Session;
use crate::media::SAMPLE_RATE;
use crate::system::TICKS_PER_SECOND;

const CHECK: Duration = Duration::from_secs(2);
/// Sans autorisation, macOS ne donne que du silence, sans le dire.
const DEAF: Duration = Duration::from_secs(8);

/// Chaque prise ouvre elle-même ce qu'il lui faut.
pub(super) struct Ready;

pub(super) fn prepare() -> Result<Ready> {
    Ok(Ready)
}

/// Rend `Ok` à l'arrêt demandé, et quand le micro est à rouvrir : muet, ou plus celui par défaut.
pub(super) fn capture(session: &Session, take: &Take) -> Result<()> {
    match take.input {
        AudioInput::Microphone => microphone(session, take),
        AudioInput::System | AudioInput::Process(_) => {
            ensure!(
                is_mixing_supported(),
                "enregistrer le son des applications demande macOS 14.2 ou plus récent"
            );
            take.report(session, None);
            while !take.is_stopping(session) {
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(())
        }
    }
}

fn microphone(session: &Session, take: &Take) -> Result<()> {
    let microphone = Microphone::open()?;
    let mut studio = Studio::default();
    let mut clock = Clock::default();
    let mut next_check = Instant::now() + CHECK;
    let mut heard = Instant::now();
    let mut works = false;
    let mut blocks = 0; // Provisoire.
    while !take.is_stopping(session) {
        if let Some((end, mut frames)) = microphone.listen(Duration::from_millis(200))? {
            blocks += 1;
            let time = clock.place(end, frames.len());
            let duration = frames.len() as i64 * TICKS_PER_SECOND / i64::from(SAMPLE_RATE);
            // Un vrai micro a toujours un souffle.
            if frames.as_flattened().iter().any(|sample| *sample != 0.0) {
                heard = Instant::now();
                if !works {
                    works = true;
                    take.report(session, None);
                }
            }
            let late = if microphone.is_treated() {
                0
            } else {
                studio.treat(session, &mut frames).unwrap_or(0)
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
        if heard.elapsed() > DEAF {
            let problem = anyhow!(
                "aucun son. S'il n'est pas coupé, autoriser Memento dans Réglages Système > Confidentialité et sécurité > Micro"
            );
            take.report(session, Some(&problem));
            println!("  micro muet : {blocks} blocs reçus, déjà entendu : {works}");
            // Un Mac surchargé ouvre parfois un micro qui reste muet : autant le rouvrir.
            return Ok(());
        }
        if Instant::now() >= next_check {
            next_check = Instant::now() + CHECK;
            if microphone.is_outdated() {
                return Ok(());
            }
        }
    }
    Ok(())
}
