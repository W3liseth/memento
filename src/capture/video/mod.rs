//! Filme la source choisie et l'encode à cadence fixe.
//!
//! Chaque système fournit trois pièces : `Studio`, ce qu'elles partagent ; `Grabber`, qui filme
//! une cible ; `Recorder`, qui met à la bonne taille et encode.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

#[cfg(target_os = "linux")]
pub(crate) use self::linux::forget_choice;
#[cfg(target_os = "linux")]
use self::linux::{Grabber, Recorder, Studio};
#[cfg(target_os = "macos")]
pub(super) use self::macos::Stopped;
#[cfg(target_os = "macos")]
use self::macos::{Grabber, Recorder, Studio};
#[cfg(windows)]
use self::windows::{Grabber, Recorder, Studio};
use super::sources::{self, Resolved, Target};
use super::store::{Track, VideoFormat};
use super::{LiveInfo, Session, sleep_until};
use crate::config::Source;
use crate::system::{MediaSession, TICKS_PER_SECOND, now_ticks};

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(8);
/// Un jeu fermé laisse le temps de clipper sa fin, ou de rouvrir sa fenêtre s'il change
/// d'affichage.
const FAREWELL: Duration = Duration::from_secs(10);

/// Image encodée, en Annex B.
struct Encoded<'a> {
    data: &'a [u8],
    time: i64,
    duration: i64,
    key: bool,
}

/// Reçoit les images encodées, dans l'ordre.
type Sink<'a> = dyn FnMut(Encoded<'_>) -> Result<()> + 'a;

/// Rectangle non vide, en pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
}

