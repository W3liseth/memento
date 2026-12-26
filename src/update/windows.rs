//! Windows : un programme qui tourne ne s'efface pas, mais il se renomme.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegGetValueW, RegSetKeyValueW,
};
use windows::core::{HSTRING, PCWSTR, w};

pub(super) const PACKAGE: &str = "memento-windows-x86_64.exe.gz";
/// Fiche de Memento dans les applications installées, écrite par l'installeur.
const UNINSTALL: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Memento_is1");

pub(super) fn target() -> Result<PathBuf> {
    std::env::current_exe().context("emplacement de Memento inconnu")
}

pub(super) fn program(target: &Path) -> PathBuf {
    target.to_owned()
}

pub(super) fn unpack(package: &[u8], target: &Path) -> Result<PathBuf> {
    // Windows ne lance que ce qui finit par « .exe ».
    let fresh = target.with_extension("nouveau.exe");
    if let Err(e) = super::unpack_program(package, &fresh) {
        discard(&fresh);
        return Err(e);
    }
    Ok(fresh)
}

pub(super) fn swap(fresh: &Path, target: &Path) -> Result<()> {
    // Une version encore plus ancienne peut finir de se fermer sous le premier nom.
    let old = (1..100)
        .map(|n| target.with_extension(format!("ancien{n}")))
        .find(|p| !p.exists() || std::fs::remove_file(p).is_ok())
        .context("trop d'anciennes versions à effacer")?;
    std::fs::rename(target, &old).context("retrait de l'ancienne version")?;
    if let Err(e) = std::fs::rename(fresh, target) {
        let _ = std::fs::rename(&old, target);
        return Err(e).context("mise en place de la nouvelle version");
    }
    Ok(())
}

pub(super) fn discard(fresh: &Path) {
    let _ = std::fs::remove_file(fresh);
}

pub(super) fn clean(target: &Path) {
    discard(&target.with_extension("nouveau.exe"));
    for n in 1..100 {
        let old = target.with_extension(format!("ancien{n}"));
        if !old.exists() {
            break;
        }
        discard(&old);
    }
}

/// Tient à jour la version affichée par Windows, si c'est bien cette copie qui est installée.
pub(super) fn register(target: &Path, version: &str) {
    let mut buffer = [0u16; 1024];
    let mut bytes = size_of_val(&buffer) as u32;
    // SAFETY: la taille annoncée est celle du tampon, en octets.
    let found = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            UNINSTALL,
            w!("InstallLocation"),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if found.is_err() {
        return;
    }
    let folder = String::from_utf16_lossy(&buffer[..bytes as usize / 2]);
    let folder = Path::new(folder.trim_end_matches('\0').trim_end_matches('\\'));
    if target.parent() != Some(folder) {
        return;
    }
    let text = HSTRING::from(version);
    let bytes = (text.len() as u32 + 1) * 2;
    // SAFETY: HSTRING est terminée par zéro et vit jusqu'à la fin de l'appel.
    let _ = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            UNINSTALL,
            w!("DisplayVersion"),
            REG_SZ.0,
            Some(text.as_ptr().cast()),
            bytes,
        )
    };
}
