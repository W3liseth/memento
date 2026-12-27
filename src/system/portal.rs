//! Demandes au bureau par les « portails » : partage d'écran et raccourcis, que Wayland ne laisse
//! pas prendre sans accord.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{Context, Result, bail};
use zbus::blocking::proxy::SignalIterator;
use zbus::blocking::{Connection, Proxy};
use zbus::proxy::CacheProperties;
use zbus::zvariant::{DynamicType, ObjectPath, OwnedObjectPath, OwnedValue, Value};

const SERVICE: &str = "org.freedesktop.portal.Desktop";
const PLACE: &str = "/org/freedesktop/portal/desktop";

pub(crate) type Options<'a> = HashMap<&'a str, Value<'a>>;
pub(crate) type Results = HashMap<String, OwnedValue>;

/// L'utilisateur a dit non. Lui redemander tout seul l'importunerait.
#[derive(Debug)]
pub(crate) struct Declined(pub &'static str);

impl std::fmt::Display for Declined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Declined {}

/// Accès à un portail. Le fermer met fin à tout ce qu'il a ouvert.
#[derive(Clone)]
pub(crate) struct Portal {
    conn: Connection,
    interface: &'static str,
}

impl Portal {
    pub fn open(interface: &'static str) -> Result<Self> {
        let conn = Connection::session().context("aucun bus de session")?;
        let portal = Self { conn, interface };
        // Certains bureaux veulent savoir qui demande : le nom du fichier `memento.desktop`. Les
        // plus anciens ne connaissent pas la question.
        if let Ok(place) = ObjectPath::try_from(PLACE)
            && let Ok(registry) = portal.proxy(place, "org.freedesktop.host.portal.Registry")
        {
            let _ = registry.call::<_, _, ()>("Register", &("memento", Options::new()));
        }
        Ok(portal)
    }

    fn proxy<'a>(&self, path: ObjectPath<'a>, interface: &'a str) -> Result<Proxy<'a>> {
        let builder = zbus::blocking::proxy::Builder::new(&self.conn);
        let builder = builder.destination(SERVICE)?.path(path)?;
        let builder = builder.interface(interface)?;
        Ok(builder.cache_properties(CacheProperties::No).build()?)
    }

    pub fn main(&self) -> Result<Proxy<'static>> {
        self.proxy(ObjectPath::try_from(PLACE)?, self.interface)
    }

    /// Nombre publié par le portail ; zéro s'il n'existe pas.
    pub fn number(&self, name: &str) -> u32 {
        let main = self.main().ok();
        main.and_then(|main| main.get_property(name).ok())
            .unwrap_or(0)
    }

    pub fn token() -> String {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        format!("memento_{}_{number}", std::process::id())
    }

    /// Fait une demande et attend la réponse du bureau, donc souvent celle de l'utilisateur.
    /// `body` reçoit le jeton qui nomme la demande.
    pub fn ask<B>(&self, method: &str, body: impl FnOnce(String) -> B) -> Result<Results>
    where
        B: serde::Serialize + DynamicType,
    {
        let token = Self::token();
        let sender = self.conn.unique_name().context("bus sans nom")?;
        let sender = sender.trim_start_matches(':').replace('.', "_");
        let path = format!("{PLACE}/request/{sender}/{token}");
        // Écouter avant de demander : la réponse peut être immédiate.
        let request = self.proxy(
            ObjectPath::try_from(path)?,
            "org.freedesktop.portal.Request",
        )?;
        let mut answers = request.receive_signal("Response")?;
        let _: OwnedObjectPath = self
            .main()?
            .call(method, &body(token))
            .with_context(|| format!("portail {}", self.interface))?;
        let answer = answers.next().context("le bureau n'a pas répondu")?;
        let (code, results): (u32, Results) = answer.body().deserialize()?;
        match code {
            0 => Ok(results),
            1 => Err(Declined("demande refusée").into()),
            _ => bail!("le bureau n'a pas pu répondre à la demande"),
        }
    }

    /// Ouvre une séance, que `closed` suit.
    pub fn session(&self) -> Result<OwnedObjectPath> {
        let results = self.ask("CreateSession", |token| {
            (Options::from([
                ("handle_token", token.into()),
                ("session_handle_token", Self::token().into()),
            ]),)
        })?;
        let handle = results.get("session_handle").context("séance sans nom")?;
        // Certains bureaux rendent un chemin, d'autres un texte.
        let path = match &**handle {
            Value::Str(text) => text.to_string(),
            Value::ObjectPath(path) => path.to_string(),
            _ => bail!("séance sans nom"),
        };
        Ok(OwnedObjectPath::try_from(path)?)
    }

    /// Rend la main quand le bureau, ou l'utilisateur, met fin à la séance.
    pub fn closed(&self, session: &OwnedObjectPath) -> Result<SignalIterator<'static>> {
        let session = self.proxy(
            session.clone().into_inner(),
            "org.freedesktop.portal.Session",
        )?;
        Ok(session.receive_signal("Closed")?)
    }

    pub fn close(self) {
        let _ = self.conn.close();
    }
}

