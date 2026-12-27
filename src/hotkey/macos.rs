//! Raccourcis globaux de macOS. Ils ne demandent aucune autorisation : Memento ne voit que les
//! combinaisons qu'il a réservées.

use std::cell::RefCell;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr;

use anyhow::{Result, ensure};
use objc2_core_foundation::{CFData, CFString};

use super::keys::{Key, find};
use super::{Action, Bindings, Hotkey};

/// Interfaces de Carbon qui n'ont pas de remplaçant.
mod carbon {
    use super::*;

    pub const KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
    pub const PRESSED: u32 = 5;
    pub const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
    pub const HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
    pub const SHIFT: u32 = 1 << 9;
    pub const OPTION: u32 = 1 << 11;
    pub const CONTROL: u32 = 1 << 12;
    /// Une autre application tient déjà cette combinaison.
    pub const TAKEN: i32 = -9878;

    #[repr(C)]
    pub struct EventKind {
        pub class: u32,
        pub kind: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct HotKeyId {
        pub signature: u32,
        pub id: u32,
    }

    pub type Handler = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i32;

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        pub static kTISPropertyUnicodeKeyLayoutData: &'static CFString;
        pub fn GetEventDispatcherTarget() -> *mut c_void;
        pub fn InstallEventHandler(
            target: *mut c_void,
            handler: Handler,
            count: usize,
            kinds: *const EventKind,
            context: *mut c_void,
            out: *mut *mut c_void,
        ) -> i32;
        pub fn RemoveEventHandler(handler: *mut c_void) -> i32;
        pub fn RegisterEventHotKey(
            code: u32,
            modifiers: u32,
            id: HotKeyId,
            target: *mut c_void,
            options: u32,
            out: *mut *mut c_void,
        ) -> i32;
        pub fn UnregisterEventHotKey(hotkey: *mut c_void) -> i32;
        pub fn GetEventParameter(
            event: *mut c_void,
            name: u32,
            kind: u32,
            actual_kind: *mut u32,
            size: usize,
            actual_size: *mut usize,
            data: *mut c_void,
        ) -> i32;
        pub fn TISCopyCurrentKeyboardLayoutInputSource() -> *mut c_void;
        pub fn TISGetInputSourceProperty(source: *mut c_void, key: &CFString) -> *const CFData;
        pub fn LMGetKbdType() -> u8;
        pub fn UCKeyTranslate(
            layout: *const c_void,
            code: u16,
            action: u16,
            modifiers: u32,
            keyboard: u32,
            options: u32,
            dead_keys: *mut u32,
            size: usize,
            length: *mut usize,
            text: *mut u16,
        ) -> i32;
        pub fn CFRelease(object: *const c_void);
    }
}

type OnPress = Box<dyn Fn(Action)>;

/// À créer et à utiliser sur le fil de l'interface, où macOS livre les raccourcis.
pub struct HotkeyListener {
    state: RefCell<State>,
    handler: *mut c_void,
    /// Ce que `pressed` appelle. Libéré après lui, dans `Drop`.
    on_press: *mut OnPress,
    _main_thread: PhantomData<*const ()>,
}

#[derive(Default)]
struct State {
    wanted: Bindings,
    registered: [Option<Registration>; Action::ALL.len()],
    errors: [Option<String>; Action::ALL.len()],
}

/// Combinaison réservée auprès de macOS.
struct Registration(*mut c_void);

impl Registration {
    fn new(hotkey: Hotkey, action: Action) -> std::result::Result<Self, String> {
        let code = find(hotkey.vk).and_then(code_of);
        let code = code.ok_or_else(|| format!("{hotkey} n'existe pas sur un clavier de Mac"))?;
        let held = [
            (hotkey.ctrl, carbon::CONTROL),
            (hotkey.alt, carbon::OPTION),
            (hotkey.shift, carbon::SHIFT),
        ];
        let modifiers = held.iter().filter(|(held, _)| *held).map(|(_, flag)| flag);
        let id = carbon::HotKeyId {
            signature: u32::from_be_bytes(*b"mmto"),
            id: action as u32,
        };
        let mut handle = ptr::null_mut();
        // SAFETY: pointeur valide pendant l'appel.
        let status = unsafe {
            carbon::RegisterEventHotKey(
                u32::from(code),
                modifiers.sum(),
                id,
                carbon::GetEventDispatcherTarget(),
                0,
                &raw mut handle,
            )
        };
        match status {
            0 => Ok(Self(handle)),
            carbon::TAKEN => Err(format!("{hotkey} est déjà pris par une autre application")),
            _ => Err(format!("{hotkey} est refusé par macOS ({status})")),
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: combinaison réservée par `new`, rendue une seule fois.
        unsafe { carbon::UnregisterEventHotKey(self.0) };
    }
}

impl HotkeyListener {
    pub fn spawn(bindings: Bindings, on_press: impl Fn(Action) + Send + 'static) -> Result<Self> {
        let on_press: *mut OnPress = Box::into_raw(Box::new(Box::new(on_press)));
        let kind = carbon::EventKind {
            class: carbon::KEYBOARD,
            kind: carbon::PRESSED,
        };
        let mut handler = ptr::null_mut();
        // SAFETY: `on_press` vit jusqu'au retrait de `pressed`, dans `Drop`.
        let status = unsafe {
            carbon::InstallEventHandler(
                carbon::GetEventDispatcherTarget(),
                pressed,
                1,
                &raw const kind,
                on_press.cast(),
                &raw mut handler,
            )
        };
        let listener = Self {
            state: RefCell::default(),
            handler,
            on_press,
            _main_thread: PhantomData,
        };
        ensure!(status == 0, "macOS refuse les raccourcis ({status})");
        listener.set(bindings);
        Ok(listener)
    }

