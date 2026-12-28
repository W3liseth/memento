//! Interfaces non documentées de Windows pour le routage audio.
//!
//! `AudioPolicyConfig` est ce qu'utilise la page « Mélangeur de volume » des Paramètres pour
//! donner une sortie à chaque application ; `PolicyConfig` change le périphérique par défaut.
//! Aucune API publique n'existe pour cela. Toute erreur est remontée sans bloquer le mixeur.

use std::ffi::c_void;
use std::mem::ManuallyDrop;

use anyhow::{Context, Result, anyhow, ensure};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_DeviceDesc;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    EDataFlow, ERole, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCommunications, eConsole, eMultimedia,
    eRender,
};
use windows::Win32::Media::KernelStreaming::{SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT};
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::System::WinRT::{IActivationFactory, RoGetActivationFactory};
use windows::core::{BOOL, GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, PWSTR};

/// Objet COM dont on n'appelle qu'une méthode, désignée par sa position dans la vtable.
struct RawObject(IUnknown);

impl RawObject {
    fn query(source: &impl Interface, iid: &GUID) -> Option<Self> {
        let mut raw = std::ptr::null_mut::<c_void>();
        // SAFETY: `raw` reçoit une référence possédée, reprise aussitôt par IUnknown.
        unsafe {
            source.query(iid, &mut raw).ok().ok()?;
            (!raw.is_null()).then(|| Self(IUnknown::from_raw(raw)))
        }
    }

    /// # Safety
    /// `slot` doit exister dans la vtable de l'interface obtenue et `F` être sa signature exacte.
    unsafe fn method<F: Copy>(&self, slot: usize) -> F {
        const { assert!(size_of::<F>() == size_of::<*const c_void>()) };
        // SAFETY: garanti par l'appelant ; un pointeur COM pointe sur un pointeur de vtable.
        unsafe {
            let vtable = *self.0.as_raw().cast::<*const *const c_void>();
            std::mem::transmute_copy(&*vtable.add(slot))
        }
    }
}

/// Routage persistant d'une application vers une sortie.
pub struct AppRouter(RawObject);

type SetPersistedEndpoint =
    unsafe extern "system" fn(*mut c_void, u32, EDataFlow, ERole, *mut c_void) -> HRESULT;
type GetPersistedEndpoint =
    unsafe extern "system" fn(*mut c_void, u32, EDataFlow, ERole, *mut *mut c_void) -> HRESULT;

impl AppRouter {
    /// Depuis Windows 10 21H2 / Windows 11.
    const IID_CURRENT: GUID = GUID::from_u128(0xab3d4648_e242_459f_b02f_541c70306324);
    /// Windows 10 1803 à 21H1.
    const IID_LEGACY: GUID = GUID::from_u128(0x2a59116d_6c4f_45e0_a74f_707e3fef9258);
    /// 6 méthodes d'IInspectable, puis 19 sans rapport avec le routage.
    const SLOT_SET: usize = 25;
    const SLOT_GET: usize = 26;

    pub fn new() -> Result<Self> {
        let class = HSTRING::from("Windows.Media.Internal.AudioPolicyConfig");
        // SAFETY: nom de classe valide ; l'absence de la classe est une erreur ordinaire.
        let factory: IActivationFactory =
            unsafe { RoGetActivationFactory(&class) }.context("AudioPolicyConfig indisponible")?;
        RawObject::query(&factory, &Self::IID_CURRENT)
            .or_else(|| RawObject::query(&factory, &Self::IID_LEGACY))
            .map(Self)
            .ok_or_else(|| anyhow!("routage par application non pris en charge par ce Windows"))
    }

    /// Envoie le son du processus vers `device`, ou vers la sortie par défaut si `None`.
    pub fn route(&self, pid: u32, device: Option<&str>) -> Result<()> {
        let path = match device {
            Some(id) => HSTRING::from(format!(
                r"\\?\SWD#MMDEVAPI#{id}#{{e6327cad-dcec-4949-ae8a-991e976a79d2}}"
            )),
            None => HSTRING::new(),
        };
        // Une HSTRING est un pointeur opaque ; vide, c'est le pointeur nul attendu ici.
        // SAFETY: HSTRING est `repr(transparent)` autour de ce pointeur, emprunté pour l'appel.
        let handle: *mut c_void = unsafe { std::mem::transmute_copy(&path) };
        // SAFETY: emplacement et signature vérifiés pour les deux IID ci-dessus.
        unsafe {
            let set: SetPersistedEndpoint = self.0.method(Self::SLOT_SET);
            for role in [eConsole, eMultimedia] {
                set(self.0.0.as_raw(), pid, eRender, role, handle)
                    .ok()
                    .with_context(|| format!("routage du processus {pid}"))?;
            }
        }
        Ok(())
    }

    /// Sortie imposée au processus, vide s'il suit la sortie par défaut.
    pub fn current(&self, pid: u32) -> Result<String> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: la HSTRING reçue est possédée ; elle est libérée par le Drop de `value`.
        unsafe {
            let get: GetPersistedEndpoint = self.0.method(Self::SLOT_GET);
            get(self.0.0.as_raw(), pid, eRender, eMultimedia, &mut raw).ok()?;
            let value: HSTRING = std::mem::transmute(raw);
            Ok(value.to_string())
        }
    }
}

/// Réglages des périphériques, tels que les change la page « Son » de Windows.
fn policy_config() -> Result<RawObject> {
    const CLSID: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
    const IID: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
    // SAFETY: création standard d'un objet COM sur un thread initialisé.
    let unknown: IUnknown = unsafe { CoCreateInstance(&CLSID, None, CLSCTX_ALL) }?;
    RawObject::query(&unknown, &IID)
        .ok_or_else(|| anyhow!("réglage des périphériques non pris en charge par ce Windows"))
}

