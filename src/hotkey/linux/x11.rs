//! Raccourcis pris au serveur X.
//!
//! La touche est réservée pour que le jeu ne la reçoive pas, mais c'est le clavier brut qui la
//! signale : il parle même quand un jeu garde le clavier pour lui.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use parking_lot::Mutex;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{self, ConnectionExt as _, Device, EventMask, XIEventMask};
use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, Keycode, ModMask};

use super::super::{Action, Hotkey, keys};
use super::{OnPress, Shared};
use crate::system::x11::Desk;

const LIMITED: &str = "Ce bureau Wayland ne propose pas de raccourcis globaux : celui-ci ne \
    marche que quand un jeu lancé par XWayland est au premier plan.";

pub(super) struct Listener {
    waker: UnixStream,
    closing: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// `limited` : sous Wayland, le serveur X ne voit le clavier que dans ses propres fenêtres.
    pub fn spawn(shared: Arc<Mutex<Shared>>, on_press: OnPress, limited: bool) -> Result<Self> {
        let (waker, sleeper) = UnixStream::pair()?;
        waker.set_nonblocking(true)?;
        sleeper.set_nonblocking(true)?;
        let closing = Arc::new(AtomicBool::new(false));
        let mut keyboard = Keyboard::open(limited)?;
        let stop = Arc::clone(&closing);
        let thread = std::thread::Builder::new()
            .name("raccourci".into())
            .spawn(move || {
                let done = keyboard.run(&shared, &on_press, &sleeper, &stop);
                if let Err(e) = done {
                    let reason = Some(format!("Raccourcis interrompus : {e:#}."));
                    shared.lock().errors.fill(reason);
                }
            })
            .context("démarrage du thread de raccourci")?;
        Ok(Self {
            waker,
            closing,
            thread: Some(thread),
        })
    }

    pub fn wake(&self) {
        // Plein, le tube a déjà de quoi réveiller le fil.
        let _ = (&self.waker).write(&[1]);
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Relaxed);
        self.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Keyboard {
    desk: Desk,
    limited: bool,
    /// Touches réservées, leurs modificateurs et leur action.
    held: Vec<(Keycode, ModMask, Action)>,
    /// Touches enfoncées : le clavier les répète tant qu'elles le restent.
    down: Vec<Keycode>,
}

/// Verr. Maj et Verr. Num ne doivent rien changer.
const LOCKS: [u16; 4] = [0, 1 << 1, 1 << 4, 1 << 1 | 1 << 4];
/// Maj, Ctrl et Alt.
const MODIFIERS: u16 = 1 | 1 << 2 | 1 << 3;

fn modifiers(hotkey: Hotkey) -> ModMask {
    let mut mask = ModMask::default();
    for (held, modifier) in [
        (hotkey.shift, ModMask::SHIFT),
        (hotkey.ctrl, ModMask::CONTROL),
        (hotkey.alt, ModMask::M1),
    ] {
        if held {
            mask |= modifier;
        }
    }
    mask
}

impl Keyboard {
    fn open(limited: bool) -> Result<Self> {
        let desk = Desk::open()?;
        let version = desk.conn.xinput_xi_query_version(2, 1)?.reply();
        let version = version.context("serveur X sans clavier brut")?;
        anyhow::ensure!(
            (version.major_version, version.minor_version) >= (2, 1),
            "serveur X trop ancien"
        );
        let mask = XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE;
        let events = EventMask {
            deviceid: Device::ALL_MASTER.into(),
            mask: vec![mask],
        };
        xinput::xi_select_events(&desk.conn, desk.root, &[events])?.check()?;
        Ok(Self {
            desk,
            limited,
            held: Vec::new(),
            down: Vec::new(),
        })
    }