pub(super) fn run(session: &Session) -> Result<()> {
    let _codecs = MediaSession::start()?;
    let config = &session.config;
    let studio = Studio::open()?;
    let follows_game = config.source == Source::Auto;
    let known = session.game.lock().clone();
    let mut resolved = match sources::resolve(&config.source, known.as_ref(), &session.roster) {
        Ok(resolved) => resolved,
        // Fermé pendant le démarrage : le superviseur attend le suivant.
        Err(_) if follows_game => {
            session.game_over.store(true, Ordering::Relaxed);
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let stopping = || session.is_stopping();
    let open = |target| Grabber::open(&studio, target, config, &stopping);
    let Some(mut grabber) = open(resolved.target)? else {
        return Ok(());
    };

    // Un jeu s'ouvre souvent dans une petite fenêtre avant de prendre tout l'écran.
    let screen = match resolved.target {
        Target::Window(handle) if follows_game => sources::screen_size(handle),
        _ => None,
    };
    let source_size = screen.unwrap_or_else(|| grabber.size());
    let (width, height) = config.resolution.output_size(source_size);
    let format = VideoFormat {
        width,
        height,
        fps: config.fps,
        bitrate: config.quality.bitrate(width, height, config.fps),
    };
    let mut recorder = Recorder::open(&studio, &format)?;
    grabber.aim((width, height))?;
    session.store.set_format(format);

    let mut live = LiveInfo {
        source: resolved.label.clone(),
        process: resolved.process.clone(),
        encoder: recorder.name().to_owned(),
        width,
        height,
        fps: config.fps,
    };
    let mut subject = Subject::default();
    subject.update(session, &resolved);
    if follows_game {
        *session.game.lock() = Some(resolved.clone());
    }
    let mut closed_since = None;

    let interval = Duration::from_secs(1) / config.fps;
    let frame_ticks = TICKS_PER_SECOND / i64::from(config.fps);
    let started = Instant::now();
    let origin = now_ticks();
    let mut frame_index = 0u64;
    let mut has_picture = false;
    let mut second = Instant::now();
    let mut encoded = 0u32;
    // Mesure provisoire.
    let (mut turns, mut late, mut fresh, mut refused) = (0u32, 0u128, 0u32, 0u32);
    let mut worst = [Duration::ZERO; 3];
    let mut lag = (Duration::ZERO, Duration::ZERO);

    while !session.is_stopping() {
        let due = started + Duration::from_secs(frame_index) / config.fps;
        sleep_until(due);
        // En retard de plus d'une image : on saute les échéances passées au lieu d'accélérer.
        let asleep = due.elapsed();
        lag = (lag.0 + asleep, lag.1.max(asleep));
        let behind = due.elapsed().as_nanos() / interval.as_nanos();
        frame_index += behind as u64;
        (turns, late) = (turns + 1, late + behind);
        let step = Instant::now();
        let time = origin + (frame_index as i64) * TICKS_PER_SECOND / i64::from(config.fps);
        frame_index += 1;

        let mut store = |frame: Encoded<'_>| {
            encoded += 1;
            session.store.push(
                Track::Video,
                frame.time,
                frame.duration,
                frame.key,
                frame.data,
            )
        };
        recorder.pump(&mut store)?;
        worst[0] = worst[0].max(step.elapsed());
        let step = Instant::now();

        if recorder.is_ready()
            && let Some(frame) = grabber.latest(&studio)?
        {
            recorder.load(frame)?;
            has_picture = true;
            fresh += 1;
        }
        worst[1] = worst[1].max(step.elapsed());
        if has_picture {
            // L'encodeur vient parfois de libérer une place : on lui laisse une demi-image.
            let patience = Instant::now() + interval / 2;
            while !recorder.is_ready() && Instant::now() < patience {
                std::thread::sleep(Duration::from_millis(1));
                recorder.pump(&mut store)?;
            }
            if recorder.is_ready() {
                let step = Instant::now();
                recorder.submit(time, frame_ticks, &mut store)?;
                worst[2] = worst[2].max(step.elapsed());
            } else {
                refused += 1;
            }
            if session.live.lock().is_none() {
                *session.live.lock() = Some(live.clone());
            }
        } else if started.elapsed() > FIRST_FRAME_TIMEOUT {
            bail!("aucune image reçue de « {} »", resolved.label);
        }

        if second.elapsed() >= Duration::from_secs(1) {
            let rate = f64::from(encoded) / second.elapsed().as_secs_f64();
            session
                .fps_milli
                .store((rate * 1000.0) as u32, Ordering::Relaxed);
            if cfg!(test) {
                eprintln!(
                    "MESURE {encoded} encodées, {turns} tours, {late} sautés, {fresh} neuves, {refused} refusées, pire {worst:?}, réveil en retard de {:?} (pire {:?})",
                    lag.0 / turns.max(1),
                    lag.1
                );
            }
            (turns, late, fresh, refused, worst) = (0, 0, 0, 0, [Duration::ZERO; 3]);
            lag = (Duration::ZERO, Duration::ZERO);
            encoded = 0;
            second = Instant::now();

            let next = sources::resolve(&config.source, Some(&resolved), &session.roster);
            if next.is_ok() {
                closed_since = None;
            } else if follows_game
                && closed_since.get_or_insert_with(Instant::now).elapsed() >= FAREWELL
            {
                session.game_over.store(true, Ordering::Relaxed);
                return Ok(());
            }
            if let Ok(next) = next
                && (next.target != resolved.target || grabber.is_closed())
                // La fenêtre peut se fermer pendant l'ouverture : on réessaiera.
                && let Ok(Some(mut opened)) = open(next.target)
                && opened.aim((width, height)).is_ok()
            {
                grabber = opened;
                resolved = next;
                live.source.clone_from(&resolved.label);
                live.process.clone_from(&resolved.process);
                if follows_game {
                    *session.game.lock() = Some(resolved.clone());
                }
                *session.live.lock() = Some(live.clone());
            }
            subject.update(session, &resolved);
        }
    }
    Ok(())
}

/// Nom sous lequel ranger un clip : le dernier jeu vu plein écran tant qu'il tourne encore.
#[derive(Default)]
struct Subject {
    window: Option<isize>,
}

impl Subject {
    fn update(&mut self, session: &Session, resolved: &Resolved) {
        let name = if let Target::Window(_) = resolved.target {
            Some(resolved.label.clone())
        } else if let Some(game) = sources::foreground_game(&session.roster) {
            if let Target::Window(window) = game.target {
                self.window = Some(window);
            }
            Some(game.label)
        } else if self.window.is_some_and(sources::window_exists) {
            return;
        } else {
            self.window = None;
            None
        };
        *session.subject.lock() = name;
    }
}

/// Plus grand rectangle centré qui garde les proportions, aligné sur des pixels pairs (NV12).
#[cfg(not(target_os = "macos"))]
fn letterbox(source: (u32, u32), target: (u32, u32)) -> Area {
    let scale =
        (f64::from(target.0) / f64::from(source.0)).min(f64::from(target.1) / f64::from(source.1));
    let fit = |length: u32, limit: u32| {
        let scaled = (f64::from(length) * scale).round() as u32;
        // Un écart d'un ou deux pixels vient de l'arrondi : on remplit plutôt que de border.
        if limit.saturating_sub(scaled) <= 2 {
            limit
        } else {
            scaled.max(2) & !1
        }
    };
    let (width, height) = (fit(source.0, target.0), fit(source.1, target.1));
    Area {
        left: ((target.0 - width) / 2) & !1,
        top: ((target.1 - height) / 2) & !1,
        width,
        height,
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;

    fn edges(source: (u32, u32), target: (u32, u32)) -> [u32; 4] {
        let area = letterbox(source, target);
        [area.left, area.top, area.width, area.height]
    }

    #[test]
    fn same_aspect_ratio_fills_the_picture() {
        assert_eq!(edges((2560, 1440), (1920, 1080)), [0, 0, 1920, 1080]);
        assert_eq!(edges((1367, 769), (1366, 768)), [0, 0, 1366, 768]);
    }

    #[test]
    fn other_aspect_ratios_are_centered() {
        assert_eq!(edges((1440, 1080), (1920, 1080)), [240, 0, 1440, 1080]);
        assert_eq!(edges((3440, 1440), (1920, 1080)), [0, 138, 1920, 804]);
    }
}
