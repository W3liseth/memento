//! Raccourcis demandés au bureau sous Wayland. C'est lui qui attribue la touche, avec l'accord de
//! l'utilisateur.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use super::super::{Action, Bindings, Hotkey, keys};
use super::{OnPress, Shared};
use crate::system::portal::{Declined, Options, Portal, Results};

const INTERFACE: &str = "org.freedesktop.portal.GlobalShortcuts";

/// Nom sous lequel le bureau retient un raccourci, et ce qu'il en dit à l'utilisateur.
fn describe(action: Action) -> (&'static str, &'static str) {
    match action {
        Action::Clip => ("clip", "Enregistrer un clip"),
        Action::NextOutput => ("sortie", "Changer de sortie audio"),
    }
}

pub(super) fn is_present() -> bool {
    Portal::open(INTERFACE).is_ok_and(|portal| {
        let present = portal.number("version") > 0;
        portal.close();
        present
    })
}

pub(super) fn spawn(shared: Arc<Mutex<Shared>>, on_press: OnPress) -> Result<Sender<()>> {
    let (waker, wakes) = mpsc::channel();
    let _ = waker.send(());
    std::thread::Builder::new()
        .name("raccourci".into())
        .spawn(move || {
            let mut bound: Option<Bound> = None;
            // Demande déjà faite, acceptée ou non : la refaire importunerait l'utilisateur.
            let mut asked = Bindings::default();
            while wakes.recv().is_ok() {
                let wanted = shared.lock().wanted;
                let idle = wanted == Bindings::default();
                if let Some(bound) = &bound {
                    bound.idle.store(idle, Ordering::Relaxed);
                }
                // La saisie d'un raccourci les éteint tous un instant : le bureau garde le sien.
                if idle || wanted == asked {
                    continue;
                }
                asked = wanted;
                drop(bound.take());
                let mut errors = [const { None }; Action::ALL.len()];
                match Bound::ask(&wanted, &on_press) {
                    Ok((opened, notes)) => {
                        bound = Some(opened);
                        errors = notes;
                    }
                    Err(e) => {
                        let reason = if e.is::<Declined>() {
                            "Le bureau n'a pas donné ce raccourci : la demande a été refusée."
                                .to_owned()
                        } else {
                            format!("Raccourci refusé par le bureau : {e:#}.")
                        };
                        for action in Action::ALL {
                            if wanted[action as usize].is_some() {
                                errors[action as usize] = Some(reason.clone());
                            }
                        }
                    }
                }
                shared.lock().errors = errors;
            }
        })
        .context("démarrage du thread de raccourci")?;
    Ok(waker)
}

/// Raccourcis accordés. Le bureau les reprend quand la connexion se ferme.
struct Bound {
    portal: Portal,
    idle: Arc<AtomicBool>,
}

impl Drop for Bound {
    fn drop(&mut self) {
        self.portal.clone().close();
    }
}

type Notes = [Option<String>; Action::ALL.len()];

impl Bound {
    fn ask(wanted: &Bindings, on_press: &OnPress) -> Result<(Self, Notes)> {
        let portal = Portal::open(INTERFACE)?;
        let bound = Self {
            portal: portal.clone(),
            idle: Arc::default(),
        };
        let session = portal.session()?;
        // Écouter d'abord : le raccourci peut servir aussitôt accordé.
        let presses = portal.main()?.receive_signal("Activated")?;
        let chosen = |action: &Action| Some((*action, wanted[*action as usize]?));
        let shortcuts: Vec<(&str, Options)> = Action::ALL
            .iter()
            .filter_map(chosen)
            .map(|(action, hotkey)| {
                let (id, text) = describe(action);
                let mut options = Options::from([("description", Value::from(text))]);
                if let Some(trigger) = trigger(hotkey) {
                    options.insert("preferred_trigger", trigger.into());
                }
                (id, options)
            })
            .collect();
        let results = portal.ask("BindShortcuts", |token| {
            let options = Options::from([("handle_token", Value::from(token))]);
            (session.clone(), shortcuts, "", options)
        })?;
        let given = given(&results);
        let mut notes = [const { None }; Action::ALL.len()];
        for (action, hotkey) in Action::ALL.iter().filter_map(chosen) {
            let (id, _) = describe(action);
            let description = given.iter().find(|(name, _)| name == id).map(|g| &*g.1);
            notes[action as usize] = note(hotkey, description);
        }

        let (on_press, idle) = (Arc::clone(on_press), Arc::clone(&bound.idle));
        std::thread::Builder::new()
            .name("raccourci-bureau".into())
            .spawn(move || {
                // S'arrête quand la connexion se ferme.
                for press in presses {
                    type Press = (OwnedObjectPath, String, u64, Results);
                    let Ok((from, id, _, _)) = press.body().deserialize::<Press>() else {
                        continue;
                    };
                    let pressed = Action::ALL.into_iter().find(|a| describe(*a).0 == id);
                    if let Some(action) = pressed
                        && from == session
                        && !idle.load(Ordering::Relaxed)
                    {
                        on_press.lock()(action);
                    }
                }
            })?;
        Ok((bound, notes))
    }
}