    fn run(
        &mut self,
        shared: &Mutex<Shared>,
        on_press: &OnPress,
        sleeper: &UnixStream,
        closing: &AtomicBool,
    ) -> Result<()> {
        self.bind(shared)?;
        loop {
            while let Some(event) = self.desk.conn.poll_for_event()? {
                match event {
                    Event::XinputRawKeyPress(key) => {
                        let code = Keycode::try_from(key.detail)?;
                        if !self.down.contains(&code) {
                            self.down.push(code);
                            if let Some(action) = self.action(code)? {
                                on_press.lock()(action);
                            }
                        }
                    }
                    Event::XinputRawKeyRelease(key) => {
                        self.down.retain(|code| u32::from(*code) != key.detail);
                    }
                    // Le clavier a changé de disposition.
                    Event::MappingNotify(_) => self.bind(shared)?,
                    _ => {}
                }
            }
            let wait = |fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let server = self.desk.conn.stream().as_raw_fd();
            let mut files = [wait(server), wait(sleeper.as_raw_fd())];
            // SAFETY: deux descripteurs ouverts, rangés dans un tableau local.
            unsafe { libc::poll(files.as_mut_ptr(), files.len() as libc::nfds_t, -1) };
            if files[1].revents != 0 {
                let mut bytes = [0; 64];
                while matches!((&*sleeper).read(&mut bytes), Ok(1..)) {}
                if closing.load(Ordering::Relaxed) {
                    return Ok(());
                }
                self.bind(shared)?;
            }
        }
    }

    fn action(&self, code: Keycode) -> Result<Option<Action>> {
        if !self.held.iter().any(|held| held.0 == code) {
            return Ok(None);
        }
        let state = self.desk.conn.query_pointer(self.desk.root)?.reply()?.mask;
        let state = ModMask::from(u16::from(state) & MODIFIERS);
        let found = self.held.iter().find(|h| h.0 == code && h.1 == state);
        Ok(found.map(|held| held.2))
    }

