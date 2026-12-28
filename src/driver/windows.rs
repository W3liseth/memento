//! Installation et retrait du pilote de Windows.
//!
//! Le programme se relance lui-même avec les droits d'administrateur, le temps de créer le
//! périphérique qui porte le pilote. Le reste de Memento n'a jamais ces droits.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW,
    CM_Get_Device_Interface_ListW, CR_SUCCESS, DICD_GENERATE_ID, DIF_REGISTERDEVICE,
    DIGCF_ALLCLASSES, DIUNINSTALLDRIVER_FLAGS, DiUninstallDevice, DiUninstallDriverW, HDEVINFO,
    SETUP_DI_REGISTRY_PROPERTY, SP_DEVINFO_DATA, SPDRP_FRIENDLYNAME, SPDRP_HARDWAREID,
    SPDRP_SECURITY_SDS, SetupDiCallClassInstaller, SetupDiCreateDeviceInfoList,
    SetupDiCreateDeviceInfoW, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
    SetupDiGetClassDevsW, SetupDiGetDevicePropertyW, SetupDiGetDeviceRegistryPropertyW,
    SetupDiSetDeviceRegistryPropertyW, UPDATEDRIVERFORPLUGANDPLAYDEVICES_FLAGS,
    UpdateDriverForPlugAndPlayDevicesW,
};
use windows::Win32::Devices::Properties::{DEVPKEY_Device_DriverVersion, DEVPROPTYPE};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS_REBOOT_REQUIRED, HWND,
};
use windows::Win32::System::SystemInformation::{
    IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_UNKNOWN,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, INFINITE, IsWow64Process2, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{BOOL, GUID, HRESULT, HSTRING, PCWSTR, w};

use super::State;

const ARGUMENT: &str = "--pilote";
const INSTALL: &str = "installer";
const REMOVE: &str = "retirer";
/// Installe s'il le faut, après avoir demandé les droits : pour l'installeur.
const ASK: &str = "demander";
/// Retire de même, à la désinstallation.
const GIVE_BACK: &str = "rendre";

const FILES: [(&str, &[u8]); 3] = [
    (
        "SynchronousAudioRouter.inf",
        include_bytes!("../../installeurs/pilote/SynchronousAudioRouter.inf"),
    ),
    (
        "SynchronousAudioRouter.cat",
        include_bytes!("../../installeurs/pilote/SynchronousAudioRouter.cat"),
    ),
    (
        "SynchronousAudioRouter.sys",
        include_bytes!("../../installeurs/pilote/SynchronousAudioRouter.sys"),
    ),
];
/// Version du pilote livré, celle de `DriverVer` dans son fichier `.inf`.
const VERSION: [u32; 4] = [0, 14, 0, 433];

const HARDWARE_ID: &str = r"SW\{0BCFFA5C-E754-48CF-A783-A64C0DC0BB2C}";
/// Classe des périphériques audio.
const MEDIA: GUID = GUID::from_u128(0x4d36e96c_e325_11ce_bfc1_08002be10318);
/// Interface par laquelle Memento demande ses périphériques au pilote.
const CONTROL: GUID = GUID::from_u128(0xc16e8d6c_c4cc_4c76_b11c_79b8414ea968);
/// Nom donné au périphérique que Memento crée : un autre logiciel peut avoir créé le sien.
const NAME: &str = "Memento";
/// Accès : Windows et les administrateurs, le service audio, et la personne devant l'ordinateur.
const ACCESS: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGWGX;;;LS)(A;;GRGWGX;;;IU)";

pub(super) fn state() -> State {
    if !is_x64() {
        return State::Unsupported(
            "Le pilote audio n'existe que pour les processeurs Intel et AMD : les canaux n'apparaissent pas dans Windows sur cet ordinateur.",
        );
    }
    let outdated = || {
        let nodes = Nodes::all().ok()?;
        let ours = nodes.find(true)?;
        Some(nodes.version(&ours)? < VERSION)
    };
    if control_path().is_none() || outdated().unwrap_or(false) {
        State::Missing
    } else {
        State::Ready
    }
}

