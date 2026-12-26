//! Tampon circulaire sur disque.
//!
//! Les paquets encodés sont écrits dans des segments de quelques secondes. Un segment est
//! supprimé du disque quand plus personne ne le référence : un export en cours garde donc
//! les siens, même si le tampon a tourné entre-temps.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use parking_lot::Mutex;

use crate::config::ChannelId;
use crate::system::TICKS_PER_SECOND;

const SEGMENT_TICKS: i64 = 4 * TICKS_PER_SECOND;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Track {
    Video,
    System,
    Mic,
    /// Son d'une seule application, rangé dans son canal.
    App {
        channel: ChannelId,
        pid: u32,
    },
    /// La même chose, passée par les effets de Memento. `System` ne l'entend pas : le mixage
    /// doit l'ajouter.
    Processed {
        channel: ChannelId,
        pid: u32,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Packet {
    pub track: Track,
    /// Instant QPC, en unités de 100 ns.
    pub time: i64,
    pub duration: i64,
    pub key: bool,
    pub offset: u64,
    pub len: u32,
}

/// Paramètres du flux vidéo, nécessaires pour écrire le MP4.
#[derive(Clone, Debug)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

#[derive(Debug)]
pub struct Segment {
    pub path: PathBuf,
    pub packets: Vec<Packet>,
    bytes: u64,
}

impl Segment {
    #[cfg(test)]
    pub fn detached() -> Self {
        Self {
            path: PathBuf::from("segment-inexistant"),
            packets: Vec::new(),
            bytes: 0,
        }
    }

    fn first_key(&self) -> Option<i64> {
        self.packets
            .iter()
            .find(|p| p.track == Track::Video && p.key)
            .map(|p| p.time)
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        // Au pire, clean_leftovers le supprimera au prochain démarrage.
        let _ = std::fs::remove_file(&self.path);
    }
}

struct OpenSegment {
    writer: BufWriter<File>,
    segment: Segment,
}

struct Inner {
    dir: PathBuf,
    next_index: u64,
    retention: i64,
    closed: VecDeque<Arc<Segment>>,
    open: Option<OpenSegment>,
    format: Option<VideoFormat>,
    newest_video: Option<i64>,
}

pub struct Store {
    inner: Mutex<Inner>,
}

/// Copie figée du tampon, lisible pendant que la capture continue.
pub struct Snapshot {
    pub segments: Vec<Arc<Segment>>,
    pub format: VideoFormat,
}

/// Supprime les segments laissés par un arrêt brutal.
pub fn clean_leftovers(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "seg") {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Store {
    pub fn create(dir: &Path, retention: Duration) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("création du tampon {}", dir.display()))?;
        Ok(Self {
            inner: Mutex::new(Inner {
                dir: dir.to_owned(),
                next_index: 0,
                retention: to_ticks(retention),
                closed: VecDeque::new(),
                open: None,
                format: None,
                newest_video: None,
            }),
        })
    }

    pub fn set_format(&self, format: VideoFormat) {
        self.inner.lock().format = Some(format);
    }

    pub fn set_retention(&self, retention: Duration) {
        let mut inner = self.inner.lock();
        inner.retention = to_ticks(retention);
        inner.evict();
    }

    pub fn push(
        &self,
        track: Track,
        time: i64,
        duration: i64,
        key: bool,
        data: &[u8],
    ) -> Result<()> {
        let mut inner = self.inner.lock();
        // On ne coupe que sur une image clé, pour que chaque segment commence proprement.
        let due = inner.open.as_ref().is_some_and(|open| {
            let started = open.segment.packets.first().map_or(time, |p| p.time);
            time - started >= SEGMENT_TICKS
        });
        if due && track == Track::Video && key {
            inner.rotate()?;
            inner.evict();
        }
        let open = inner.open_segment()?;
        open.writer
            .write_all(data)
            .context("écriture du tampon (disque plein ?)")?;
        open.segment.packets.push(Packet {
            track,
            time,
            duration,
            key,
            offset: open.segment.bytes,
            len: u32::try_from(data.len()).context("paquet trop volumineux")?,
        });
        open.segment.bytes += data.len() as u64;
        if track == Track::Video {
            inner.newest_video = Some(time + duration);
        }
        Ok(())
    }

    /// Durée disponible pour un clip et place occupée sur le disque.
    pub fn usage(&self) -> (Duration, u64) {
        let inner = self.inner.lock();
        let open = inner.open.as_ref().map(|o| &o.segment);
        let segments = || inner.closed.iter().map(Arc::as_ref).chain(open);
        let bytes = segments().map(|s| s.bytes).sum();
        let oldest = segments().find_map(Segment::first_key);
        let ticks = match (oldest, inner.newest_video) {
            (Some(oldest), Some(newest)) => (newest - oldest).clamp(0, inner.retention),
            _ => 0,
        };
        (Duration::from_nanos(ticks as u64 * 100), bytes)
    }

    /// `None` tant qu'aucune image n'a été encodée.
    pub fn snapshot(&self) -> Result<Option<Snapshot>> {
        let mut inner = self.inner.lock();
        inner.rotate()?;
        let Some(format) = inner.format.clone() else {
            return Ok(None);
        };
        if inner.newest_video.is_none() {
            return Ok(None);
        }
        Ok(Some(Snapshot {
            segments: inner.closed.iter().cloned().collect(),
            format,
        }))
    }
}

impl Inner {
    fn open_segment(&mut self) -> Result<&mut OpenSegment> {
        if self.open.is_none() {
            let name = format!("{}-{:08}.seg", std::process::id(), self.next_index);
            let path = self.dir.join(name);
            self.next_index += 1;
            let file = File::create(&path)
                .with_context(|| format!("création du segment {}", path.display()))?;
            self.open = Some(OpenSegment {
                writer: BufWriter::with_capacity(1 << 20, file),
                segment: Segment {
                    path,
                    packets: Vec::with_capacity(1024),
                    bytes: 0,
                },
            });
        }
        Ok(self.open.as_mut().expect("segment ouvert juste au-dessus"))
    }

    fn rotate(&mut self) -> Result<()> {
        if let Some(mut open) = self.open.take() {
            open.writer
                .flush()
                .context("écriture du tampon (disque plein ?)")?;
            // Fermé avant le segment : Windows refuse de supprimer un fichier ouvert.
            drop(open.writer);
            self.closed.push_back(Arc::new(open.segment));
        }
        Ok(())
    }

    /// Retire les segments devenus inutiles : le suivant suffit à couvrir la durée voulue.
    fn evict(&mut self) {
        let Some(newest) = self.newest_video else {
            return;
        };
        let oldest_needed = newest - self.retention;
        while let Some(next) = self.closed.get(1) {
            if next.first_key().is_some_and(|key| key <= oldest_needed) {
                self.closed.pop_front();
            } else {
                break;
            }
        }
    }
}

fn to_ticks(duration: Duration) -> i64 {
    i64::try_from(duration.as_nanos() / 100).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("memento-test-{}-{name}", std::process::id()));
            Self(dir)
        }

        fn segments(&self) -> usize {
            std::fs::read_dir(&self.0).map_or(0, |d| d.count())
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Une image clé par seconde, une image par demi-seconde.
    fn feed(store: &Store, from: i64, to: i64) {
        store.set_format(VideoFormat {
            width: 16,
            height: 16,
            fps: 2,
            bitrate: 1,
        });
        for half in from * 2..to * 2 {
            let time = half * TICKS_PER_SECOND / 2;
            store
                .push(
                    Track::Video,
                    time,
                    TICKS_PER_SECOND / 2,
                    half % 2 == 0,
                    &[7; 10],
                )
                .expect("écriture dans un dossier temporaire");
        }
    }

    #[test]
    fn buffer_keeps_only_the_requested_duration() {
        let dir = TempDir::new("retention");
        let store = Store::create(&dir.0, Duration::from_secs(10)).expect("dossier temporaire");
        feed(&store, 0, 60);
        let (buffered, _) = store.usage();
        assert_eq!(buffered, Duration::from_secs(10));
        assert!(dir.segments() <= 5, "{} segments", dir.segments());

        let snapshot = store
            .snapshot()
            .expect("lecture")
            .expect("images présentes");
        let oldest = snapshot.segments[0].first_key().expect("image clé");
        assert!(oldest <= 50 * TICKS_PER_SECOND);
    }

    #[test]
    fn snapshot_survives_eviction_then_frees_the_disk() {
        let dir = TempDir::new("snapshot");
        let store = Store::create(&dir.0, Duration::from_secs(8)).expect("dossier temporaire");
        feed(&store, 0, 20);
        let snapshot = store
            .snapshot()
            .expect("lecture")
            .expect("images présentes");
        let held = snapshot.segments[0].path.clone();
        feed(&store, 20, 60);
        assert!(held.exists(), "un export doit pouvoir finir sa lecture");
        drop(snapshot);
        assert!(!held.exists(), "le segment doit être supprimé ensuite");
    }

    #[test]
    fn dropping_the_store_removes_every_segment() {
        let dir = TempDir::new("drop");
        let store = Store::create(&dir.0, Duration::from_secs(8)).expect("dossier temporaire");
        feed(&store, 0, 20);
        drop(store);
        assert_eq!(dir.segments(), 0);
    }
}