/// Dit à Windows que les deux voies d'un périphérique sont la gauche et la droite. Sans cela,
/// certaines applications n'envoient un son mono qu'à gauche.
pub fn set_stereo(id: &str) -> Result<()> {
    /// 3 méthodes d'IUnknown, puis une sans rapport.
    const SLOT_GET_FORMAT: usize = 4;
    const SLOT_SET_FORMAT: usize = 6;
    type GetFormat =
        unsafe extern "system" fn(*mut c_void, PCWSTR, BOOL, *mut *mut WAVEFORMATEX) -> HRESULT;
    type SetFormat = unsafe extern "system" fn(
        *mut c_void,
        PCWSTR,
        *const WAVEFORMATEX,
        *const WAVEFORMATEX,
    ) -> HRESULT;
    const EXTRA: usize = size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>();

    let id = HSTRING::from(id);
    let policy = policy_config()?;
    // SAFETY: emplacements et signatures connus de IPolicyConfig ; le format reçu est copié,
    // après contrôle de sa taille, puis libéré par COM.
    unsafe {
        let get: GetFormat = policy.method(SLOT_GET_FORMAT);
        let mut format = std::ptr::null_mut();
        let name = PCWSTR(id.as_ptr());
        get(policy.0.as_raw(), name, BOOL(0), &mut format).ok()?;
        ensure!(!format.is_null(), "format inconnu");
        let is_extended = usize::from((*format).cbSize) >= EXTRA && (*format).nChannels == 2;
        let copy = is_extended.then(|| format.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned());
        CoTaskMemFree(Some(format.cast()));
        let mut wanted = copy.context("format inattendu")?;
        let stereo = SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT;
        if wanted.dwChannelMask == stereo {
            return Ok(());
        }
        wanted.dwChannelMask = stereo;
        let mut mix = wanted;
        mix.SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
        mix.Format.wBitsPerSample = 32;
        mix.Samples.wValidBitsPerSample = 32;
        mix.Format.nBlockAlign = 8;
        mix.Format.nAvgBytesPerSec = mix.Format.nSamplesPerSec * 8;
        let set: SetFormat = policy.method(SLOT_SET_FORMAT);
        let (wanted, mix) = (&raw const wanted, &raw const mix);
        set(policy.0.as_raw(), name, wanted.cast(), mix.cast())
            .ok()
            .context("réglage des voies")
    }
}

/// Donne à un périphérique le nom affiché par Windows, qui retient sinon le premier.
pub fn set_name(id: &str, name: &str) -> Result<()> {
    /// 3 méthodes d'IUnknown, puis 9 sans rapport.
    const SLOT_SET_PROPERTY: usize = 12;
    type SetProperty = unsafe extern "system" fn(
        *mut c_void,
        PCWSTR,
        BOOL,
        *const PROPERTYKEY,
        *const PROPVARIANT,
    ) -> HRESULT;

    let id = HSTRING::from(id);
    let mut text: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // Le texte vit dans `text` : ManuallyDrop empêche PropVariantClear de tenter de le libérer.
    let value = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_LPWSTR,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    pwszVal: PWSTR(text.as_mut_ptr()),
                },
            }),
        },
    });
    let policy = policy_config()?;
    // SAFETY: emplacement et signature connus de IPolicyConfig ; `value` vit pendant l'appel.
    unsafe {
        let set: SetProperty = policy.method(SLOT_SET_PROPERTY);
        let id = PCWSTR(id.as_ptr());
        set(
            policy.0.as_raw(),
            id,
            BOOL(0),
            &PKEY_Device_DeviceDesc,
            &*value,
        )
        .ok()
        .context("nom du périphérique")
    }
}

/// Change le périphérique par défaut de Windows, pour tous les rôles.
pub fn set_default_endpoint(id: &str) -> Result<()> {
    [eConsole, eMultimedia, eCommunications]
        .into_iter()
        .try_for_each(|role| set_default_role(id, role))
}

pub fn set_default_role(id: &str, role: ERole) -> Result<()> {
    /// 3 méthodes d'IUnknown, puis 10 sans rapport.
    const SLOT_SET_DEFAULT: usize = 13;
    type SetDefault = unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT;

    let id = HSTRING::from(id);
    let policy = policy_config()?;
    // SAFETY: emplacement et signature connus de IPolicyConfig, stables depuis Windows 7.
    unsafe {
        let set: SetDefault = policy.method(SLOT_SET_DEFAULT);
        set(policy.0.as_raw(), PCWSTR(id.as_ptr()), role).ok()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::ComGuard;
    use windows::Win32::System::Com::COINIT_MULTITHREADED;

    /// `MEMENTO_TEST_PID=<pid> MEMENTO_TEST_DEVICE=<id> cargo test -- --ignored route_round_trip`
    #[test]
    #[ignore = "modifie le routage audio du processus désigné"]
    fn route_round_trip() {
        let _com = ComGuard::new(COINIT_MULTITHREADED).expect("COM");
        let pid = std::env::var("MEMENTO_TEST_PID")
            .expect("pid")
            .parse()
            .expect("nombre");
        let device = std::env::var("MEMENTO_TEST_DEVICE").expect("identifiant de sortie");
        let router = AppRouter::new().expect("AudioPolicyConfig");
        println!("avant : {:?}", router.current(pid));
        router.route(pid, Some(&device)).expect("routage");
        std::thread::sleep(std::time::Duration::from_millis(500));
        println!("routé : {:?}", router.current(pid));
        assert!(router.current(pid).expect("lecture").contains(&device));
        router.route(pid, None).expect("retour au défaut");
        println!("rétabli : {:?}", router.current(pid));
        assert_eq!(router.current(pid).expect("lecture"), "");
    }
}