/// Chemin par lequel ouvrir le pilote, s'il est installé et démarré.
pub(crate) fn control_path() -> Option<HSTRING> {
    let mut length = 0;
    // SAFETY: les tampons ont la taille annoncée à Windows.
    unsafe {
        let present = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
        let sized = CM_Get_Device_Interface_List_SizeW(&mut length, &CONTROL, None, present);
        if sized != CR_SUCCESS || length < 2 {
            return None;
        }
        let mut list = vec![0u16; length as usize];
        if CM_Get_Device_Interface_ListW(&CONTROL, None, &mut list, present) != CR_SUCCESS {
            return None;
        }
        let first = list.split(|c| *c == 0).next()?;
        (!first.is_empty()).then(|| HSTRING::from_wide(first))
    }
}

/// Memento peut tourner, émulé, sur un ordinateur ARM : le pilote, lui, ne le peut pas.
fn is_x64() -> bool {
    let mut process = IMAGE_FILE_MACHINE::default();
    let mut native = IMAGE_FILE_MACHINE_UNKNOWN;
    // SAFETY: pseudo-handle du processus courant et variables locales.
    let asked = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, Some(&mut native)) };
    asked.is_err() || native == IMAGE_FILE_MACHINE_AMD64
}

pub(super) fn install() -> Result<bool> {
    run_as_administrator(INSTALL).context("pilote audio non installé")
}

/// Relance ce programme avec les droits d'administrateur. Rend `true` s'il faut redémarrer.
fn run_as_administrator(command: &str) -> Result<bool> {
    let program = HSTRING::from(std::env::current_exe()?.as_path());
    let arguments = HSTRING::from(format!("{ARGUMENT} {command}"));
    let mut request = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(program.as_ptr()),
        lpParameters: PCWSTR(arguments.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    let mut code = 1;
    // SAFETY: les chaînes vivent jusqu'à la fin de l'appel ; le processus rendu est fermé ici.
    unsafe {
        if let Err(e) = ShellExecuteExW(&mut request) {
            if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                bail!("autorisation refusée");
            }
            return Err(e).context("demande d'autorisation à Windows");
        }
        WaitForSingleObject(request.hProcess, INFINITE);
        let read = GetExitCodeProcess(request.hProcess, &mut code);
        let _ = CloseHandle(request.hProcess);
        read?;
    }
    match code {
        0 => Ok(false),
        code if code == ERROR_SUCCESS_REBOOT_REQUIRED.0 => Ok(true),
        code => bail!("refus de Windows (code {code})"),
    }
}

pub(super) fn run_command() -> Option<i32> {
    let mut arguments = std::env::args().skip(1);
    if arguments.next().as_deref() != Some(ARGUMENT) {
        return None;
    }
    let result = match arguments.next().as_deref() {
        Some(INSTALL) => add(),
        Some(REMOVE) => remove(),
        Some(ASK) if state() == State::Missing => install(),
        Some(GIVE_BACK) if Nodes::all().is_ok_and(|n| n.find(true).is_some()) => {
            run_as_administrator(REMOVE)
        }
        Some(ASK | GIVE_BACK) => Ok(false),
        _ => return Some(2),
    };
    Some(match result {
        Ok(false) => 0,
        Ok(true) => ERROR_SUCCESS_REBOOT_REQUIRED.0 as i32,
        Err(e) => {
            eprintln!("{e:#}");
            let cause = e.downcast_ref::<windows::core::Error>();
            // Les codes de Windows tiennent dans les 16 derniers bits.
            cause.map_or(1, |e| (e.code().0 & 0xFFFF).max(1))
        }
    })
}

