//! Aperçu d'un clip pour la frise : forme d'onde de chaque piste et pellicule d'images.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use parking_lot::Mutex;

use super::SAMPLE_RATE;
use super::mp4::Movie;
use super::picture::{Film, Picture};
use super::sound::{Layout, PEAK_FRAMES, Stream};
use crate::system::{MediaSession, TICKS_PER_SECOND};

/// Images de la pellicule, réparties sur la durée du clip.
pub(crate) const STRIP: usize = 16;
const STRIP_BOUNDS: (u32, u32) = (192, 108);
/// Paquets relevés entre deux publications.
const BATCH: usize = 256;

pub(crate) struct Survey {
    /// Crête de chaque paquet audio, piste par piste. Se remplit au fil de l'analyse.
    pub peaks: Vec<Mutex<Vec<f32>>>,
    /// Images prêtes et pas encore reprises par l'interface.
    pub strip: Mutex<Vec<(usize, Picture)>>,
    cancelled: AtomicBool,
}

impl Survey {
    pub fn start(
        path: &Path,
        movie: &Arc<Movie>,
        duration: i64,
        wake: &Arc<dyn Fn() + Send + Sync>,
    ) -> Arc<Self> {
        let stems = Layout::of(movie).stems.len();
        let survey = Arc::new(Self {
            peaks: (0..stems).map(|_| Mutex::default()).collect(),
            strip: Mutex::default(),
            cancelled: AtomicBool::new(false),
        });
        // `None` : la pellicule ; sinon l'indice d'une piste.
        for job in std::iter::once(None).chain((0..stems).map(Some)) {
            let (survey, path) = (Arc::clone(&survey), path.to_owned());
            let (movie, wake) = (Arc::clone(movie), Arc::clone(wake));
            // L'aperçu est un confort : sans lui, la frise reste utilisable.
            let _ = std::thread::Builder::new()
                .name("apercu".into())
                .spawn(move || {
                    let Ok(_codecs) = MediaSession::start() else {
                        return;
                    };
                    let _ = match job {
                        None => survey.draw_strip(&path, &movie, duration, &*wake),
                        Some(index) => survey.measure(&path, &movie, index, &*wake),
                    };
                });
        }
        survey
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    fn measure(&self, path: &Path, movie: &Movie, index: usize, wake: &dyn Fn()) -> Result<()> {
        let mut stream = Stream::open(path, Layout::of(movie).stems[index])?;
        let mut batch = Vec::with_capacity(BATCH);
        self.peaks[index].lock().reserve(stream.packets());
        while !self.cancelled.load(Ordering::Relaxed) {
            let peak = stream.next_peak()?;
            batch.extend(peak);
            if batch.len() == BATCH || peak.is_none() {
                self.peaks[index].lock().append(&mut batch);
                wake();
            }
            if peak.is_none() {
                break;
            }
        }
        Ok(())
    }

    fn draw_strip(&self, path: &Path, movie: &Movie, duration: i64, wake: &dyn Fn()) -> Result<()> {
        let mut film = Film::open(path, movie)?;
        for index in 0..STRIP {
            if self.cancelled.load(Ordering::Relaxed) {
                break;
            }
            let middle = duration * (2 * index as i64 + 1) / (2 * STRIP as i64);
            if film.seek_key(middle)?.is_some() {
                let picture = film.picture(STRIP_BOUNDS)?;
                self.strip.lock().push((index, picture));
                wake();
            }
        }
        Ok(())
    }

    /// Crête d'une piste entre deux instants du film.
    pub fn peak(peaks: &[f32], from: i64, to: i64) -> f32 {
        let index = |ticks: i64| {
            let frame =
                ticks.max(0) as i128 * i128::from(SAMPLE_RATE) / i128::from(TICKS_PER_SECOND);
            frame as usize / PEAK_FRAMES
        };
        let from = index(from).min(peaks.len());
        let to = (index(to) + 1).clamp(from, peaks.len());
        peaks[from..to].iter().copied().fold(0.0, f32::max)
    }
}
