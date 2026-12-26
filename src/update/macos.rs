//! macOS : l'application est un dossier `Memento.app`, remplacé en entier.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};

pub(super) const PACKAGE: &str = "memento-macos.tar.gz";
/// Dossier de travail, à côté de l'application : le remplacement n'est alors qu'un renommage.
const WORK: &str = ".memento-maj";

pub(super) fn target() -> Result<PathBuf> {
    let program = std::env::current_exe().context("emplacement de Memento inconnu")?;
    let bundle = program
        .ancestors()
        .nth(3)
        .filter(|p| p.extension().is_some_and(|e| e == "app"))
        .context("seule l'application Memento.app se met à jour")?;
    // macOS lance d'un dossier provisoire, en lecture seule, une application pas encore rangée.
    let text = bundle.to_string_lossy();
    if text.contains("/AppTranslocation/") || text.starts_with("/Volumes/") {
        bail!("glisser d'abord Memento dans le dossier Applications, puis l'ouvrir de là");
    }
    Ok(bundle.to_owned())
}

pub(super) fn program(target: &Path) -> PathBuf {
    target.join("Contents/MacOS/memento")
}

fn work(target: &Path) -> PathBuf {
    target.with_file_name(WORK)
}

pub(super) fn unpack(package: &[u8], target: &Path) -> Result<PathBuf> {
    let work = work(target);
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir(&work)?;
    let extracted = extract(package, &work);
    if extracted.is_err() {
        let _ = std::fs::remove_dir_all(&work);
    }
    extracted.map(|()| work.join("Memento.app"))
}

fn extract(package: &[u8], work: &Path) -> Result<()> {
    let mut tar = Command::new("/usr/bin/tar")
        .args(["-xzf", "-", "-C"])
        .arg(work)
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // Une archive abîmée arrête `tar` avant la fin de l'envoi : c'est son code qui compte.
    let sent = tar.stdin.take().map(|mut input| input.write_all(package));
    ensure!(tar.wait()?.success(), "archive illisible");
    sent.transpose()?;
    Ok(())
}

pub(super) fn swap(fresh: &Path, target: &Path) -> Result<()> {
    let old = work(target).join("ancien.app");
    std::fs::rename(target, &old).context("retrait de l'ancienne version")?;
    if let Err(e) = std::fs::rename(fresh, target) {
        let _ = std::fs::rename(&old, target);
        return Err(e).context("mise en place de la nouvelle version");
    }
    Ok(())
}

pub(super) fn discard(fresh: &Path) {
    if let Some(work) = fresh.parent() {
        let _ = std::fs::remove_dir_all(work);
    }
}

pub(super) fn clean(target: &Path) {
    let _ = std::fs::remove_dir_all(work(target));
}

pub(super) fn register(_target: &Path, _version: &str) {}