/// Installe le pilote, avec les droits d'administrateur. Rend `true` s'il faut redémarrer.
fn add() -> Result<bool> {
    ensure!(is_x64(), "processeur non pris en charge par le pilote");
    let package = Package::unpack()?;
    let created = if Nodes::all()?.find(false).is_none() {
        create_node()?;
        true
    } else {
        false
    };
    let mut reboot = BOOL(0);
    // SAFETY: chaînes terminées par zéro, vivantes pendant l'appel.
    let updated = unsafe {
        UpdateDriverForPlugAndPlayDevicesW(
            None,
            &HSTRING::from(HARDWARE_ID),
            &HSTRING::from(package.inf().as_path()),
            UPDATEDRIVERFORPLUGANDPLAYDEVICES_FLAGS(0),
            Some(&mut reboot),
        )
    };
    match updated {
        Ok(()) => {}
        // Un pilote au moins aussi récent est déjà en place.
        Err(e) if !created && e.code() == HRESULT::from_win32(ERROR_NO_MORE_ITEMS.0) => {}
        Err(e) => {
            if created {
                let _ = remove_node();
            }
            return Err(e).context("installation du pilote audio");
        }
    }
    if created {
        let nodes = Nodes::all()?;
        if let Some(mut node) = nodes.find(false) {
            nodes.write(&mut node, SPDRP_FRIENDLYNAME, NAME, 1)?;
        }
    }
    Ok(reboot.as_bool())
}

/// Retire ce que `add` a installé, et seulement cela.
fn remove() -> Result<bool> {
    let Some(reboot) = remove_node()? else {
        return Ok(false);
    };
    let package = Package::unpack()?;
    // Échoue si un autre logiciel s'en sert encore : le pilote doit alors rester.
    // SAFETY: chaîne terminée par zéro, vivante pendant l'appel.
    let _ = unsafe {
        DiUninstallDriverW(
            None,
            &HSTRING::from(package.inf().as_path()),
            DIUNINSTALLDRIVER_FLAGS(0),
            None,
        )
    };
    Ok(reboot)
}

/// Rend `None` si Memento n'a pas créé de périphérique, sinon s'il faut redémarrer.
fn remove_node() -> Result<Option<bool>> {
    let nodes = Nodes::all()?;
    // Une installation interrompue laisse un périphérique sans nom ni pilote.
    let abandoned = || nodes.find(false).filter(|n| nodes.version(n).is_none());
    let Some(node) = nodes.find(true).or_else(abandoned) else {
        return Ok(None);
    };
    let mut reboot = BOOL(0);
    // SAFETY: `node` vient de cette liste, encore ouverte.
    unsafe { DiUninstallDevice(HWND::default(), nodes.0, &node, 0, Some(&mut reboot)) }
        .context("retrait du périphérique")?;
    Ok(Some(reboot.as_bool()))
}

fn create_node() -> Result<()> {
    // SAFETY: la liste rendue est libérée par Nodes.
    let nodes = Nodes(unsafe { SetupDiCreateDeviceInfoList(Some(&MEDIA), None) }?);
    let mut node = blank();
    // SAFETY: `node` a la taille annoncée et appartient à cette liste.
    unsafe {
        SetupDiCreateDeviceInfoW(
            nodes.0,
            w!("MEDIA"),
            &MEDIA,
            None,
            None,
            DICD_GENERATE_ID,
            Some(&mut node),
        )
        .context("création du périphérique")?;
        nodes.write(&mut node, SPDRP_HARDWAREID, HARDWARE_ID, 2)?;
        nodes.write(&mut node, SPDRP_SECURITY_SDS, ACCESS, 1)?;
        SetupDiCallClassInstaller(DIF_REGISTERDEVICE, nodes.0, Some(&node))
            .context("enregistrement du périphérique")?;
    }
    Ok(())
}

fn blank() -> SP_DEVINFO_DATA {
    SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    }
}

/// Liste de périphériques tenue par Windows.
struct Nodes(HDEVINFO);

impl Nodes {
    /// Toutes les classes : un périphérique sans pilote n'en a pas encore.
    fn all() -> Result<Self> {
        // SAFETY: la liste rendue est libérée par Drop.
        let list = unsafe { SetupDiGetClassDevsW(None, None, None, DIGCF_ALLCLASSES) };
        Ok(Self(list.context("liste des périphériques")?))
    }

