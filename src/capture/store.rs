//! Tampon circulaire sur disque.
//!
//! Les paquets encodés sont écrits dans des segments de quelques secondes. Un segment est
//! supprimé du disque quand plus personne ne le référence : un export en cours garde donc
//! les siens, même si le tampon a tourné entre-temps.
//!
//! Un thread à part touche seul au disque. Ceux qui filment et écoutent n'attendent jamais : un
//! disque occupé, par un jeu qui charge ou un clip qui s'écrit, trouerait l'image et le son.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use parking_lot::{Condvar, Mutex};

use crate::config::ChannelId;
use crate::system::TICKS_PER_SECOND;

const SEGMENT_TICKS: i64 = 4 * TICKS_PER_SECOND;
/// Octets gardés en mémoire quand le disque ne suit pas : une dizaine de secondes au débit
/// usuel. Au-delà, l'image attend ; le son, bien plus léger, jamais.
const MOST_WAITING: usize = 256 << 20;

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

/// Travail du thread d'écriture, dans l'ordre.
enum Task {
    Open(PathBuf),
    Write(Vec<u8>),
    Close,
    /// Un segment à supprimer, si aucun export ne le lit.
    Discard(Arc<Segment>),
    /// Prévient que tout ce qui précède est écrit.
    Report(Sender<()>),
}

/// Ce que le thread d'écriture partage avec les autres.
#[derive(Default)]
struct Progress {
    waiting: Mutex<usize>,
    advanced: Condvar,
    failure: Mutex<Option<String>>,
}

impl Progress {
    fn check(&self) -> Result<()> {
        match &*self.failure.lock() {
            Some(problem) => bail!("{problem}"),
            None => Ok(()),
        }
    }
}

struct Inner {
    dir: PathBuf,
    next_index: u64,
    retention: i64,
    closed: VecDeque<Arc<Segment>>,
    open: Option<Segment>,
    format: Option<VideoFormat>,
    newest_video: Option<i64>,
    /// `None` seulement pendant la fermeture.
    tasks: Option<Sender<Task>>,
}

pub struct Store {
    inner: Mutex<Inner>,
    progress: Arc<Progress>,
    writer: Option<JoinHandle<()>>,
}