    pub fn set(&self, bindings: Bindings) {
        let mut state = self.state.borrow_mut();
        if state.wanted == bindings {
            return;
        }
        state.wanted = bindings;
        // Tout rendre d'abord : deux actions peuvent échanger leurs combinaisons.
        state.registered = Default::default();
        for action in Action::ALL {
            let index = action as usize;
            let registration = bindings[index].map(|hotkey| Registration::new(hotkey, action));
            (state.registered[index], state.errors[index]) = match registration {
                None => (None, None),
                Some(Ok(registration)) => (Some(registration), None),
                Some(Err(reason)) => (None, Some(reason)),
            };
        }
    }

    /// Raison pour laquelle le raccourci d'une action est inactif, le cas échéant.
    pub fn error(&self, action: Action) -> Option<String> {
        self.state.borrow().errors[action as usize].clone()
    }
}

impl Drop for HotkeyListener {
    fn drop(&mut self) {
        self.state.borrow_mut().registered = Default::default();
        // SAFETY: une fois retiré, `pressed` n'est plus appelé : `on_press` n'est alors plus à
        // personne d'autre.
        unsafe {
            if !self.handler.is_null() {
                carbon::RemoveEventHandler(self.handler);
            }
            drop(Box::from_raw(self.on_press));
        }
    }
}

/// Appelée par macOS, sur le fil de l'interface, à chaque raccourci.
unsafe extern "C" fn pressed(_: *mut c_void, event: *mut c_void, on_press: *mut c_void) -> i32 {
    let mut id = carbon::HotKeyId::default();
    // SAFETY: événement vivant, et structure de la taille annoncée.
    let status = unsafe {
        carbon::GetEventParameter(
            event,
            carbon::DIRECT_OBJECT,
            carbon::HOT_KEY_ID,
            ptr::null_mut(),
            size_of_val(&id),
            ptr::null_mut(),
            (&raw mut id).cast(),
        )
    };
    let action = Action::ALL.into_iter().find(|a| *a as u32 == id.id);
    if status == 0
        && let Some(action) = action
    {
        // SAFETY: `on_press` vient de `spawn` et vit jusqu'au retrait de cette fonction.
        unsafe { (*on_press.cast::<OnPress>())(action) };
    }
    0
}

/// Place d'une touche sur le clavier de l'utilisateur. Une lettre change de place d'un pays à
/// l'autre ; les autres touches ont une place fixe.
fn code_of(key: &Key) -> Option<u16> {
    let letter = key.letter().and_then(|letter| {
        let layout = Layout::current()?;
        (0..=50).find(|code| layout.types(*code) == Some(letter))
    });
    letter.or(key.code)
}

/// Disposition du clavier en service.
struct Layout {
    source: *mut c_void,
    data: *const c_void,
}

impl Layout {
    fn current() -> Option<Self> {
        // SAFETY: la source est rendue à libérer, et ses données vivent autant qu'elle.
        unsafe {
            let source = carbon::TISCopyCurrentKeyboardLayoutInputSource();
            if source.is_null() {
                return None;
            }
            let key = carbon::kTISPropertyUnicodeKeyLayoutData;
            let data = carbon::TISGetInputSourceProperty(source, key).as_ref();
            Some(Self {
                source,
                data: data.map_or(ptr::null(), |data| data.byte_ptr().cast()),
            })
        }
    }

