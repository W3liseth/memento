//! Propriétés de Core Audio : lecture, écriture, périphériques, volumes.

use std::ffi::c_void;
use std::ptr::NonNull;

use anyhow::{Context, Result, ensure};
use objc2::rc::Retained;
use objc2_core_audio::*;
use objc2_core_audio_types::{AudioTimeStamp, AudioTimeStampFlags};
use objc2_foundation::NSString;

use crate::audio::Device;
use crate::system::{TICKS_PER_SECOND, now_ticks};

/// Tout, dans Core Audio, est un objet désigné par un numéro.
pub(super) type Object = AudioObjectID;

pub(super) const SYSTEM: Object = kAudioObjectSystemObject as Object;
pub(super) const GLOBAL: u32 = kAudioObjectPropertyScopeGlobal;
pub(super) const INPUT: u32 = kAudioObjectPropertyScopeInput;
pub(super) const OUTPUT: u32 = kAudioObjectPropertyScopeOutput;

/// Début de l'identifiant des périphériques que Memento crée pour lui-même.
pub(super) const OWN: &str = "memento-";

/// Types que Core Audio échange tels quels.
///
/// # Safety
/// Toute suite d'octets doit en être une valeur valable.
pub(super) unsafe trait Plain: Copy + Default {}
unsafe impl Plain for u32 {}
unsafe impl Plain for i32 {}
unsafe impl Plain for f32 {}
unsafe impl Plain for f64 {}
unsafe impl Plain for [u32; 2] {}

/// Propriété d'un objet. `element` vaut 0, ou le numéro d'une voie.
#[derive(Clone, Copy)]
pub(super) struct Property {
    object: Object,
    address: AudioObjectPropertyAddress,
}

impl Property {
    pub fn new(object: Object, selector: u32, scope: u32) -> Self {
        Self::of_channel(object, selector, scope, kAudioObjectPropertyElementMain)
    }

    pub fn of_channel(object: Object, selector: u32, scope: u32, element: u32) -> Self {
        Self {
            object,
            address: AudioObjectPropertyAddress {
                mSelector: selector,
                mScope: scope,
                mElement: element,
            },
        }
    }

    pub fn exists(&self) -> bool {
        // SAFETY: adresse valide pendant l'appel.
        unsafe { AudioObjectHasProperty(self.object, NonNull::from(&self.address)) }
    }

    fn can_change(&self) -> bool {
        let mut settable = 0;
        // SAFETY: pointeurs valides pendant l'appel.
        let status = unsafe {
            AudioObjectIsPropertySettable(
                self.object,
                NonNull::from(&self.address),
                NonNull::from(&mut settable),
            )
        };
        status == 0 && settable != 0
    }

    pub fn get<T: Plain>(&self) -> Result<T> {
        let mut value = T::default();
        let mut size = size_of::<T>() as u32;
        // SAFETY: Core Audio n'écrit pas plus que la taille annoncée, et T accepte tout octet.
        let status = unsafe {
            AudioObjectGetPropertyData(
                self.object,
                NonNull::from(&self.address),
                0,
                std::ptr::null(),
                NonNull::from(&mut size),
                NonNull::from(&mut value).cast(),
            )
        };
        check(status, "lecture")?;
        ensure!(size as usize == size_of::<T>(), "réponse incomplète");
        Ok(value)
    }

    pub fn flag(&self) -> bool {
        self.get::<u32>().is_ok_and(|value| value != 0)
    }

    pub fn set<T: Plain>(&self, value: T) -> Result<()> {
        self.set_raw(&value, size_of::<T>())
    }

    /// `size` octets au plus sont lus dans `value`.
    pub fn set_raw<T: ?Sized>(&self, value: &T, size: usize) -> Result<()> {
        ensure!(size <= size_of_val(value), "taille annoncée trop grande");
        // SAFETY: `value` porte au moins `size` octets, que Core Audio ne fait que lire.
        let status = unsafe {
            AudioObjectSetPropertyData(
                self.object,
                NonNull::from(&self.address),
                0,
                std::ptr::null(),
                size as u32,
                NonNull::from(value).cast::<c_void>(),
            )
        };
        check(status, "réglage")
    }