    /// Périphérique qui porte ce pilote ; avec `ours`, seulement celui que Memento a créé.
    fn find(&self, ours: bool) -> Option<SP_DEVINFO_DATA> {
        for index in 0.. {
            let mut node = blank();
            // SAFETY: `node` a la taille annoncée ; un indice trop grand est une erreur ordinaire.
            unsafe { SetupDiEnumDeviceInfo(self.0, index, &mut node) }.ok()?;
            let carries = self.read(&node, SPDRP_HARDWAREID).is_some_and(|ids| {
                ids.split('\0')
                    .any(|id| id.eq_ignore_ascii_case(HARDWARE_ID))
            });
            let named = || {
                self.read(&node, SPDRP_FRIENDLYNAME)
                    .is_some_and(|name| name.trim_end_matches('\0') == NAME)
            };
            if carries && (!ours || named()) {
                return Some(node);
            }
        }
        None
    }

    fn read(&self, node: &SP_DEVINFO_DATA, property: SETUP_DI_REGISTRY_PROPERTY) -> Option<String> {
        let mut bytes = [0u8; 2048];
        let mut length = 0;
        // SAFETY: tampon local de la taille annoncée.
        unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                self.0,
                node,
                property,
                None,
                Some(&mut bytes),
                Some(&mut length),
            )
        }
        .ok()?;
        Some(text(bytes.get(..length as usize)?))
    }

    /// `ends` : zéros qui terminent la valeur, deux pour une liste.
    fn write(
        &self,
        node: &mut SP_DEVINFO_DATA,
        property: SETUP_DI_REGISTRY_PROPERTY,
        value: &str,
        ends: usize,
    ) -> Result<()> {
        let wide = value.encode_utf16().chain(std::iter::repeat_n(0, ends));
        let bytes: Vec<u8> = wide.flat_map(u16::to_le_bytes).collect();
        // SAFETY: `node` appartient à cette liste.
        unsafe { SetupDiSetDeviceRegistryPropertyW(self.0, node, property, Some(&bytes)) }
            .context("description du périphérique")
    }

    fn version(&self, node: &SP_DEVINFO_DATA) -> Option<[u32; 4]> {
        let mut bytes = [0u8; 128];
        let mut kind = DEVPROPTYPE::default();
        let mut length = 0;
        // SAFETY: tampon local de la taille annoncée.
        unsafe {
            SetupDiGetDevicePropertyW(
                self.0,
                node,
                &DEVPKEY_Device_DriverVersion,
                &mut kind,
                Some(&mut bytes),
                Some(&mut length),
                0,
            )
        }
        .ok()?;
        parse_version(&text(bytes.get(..length as usize)?))
    }
}

impl Drop for Nodes {
    fn drop(&mut self) {
        // SAFETY: liste ouverte par Windows et libérée une seule fois.
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

fn text(bytes: &[u8]) -> String {
    let wide = bytes.as_chunks::<2>().0.iter();
    String::from_utf16_lossy(&wide.map(|b| u16::from_le_bytes(*b)).collect::<Vec<_>>())
}

fn parse_version(text: &str) -> Option<[u32; 4]> {
    let mut parts = text.trim_end_matches('\0').split('.');
    let mut next = || parts.next()?.parse().ok();
    Some([next()?, next()?, next()?, next()?])
}

/// Fichiers du pilote, posés le temps de l'installation. Windows vérifie leur signature.
struct Package(PathBuf);

impl Package {
    fn unpack() -> Result<Self> {
        let folder = std::env::temp_dir().join(format!("memento-pilote-{}", std::process::id()));
        std::fs::create_dir(&folder).context("préparation du pilote")?;
        let package = Self(folder);
        for (name, bytes) in FILES {
            std::fs::write(package.0.join(name), bytes).context("préparation du pilote")?;
        }
        Ok(package)
    }

    fn inf(&self) -> PathBuf {
        Path::join(&self.0, FILES[0].0)
    }
}

impl Drop for Package {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_declared_version_is_that_of_the_shipped_driver() {
        let inf = String::from_utf8_lossy(FILES[0].1);
        let line = inf
            .lines()
            .find(|l| l.starts_with("DriverVer"))
            .expect("version");
        let version = line.rsplit(',').next().expect("numéro").trim();
        assert_eq!(parse_version(version), Some(VERSION));
        assert!(inf.contains(HARDWARE_ID));
    }
}
