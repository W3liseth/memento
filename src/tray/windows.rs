//! Icône de Windows.
//!
//! Un thread possède une fenêtre jamais montrée : Windows y envoie les clics sur l'icône, et une
//! deuxième instance y demande de rouvrir la première.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;

use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HGDIOBJ};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use super::{Buffer, Image, Request};

/// Clic sur l'icône, relayé par Windows.
const MSG_ICON: u32 = WM_APP + 1;
/// Une seconde instance demande la fenêtre.
const MSG_OPEN: u32 = WM_APP + 2;
/// L'état voulu a changé.
const MSG_REFRESH: u32 = WM_APP + 3;
/// Copies postées à la boucle par la procédure, qui ne doit rien faire de long.
const MSG_CLICK: u32 = WM_APP + 4;
const MSG_RESTORE: u32 = WM_APP + 5;

const ICON_ID: u32 = 1;
/// Touche Entrée sur l'icône : NIN_SELECT avec le bit du clavier.
const KEY_SELECT: u32 = NIN_SELECT | 1;

#[derive(Default)]
struct Shared {
    visible: AtomicBool,
    buffer: Mutex<Buffer>,
}

pub(crate) struct Tray {
    window: isize,
    shared: Arc<Shared>,
    requests: Receiver<Request>,
    thread: Option<JoinHandle<()>>,
}

impl Tray {
    /// `wake` est appelé après chaque demande, pour que l'interface la lise même cachée.
    pub fn spawn(image: Image, wake: impl Fn() + Send + 'static) -> Result<Self> {
        let shared = Arc::new(Shared::default());
        let (sender, requests) = mpsc::channel();
        let (ready_tx, ready) = mpsc::channel();
        let state = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("notification".into())
            .spawn(move || {
                let worker = Worker::new(image, state, sender, Box::new(wake));
                match worker {
                    Ok(mut worker) => {
                        let _ = ready_tx.send(Ok(worker.window.0 as isize));
                        worker.run();
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
            })?;
        let window = ready.recv().context("zone de notification")??;
        Ok(Self {
            window,
            shared,
            requests,
            thread: Some(thread),
        })
    }

    pub fn poll(&self) -> Option<Request> {
        self.requests.try_recv().ok()
    }

    /// Montre ou retire l'icône, et dit ce que fait le tampon.
    pub fn update(&self, visible: bool, buffer: Buffer) {
        let shown = self.shared.visible.swap(visible, Ordering::Relaxed);
        let was = std::mem::replace(&mut *self.shared.buffer.lock(), buffer);
        if (shown, was) != (visible, buffer) {
            self.post(MSG_REFRESH);
        }
    }

    fn post(&self, message: u32) {
        // SAFETY: message sans pointeur vers une fenêtre qui vit autant que le thread.
        let _ = unsafe {
            PostMessageW(
                Some(HWND(self.window as *mut _)),
                message,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.post(WM_QUIT);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Côté des icônes de la zone de notification, en pixels.
pub(crate) fn icon_side() -> u32 {
    // SAFETY: lecture sans pointeur.
    let side = unsafe { GetSystemMetrics(SM_CXSMICON) };
    u32::try_from(side).unwrap_or(16).clamp(16, 64)
}

/// Demande à l'instance `name` de montrer sa fenêtre.
pub(crate) fn reopen(name: &str) {
    // SAFETY: noms valides ; le message ne porte aucun pointeur.
    unsafe {
        if let Ok(window) = FindWindowW(PCWSTR::null(), &window_name(name)) {
            let mut pid = 0;
            GetWindowThreadProcessId(window, Some(&mut pid));
            // Sans cette permission, la fenêtre s'ouvrirait derrière les autres.
            let _ = AllowSetForegroundWindow(pid);
            let _ = PostMessageW(Some(window), MSG_OPEN, WPARAM(0), LPARAM(0));
        }
    }
}

fn window_name(instance: &str) -> HSTRING {
    HSTRING::from(format!("{instance} (notification)"))
}

struct Worker {
    window: HWND,
    icon: HICON,
    shared: Arc<Shared>,
    requests: Sender<Request>,
    wake: Box<dyn Fn()>,
    added: bool,
}

thread_local! {
    /// Diffusé par l'explorateur quand il redémarre : les icônes sont à remettre.
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
}

extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let relay = match message {
        MSG_ICON => Some(MSG_CLICK),
        m if m != 0 && m == TASKBAR_CREATED.get() => Some(MSG_RESTORE),
        _ => None,
    };
    // SAFETY: fenêtre de ce thread, arguments transmis tels quels.
    unsafe {
        if let Some(relay) = relay {
            let _ = PostMessageW(Some(window), relay, w, l);
            return LRESULT(0);
        }
        DefWindowProcW(window, message, w, l)
    }
}

impl Worker {
    fn new(
        image: Image,
        shared: Arc<Shared>,
        requests: Sender<Request>,
        wake: Box<dyn Fn()>,
    ) -> Result<Self> {
        const CLASS: PCWSTR = w!("MementoNotification");
        let icon = icon(&image)?;
        // SAFETY: noms valides ; réenregistrer la classe échoue sans effet.
        let window = unsafe {
            TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
            let instance = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                lpszClassName: CLASS,
                ..Default::default()
            };
            RegisterClassW(&class);
            // Fenêtre ordinaire : celles réservées aux messages ne reçoivent pas TaskbarCreated.
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                CLASS,
                &window_name(&crate::system::instance_name()),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )
            .context("fenêtre de notification")?
        };
        Ok(Self {
            window,
            icon,
            shared,
            requests,
            wake,
            added: false,
        })
    }

    fn run(&mut self) {
        let mut message = MSG::default();
        // SAFETY: file de messages de ce thread.
        while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
            match message.message {
                MSG_CLICK => match message.lParam.0 as u32 & 0xFFFF {
                    NIN_SELECT | KEY_SELECT => self.request(Request::Open),
                    WM_CONTEXTMENU => self.menu(message.wParam),
                    _ => {}
                },
                MSG_OPEN => self.request(Request::Open),
                MSG_REFRESH => self.refresh(),
                MSG_RESTORE => {
                    self.added = false;
                    self.refresh();
                }
                // SAFETY: message reçu à l'instant.
                _ => unsafe {
                    DispatchMessageW(&message);
                },
            }
        }
    }

    fn request(&self, request: Request) {
        let _ = self.requests.send(request);
        (self.wake)();
    }

    fn data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window,
            uID: ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: MSG_ICON,
            hIcon: self.icon,
            ..Default::default()
        };
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let tip = match *self.shared.buffer.lock() {
            Buffer::Paused => "Memento · tampon en pause",
            Buffer::Waiting => "Memento · en attente d'un jeu",
            Buffer::Active => "Memento · tampon actif",
        };
        for (slot, unit) in data.szTip.iter_mut().zip(tip.encode_utf16()) {
            *slot = unit;
        }
        data
    }

