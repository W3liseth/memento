//! Fichiers sur macOS et Linux, par les outils du bureau.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};

use super::{Clip, LocalTime, Picture, THUMBNAIL_SIZE};
use crate::media::mp4::{Kind, Movie};
use crate::media::picture::Film;
use crate::system::{TICKS_PER_SECOND, unavailable};

/// Rien à préparer sur le thread de la bibliothèque.
pub(super) struct Shell;

impl Shell {
    pub fn start() -> Self {
        Self
    }
}

pub(super) fn local_time(time: SystemTime) -> LocalTime {
    let unix = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = unix.as_secs() as libc::time_t;
    // SAFETY: `tm` ne contient que des nombres et un pointeur, valides à zéro ; localtime_r ne lit
    // et n'écrit que ces deux variables locales.
    let local = unsafe {
        let mut local: libc::tm = std::mem::zeroed();
        libc::localtime_r(&seconds, &mut local);
        local
    };
    LocalTime {
        year: local.tm_year + 1900,
        month: local.tm_mon as u32 + 1,
        day: local.tm_mday as u32,
        hour: local.tm_hour as u32,
        minute: local.tm_min as u32,
        second: local.tm_sec as u32,
    }
}

/// Le disque peut distinguer la casse ou non : seul le numéro du fichier fait foi.
pub(super) fn is_same_file(a: &Path, b: &Path) -> bool {
    let identity = |path: &Path| std::fs::metadata(path).map(|m| (m.dev(), m.ino()));
    matches!((identity(a), identity(b)), (Ok(a), Ok(b)) if a == b)
}

/// Complète un clip avec sa durée et son format, lus dans le fichier.
pub(super) fn read_video(path: &Path, clip: &mut Clip) {
    let Ok(movie) = Movie::open(path) else { return };
    let Some(track) = movie.video() else { return };
    clip.seconds = track.to_ticks(track.end) as f64 / TICKS_PER_SECOND as f64;
    if let Kind::Video { width, height } = track.kind {
        (clip.width, clip.height) = (width, height);
    }
    if clip.seconds > 0.0 {
        clip.fps = (track.samples.len() as f64 / clip.seconds).round() as u32;
    }
}

pub(super) fn thumbnail(path: &Path) -> Result<Picture> {
    let movie = Movie::open(path)?;
    let mut film = Film::open(path, &movie)?;
    let middle = movie
        .video()
        .map_or(0, |track| track.to_ticks(track.end) / 2);
    film.seek_key(middle)?.context("clip sans image")?;
    let (width, height) = THUMBNAIL_SIZE;
    let picture = film.picture((width as u32, height as u32))?;
    Ok(Picture {
        width: picture.width as usize,
        height: picture.height as usize,
        rgba: picture.rgba,
    })
}

pub(super) fn icon(_path: &Path) -> Result<Picture> {
    Err(unavailable("Icônes d'applications"))
}

thread_local! {
    /// Sous Linux, le presse-papiers se vide si celui qui l'a rempli disparaît.
    static CLIPBOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) };
}

pub(super) fn copy_file(path: &Path) -> Result<()> {
    CLIPBOARD.with_borrow_mut(|slot| {
        let clipboard = match slot {
            Some(clipboard) => clipboard,
            None => slot.insert(arboard::Clipboard::new().context("presse-papiers absent")?),
        };
        let copied = clipboard.set().file_list(&[path]);
        copied.context("presse-papiers occupé")
    })
}

#[cfg(target_os = "macos")]
pub(super) fn trash(path: &Path) -> Result<()> {
    // Le chemin passe en argument : il n'est jamais lu comme du script.
    let script =
        "on run argv\ntell application \"Finder\" to delete POSIX file (item 1 of argv)\nend run";
    run(
        "osascript",
        [OsStr::new("-e"), script.as_ref(), path.as_ref()],
    )
}

#[cfg(not(target_os = "macos"))]
pub(super) fn trash(path: &Path) -> Result<()> {
    run(
        "gio",
        [OsStr::new("trash"), OsStr::new("--"), path.as_ref()],
    )
}

/// Programme qui ouvre un fichier avec l'application prévue pour lui.
const OPENER: &str = if cfg!(target_os = "macos") {
    "open"
} else {
    "xdg-open"
};

pub(super) fn open(path: &Path) -> Result<()> {
    run(OPENER, [path])
}

#[cfg(target_os = "macos")]
pub(super) fn reveal(path: &Path) -> Result<()> {
    if path.is_dir() {
        return open(path);
    }
    run(OPENER, [OsStr::new("-R"), path.as_ref()])
}

/// Il n'existe pas de commande commune à tous les bureaux pour sélectionner un fichier.
#[cfg(not(target_os = "macos"))]
pub(super) fn reveal(path: &Path) -> Result<()> {
    let folder = path.parent().filter(|_| !path.is_dir());
    open(folder.unwrap_or(path))
}

fn run<A: AsRef<OsStr>>(program: &str, arguments: impl IntoIterator<Item = A>) -> Result<()> {
    let output = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("« {program} » est introuvable"))?;
    if !output.status.success() {
        let reason = String::from_utf8_lossy(&output.stderr);
        bail!("{program} : {}", reason.trim());
    }
    Ok(())
}

pub(super) fn pick_folder() -> Result<PathBuf> {
    // Seule la version asynchrone accepte d'être appelée hors du thread principal de macOS.
    let chosen = pollster::block_on(rfd::AsyncFileDialog::new().pick_folder());
    Ok(chosen.context("aucun dossier choisi")?.path().to_owned())
}
