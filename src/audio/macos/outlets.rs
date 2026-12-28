//! Sorties que Memento ajoute aux réglages Son de macOS, une par canal.
//!
//! Chacune est un périphérique agrégé qui ne contient que la vraie sortie du canal : une
//! application qui la choisit y joue directement, même si Memento s'arrête. Elle dit seulement
//! à Memento dans quel canal ranger l'application ; le volume et les effets passent, comme
//! toujours, par `lane`.

use std::ptr::NonNull;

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

pub(super) struct Outlet {
    pub object: Object,
    pub name: String,
    /// Vraie sortie où va le son.
    pub output: String,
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
        })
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
