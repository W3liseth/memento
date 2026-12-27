//! Applications qui jouent du son, d'après la liste que tient Core Audio.

use std::ffi::c_int;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::Result;
use objc2::rc::autoreleasepool;
use objc2_core_audio::*;
use objc2_foundation::{NSBundle, NSString};

use super::hal::{GLOBAL, OUTPUT, Object, Property, SYSTEM};
use crate::audio::classify;
use crate::config::ChannelId;

/// Processus qui joue les sons du système, et clé commune avec Windows.
const SYSTEM_SOUNDS: (&str, &str) = ("systemsoundserverd", "sons-systeme");

/// Application à laquelle un processus appartient.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Identity {
    pub key: String,
    pub name: String,
    pub path: PathBuf,
}

impl Identity {
    /// `None` pour Memento et pour un processus déjà fini.
    pub fn of(process: Object) -> Option<Self> {
        let pid: i32 = Property::new(process, kAudioProcessPropertyPID, GLOBAL)
            .get()
            .ok()?;
        if pid <= 0 || pid == std::process::id() as i32 {
            return None;
        }
        let program = program(pid)?;
        // Safari et bien d'autres jouent leur son dans un service de macOS : lui seul sait pour
        // qui il travaille.
        let owner = || {
            let owner = responsible(pid).filter(|_| is_service(&program))?;
            application(&self::program(owner)?)
        };
        let path = application(&program)
            .or_else(owner)
            .unwrap_or_else(|| program.clone());
        let name = path.file_stem()?.to_string_lossy().into_owned();
        Some(if name == SYSTEM_SOUNDS.0 {
            Self {
                key: SYSTEM_SOUNDS.1.to_owned(),
                name: "Sons système".to_owned(),
                path,
            }
        } else {
            Self {
                key: name.to_lowercase(),
                name,
                path,
            }
        })
    }

    /// Une vraie application, pas un service qui n'a peut-être rien à jouer.
    pub fn is_app(&self) -> bool {
        self.path.extension().is_some_and(|e| e == "app")
    }

    pub fn is_system(&self) -> bool {
        self.key == SYSTEM_SOUNDS.1
    }

    pub fn channel(&self) -> Option<ChannelId> {
        classify(&self.key, Some(&self.path))
            .or_else(|| says_game(&self.path).then_some(ChannelId::GAME))
    }
}

/// Processus connus de Core Audio, qu'ils jouent ou non.
pub(super) fn processes() -> Result<Vec<Object>> {
    Property::new(SYSTEM, kAudioHardwarePropertyProcessObjectList, GLOBAL).objects()
}

pub(super) fn plays(process: Object) -> bool {
    Property::new(process, kAudioProcessPropertyIsRunningOutput, GLOBAL).flag()
}

pub(super) fn listens(process: Object) -> bool {
    Property::new(process, kAudioProcessPropertyIsRunningInput, GLOBAL).flag()
}

/// Sorties que le processus utilise, son par son.
pub(super) fn outputs(process: Object) -> Vec<Object> {
    let devices = Property::new(process, kAudioProcessPropertyDevices, OUTPUT);
    devices.objects().unwrap_or_default()
}

fn program(pid: i32) -> Option<PathBuf> {
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: tampon de la taille annoncée.
    let length = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    path.truncate(usize::try_from(length).ok().filter(|length| *length > 0)?);
    Some(PathBuf::from(String::from_utf8_lossy(&path).into_owned()))
}

/// Le paquet `.app` le plus à l'extérieur : Chrome plutôt que « Google Chrome Helper ».
fn application(program: &Path) -> Option<PathBuf> {
    let outside = program.ancestors().collect::<Vec<_>>();
    let is_app = |path: &&&Path| path.extension().is_some_and(|e| e == "app");
    outside.iter().rev().find(is_app).map(|p| p.to_path_buf())
}

fn is_service(program: &Path) -> bool {
    program
        .ancestors()
        .any(|p| p.extension().is_some_and(|e| e == "xpc" || e == "appex"))
}

/// Processus pour lequel celui-ci travaille. macOS le sait, mais ne le documente pas : sans
/// cette fonction, le service garde son propre nom.
fn responsible(pid: i32) -> Option<i32> {
    type Responsible = unsafe extern "C" fn(c_int) -> c_int;
    static FUNCTION: OnceLock<Option<Responsible>> = OnceLock::new();
    let function = (*FUNCTION.get_or_init(|| {
        let address = super::symbol(c"responsibility_get_pid_responsible_for_pid")?;
        // SAFETY: signature connue de cette fonction, de macOS 10.14 à aujourd'hui.
        Some(unsafe { std::mem::transmute::<*mut libc::c_void, Responsible>(address) })
    }))?;
    // SAFETY: ne prend qu'un numéro de processus, et rend une valeur négative en cas d'échec.
    Some(unsafe { function(pid) }).filter(|owner| *owner > 0 && *owner != pid)
}

/// Une application dit sa catégorie : « public.app-category.action-games », par exemple.
fn says_game(path: &Path) -> bool {
    autoreleasepool(|_| {
        let path = NSString::from_str(&path.to_string_lossy());
        let category = NSBundle::bundleWithPath(&path).and_then(|bundle| {
            bundle.objectForInfoDictionaryKey(&NSString::from_str("LSApplicationCategoryType"))
        });
        category
            .and_then(|c| c.downcast::<NSString>().ok())
            .is_some_and(|c| c.to_string().ends_with("games"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_helper_belongs_to_its_application() {
        let helper = "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome \
                      Framework.framework/Versions/1/Helpers/Google Chrome Helper.app/Contents/\
                      MacOS/Google Chrome Helper";
        let found = application(Path::new(helper));
        assert_eq!(
            found,
            Some(PathBuf::from("/Applications/Google Chrome.app"))
        );
        assert_eq!(application(Path::new("/usr/bin/afplay")), None);
    }

    #[test]
    fn a_web_service_is_told_from_a_command() {
        let web = "/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/\
                   com.apple.WebKit.GPU.xpc/Contents/MacOS/com.apple.WebKit.GPU";
        assert!(is_service(Path::new(web)));
        assert!(!is_service(Path::new("/usr/bin/afplay")));
    }

    #[test]
    fn a_process_knows_its_own_program() {
        let own = program(std::process::id() as i32).expect("chemin");
        let expected = std::env::current_exe().expect("chemin");
        assert_eq!(own.file_name(), expected.file_name());
    }
}