    /// Réserve les raccourcis voulus à la place des précédents.
    fn bind(&mut self, shared: &Mutex<Shared>) -> Result<()> {
        let conn = &self.desk.conn;
        for (code, mask, _) in self.held.drain(..) {
            for lock in LOCKS {
                conn.ungrab_key(code, self.desk.root, mask | ModMask::from(lock))?;
            }
        }
        let wanted = shared.lock().wanted;
        let mut errors = [const { None }; Action::ALL.len()];
        for action in Action::ALL {
            let Some(hotkey) = wanted[action as usize] else {
                continue;
            };
            let mask = modifiers(hotkey);
            let codes = codes(&self.desk, hotkey)?;
            let mut free = !codes.is_empty();
            for &code in &codes {
                for lock in LOCKS {
                    let mode = GrabMode::ASYNC;
                    let mask = mask | ModMask::from(lock);
                    let grab = conn.grab_key(false, self.desk.root, mask, code, mode, mode)?;
                    free &= grab.check().is_ok();
                }
            }
            let taken = codes.iter().map(|&code| (code, mask, action));
            if free {
                self.held.extend(taken);
                errors[action as usize] = self.limited.then(|| LIMITED.to_owned());
            } else {
                for &code in &codes {
                    for lock in LOCKS {
                        conn.ungrab_key(code, self.desk.root, mask | ModMask::from(lock))?;
                    }
                }
                errors[action as usize] = Some(if codes.is_empty() {
                    format!("Ce clavier n'a pas la touche de {hotkey}.")
                } else {
                    format!("{hotkey} est déjà pris par une autre application.")
                });
            }
        }
        conn.flush()?;
        shared.lock().errors = errors;
        Ok(())
    }
}

/// Touches du clavier qui portent ce symbole. Un chiffre se trouve aussi sur le pavé numérique.
fn codes(desk: &Desk, hotkey: Hotkey) -> Result<Vec<Keycode>> {
    let Some(key) = keys::find(hotkey.vk) else {
        return Ok(Vec::new());
    };
    let pad = (0x30..=0x39)
        .contains(&key.symbol)
        .then_some(key.symbol + 0xFF80);
    let setup = desk.conn.setup();
    let (first, last) = (setup.min_keycode, setup.max_keycode);
    let map = desk
        .conn
        .get_keyboard_mapping(first, last - first + 1)?
        .reply()?;
    let width = usize::from(map.keysyms_per_keycode).max(1);
    let found = map.keysyms.chunks(width).enumerate().filter(|(_, row)| {
        // Seule et avec Maj, dans la première disposition.
        let row = &row[..row.len().min(2)];
        row.contains(&key.symbol) || pad.is_some_and(|pad| row.contains(&pad))
    });
    Ok(found.map(|(index, _)| first + index as Keycode).collect())
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use x11rb::protocol::xproto::{KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
    use x11rb::protocol::xtest::ConnectionExt as _;

    use super::super::HotkeyListener;
    use super::*;

    fn code(desk: &Desk, vk: u32) -> Keycode {
        let hotkey = Hotkey {
            vk,
            ..Hotkey::default()
        };
        codes(desk, hotkey).expect("clavier")[0]
    }

    #[test]
    #[ignore = "demande un serveur X à part"]
    fn shortcuts_work_even_when_a_game_keeps_the_keyboard() {
        const CTRL: Keycode = 37;
        let desk = Desk::open().expect("serveur X");
        let (sender, pressed) = mpsc::channel();
        let clip = Hotkey::default();
        let output = Hotkey {
            alt: true,
            ctrl: false,
            shift: false,
            vk: 0x31,
        };
        let listener = HotkeyListener::spawn(Default::default(), move |action| {
            sender.send(action).expect("essai");
        })
        .expect("écoute");
        let wait = Duration::from_millis(400);
        let set = |bindings| {
            listener.set(bindings);
            std::thread::sleep(wait);
        };
        let send = |kind, code| {
            let sent = desk
                .conn
                .xtest_fake_input(kind, code, 0, desk.root, 0, 0, 0);
            sent.expect("clavier").check().expect("clavier");
        };
        let press = |modifier: Keycode, key: Keycode| {
            send(KEY_PRESS_EVENT, modifier);
            send(KEY_PRESS_EVENT, key);
            // Une touche tenue se répète.
            std::thread::sleep(Duration::from_millis(900));
            send(KEY_RELEASE_EVENT, key);
            send(KEY_RELEASE_EVENT, modifier);
            let mut seen = Vec::new();
            while let Ok(action) = pressed.recv_timeout(wait) {
                seen.push(action);
            }
            seen
        };
        let (f9, one, alt) = (code(&desk, 0x78), code(&desk, 0x31), 64);

        assert!(press(CTRL, f9).is_empty(), "rien n'est encore réservé");
        set([Some(clip), Some(output)]);
        assert_eq!(listener.error(Action::Clip), None);
        assert_eq!(press(CTRL, f9), [Action::Clip]);
        assert_eq!(press(alt, one), [Action::NextOutput]);
        assert!(press(alt, f9).is_empty(), "autre modificateur");

        // Un jeu qui garde le clavier pour lui.
        let mode = GrabMode::ASYNC;
        let grab = desk
            .conn
            .grab_keyboard(false, desk.root, x11rb::CURRENT_TIME, mode, mode);
        grab.expect("prise").reply().expect("prise");
        assert_eq!(press(CTRL, f9), [Action::Clip]);
        desk.conn
            .ungrab_keyboard(x11rb::CURRENT_TIME)
            .expect("prise")
            .check()
            .expect("prise");

        set([None, None]);
        assert!(press(CTRL, f9).is_empty(), "plus rien n'est réservé");
        // Une autre application prend la touche.
        let grab = desk.conn.grab_key(
            false,
            desk.root,
            ModMask::CONTROL,
            f9,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        );
        grab.expect("prise").check().expect("prise");
        set([Some(clip), None]);
        let refusal = listener.error(Action::Clip).expect("refus");
        assert!(refusal.contains("déjà pris"), "{refusal}");
    }
}
