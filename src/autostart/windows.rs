//! Inscription dans la clé `Run` de l'utilisateur.

use anyhow::{Context, Result};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW,
    RegSetKeyValueW,
};
use windows::core::{HSTRING, PCWSTR, w};

use super::ARGUMENT;

const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
/// Ce que l'utilisateur a désactivé dans le Gestionnaire des tâches.
const APPROVED: PCWSTR =
    w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");
const NAME: PCWSTR = w!("Memento");

fn command() -> Result<String> {
    let exe = std::env::current_exe().context("chemin de Memento inconnu")?;
    Ok(format!("\"{}\" {ARGUMENT}", exe.display()))
}

/// Vrai si Windows lancera bien cet exécutable-ci : une entrée laissée par une copie déplacée
/// ou désactivée dans le Gestionnaire des tâches ne compte pas.
pub fn is_enabled() -> bool {
    let wanted = command().ok();
    wanted.is_some() && read_command() == wanted && !is_blocked()
}

pub fn set(enabled: bool) -> Result<()> {
    if !enabled {
        return remove(RUN).context("retrait du démarrage automatique");
    }
    let text = HSTRING::from(command()?);
    // Zéro final compris, comme l'attend le registre.
    let bytes = (text.len() as u32 + 1) * 2;
    // SAFETY: HSTRING est terminée par zéro et vit jusqu'à la fin de l'appel.
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            RUN,
            NAME,
            REG_SZ.0,
            Some(text.as_ptr().cast()),
            bytes,
        )
    }
    .ok()
    .context("inscription au démarrage de Windows")?;
    remove(APPROVED).context("réactivation du démarrage automatique")
}

fn remove(key: PCWSTR) -> windows::core::Result<()> {
    // SAFETY: chaînes statiques terminées par zéro.
    let result = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, NAME) };
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    result.ok()
}

fn read_command() -> Option<String> {
    let mut buffer = [0u16; 1024];
    let mut bytes = size_of_val(&buffer) as u32;
    // SAFETY: la taille annoncée est celle du tampon, en octets.
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN,
            NAME,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    }
    .ok()
    .ok()?;
    let units = &buffer[..bytes as usize / 2];
    Some(
        String::from_utf16_lossy(units)
            .trim_end_matches('\0')
            .to_owned(),
    )
}

fn is_blocked() -> bool {
    let mut buffer = [0u8; 64];
    let mut bytes = buffer.len() as u32;
    // SAFETY: la taille annoncée est celle du tampon.
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            APPROVED,
            NAME,
            RRF_RT_REG_BINARY,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    // Premier octet impair : désactivé.
    result.is_ok() && bytes > 0 && buffer[0] & 1 == 1
}
