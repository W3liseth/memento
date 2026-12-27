//! Raccourcis globaux : pris au serveur X, ou demandés au bureau sous Wayland.

mod portal;
mod x11;

use std::sync::Arc;
use std::sync::mpsc::Sender;

use anyhow::Result;
use parking_lot::Mutex;

use super::{Action, Bindings};
use crate::system::x11::is_wayland;

#[derive(Default)]
struct Shared {
    wanted: Bindings,
    errors: [Option<String>; Action::ALL.len()],
}

/// Ce que déclenche un raccourci. Plusieurs fils peuvent l'appeler tour à tour.
type OnPress = Arc<Mutex<dyn Fn(Action) + Send>>;

pub struct HotkeyListener {
    shared: Arc<Mutex<Shared>>,
    way: Way,
}

enum Way {
    X11(x11::Listener),
    /// Relire les raccourcis voulus. Le fil s'arrête quand il disparaît.
    Portal(Sender<()>),
}

impl HotkeyListener {
    pub fn spawn(bindings: Bindings, on_press: impl Fn(Action) + Send + 'static) -> Result<Self> {
        let shared = Arc::new(Mutex::new(Shared {
            wanted: bindings,
            ..Shared::default()
        }));
        let on_press: OnPress = Arc::new(Mutex::new(on_press));
        let wayland = is_wayland();
        let way = if wayland && portal::is_present() {
            Way::Portal(portal::spawn(Arc::clone(&shared), on_press)?)
        } else {
            Way::X11(x11::Listener::spawn(
                Arc::clone(&shared),
                on_press,
                wayland,
            )?)
        };
        Ok(Self { shared, way })
    }

    pub fn set(&self, bindings: Bindings) {
        self.shared.lock().wanted = bindings;
        match &self.way {
            Way::X11(listener) => listener.wake(),
            Way::Portal(waker) => {
                let _ = waker.send(());
            }
        }
    }

    /// Raison pour laquelle le raccourci d'une action est inactif ou limité, le cas échéant.
    pub fn error(&self, action: Action) -> Option<String> {
        self.shared.lock().errors[action as usize].clone()
    }
}
