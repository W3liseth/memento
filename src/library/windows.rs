//! Fichiers par le shell de Windows.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{FILETIME, SIZE, SYSTEMTIME};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HBITMAP, ReleaseDC,
};
use windows::Win32::Storage::EnhancedStorage::{
    PKEY_Media_Duration, PKEY_Video_FrameHeight, PKEY_Video_FrameRate, PKEY_Video_FrameWidth,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, IBindCtx, IDataObject,
};
use windows::Win32::System::Ole::{
    OleFlushClipboard, OleInitialize, OleSetClipboard, OleUninitialize,
};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Shell::{
    BHID_DataObject, FILEOPERATION_FLAGS, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI,
    FOF_SILENT, FOF_WANTNUKEWARNING, FOS_PICKFOLDERS, FileOpenDialog, FileOperation,
    IFileOpenDialog, IFileOperation, IShellItem, IShellItem2, IShellItemImageFactory,
    SHCreateItemFromParsingName, SIGDN_FILESYSPATH, SIIGBF, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
    SIIGBF_THUMBNAILONLY, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, Interface, PCWSTR, w};

use super::{Clip, LocalTime, Picture, THUMBNAIL_SIZE};
use crate::system::{self, ComGuard};

const ICON_SIZE: i32 = 32;

/// Le shell demande un appartement COM simple sur son thread.
pub(super) struct Shell {
    _com: Option<ComGuard>,
}

impl Shell {
    pub fn start() -> Self {
        Self {
            _com: ComGuard::new(COINIT_APARTMENTTHREADED).ok(),
        }
    }
}

pub(super) fn local_time(time: SystemTime) -> LocalTime {
    /// Secondes entre 1601 (FILETIME) et 1970 (Unix).
    const EPOCH_GAP: u64 = 11_644_473_600;
    let unix = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let ticks = (unix.as_secs() + EPOCH_GAP) * 10_000_000;
    let file_time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    // SAFETY: pointeurs locaux valides ; un échec laisse une date nulle, sans danger.
    unsafe {
        let _ = FileTimeToSystemTime(&file_time, &mut utc);
        let _ = SystemTimeToTzSpecificLocalTime(None, &utc, &mut local);
    }
    LocalTime {
        year: i32::from(local.wYear),
        month: u32::from(local.wMonth),
        day: u32::from(local.wDay),
        hour: u32::from(local.wHour),
        minute: u32::from(local.wMinute),
        second: u32::from(local.wSecond),
    }
}

