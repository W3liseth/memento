//! Windows : COM, Media Foundation, dossiers et processus.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, RPC_E_CHANGED_MODE,
};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Com::{
    COINIT, COINIT_MULTITHREADED, CoIncrementMTAUsage, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentThread, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, SetThreadPriority,
    THREAD_PRIORITY_BELOW_NORMAL,
};
use windows::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_RoamingAppData, FOLDERID_Videos, KF_FLAG_DEFAULT,
    SHGetKnownFolderPath,
};
use windows::core::{GUID, HSTRING, PWSTR, w};

use super::{TICKS_PER_SECOND, instance_name};

/// Garde COM : initialise l'appartement du thread et le libère à la destruction.
pub struct ComGuard {
    owned: bool,
}

impl ComGuard {
    pub fn new(mode: COINIT) -> Result<Self> {
        // SAFETY: appel sans pointeur ; l'équilibre avec CoUninitialize est tenu par Drop.
        let hr = unsafe { CoInitializeEx(None, mode) };
        if hr == RPC_E_CHANGED_MODE {
            return Ok(Self { owned: false });
        }
        hr.ok().context("initialisation de COM")?;
        Ok(Self { owned: true })
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: équilibre un CoInitializeEx réussi sur ce même thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// COM et Media Foundation, à garder sur chaque thread qui se sert des codecs.
pub struct MediaSession {
    // Libérés dans cet ordre.
    _media: MediaFoundation,
    _com: ComGuard,
}

impl MediaSession {
    pub fn start() -> Result<Self> {
        keep_modules_loaded();
        let com = ComGuard::new(COINIT_MULTITHREADED)?;
        Ok(Self {
            _media: MediaFoundation::start()?,
            _com: com,
        })
    }
}

/// Quand son dernier thread COM se termine, Windows décharge les modules de capture, même si
/// leurs propres threads n'ont pas fini : le programme tomberait. COM reste donc ouvert.
fn keep_modules_loaded() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: sans condition d'appel ; jamais rendu, pour durer autant que le programme.
        let _ = unsafe { CoIncrementMTAUsage() };
    });
}

struct MediaFoundation;

impl MediaFoundation {
    fn start() -> Result<Self> {
        // SAFETY: équilibré par Drop.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }
            .context("démarrage de Media Foundation")?;
        Ok(Self)
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        // SAFETY: équilibre un MFStartup réussi.
        let _ = unsafe { MFShutdown() };
    }
}

/// Horloge QPC exprimée en unités de 100 ns, commune à la vidéo et à l'audio.
pub fn now_ticks() -> i64 {
    use std::sync::OnceLock;
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut value = 0;
        // SAFETY: pointeur valide vers un i64 local ; ne peut pas échouer depuis Windows XP.
        let _ = unsafe { QueryPerformanceFrequency(&mut value) };
        value.max(1)
    });
    let mut counter = 0;
    // SAFETY: pointeur valide vers un i64 local.
    let _ = unsafe { QueryPerformanceCounter(&mut counter) };
    (i128::from(counter) * i128::from(TICKS_PER_SECOND) / i128::from(frequency)) as i64
}

/// Fait passer le thread courant après les autres : un travail de fond ne ralentit pas un jeu.
pub fn step_aside() {
    // SAFETY: pseudo-handle du thread courant ; un refus le laisse comme il était.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
}

/// Copie puis libère une chaîne allouée par COM.
pub fn take_com_string(text: PWSTR) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: `text` est une chaîne terminée par zéro allouée par COM, dont on devient propriétaire.
    unsafe {
        let copy = text.to_string().unwrap_or_default();
        CoTaskMemFree(Some(text.0.cast()));
        copy
    }
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    // SAFETY: identifiant valide ; la chaîne rendue est libérée par take_com_string.
    let path = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }.ok()?;
    Some(PathBuf::from(take_com_string(path)))
}

pub(super) fn config_dir() -> PathBuf {
    known_folder(&FOLDERID_RoamingAppData)
        .unwrap_or_else(std::env::temp_dir)
        .join("Memento")
}

pub(super) fn buffer_dir() -> PathBuf {
    known_folder(&FOLDERID_LocalAppData)
        .unwrap_or_else(std::env::temp_dir)
        .join("Memento")
        .join("buffer")
}

pub(super) fn clips_dir() -> PathBuf {
    known_folder(&FOLDERID_Videos)
        .unwrap_or_else(std::env::temp_dir)
        .join("Memento")
}

/// Chemin complet de l'exécutable d'un processus.
pub fn process_path(pid: u32) -> Option<PathBuf> {
    if pid == 0 {
        return None;
    }
    // SAFETY: le handle est fermé avant la sortie et le tampon a la taille annoncée.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; 1024];
        let mut length = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        );
        let _ = CloseHandle(process);
        result.ok()?;
        Some(PathBuf::from(String::from_utf16_lossy(
            &buffer[..length as usize],
        )))
    }
}

/// Nom lisible d'un exécutable : sa description de version, sinon le nom du fichier.
pub fn friendly_name(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    file_description(path)
        .map(|d| d.trim().to_owned())
        .filter(|d| !d.is_empty() && d.chars().count() <= 40)
        .unwrap_or(stem)
}

fn file_description(path: &Path) -> Option<String> {
    let file = HSTRING::from(path);
    // SAFETY: les pointeurs rendus par VerQueryValueW visent `data`, vivant jusqu'à la copie.
    unsafe {
        let size = GetFileVersionInfoSizeW(&file, None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(&file, None, size, data.as_mut_ptr().cast()).ok()?;

        let mut pointer = std::ptr::null_mut();
        let mut length = 0u32;
        let found = VerQueryValueW(
            data.as_ptr().cast(),
            w!("\\VarFileInfo\\Translation"),
            &mut pointer,
            &mut length,
        );
        if !found.as_bool() || length < 4 {
            return None;
        }
        let language = pointer.cast::<u16>().read_unaligned();
        let codepage = pointer.cast::<u16>().add(1).read_unaligned();
        let query = HSTRING::from(format!(
            "\\StringFileInfo\\{language:04x}{codepage:04x}\\FileDescription"
        ));
        if !VerQueryValueW(data.as_ptr().cast(), &query, &mut pointer, &mut length).as_bool()
            || length == 0
        {
            return None;
        }
        let text = std::slice::from_raw_parts(pointer.cast::<u16>(), length as usize);
        Some(
            String::from_utf16_lossy(text)
                .trim_end_matches('\0')
                .to_owned(),
        )
    }
}

/// Verrou d'instance unique, tenu tant que la valeur existe.
pub struct SingleInstance(HANDLE);

impl SingleInstance {
    /// Rend `None` si une autre instance tourne.
    pub fn acquire() -> Option<Self> {
        let name = HSTRING::from(format!("Local\\{}", instance_name()));
        // SAFETY: noms valides ; GetLastError est lu juste après la création.
        unsafe {
            let handle = CreateMutexW(None, true, &name).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Self(handle))
        }
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        // SAFETY: handle créé par `acquire` et fermé une seule fois.
        let _ = unsafe { CloseHandle(self.0) };
    }
}