/// Raccourci écrit comme le demandent les portails : « CTRL+F9 ».
fn trigger(hotkey: Hotkey) -> Option<String> {
    let mut text = String::new();
    for (held, name) in [
        (hotkey.ctrl, "CTRL+"),
        (hotkey.alt, "ALT+"),
        (hotkey.shift, "SHIFT+"),
    ] {
        if held {
            text.push_str(name);
        }
    }
    text.push_str(&keys::find(hotkey.vk)?.symbol_name());
    Some(text)
}

/// Raccourcis accordés : leur nom et la touche que le bureau leur a attribuée.
fn given(results: &Results) -> Vec<(String, String)> {
    let Some(list) = results.get("shortcuts") else {
        return Vec::new();
    };
    let list: Vec<(String, Results)> = list
        .try_clone()
        .ok()
        .and_then(|list: OwnedValue| list.try_into().ok())
        .unwrap_or_default();
    list.into_iter()
        .map(|(id, options)| {
            let text = options.get("trigger_description");
            let text = text.and_then(|t| <&str>::try_from(&**t).ok());
            (id, text.unwrap_or_default().to_owned())
        })
        .collect()
}

/// Ce que l'utilisateur doit savoir si la touche accordée n'est pas celle qu'il a choisie.
fn note(hotkey: Hotkey, given: Option<&str>) -> Option<String> {
    let given = match given {
        None => return Some(format!("Le bureau n'a pas accordé {hotkey}.")),
        // Sans précision du bureau, rien ne dit que la touche diffère.
        Some("") => return None,
        Some(given) => given,
    };
    // « Press <Control>F9 » et « Ctrl+F9 » disent la même chose.
    let words = |text: &str| -> BTreeSet<String> {
        let text = text.to_lowercase();
        text.split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|word| !word.is_empty() && !matches!(*word, "press" | "appuyer" | "sur"))
            .map(|word| match word {
                "control" | "primary" => "ctrl".to_owned(),
                "maj" => "shift".to_owned(),
                word => word.to_owned(),
            })
            .collect()
    };
    let wanted = trigger(hotkey)?;
    (words(given) != words(&wanted)).then(|| {
        format!("Le bureau a attribué « {given} ». Pour changer, passer par ses propres réglages.")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_given_by_the_desktop_is_told_when_it_differs() {
        let hotkey = Hotkey::default();
        assert_eq!(trigger(hotkey).as_deref(), Some("CTRL+F9"));
        for same in ["Ctrl+F9", "Press <Control>F9", ""] {
            assert_eq!(note(hotkey, Some(same)), None, "{same}");
        }
        let other = note(hotkey, Some("Meta+F9")).expect("autre touche");
        assert!(other.contains("Meta+F9"));
        assert!(note(hotkey, None).is_some());
    }

    #[test]
    #[ignore = "demande un bus de session à part, avec le vrai portail"]
    fn the_desktop_gives_and_triggers_the_shortcuts() {
        use std::time::Duration;

        use super::super::HotkeyListener;
        use crate::system::portal::tests::Desktop;

        let desktop = Desktop::open(Vec::new());
        assert!(desktop.wait_for(INTERFACE), "portail absent ou trop ancien");
        assert!(is_present());
        let (sender, pressed) = mpsc::channel();
        let listener = HotkeyListener::spawn(Default::default(), move |action| {
            sender.send(action).expect("essai");
        })
        .expect("écoute");
        let output = Hotkey {
            vk: 0x4B,
            ..Hotkey::default()
        };
        listener.set([Some(Hotkey::default()), Some(output)]);
        let wait = Duration::from_secs(5);
        assert_eq!(pressed.recv_timeout(wait), Ok(Action::Clip));
        assert_eq!(pressed.recv_timeout(wait), Ok(Action::NextOutput));
        assert_eq!(listener.error(Action::Clip), None);
        let told = listener.error(Action::NextOutput).expect("autre touche");
        assert!(told.contains("Meta+K"), "{told}");
    }
}