/// Bureau d'essai : le vrai portail lui transmet les demandes, et il répond à la place de
/// l'utilisateur.
#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use zbus::object_server::SignalEmitter;

    use super::*;

    const BACKEND: &str = "org.freedesktop.impl.portal.desktop.essai";

    pub(crate) struct Desktop {
        conn: Connection,
        remembered: Arc<AtomicBool>,
    }

    struct Screens {
        /// Vidéos PipeWire données, dans l'ordre, à qui demande l'écran.
        nodes: std::vec::IntoIter<u32>,
        /// Un accord déjà donné a resservi.
        remembered: Arc<AtomicBool>,
    }

    struct Shortcuts;

    type Answer = (u32, HashMap<String, OwnedValue>);

    fn owned(value: Value<'_>) -> OwnedValue {
        value.try_to_owned().expect("valeur")
    }

    #[zbus::interface(name = "org.freedesktop.impl.portal.ScreenCast")]
    impl Screens {
        fn create_session(
            &self,
            _handle: ObjectPath<'_>,
            _session: ObjectPath<'_>,
            _app: &str,
            _options: Results,
        ) -> Answer {
            (0, Results::from([("session_id".into(), owned("1".into()))]))
        }

        fn select_sources(
            &self,
            _handle: ObjectPath<'_>,
            _session: ObjectPath<'_>,
            _app: &str,
            options: Results,
        ) -> Answer {
            let known = options.contains_key("restore_data");
            self.remembered.store(known, Ordering::Relaxed);
            (0, Results::new())
        }

        fn start(
            &mut self,
            _handle: ObjectPath<'_>,
            _session: ObjectPath<'_>,
            _app: &str,
            _parent: &str,
            _options: Results,
        ) -> Answer {
            let details = Options::from([("size", Value::from((1280i32, 720i32)))]);
            let node = self.nodes.next().expect("vidéo");
            let streams = Value::from(vec![(node, details)]);
            let kept = Value::from(("essai", 1u32, Value::from(1u32)));
            let results = [
                ("streams".into(), owned(streams)),
                ("persist_mode".into(), owned(2u32.into())),
                ("restore_data".into(), owned(kept)),
            ];
            (0, Results::from(results))
        }

        #[zbus(property)]
        fn available_source_types(&self) -> u32 {
            3
        }

        #[zbus(property)]
        fn available_cursor_modes(&self) -> u32 {
            3
        }

        #[zbus(property, name = "version")]
        fn version(&self) -> u32 {
            4
        }
    }

    #[zbus::interface(name = "org.freedesktop.impl.portal.GlobalShortcuts")]
    impl Shortcuts {
        fn create_session(
            &self,
            _handle: ObjectPath<'_>,
            _session: ObjectPath<'_>,
            _app: &str,
            _options: Results,
        ) -> Answer {
            (0, Results::new())
        }

        /// Accorde la touche voulue, sauf pour la sortie audio, déplacée ailleurs. Puis fait comme
        /// si l'utilisateur appuyait sur chacune.
        async fn bind_shortcuts(
            &self,
            _handle: ObjectPath<'_>,
            session: ObjectPath<'_>,
            shortcuts: Vec<(String, Results)>,
            _parent: &str,
            _options: Results,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) -> Answer {
            println!("raccourcis demandés : {shortcuts:?}");
            let given: Vec<(String, Options)> = shortcuts
                .iter()
                .map(|(id, _)| {
                    let key = if id == "clip" { "Ctrl+F9" } else { "Meta+K" };
                    let details = [
                        ("description", id.clone()),
                        ("trigger_description", key.into()),
                    ];
                    let details = details.map(|(name, text)| (name, Value::from(text)));
                    (id.clone(), Options::from(details))
                })
                .collect();
            let emitter = emitter.to_owned();
            let session = session.to_owned();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(500));
                for (id, _) in &shortcuts {
                    let pressed = Self::activated(&emitter, &session, id, 1, Options::new());
                    zbus::block_on(pressed).expect("signal");
                }
            });
            (
                0,
                Results::from([("shortcuts".into(), owned(given.into()))]),
            )
        }

        #[zbus(signal)]
        async fn activated(
            emitter: &SignalEmitter<'_>,
            session: &ObjectPath<'_>,
            id: &str,
            time: u64,
            options: Options<'_>,
        ) -> zbus::Result<()>;

        #[zbus(property, name = "version")]
        fn version(&self) -> u32 {
            1
        }
    }

    impl Desktop {
        /// Demande un bus à part, puis y attend le vrai portail.
        pub fn open(nodes: Vec<u32>) -> Self {
            let remembered = Arc::new(AtomicBool::new(false));
            let screens = Screens {
                nodes: nodes.into_iter(),
                remembered: Arc::clone(&remembered),
            };
            let conn = zbus::blocking::connection::Builder::session()
                .and_then(|b| b.serve_at(PLACE, screens))
                .and_then(|b| b.serve_at(PLACE, Shortcuts))
                .and_then(|b| b.name(BACKEND))
                .and_then(|b| b.build())
                .expect("bus de session");
            Self { conn, remembered }
        }

        pub fn remembered(&self) -> bool {
            self.remembered.load(Ordering::Relaxed)
        }

        pub fn wait_for(&self, interface: &'static str) -> bool {
            // Le portail cherche ses bureaux en démarrant : il est lancé après celui-ci.
            println!("bureau prêt : {:?}", self.conn.unique_name());
            for _ in 0..100 {
                let portal = Portal::open(interface).expect("bus");
                let ready = portal.number("version") > 0;
                portal.close();
                if ready {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            false
        }
    }
}
