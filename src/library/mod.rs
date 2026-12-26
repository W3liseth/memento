//! Bibliothèque de clips : inventaire du dossier, vignettes et opérations sur les fichiers.
//!
//! Tout passe par un thread unique : le shell de Windows peut prendre des centaines de
//! millisecondes, ce que l'interface ne doit jamais attendre.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};

#[cfg(unix)]
use self::unix as os;
#[cfg(windows)]
use self::windows as os;

pub const THUMBNAIL_SIZE: (i32, i32) = (480, 270);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

impl Clip {
    /// Titre à montrer : le nom donné par l'utilisateur, ou le jeu si le nom est automatique.
    pub fn heading(&self) -> Cow<'_, str> {
        match self.title.strip_prefix(self.game.as_str()) {
            Some(stamp) if is_stamp(stamp) && stamp.contains("(coupe)") => {
                Cow::Owned(format!("{} (coupe)", self.game))
            }
            Some(stamp) if is_stamp(stamp) => Cow::Borrowed(&self.game),
            _ => Cow::Borrowed(&self.title),
        }
    }

    /// Ce que l'on sait d'un clip par son seul fichier, sans ouvrir la vidéo.
    pub fn at(path: &Path) -> Self {
        let name = |path: Option<&std::ffi::OsStr>| {
            path.map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let meta = std::fs::metadata(path).ok();
        let modified = meta.as_ref().and_then(|m| m.modified().ok());
        Self {
            path: path.to_owned(),
            title: name(path.file_stem()),
            game: name(path.parent().and_then(Path::file_name)),
            modified: os::local_time(modified.unwrap_or(SystemTime::UNIX_EPOCH)),
            bytes: meta.map_or(0, |m| m.len()),
            seconds: 0.0,
            width: 0,
            height: 0,
            fps: 0,
        }
    }
}

/// Reconnaît ` AAAA-MM-JJ HHhMMmSS`, ajouté par l'export au nom du jeu.
fn is_stamp(text: &str) -> bool {
    const MODEL: &[u8] = b" 0000-00-00 00h00m00";
    // Un doublon dans la même seconde reçoit un suffixe : « … (2) ».
    let stamp = text.split_once(" (").map_or(text, |(stamp, _)| stamp);
    stamp.len() == MODEL.len()
        && stamp.bytes().zip(MODEL).all(|(byte, model)| match model {
            b'0' => byte.is_ascii_digit(),
            other => byte == *other,
        })
}

impl LocalTime {
    pub fn now() -> Self {
        os::local_time(SystemTime::now())
    }

    /// Numéro du jour depuis une origine fixe : deux jours consécutifs diffèrent de 1.
    pub fn day_number(&self) -> i64 {
        // Algorithme « days from civil » de Howard Hinnant.
        let year = i64::from(self.year) - i64::from(self.month <= 2);
        let era = year.div_euclid(400);
        let year_of_era = year.rem_euclid(400);
        let month = (i64::from(self.month) + 9) % 12;
        let day_of_year = (153 * month + 2) / 5 + i64::from(self.day) - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        era * 146_097 + day_of_era
    }