impl Drop for Store {
    fn drop(&mut self) {
        // Le dernier fichier est fermé avant que son segment ne le supprime.
        self.inner.lock().tasks = None;
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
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
        let (tasks, work) = mpsc::channel();
        let progress = Arc::new(Progress::default());
        let shared = Arc::clone(&progress);
        let writer = std::thread::Builder::new()
            .name("tampon".into())
            .spawn(move || write(&work, &shared))
            .context("démarrage du tampon")?;
        Ok(Self {
            inner: Mutex::new(Inner {
                dir: dir.to_owned(),
                next_index: 0,
                retention: to_ticks(retention),
                closed: VecDeque::new(),
                open: None,
                format: None,
                newest_video: None,
                tasks: Some(tasks),
            }),
            progress,
            writer: Some(writer),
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
        self.progress.check()?;
        if track == Track::Video {
            let mut waiting = self.progress.waiting.lock();
            while *waiting > MOST_WAITING {
                self.progress.advanced.wait(&mut waiting);
            }
        }
        let len = u32::try_from(data.len()).context("paquet trop volumineux")?;
        let bytes = data.to_vec();
        let mut inner = self.inner.lock();
        // On ne coupe que sur une image clé, pour que chaque segment commence proprement.
        let due = inner.open.as_ref().is_some_and(|open| {
            let started = open.packets.first().map_or(time, |p| p.time);
            time - started >= SEGMENT_TICKS
        });
        if due && track == Track::Video && key {
            inner.rotate();
            inner.evict();
        }
        let open = inner.open_segment();
        open.packets.push(Packet {
            track,
            time,
            duration,
            key,
            offset: open.bytes,
            len,
        });
        open.bytes += u64::from(len);
        *self.progress.waiting.lock() += bytes.len();
        inner.order(Task::Write(bytes));
        if track == Track::Video {
            inner.newest_video = Some(time + duration);
        }
        Ok(())
    }

    /// Durée disponible pour un clip et place occupée sur le disque.
    pub fn usage(&self) -> (Duration, u64) {
        let inner = self.inner.lock();
        let segments = || inner.closed.iter().map(Arc::as_ref).chain(&inner.open);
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
        let (done, written) = mpsc::channel();
        let snapshot = {
            let mut inner = self.inner.lock();
            let Some(format) = inner.format.clone() else {
                return Ok(None);
            };
            if inner.newest_video.is_none() {
                return Ok(None);
            }
            inner.rotate();
            inner.order(Task::Report(done));
            Snapshot {
                segments: inner.closed.iter().cloned().collect(),
                format,
            }
        };
        // Hors du verrou : la capture continue pendant que le disque finit.
        written
            .recv()
            .map_err(|_| anyhow!("écriture du tampon interrompue"))?;
        self.progress.check()?;
        Ok(Some(snapshot))
    }
}

/// Exécute les écritures jusqu'à la fermeture du tampon.
fn write(work: &Receiver<Task>, progress: &Progress) {
    let mut open: Option<BufWriter<File>> = None;
    for task in work {
        let size = if let Task::Write(data) = &task {
            data.len()
        } else {
            0
        };
        if let Err(e) = perform(task, &mut open) {
            progress
                .failure
                .lock()
                .get_or_insert_with(|| format!("{e:#}"));
        }
        if size > 0 {
            *progress.waiting.lock() -= size;
            progress.advanced.notify_all();
        }
    }
}

fn perform(task: Task, open: &mut Option<BufWriter<File>>) -> Result<()> {
    let full = "écriture du tampon (disque plein ?)";
    match task {
        Task::Open(path) => {
            let file = File::create(&path)
                .with_context(|| format!("création du segment {}", path.display()))?;
            *open = Some(BufWriter::with_capacity(1 << 20, file));
        }
        Task::Write(data) => {
            // Sans fichier, sa création a échoué : c'est déjà signalé.
            if let Some(file) = open {
                file.write_all(&data).context(full)?;
            }
        }
        Task::Close => {
            // Fermé avant d'être supprimé : Windows refuse de supprimer un fichier ouvert.
            if let Some(mut file) = open.take() {
                file.flush().context(full)?;
            }
        }
        Task::Discard(segment) => drop(segment),
        Task::Report(done) => {
            // Personne n'attend plus : rien à signaler.
            let _ = done.send(());
        }
    }
    Ok(())
}

impl Inner {
    /// Le thread d'écriture vit aussi longtemps que le tampon : l'envoi n'échoue pas.
    fn order(&self, task: Task) {
        if let Some(tasks) = &self.tasks {
            let _ = tasks.send(task);
        }
    }

    fn open_segment(&mut self) -> &mut Segment {
        if self.open.is_none() {
            let name = format!("{}-{:08}.seg", std::process::id(), self.next_index);
            let path = self.dir.join(name);
            self.next_index += 1;
            self.order(Task::Open(path.clone()));
            self.open = Some(Segment {
                path,
                packets: Vec::with_capacity(1024),
                bytes: 0,
            });
        }
        self.open.as_mut().expect("segment ouvert juste au-dessus")
    }

    fn rotate(&mut self) {
        if let Some(segment) = self.open.take() {
            self.order(Task::Close);
            self.closed.push_back(Arc::new(segment));
        }
    }

    /// Retire les segments devenus inutiles : le suivant suffit à couvrir la durée voulue.
    fn evict(&mut self) {
        let Some(newest) = self.newest_video else {
            return;
        };
        let oldest_needed = newest - self.retention;
        while let Some(next) = self.closed.get(1) {
            if next.first_key().is_some_and(|key| key <= oldest_needed) {
                if let Some(old) = self.closed.pop_front() {
                    self.order(Task::Discard(old));
                }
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

    /// Laisse le thread d'écriture finir ce qu'on lui a demandé.
    fn settle(store: &Store) {
        drop(store.snapshot().expect("écriture"));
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
        settle(&store);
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
        settle(&store);
        assert!(held.exists(), "un export doit pouvoir finir sa lecture");
        drop(snapshot);
        assert!(!held.exists(), "le segment doit être supprimé ensuite");
    }

    #[test]
    fn a_snapshot_is_entirely_on_the_disk() {
        let dir = TempDir::new("complet");
        let store = Store::create(&dir.0, Duration::from_secs(30)).expect("dossier temporaire");
        feed(&store, 0, 20);
        let snapshot = store
            .snapshot()
            .expect("lecture")
            .expect("images présentes");
        for segment in &snapshot.segments {
            let written = std::fs::metadata(&segment.path).expect("segment").len();
            assert_eq!(written, segment.bytes);
        }
    }

    #[test]
    fn a_disk_failure_is_reported() {
        let dir = TempDir::new("panne");
        let store = Store::create(&dir.0, Duration::from_secs(30)).expect("dossier temporaire");
        std::fs::remove_dir_all(&dir.0).expect("dossier retiré");
        store
            .push(Track::Mic, 0, 1, false, &[1])
            .expect("mis en file");
        let refused = (0..200).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            store.push(Track::Mic, 0, 1, false, &[1]).is_err()
        });
        assert!(refused, "la panne doit arrêter l'enregistrement");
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