    pub fn objects(&self) -> Result<Vec<Object>> {
        // La liste peut s'allonger entre les deux appels : le second dit combien il en rend.
        let mut size = 0;
        // SAFETY: pointeurs valides pendant l'appel.
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                self.object,
                NonNull::from(&self.address),
                0,
                std::ptr::null(),
                NonNull::from(&mut size),
            )
        };
        check(status, "liste")?;
        let mut list = vec![0; size as usize / size_of::<Object>()];
        if list.is_empty() {
            return Ok(list);
        }
        // SAFETY: le tampon a la taille annoncée.
        let status = unsafe {
            AudioObjectGetPropertyData(
                self.object,
                NonNull::from(&self.address),
                0,
                std::ptr::null(),
                NonNull::from(&mut size),
                NonNull::from(list.as_mut_slice()).cast(),
            )
        };
        check(status, "liste")?;
        list.truncate(size as usize / size_of::<Object>());
        Ok(list)
    }

    pub fn text(&self) -> Result<String> {
        let mut text: *mut NSString = std::ptr::null_mut();
        let mut size = size_of_val(&text) as u32;
        // SAFETY: ces propriétés rendent une CFString, interchangeable avec NSString, que
        // l'appelant doit libérer : c'est ce que fait Retained.
        let text = unsafe {
            let status = AudioObjectGetPropertyData(
                self.object,
                NonNull::from(&self.address),
                0,
                std::ptr::null(),
                NonNull::from(&mut size),
                NonNull::from(&mut text).cast(),
            );
            check(status, "lecture")?;
            Retained::from_raw(text)
        };
        Ok(text.context("texte absent")?.to_string())
    }
}

/// Instant où finit un bloc de `frames` trames que macOS dit avoir pris à partir de `start`.
///
/// Dater à l'arrivée ferait passer pour un manque le retard d'une machine occupée.
pub(super) fn end_of(start: &AudioTimeStamp, frames: usize, rate: f64) -> i64 {
    let now = now_ticks();
    static OLD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *OLD.get_or_init(|| std::env::var_os("ESSAI_ARRIVEE").is_some()) {
        return now;
    }
    if !start.mFlags.contains(AudioTimeStampFlags::HostTimeValid) {
        return now;
    }
    // SAFETY: lecture de l'horloge et conversion, permises sur le thread audio.
    let nanos = unsafe {
        let age = AudioGetCurrentHostTime().saturating_sub(start.mHostTime);
        AudioConvertHostTimeToNanos(age)
    };
    let lasted = (frames as f64 * TICKS_PER_SECOND as f64 / rate) as i64;
    let end = i64::try_from(nanos / 100).map_or(now, |age| now - age + lasted);
    // Un pilote qui se trompe ne doit pas envoyer le son ailleurs dans le clip.
    if (end - now).abs() < TICKS_PER_SECOND {
        end
    } else {
        now
    }
}

/// Core Audio code ses erreurs sur quatre lettres.
pub(super) fn check(status: i32, what: &str) -> Result<()> {
    let letters = status.to_be_bytes();
    let code = match str::from_utf8(&letters) {
        Ok(text) if letters.iter().all(|b| b.is_ascii_graphic() || *b == b' ') => text.to_owned(),
        _ => status.to_string(),
    };
    ensure!(status == 0, "{what} refusée par macOS ({code})");
    Ok(())
}

/// Périphériques que l'utilisateur peut choisir dans ce sens.
pub(super) fn devices(scope: u32) -> Result<Vec<(Device, Object)>> {
    let all = Property::new(SYSTEM, kAudioHardwarePropertyDevices, GLOBAL).objects()?;
    let usable = |object: &Object| {
        let property = |selector| Property::new(*object, selector, scope);
        property(kAudioDevicePropertyDeviceCanBeDefaultDevice).flag()
            && !Property::new(*object, kAudioDevicePropertyIsHidden, GLOBAL).flag()
            && property(kAudioDevicePropertyStreams)
                .objects()
                .is_ok_and(|streams| !streams.is_empty())
    };
    let described = all
        .into_iter()
        .filter(usable)
        // Un périphérique débranché entre-temps ne répond plus.
        .filter_map(|object| Some((describe(object).ok()?, object)));
    Ok(described
        .filter(|(device, _)| !device.id.starts_with(OWN))
        .collect())
}