    /// Caractère qu'écrit une touche seule.
    fn types(&self, code: u16) -> Option<char> {
        /// Dire ce que la touche afficherait, sans attendre la lettre qui suit un accent.
        const DISPLAY: u16 = 3;
        const NO_DEAD_KEYS: u32 = 1;
        if self.data.is_null() {
            return None;
        }
        let (mut dead, mut length, mut text) = (0, 0, [0u16; 4]);
        // SAFETY: disposition vivante, et tampon de la taille annoncée.
        let status = unsafe {
            carbon::UCKeyTranslate(
                self.data,
                code,
                DISPLAY,
                0,
                u32::from(carbon::LMGetKbdType()),
                NO_DEAD_KEYS,
                &raw mut dead,
                text.len(),
                &raw mut length,
                text.as_mut_ptr(),
            )
        };
        let text = text.get(..length).filter(|_| status == 0)?;
        char::decode_utf16(text.iter().copied()).next()?.ok()
    }
}

impl Drop for Layout {
    fn drop(&mut self) {
        // SAFETY: source rendue à libérer par `current`.
        unsafe { carbon::CFRelease(self.source) };
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Codes de l'en-tête Events.h, pour un clavier américain comme pour tout autre.
    #[test]
    fn a_function_key_keeps_its_place() {
        let code = |vk| find(vk).and_then(code_of);
        assert_eq!(code(0x78), Some(101), "F9");
        assert_eq!(code(0x20), Some(49), "espace");
        assert_eq!(code(0x87), None, "F24 n'existe pas sur un Mac");
    }

    /// Appuie sur une touche comme le ferait un clavier.
    fn press(code: u16, flags: objc2_core_graphics::CGEventFlags) {
        use objc2_core_graphics::{CGEvent, CGEventTapLocation};
        for down in [true, false] {
            let event = CGEvent::new_keyboard_event(None, code, down);
            CGEvent::set_flags(event.as_deref(), flags);
            CGEvent::post(CGEventTapLocation::HIDEventTap, event.as_deref());
        }
    }

    /// Pour l'essai du vrai programme, par `installeurs/essai-macos.sh`.
    #[test]
    #[ignore = "appuie sur Ctrl + F9"]
    fn the_clip_shortcut_is_pressed() {
        press(101, objc2_core_graphics::CGEventFlags::MaskControl);
        // L'appui part après le retour de l'appel.
        std::thread::sleep(std::time::Duration::from_millis(300));
    }

    #[test]
    #[ignore = "appuie sur des touches ; demande le premier fil"]
    pub(crate) fn shortcuts_work_whatever_has_the_keyboard() {
        use std::sync::mpsc;
        use std::time::Duration;

        use objc2_core_graphics::CGEventFlags;

        use crate::overlay::macos_tests::pump;

        println!(
            "droit d'appuyer : {}",
            objc2_core_graphics::CGPreflightPostEventAccess()
        );
        pump(Duration::from_millis(300));
        let (sender, presses) = mpsc::channel();
        let clip = Hotkey::default();
        let letter = Hotkey {
            alt: true,
            vk: u32::from(b'M'),
            ..clip
        };
        let listener = HotkeyListener::spawn([Some(clip), None], move |action| {
            sender.send(action).expect("essai en cours");
        });
        let listener = listener.expect("raccourcis");
        assert_eq!(listener.error(Action::Clip), None);
        let heard = || {
            pump(Duration::from_millis(500));
            presses.try_iter().collect::<Vec<_>>()
        };
        let control = CGEventFlags::MaskControl;
        // Diagnostic provisoire.
        {
            use objc2_core_graphics::{
                CGEvent, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
            };
            let fn_key = CGEventFlags::MaskSecondaryFn;
            for (name, flags) in [("ctrl", control), ("ctrl+fn", control | fn_key)] {
                for tap in [
                    CGEventTapLocation::HIDEventTap,
                    CGEventTapLocation::SessionEventTap,
                    CGEventTapLocation::AnnotatedSessionEventTap,
                ] {
                    for real in [false, true] {
                        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
                        let hit = |code: u16, down: bool, flags| {
                            let event = CGEvent::new_keyboard_event(source.as_deref(), code, down);
                            CGEvent::set_flags(event.as_deref(), flags);
                            CGEvent::post(tap, event.as_deref());
                            std::thread::sleep(Duration::from_millis(30));
                        };
                        if real {
                            hit(59, true, control);
                        }
                        hit(101, true, flags);
                        hit(101, false, flags);
                        if real {
                            hit(59, false, CGEventFlags::empty());
                        }
                        println!("{name}, {tap:?}, touche Ctrl {real} : {:?}", heard());
                    }
                }
            }
        }
        // Clavier américain : F9, puis M.
        press(101, control);
        assert_eq!(heard(), [Action::Clip]);
        press(101, CGEventFlags::empty());
        assert_eq!(heard(), [], "sans Ctrl");
        listener.set([Some(letter), Some(clip)]);
        press(101, control);
        assert_eq!(heard(), [Action::NextOutput], "combinaisons échangées");
        press(46, control | CGEventFlags::MaskAlternate);
        assert_eq!(heard(), [Action::Clip], "une lettre");
        drop(listener);
        press(101, control);
        assert_eq!(heard(), [], "raccourcis rendus");
    }
}
