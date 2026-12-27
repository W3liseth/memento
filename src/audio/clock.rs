//! Instants d'un son enregistré.

use crate::media::SAMPLE_RATE;
use crate::system::{TICKS_PER_SECOND, now_ticks};

/// Date un son qui arrive par à-coups : les blocs se suivent, et leur horloge n'est recalée que
/// peu à peu sur celle de l'ordinateur.
#[derive(Default)]
pub(crate) struct Clock {
    /// Début du bloc suivant si rien ne manque.
    next: Option<i64>,
}

impl Clock {
    /// Écart au-delà duquel du son a manqué : la source s'était tue.
    const GAP: i64 = TICKS_PER_SECOND * 60 / 1000;
    /// Part de l'écart corrigée à chaque bloc.
    const STEP: i64 = 64;

    /// Instant où a commencé un bloc de `frames` trames qui vient d'arriver.
    pub fn stamp(&mut self, frames: usize) -> i64 {
        self.place(now_ticks(), frames)
    }

    /// De même, pour un bloc arrivé à l'instant `now`.
    pub fn place(&mut self, now: i64, frames: usize) -> i64 {
        let duration = frames as i64 * TICKS_PER_SECOND / i64::from(SAMPLE_RATE);
        let arrived = now - duration;
        let start = match self.next {
            Some(next) if (arrived - next).abs() < Self::GAP => {
                next + (arrived - next) / Self::STEP
            }
            _ => {
                if cfg!(test) && self.next.is_some() {
                    eprintln!("REPRISE {} ms", (arrived - self.next.unwrap_or(0)) / 10_000);
                }
                arrived
            }
        };
        self.next = Some(start + duration);
        start
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = TICKS_PER_SECOND / 1000;

    #[test]
    fn jitter_does_not_shake_the_clock() {
        let mut clock = Clock::default();
        let first = clock.place(100 * MS, 480);
        assert_eq!(first, 90 * MS);
        // Blocs de 10 ms qui arrivent avec jusqu'à 20 ms de retard.
        for block in 1..200i64 {
            let late = [0, 20, 5, 12][block as usize % 4] * MS;
            let start = clock.place((100 + block * 10) * MS + late, 480);
            let ideal = (90 + block * 10) * MS;
            assert!((start - ideal).abs() < 15 * MS, "bloc {block}");
        }
    }

    #[test]
    fn a_silence_restarts_the_clock() {
        let mut clock = Clock::default();
        clock.place(100 * MS, 480);
        assert_eq!(clock.place(900 * MS, 480), 890 * MS);
    }
}
