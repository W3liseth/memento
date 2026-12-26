//! Linux : le programme est un seul fichier, installé dans le dossier de l'utilisateur.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

pub(super) const PACKAGE: &str = "memento-linux-x86_64.gz";

pub(super) fn target() -> Result<PathBuf> {
    std::env::current_exe().context("emplacement de Memento inconnu")
}

pub(super) fn program(target: &Path) -> PathBuf {
    target.to_owned()
}

pub(super) fn unpack(package: &[u8], target: &Path) -> Result<PathBuf> {
    let fresh = target.with_added_extension("nouveau");
    let written = super::unpack_program(package, &fresh).and_then(|()| {
        std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    });
    if let Err(e) = written {
        discard(&fresh);
        return Err(e);
    }
    Ok(fresh)
}

/// Linux garde l'ancien fichier en vie tant qu'il tourne.
pub(super) fn swap(fresh: &Path, target: &Path) -> Result<()> {
    std::fs::rename(fresh, target).context("remplacement du programme")
}

pub(super) fn discard(fresh: &Path) {
    let _ = std::fs::remove_file(fresh);
}

pub(super) fn clean(target: &Path) {
    discard(&target.with_added_extension("nouveau"));
}

pub(super) fn register(_target: &Path, _version: &str) {}