/// Windows ne distingue pas la casse.
pub(super) fn is_same_file(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// Complète un clip avec sa durée et son format.
pub(super) fn read_video(path: &Path, clip: &mut Clip) {
    // SAFETY: lectures de propriétés du shell ; une propriété absente est une erreur ordinaire.
    unsafe {
        if let Ok(item) = shell_item(path).and_then(|i| Ok(i.cast::<IShellItem2>()?)) {
            clip.seconds = item.GetUInt64(&PKEY_Media_Duration).unwrap_or(0) as f64 / 1e7;
            clip.width = item.GetUInt32(&PKEY_Video_FrameWidth).unwrap_or(0);
            clip.height = item.GetUInt32(&PKEY_Video_FrameHeight).unwrap_or(0);
            clip.fps = (item.GetUInt32(&PKEY_Video_FrameRate).unwrap_or(0) + 500) / 1000;
        }
    }
}

pub(super) fn thumbnail(path: &Path) -> Result<Picture> {
    let (width, height) = THUMBNAIL_SIZE;
    shell_image(
        path,
        width,
        height,
        SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK,
    )
}

pub(super) fn icon(path: &Path) -> Result<Picture> {
    shell_image(path, ICON_SIZE, ICON_SIZE, SIIGBF_ICONONLY)
}

fn shell_item(path: &Path) -> Result<IShellItem> {
    // SAFETY: chemin terminé par zéro, vivant pendant l'appel.
    let item = unsafe { SHCreateItemFromParsingName(&HSTRING::from(path), None::<&IBindCtx>) }
        .with_context(|| format!("accès à {}", path.display()))?;
    Ok(item)
}

pub(super) fn copy_file(path: &Path) -> Result<()> {
    let item = shell_item(path)?;
    // SAFETY: OLE est initialisé sur ce thread, déjà en appartement simple ; vider l'objet
    // aussitôt laisse au presse-papiers une copie autonome.
    unsafe {
        OleInitialize(None)?;
        let copied = item
            .BindToHandler::<_, IDataObject>(None::<&IBindCtx>, &BHID_DataObject)
            .and_then(|data| OleSetClipboard(&data))
            .and_then(|()| OleFlushClipboard());
        OleUninitialize();
        copied.context("presse-papiers occupé")
    }
}

fn shell_image(path: &Path, width: i32, height: i32, flags: SIIGBF) -> Result<Picture> {
    let factory: IShellItemImageFactory = shell_item(path)?.cast()?;
    let size = SIZE {
        cx: width,
        cy: height,
    };
    // SAFETY: le bitmap rendu est possédé, et supprimé après la copie de ses pixels.
    unsafe {
        let bitmap = factory.GetImage(size, flags)?;
        let picture = copy_pixels(bitmap);
        let _ = DeleteObject(bitmap.into());
        picture
    }
}

/// # Safety
/// `bitmap` doit être un bitmap GDI valide.
unsafe fn copy_pixels(bitmap: HBITMAP) -> Result<Picture> {
    let mut info = BITMAP::default();
    // SAFETY: taille annoncée exacte ; le tampon de pixels fait largeur × hauteur × 4 octets.
    unsafe {
        let read = GetObjectW(
            bitmap.into(),
            size_of::<BITMAP>() as i32,
            Some((&raw mut info).cast()),
        );
        if read == 0 || info.bmWidth <= 0 || info.bmHeight <= 0 {
            bail!("image illisible");
        }
        let (width, height) = (info.bmWidth as usize, info.bmHeight as usize);
        let mut rgba = vec![0u8; width * height * 4];
        let mut header = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: info.bmWidth,
                biHeight: -info.bmHeight, // de haut en bas
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let screen = GetDC(None);
        let lines = GetDIBits(
            screen,
            bitmap,
            0,
            height as u32,
            Some(rgba.as_mut_ptr().cast()),
            &mut header,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, screen);
        if lines == 0 {
            bail!("image illisible");
        }
        // Une vignette sans canal alpha arrive entièrement transparente.
        let opaque = rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 0);
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
            if opaque {
                pixel[3] = 255;
            }
        }
        Ok(Picture {
            width,
            height,
            rgba,
        })
    }
}

pub(super) fn trash(path: &Path) -> Result<()> {
    let flags: FILEOPERATION_FLAGS = FOF_ALLOWUNDO
        | FOF_NOCONFIRMATION
        | FOF_SILENT
        | FOF_NOERRORUI
        // Sur un disque sans corbeille, Windows demande avant d'effacer pour de bon.
        | FOF_WANTNUKEWARNING;
    // SAFETY: séquence IFileOperation standard sur un thread COM initialisé.
    unsafe {
        let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
        operation.SetOperationFlags(flags)?;
        operation.DeleteItem(&shell_item(path)?, None)?;
        operation.PerformOperations()?;
        if operation.GetAnyOperationsAborted()?.as_bool() {
            bail!("opération annulée");
        }
    }
    Ok(())
}

pub(super) fn open(path: &Path) -> Result<()> {
    execute(&HSTRING::from(path), None)
}

pub(super) fn reveal(path: &Path) -> Result<()> {
    if path.is_dir() {
        return open(path);
    }
    let arguments = HSTRING::from(format!("/select,\"{}\"", path.display()));
    execute(&HSTRING::from("explorer.exe"), Some(&arguments))
}

fn execute(file: &HSTRING, arguments: Option<&HSTRING>) -> Result<()> {
    let arguments = arguments.map_or(PCWSTR::null(), |a| PCWSTR(a.as_ptr()));
    // SAFETY: chaînes terminées par zéro, vivantes pendant l'appel.
    let code = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            file,
            arguments,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    }
    .0 as isize;
    // Contrat historique de ShellExecute : une valeur supérieure à 32 signale un succès.
    if code <= 32 {
        bail!("Windows a refusé d'ouvrir le fichier (code {code})");
    }
    Ok(())
}

pub(super) fn pick_folder() -> Result<PathBuf> {
    let _com = ComGuard::new(COINIT_APARTMENTTHREADED)?;
    // SAFETY: boîte de dialogue standard sur un thread STA dédié.
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL)?;
        dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS)?;
        dialog.Show(None)?;
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        Ok(PathBuf::from(system::take_com_string(path)))
    }
}