    /// « Aujourd'hui », « Hier » ou « Samedi 12 décembre ».
    pub fn day_label(&self, today: &Self) -> String {
        const DAYS: [&str; 7] = [
            "Mercredi", "Jeudi", "Vendredi", "Samedi", "Dimanche", "Lundi", "Mardi",
        ];
        const MONTHS: [&str; 12] = [
            "janvier",
            "février",
            "mars",
            "avril",
            "mai",
            "juin",
            "juillet",
            "août",
            "septembre",
            "octobre",
            "novembre",
            "décembre",
        ];
        match today.day_number() - self.day_number() {
            0 => return "Aujourd'hui".to_owned(),
            1 => return "Hier".to_owned(),
            _ => {}
        }
        let weekday = DAYS[self.day_number().rem_euclid(7) as usize];
        let month = MONTHS[(self.month.clamp(1, 12) - 1) as usize];
        if self.year == today.year {
            format!("{weekday} {} {month}", self.day)
        } else {
            format!("{weekday} {} {month} {}", self.day, self.year)
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    pub path: PathBuf,
    pub title: String,
    pub game: String,
    pub modified: LocalTime,
    pub bytes: u64,
    pub seconds: f64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

/// Image RGBA prémultipliée.
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

enum Request {
    Scan(PathBuf),
    Thumbnail(PathBuf),
    Icon(PathBuf),
    Trash(PathBuf),
    Rename(PathBuf, String),
    Open(PathBuf),
    Reveal(PathBuf),
    Copy(PathBuf),
}

pub enum Reply {
    Clips(Vec<Clip>),
    /// `None` : le système n'a pas d'image pour ce fichier.
    Picture(PathBuf, Option<Picture>),
    Trashed(PathBuf),
    Renamed(PathBuf, PathBuf),
    Copied,
    Failed(String),
}

pub struct Library {
    requests: Option<Sender<Request>>,
    replies: Receiver<Reply>,
    thread: Option<JoinHandle<()>>,
}

impl Library {
    pub fn spawn(wake: impl Fn() + Send + 'static) -> Result<Self> {
        let (requests, inbox) = mpsc::channel();
        let (outbox, replies) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("bibliotheque".into())
            .spawn(move || {
                let _shell = os::Shell::start();
                let mut known = HashMap::new();
                for request in inbox {
                    let reply = answer(request, &mut known);
                    if let Some(reply) = reply
                        && outbox.send(reply).is_err()
                    {
                        return;
                    }
                    wake();
                }
            })
            .context("démarrage de la bibliothèque")?;
        Ok(Self {
            requests: Some(requests),
            replies,
            thread: Some(thread),
        })
    }

    fn send(&self, request: Request) {
        if let Some(requests) = &self.requests {
            // Le thread ne s'arrête qu'à la destruction de Library.
            let _ = requests.send(request);
        }
    }

    pub fn poll(&self) -> Option<Reply> {
        self.replies.try_recv().ok()
    }

    pub fn scan(&self, dir: &Path) {
        self.send(Request::Scan(dir.to_owned()));
    }

    pub fn request_thumbnail(&self, path: &Path) {
        self.send(Request::Thumbnail(path.to_owned()));
    }

    pub fn request_icon(&self, path: &Path) {
        self.send(Request::Icon(path.to_owned()));
    }

    /// Met le clip à la corbeille du système.
    pub fn trash(&self, path: &Path) {
        self.send(Request::Trash(path.to_owned()));
    }

    pub fn rename(&self, path: &Path, title: &str) {
        self.send(Request::Rename(path.to_owned(), title.to_owned()));
    }

    pub fn open(&self, path: &Path) {
        self.send(Request::Open(path.to_owned()));
    }

    /// Copie le fichier lui-même dans le presse-papiers, comme le ferait l'explorateur.
    pub fn copy(&self, path: &Path) {
        self.send(Request::Copy(path.to_owned()));
    }

    pub fn reveal(&self, path: &Path) {
        self.send(Request::Reveal(path.to_owned()));
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // Fermer le canal termine la boucle du thread.
        self.requests = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

type Known = HashMap<PathBuf, (u64, SystemTime, Clip)>;

fn answer(request: Request, known: &mut Known) -> Option<Reply> {
    let failed = |action: &str, e: &anyhow::Error| Some(Reply::Failed(format!("{action} : {e:#}")));
    match request {
        Request::Scan(dir) => Some(Reply::Clips(scan(&dir, known))),
        Request::Thumbnail(path) => {
            let picture = os::thumbnail(&path).ok();
            Some(Reply::Picture(path, picture))
        }
        Request::Icon(path) => {
            let picture = os::icon(&path).ok();
            Some(Reply::Picture(path, picture))
        }
        Request::Trash(path) => match os::trash(&path) {
            Ok(()) => Some(Reply::Trashed(path)),
            Err(e) => failed("Suppression impossible", &e),
        },
        Request::Rename(path, title) => match rename(&path, &title) {
            Ok(target) => Some(Reply::Renamed(path, target)),
            Err(e) => failed("Renommage impossible", &e),
        },
        Request::Open(path) => os::open(&path)
            .err()
            .and_then(|e| failed("Ouverture impossible", &e)),
        Request::Reveal(path) => os::reveal(&path)
            .err()
            .and_then(|e| failed("Ouverture du dossier impossible", &e)),
        Request::Copy(path) => match os::copy_file(&path) {
            Ok(()) => Some(Reply::Copied),
            Err(e) => failed("Copie impossible", &e),
        },
    }
}

/// Clips du dossier et de ses sous-dossiers directs (un par jeu), du plus récent au plus ancien.
fn scan(dir: &Path, known: &mut Known) -> Vec<Clip> {
    let mut found = Known::new();
    let mut visit = |folder: &Path, game: &str| -> Vec<PathBuf> {
        let mut folders = Vec::new();
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                folders.push(path);
                continue;
            }
            if !path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
            {
                continue;
            }
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            // Lire les propriétés d'une vidéo est lent : on ne relit que les fichiers changés.
            let record = match known.remove(&path) {
                Some(record) if record.0 == meta.len() && record.1 == modified => record,
                _ => {
                    let clip = describe(&path, game, meta.len(), modified);
                    (meta.len(), modified, clip)
                }
            };
            found.insert(path, record);
        }
        folders
    };
    for folder in visit(dir, "Sans jeu") {
        let game = folder
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        visit(&folder, &game);
    }
    *known = found;
    let mut clips: Vec<(SystemTime, Clip)> =
        known.values().map(|(_, t, c)| (*t, c.clone())).collect();
    clips.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.path.cmp(&b.1.path)));
    clips.into_iter().map(|(_, clip)| clip).collect()
}

fn describe(path: &Path, game: &str, bytes: u64, modified: SystemTime) -> Clip {
    let mut clip = Clip {
        game: game.to_owned(),
        modified: os::local_time(modified),
        bytes,
        ..Clip::at(path)
    };
    os::read_video(path, &mut clip);
    clip
}

fn rename(path: &Path, title: &str) -> Result<PathBuf> {
    let title = title.trim();
    if title.is_empty() {
        bail!("le nom est vide");
    }
    let target = path.with_file_name(format!("{}.mp4", crate::capture::file_name(title)));
    if target == path {
        return Ok(target);
    }
    // Changer seulement la casse peut viser le même fichier : ce n'est alors pas un doublon.
    if target.exists() && !os::is_same_file(path, &target) {
        bail!("un clip porte déjà ce nom");
    }
    std::fs::rename(path, &target)?;
    Ok(target)
}

/// Ouvre le sélecteur de dossier sur son propre thread ; le canal se ferme si l'on annule.
pub fn pick_folder(wake: impl Fn() + Send + 'static) -> Receiver<PathBuf> {
    let (sender, receiver) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("choix-dossier".into())
        .spawn(move || {
            if let Ok(path) = os::pick_folder() {
                let _ = sender.send(path);
            }
            wake();
        });
    // Sans thread, `sender` est déjà détruit : l'appelant y voit une annulation.
    drop(spawned);
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(year: i32, month: u32, day: u32) -> LocalTime {
        LocalTime {
            year,
            month,
            day,
            ..LocalTime::default()
        }
    }

    #[test]
    fn day_labels_are_relative_then_absolute() {
        let today = date(2026, 12, 26);
        assert_eq!(today.day_label(&today), "Aujourd'hui");
        assert_eq!(date(2026, 12, 25).day_label(&today), "Hier");
        // Jours relevés sur un calendrier.
        assert_eq!(date(2026, 12, 12).day_label(&today), "Samedi 12 décembre");
        assert_eq!(date(2024, 2, 29).day_label(&today), "Jeudi 29 février 2024");
    }

    #[test]
    fn a_renamed_clip_never_replaces_another() {
        let dir = std::env::temp_dir().join(format!("memento-noms-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dossier");
        let write = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, name).expect("fichier");
            path
        };
        let (first, second) = (write("partie.mp4"), write("finale.mp4"));
        assert!(rename(&first, "finale").is_err());
        let recased = rename(&first, "Partie").expect("casse");
        assert_eq!(
            std::fs::read_to_string(&recased).expect("clip"),
            "partie.mp4"
        );
        // Sur un disque qui distingue la casse, « partie » est de nouveau un autre fichier.
        write("partie.mp4");
        let clash = rename(&second, "Partie");
        let kept = std::fs::read_to_string(&second).expect("clip");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(clash.is_err());
        assert_eq!(kept, "finale.mp4");
    }

    #[test]
    fn local_time_keeps_the_seconds_and_a_plausible_day() {
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_005);
        let local = os::local_time(time);
        // 14 novembre 2023, 22:13:25 UTC : le fuseau peut faire passer au lendemain.
        assert_eq!((local.year, local.month, local.second), (2023, 11, 25));
        assert!((14..=15).contains(&local.day));
    }

    #[test]
    fn yesterday_works_across_new_year() {
        assert_eq!(date(2026, 12, 31).day_label(&date(2027, 1, 1)), "Hier");
    }

    #[test]
    fn only_automatic_names_are_shortened_to_the_game() {
        assert!(is_stamp(" 2026-12-26 22h11m05"));
        assert!(is_stamp(" 2026-12-26 22h11m05 (2)"));
        assert!(!is_stamp(""));
        assert!(!is_stamp(" ace au stade 22h11m05"));
        assert!(!is_stamp(" 2026-12-26 22h11m05 finale"));
    }
}
