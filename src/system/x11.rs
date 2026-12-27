//! Bureau X11, ou XWayland : c'est là que tournent presque tous les jeux, ceux de Proton compris.

use std::sync::OnceLock;

use anyhow::{Context, Result};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::res::{self, ClientIdMask, ClientIdSpec};
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

x11rb::atom_manager! {
    pub(crate) Atoms: AtomsCookie {
        UTF8_STRING,
        _GTK_FRAME_EXTENTS,
        _NET_ACTIVE_WINDOW,
        _NET_CLIENT_LIST,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_WINDOW_TYPE_NOTIFICATION,
    }
}

/// Connexion au serveur X. Chaque thread qui attend des événements a la sienne.
pub(crate) struct Desk {
    pub conn: RustConnection,
    pub screen: usize,
    pub root: Window,
    pub atoms: Atoms,
    /// Le serveur sait à quel programme appartient une connexion.
    knows_owners: bool,
}

/// Le bureau est en Wayland : X n'y voit que les programmes qui passent par lui.
pub(crate) fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|name| !name.is_empty())
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind == "wayland")
}

impl Desk {
    pub fn open() -> Result<Self> {
        let (conn, screen) = x11rb::connect(None).context("aucun serveur X ne répond")?;
        let atoms = Atoms::new(&conn)?.reply()?;
        let knows_owners = conn
            .extension_information(res::X11_EXTENSION_NAME)?
            .is_some()
            && res::query_version(&conn, 1, 2)?
                .reply()
                .is_ok_and(|v| (v.server_major, v.server_minor) >= (1, 2));
        Ok(Self {
            root: conn.setup().roots[screen].root,
            conn,
            screen,
            atoms,
            knows_owners,
        })
    }

    /// Connexion commune, pour les questions sans suite. Absente si aucun serveur ne répond.
    pub fn shared() -> Option<&'static Self> {
        static DESK: OnceLock<Option<Desk>> = OnceLock::new();
        DESK.get_or_init(|| Self::open().ok()).as_ref()
    }

    /// Nombres rangés dans une propriété : fenêtres, atomes, tailles.
    pub fn numbers(&self, window: Window, property: Atom) -> Vec<u32> {
        let ask = self
            .conn
            .get_property(false, window, property, AtomEnum::ANY, 0, 4096);
        let reply = ask.ok().and_then(|cookie| cookie.reply().ok());
        reply
            .and_then(|reply| Some(reply.value32()?.collect()))
            .unwrap_or_default()
    }

    fn text(&self, window: Window, property: Atom) -> Option<String> {
        let ask = self
            .conn
            .get_property(false, window, property, AtomEnum::ANY, 0, 1024);
        let bytes = ask.ok()?.reply().ok()?.value;
        let text = String::from_utf8_lossy(&bytes);
        let text = text.trim_matches(['\0', ' ']);
        (!text.is_empty()).then(|| text.to_owned())
    }

    pub fn title(&self, window: Window) -> String {
        self.text(window, self.atoms._NET_WM_NAME)
            .or_else(|| self.text(window, AtomEnum::WM_NAME.into()))
            .unwrap_or_default()
    }

    /// Programme à qui appartient une fenêtre.
    pub fn owner(&self, window: Window) -> Option<u32> {
        let known = || {
            let spec = ClientIdSpec {
                client: window,
                mask: ClientIdMask::LOCAL_CLIENT_PID,
            };
            let reply = res::query_client_ids(&self.conn, &[spec]).ok()?;
            let ids = reply.reply().ok()?.ids;
            ids.iter().find_map(|id| id.value.first().copied())
        };
        // Un programme en bac à sable se trompe sur son propre numéro, pas le serveur.
        let known = self.knows_owners.then(known).flatten();
        known
            .or_else(|| {
                self.numbers(window, self.atoms._NET_WM_PID)
                    .first()
                    .copied()
            })
            .filter(|pid| *pid != 0)
    }
}
