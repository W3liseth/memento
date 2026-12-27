//! Raccourcis enregistrés auprès de Windows par `RegisterHotKey`.

use std::sync::Arc;
use std::sync::mpsc;
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use parking_lot::Mutex;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyNameTextW, HOT_KEY_MODIFIERS, MAPVK_VK_TO_VSC_EX, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MapVirtualKeyW, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_APP, WM_HOTKEY, WM_QUIT,
};

use super::{Action, Bindings, Hotkey};

const MSG_REBIND: u32 = WM_APP + 1;

/// Identifiant donné à Windows.
fn id(action: Action) -> i32 {
    action as i32 + 1
}

fn modifiers(hotkey: Hotkey) -> HOT_KEY_MODIFIERS {
    let mut flags = MOD_NOREPEAT;
    if hotkey.ctrl {
        flags |= MOD_CONTROL;
    }
    if hotkey.alt {
        flags |= MOD_ALT;
    }
    if hotkey.shift {
        flags |= MOD_SHIFT;
    }
    flags
}

/// Nom de la touche dans la disposition de clavier de l'utilisateur.
pub(super) fn key_name(vk: u32) -> Option<String> {
    // SAFETY: tampon local dont la longueur est portée par la slice.
    unsafe {
        let scan = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX);
        let extended = scan & 0xE000 != 0 || matches!(vk, 0x21..=0x28 | 0x2D | 0x2E);
        let lparam = ((scan & 0xFF) << 16) | (u32::from(extended) << 24);
        let mut buffer = [0u16; 64];
        let length = GetKeyNameTextW(lparam as i32, &mut buffer);
        (length > 0).then(|| String::from_utf16_lossy(&buffer[..length as usize]))
    }
}

#[derive(Default)]
struct Shared {
    wanted: Bindings,
    errors: [Option<String>; Action::ALL.len()],
}

/// Thread dédié à `RegisterHotKey`, qui exige une boucle de messages.
pub struct HotkeyListener {
    thread_id: u32,
    shared: Arc<Mutex<Shared>>,
    thread: Option<JoinHandle<()>>,
}

impl HotkeyListener {
    pub fn spawn(bindings: Bindings, on_press: impl Fn(Action) + Send + 'static) -> Result<Self> {
        let shared = Arc::new(Mutex::new(Shared {
            wanted: bindings,
            ..Shared::default()
        }));
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("raccourci".into())
            .spawn(move || run(&thread_shared, &ready_tx, on_press))
            .context("démarrage du thread de raccourci")?;
        let thread_id = ready_rx.recv().context("thread de raccourci interrompu")?;
        Ok(Self {
            thread_id,
            shared,
            thread: Some(thread),
        })
    }

    pub fn set(&self, bindings: Bindings) {
        self.shared.lock().wanted = bindings;
        self.post(MSG_REBIND);
    }

    /// Raison pour laquelle le raccourci d'une action est inactif, le cas échéant.
    pub fn error(&self, action: Action) -> Option<String> {
        self.shared.lock().errors[action as usize].clone()
    }

    fn post(&self, message: u32) {
        // SAFETY: message sans pointeur vers un thread que l'on possède.
        let _ = unsafe { PostThreadMessageW(self.thread_id, message, WPARAM(0), LPARAM(0)) };
    }
}

impl Drop for HotkeyListener {
    fn drop(&mut self) {
        self.post(WM_QUIT);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(shared: &Mutex<Shared>, ready: &mpsc::Sender<u32>, on_press: impl Fn(Action)) {
    let mut message = MSG::default();
    // SAFETY: tous les appels portent sur la file de messages de ce thread.
    unsafe {
        // Force la création de la file avant que quiconque n'y poste.
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
        rebind(shared);
        let _ = ready.send(GetCurrentThreadId());
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            match message.message {
                WM_HOTKEY => {
                    let pressed = |a: &Action| id(*a) as usize == message.wParam.0;
                    if let Some(action) = Action::ALL.into_iter().find(pressed) {
                        on_press(action);
                    }
                }
                MSG_REBIND => rebind(shared),
                _ => {}
            }
        }
        for action in Action::ALL {
            let _ = UnregisterHotKey(None, id(action));
        }
    }
}

fn rebind(shared: &Mutex<Shared>) {
    let mut shared = shared.lock();
    // SAFETY: enregistrement lié au thread courant ; l'échec est remonté à l'interface.
    unsafe {
        for action in Action::ALL {
            let _ = UnregisterHotKey(None, id(action));
        }
        for action in Action::ALL {
            shared.errors[action as usize] = shared.wanted[action as usize].and_then(|hotkey| {
                RegisterHotKey(None, id(action), modifiers(hotkey), hotkey.vk)
                    .err()
                    .map(|_| format!("{hotkey} est déjà pris par une autre application."))
            });
        }
    }
}

/// Combinaison actuellement enfoncée, lue directement au clavier pour couvrir toutes les
/// touches. `None` tant que seuls des modificateurs sont tenus.
pub fn pressed_combination(_ctx: &eframe::egui::Context) -> Option<Hotkey> {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    // SAFETY: lecture d'état sans pointeur.
    let held = |vk: u32| unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0;
    let ignored = |vk: u32| {
        // Modificateurs, verrouillages, touches Windows, codes d'IME et codes réservés.
        matches!(vk, 0x10..=0x12 | 0x14..=0x1A | 0x1C..=0x1F | 0x5B | 0x5C | 0x90 | 0xA0..=0xA5)
            || vk >= 0xE5
    };
    let vk = (0x08..0xFF).find(|&vk| !ignored(vk) && held(vk))?;
    Some(Hotkey {
        ctrl: held(0x11),
        alt: held(0x12),
        shift: held(0x10),
        vk,
    })
}
