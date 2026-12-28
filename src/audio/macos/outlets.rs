//! Sorties que Memento ajoute aux réglages Son de macOS, une par canal.
//!
//! Chacune est un périphérique agrégé qui ne contient que la vraie sortie du canal : une
//! application qui la choisit y joue directement, même si Memento s'arrête. Elle dit seulement
//! à Memento dans quel canal ranger l'application ; le volume et les effets passent, comme
//! toujours, par `lane`.

use std::ptr::NonNull;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_core_audio::*;

use super::hal::{GLOBAL, Object, Property, SYSTEM, check};
use super::lane::{dictionary, list, number, text};
use crate::config::ChannelId;
use crate::system;

/// Identifiant de la sortie d'un canal, le même d'un lancement à l'autre.
pub(super) fn identifier(channel: ChannelId) -> String {
    format!("{}{}", prefix(), channel.0)
}

fn prefix() -> String {
    format!("{}.", system::instance_name().to_lowercase())
}

/// Le temps que toutes les applications qui démarrent soient vues.
pub(super) const SETTLING: Duration = Duration::from_millis(400);
/// Écart au plus entre l'ouverture d'une sortie et le départ de l'application qui la prend.
const TOGETHER: Duration = Duration::from_millis(600);

/// Une application qui joue vers la même vraie sortie qu'un canal.
pub(super) struct Candidate {
    pub process: Object,
    pub since: Instant,
    pub is_system: bool,
}

/// Qui vient de prendre une sortie ? macOS ne donne, pour chaque application, que la vraie
/// sortie derrière la nôtre. Il dit en revanche quand la nôtre se met à servir : c'est alors
/// l'application partie au même moment ou, si aucune ne part, la seule qui joue. Dans le doute,
/// personne.
pub(super) fn taker(opened: Instant, playing: &[Candidate]) -> Option<Object> {
    let gap = |c: &Candidate| opened.max(c.since) - opened.min(c.since);
    let starts = |c: &&Candidate| gap(c) < TOGETHER;
    let some_start = playing.iter().any(|c| starts(&c));
    let mut found = playing.iter().filter(|c| !some_start || starts(c));
    match (found.next(), found.next()) {
        (Some(only), None) if !only.is_system => Some(only.process),
        _ => None,
    }
}

pub(super) struct Outlet {
    pub object: Object,
    pub name: String,
    /// Vraie sortie où va le son.
    pub output: String,
    /// Depuis quand une application y joue.
    pub opened: Option<Instant>,
    /// Cette application a déjà été cherchée.
    pub judged: bool,
}

impl Outlet {
    pub fn new(channel: ChannelId, name: &str, output: &str) -> Result<Self> {
        let device = dictionary(&[(kAudioSubDeviceUIDKey, text(output))]);
        let description = dictionary(&[
            (kAudioAggregateDeviceNameKey, text(name)),
            (kAudioAggregateDeviceUIDKey, text(&identifier(channel))),
            (kAudioAggregateDeviceMainSubDeviceKey, text(output)),
            (kAudioAggregateDeviceIsPrivateKey, number(0)),
            (kAudioAggregateDeviceIsStackedKey, number(0)),
            (kAudioAggregateDeviceSubDeviceListKey, list(&[device])),
        ]);
        let mut object = 0;
        // SAFETY: NSDictionary et CFDictionary sont le même objet, de l'aveu d'Apple.
        let status = unsafe {
            AudioHardwareCreateAggregateDevice(
                &*Retained::as_ptr(&description).cast(),
                NonNull::from(&mut object),
            )
        };
        check(status, "création de la sortie")?;
        Ok(Self {
            object,
            name: name.to_owned(),
            output: output.to_owned(),
            opened: None,
            judged: false,
        })
    }

    pub fn look(&mut self) {
        let running = kAudioDevicePropertyDeviceIsRunningSomewhere;
        if !Property::new(self.object, running, GLOBAL).flag() {
            (self.opened, self.judged) = (None, false);
        } else if self.opened.is_none() {
            self.opened = Some(Instant::now());
        }
    }

    /// Envoie le son vers une autre vraie sortie, sans que les applications aient à rouvrir.
    pub fn lead_to(&mut self, output: &str) -> Result<()> {
        self.write(
            kAudioAggregateDevicePropertyFullSubDeviceList,
            &list(&[text(output)]),
        )
        .and_then(|()| self.write(kAudioAggregateDevicePropertyMainSubDevice, &text(output)))
        .context("changement de sortie")?;
        output.clone_into(&mut self.output);
        Ok(())
    }

    fn write(&self, selector: u32, value: &Retained<AnyObject>) -> Result<()> {
        let pointer = Retained::as_ptr(value);
        Property::new(self.object, selector, GLOBAL).set_raw(&pointer, size_of_val(&pointer))
    }
}

impl Drop for Outlet {
    fn drop(&mut self) {
        destroy(self.object);
    }
}

/// Retire ce qu'un arrêt brutal a laissé.
pub(super) fn clear() {
    let all = Property::new(SYSTEM, kAudioHardwarePropertyDevices, GLOBAL).objects();
    for object in all.unwrap_or_default() {
        let uid = Property::new(object, kAudioDevicePropertyDeviceUID, GLOBAL).text();
        if uid.is_ok_and(|uid| uid.starts_with(&prefix())) {
            destroy(object);
        }
    }
}

fn destroy(object: Object) {
    // SAFETY: périphérique agrégé créé par Memento ; un numéro périmé est une erreur ordinaire.
    unsafe { AudioHardwareDestroyAggregateDevice(object) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_is_given_only_to_the_application_that_took_it() {
        let opened = Instant::now();
        let candidate = |process, before, is_system| Candidate {
            process,
            since: opened - Duration::from_millis(before),
            is_system,
        };
        let old = || candidate(1, 60_000, false);
        assert_eq!(taker(opened, &[]), None);
        assert_eq!(taker(opened, &[old()]), Some(1), "elle change de sortie");
        assert_eq!(taker(opened, &[old(), candidate(2, 200, false)]), Some(2));
        assert_eq!(taker(opened, &[old(), candidate(2, 9_000, false)]), None);
        let both = [candidate(1, 100, false), candidate(2, 200, false)];
        assert_eq!(taker(opened, &both), None, "deux à la fois");
        let bell = [old(), candidate(2, 100, true)];
        assert_eq!(taker(opened, &bell), None, "un son du système");
    }
}