    fn refresh(&mut self) {
        let data = self.data();
        let wanted = self.shared.visible.load(Ordering::Relaxed);
        // SAFETY: structure complète, fenêtre et icône vivantes.
        unsafe {
            match (wanted, self.added) {
                (true, false) => {
                    // Si l'explorateur n'est pas prêt, il préviendra avec TaskbarCreated.
                    self.added = Shell_NotifyIconW(NIM_ADD, &data).as_bool();
                    let _ = Shell_NotifyIconW(NIM_SETVERSION, &data);
                }
                (true, true) => {
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
                }
                (false, true) => {
                    let _ = Shell_NotifyIconW(NIM_DELETE, &data);
                    self.added = false;
                }
                (false, false) => {}
            }
        }
    }

    fn menu(&self, anchor: WPARAM) {
        let buffer = match *self.shared.buffer.lock() {
            Buffer::Paused => w!("Activer le tampon"),
            Buffer::Waiting | Buffer::Active => w!("Mettre le tampon en pause"),
        };
        let entries = [
            (Request::Open, w!("Ouvrir Memento")),
            (Request::Clip, w!("Clipper")),
            (Request::ToggleBuffer, buffer),
            (Request::Quit, w!("Quitter")),
        ];
        // Coordonnées signées : un écran peut se trouver à gauche du principal.
        let at = POINT {
            x: i32::from(anchor.0 as u16 as i16),
            y: i32::from((anchor.0 >> 16) as u16 as i16),
        };
        // SAFETY: le menu est détruit avant la sortie ; la fenêtre appartient à ce thread.
        let chosen = unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            for (index, (request, label)) in entries.iter().enumerate() {
                if *request == Request::Quit {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                }
                let _ = AppendMenuW(menu, MF_STRING, index + 1, *label);
            }
            let _ = SetMenuDefaultItem(menu, 1, 0);
            // Demandé par Windows pour que le menu se ferme d'un clic ailleurs.
            let _ = SetForegroundWindow(self.window);
            let chosen = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                at.x,
                at.y,
                None,
                self.window,
                None,
            );
            let _ = DestroyMenu(menu);
            chosen.0 as usize
        };
        if let Some((request, _)) = chosen.checked_sub(1).and_then(|i| entries.get(i)) {
            self.request(*request);
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // SAFETY: objets créés par ce thread et libérés une seule fois.
        unsafe {
            if self.added {
                let _ = Shell_NotifyIconW(NIM_DELETE, &self.data());
            }
            let _ = DestroyWindow(self.window);
            let _ = DestroyIcon(self.icon);
        }
    }
}

fn icon(image: &Image) -> Result<HICON> {
    let side = image.size as i32;
    ensure!(
        image.rgba.len() == (image.size * image.size * 4) as usize,
        "image d'icône incomplète"
    );
    let bgra: Vec<u8> = image
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[r, g, b, a]| [b, g, r, a])
        .collect();
    // Masque ignoré par Windows quand l'image a sa propre transparence.
    // Une ligne d'un bit par pixel occupe un nombre pair d'octets.
    let mask = vec![0u8; (image.size.div_ceil(16) * 2 * image.size) as usize];
    // SAFETY: tampons de la taille annoncée ; CreateIconIndirect copie les deux bitmaps.
    unsafe {
        let color = CreateBitmap(side, side, 1, 32, Some(bgra.as_ptr().cast()));
        let mask = CreateBitmap(side, side, 1, 1, Some(mask.as_ptr().cast()));
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: true.into(),
            hbmMask: mask,
            hbmColor: color,
            ..Default::default()
        });
        let _ = DeleteObject(HGDIOBJ(color.0));
        let _ = DeleteObject(HGDIOBJ(mask.0));
        icon.context("icône de notification")
    }
}