fn describe(object: Object) -> Result<Device> {
    Ok(Device {
        id: Property::new(object, kAudioDevicePropertyDeviceUID, GLOBAL).text()?,
        name: Property::new(object, kAudioObjectPropertyName, GLOBAL).text()?,
    })
}

/// Propriété qui porte le périphérique par défaut.
pub(super) fn default_device(scope: u32) -> Property {
    let selector = if scope == INPUT {
        kAudioHardwarePropertyDefaultInputDevice
    } else {
        kAudioHardwarePropertyDefaultOutputDevice
    };
    Property::new(SYSTEM, selector, GLOBAL)
}

/// Voies gauche et droite, comptées à partir de un.
pub(super) fn stereo_channels(device: Object, scope: u32) -> [u32; 2] {
    Property::new(
        device,
        kAudioDevicePropertyPreferredChannelsForStereo,
        scope,
    )
    .get()
    .unwrap_or([1, 2])
}

/// Un réglage du périphérique : d'un bloc s'il le permet, sinon voie par voie.
fn controls(device: Object, scope: u32, selector: u32) -> Vec<Property> {
    let whole = Property::new(device, selector, scope);
    if whole.exists() {
        return vec![whole];
    }
    stereo_channels(device, scope)
        .map(|channel| Property::of_channel(device, selector, scope, channel))
        .into_iter()
        .filter(Property::exists)
        .collect()
}

fn adjustable(device: Object, scope: u32, selector: u32, what: &str) -> Result<Vec<Property>> {
    let mut controls = controls(device, scope, selector);
    controls.retain(Property::can_change);
    ensure!(!controls.is_empty(), "{what} : ce périphérique n'en a pas");
    Ok(controls)
}

/// 1 pour un périphérique sans volume, comme beaucoup d'écrans.
pub(super) fn volume(device: Object, scope: u32) -> f32 {
    controls(device, scope, kAudioDevicePropertyVolumeScalar)
        .iter()
        .filter_map(|control| control.get::<f32>().ok())
        .reduce(f32::max)
        .unwrap_or(1.0)
}

pub(super) fn set_volume(device: Object, scope: u32, volume: f32) -> Result<()> {
    let selector = kAudioDevicePropertyVolumeScalar;
    let controls = adjustable(device, scope, selector, "Réglage du volume")?;
    let levels: Vec<f32> = controls.iter().map(|c| c.get().unwrap_or(0.0)).collect();
    let loudest = levels.iter().copied().fold(0.0, f32::max);
    for (control, level) in controls.iter().zip(levels) {
        // L'équilibre entre la gauche et la droite ne bouge pas.
        let share = if loudest > 0.0 { level / loudest } else { 1.0 };
        control.set((volume * share).clamp(0.0, 1.0))?;
    }
    Ok(())
}

pub(super) fn is_muted(device: Object, scope: u32) -> bool {
    let controls = controls(device, scope, kAudioDevicePropertyMute);
    !controls.is_empty() && controls.iter().all(Property::flag)
}

pub(super) fn set_mute(device: Object, scope: u32, muted: bool) -> Result<()> {
    for control in adjustable(device, scope, kAudioDevicePropertyMute, "Mode muet")? {
        control.set(u32::from(muted))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_sound_keeps_its_own_time() {
        const MS: i64 = TICKS_PER_SECOND / 1000;
        // SAFETY: que des nombres, pour qui zéro est une valeur valide.
        let mut start: AudioTimeStamp = unsafe { std::mem::zeroed() };
        assert!((end_of(&start, 480, 48_000.0) - now_ticks()).abs() < 5 * MS);
        // Pris il y a 200 ms, il dure 10 ms.
        start.mFlags = AudioTimeStampFlags::HostTimeValid;
        // SAFETY: lecture de l'horloge et conversion.
        start.mHostTime =
            unsafe { AudioGetCurrentHostTime() - AudioConvertNanosToHostTime(200_000_000) };
        let late = now_ticks() - end_of(&start, 480, 48_000.0);
        assert!((late - 190 * MS).abs() < 5 * MS, "{late}");
    }
}
