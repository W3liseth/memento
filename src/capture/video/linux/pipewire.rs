//! Réception des images d'un partage d'écran par libpipewire, chargée seulement à ce moment.
//!
//! PipeWire dépose les images sur son propre fil. La plus récente attend là que l'enregistrement
//! la prenne ; les autres lui sont rendues aussitôt.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::fd::{IntoRawFd, OwnedFd};
use std::ptr::{NonNull, null, null_mut};

use anyhow::{Context, Result, bail, ensure};
use libloading::Library;

use super::super::Area;
use super::picture::Shot;
use super::pod::{self, Choice, Value};

/// Objets de PipeWire dont on ne voit que l'adresse.
type Opaque = c_void;

#[repr(C)]
struct Hook {
    links: [*mut c_void; 2],
    funcs: *const c_void,
    data: *mut c_void,
    removed: *mut c_void,
    private: *mut c_void,
}

#[repr(C)]
struct StreamEvents {
    version: u32,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut Buffer)>,
    remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut Buffer)>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<unsafe extern "C" fn(*mut c_void)>,
    command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
}

/// Début de `pw_buffer`.
#[repr(C)]
struct Buffer {
    content: *mut Content,
}

/// `spa_buffer`.
#[repr(C)]
struct Content {
    n_metas: u32,
    n_datas: u32,
    metas: *mut Meta,
    datas: *mut Data,
}

#[repr(C)]
struct Meta {
    kind: u32,
    size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct Data {
    kind: u32,
    flags: u32,
    fd: i64,
    offset: u32,
    size: u32,
    data: *mut c_void,
    chunk: *mut Chunk,
}

#[repr(C)]
struct Chunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct Crop {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
}

const STATE_ERROR: c_int = -1;
const STATE_UNCONNECTED: c_int = 0;
const STATE_CONNECTING: c_int = 1;
const DIRECTION_INPUT: c_int = 0;
const AUTOCONNECT: c_int = 1 << 0;
const MAP_BUFFERS: c_int = 1 << 2;

const OBJECT_FORMAT: u32 = 0x40003;
const OBJECT_BUFFERS: u32 = 0x40004;
const OBJECT_META: u32 = 0x40005;
const PARAM_ENUM_FORMAT: u32 = 3;
const PARAM_FORMAT: u32 = 4;
const PARAM_BUFFERS: u32 = 5;
const PARAM_META: u32 = 6;

const MEDIA_TYPE: u32 = 1;
const MEDIA_SUBTYPE: u32 = 2;
const VIDEO: Value = Value::Id(2);
const RAW: Value = Value::Id(1);
const VIDEO_FORMAT: u32 = 0x20001;
const VIDEO_SIZE: u32 = 0x20003;
const VIDEO_FRAMERATE: u32 = 0x20004;
const VIDEO_MAX_FRAMERATE: u32 = 0x20005;
const RGBX: u32 = 7;
const BGRX: u32 = 8;
const RGBA: u32 = 11;
const BGRA: u32 = 12;

const BUFFERS_COUNT: u32 = 1;
const BUFFERS_DATA_TYPE: u32 = 6;
const DATA_MEMORY: u32 = 1;
const DATA_MEMORY_FILE: u32 = 2;

const META_TYPE: u32 = 1;
const META_SIZE: u32 = 2;
const META_CROP: u32 = 2;

/// Image abîmée en route.
const CHUNK_CORRUPTED: i32 = 1;

macro_rules! library {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        /// Fonctions utilisées de libpipewire.
        struct Calls {
            $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
            _library: Library,
        }

        impl Calls {
            fn load() -> Result<Self> {
                // SAFETY: bibliothèque du système, dont ces fonctions gardent leur forme dans
                // toute la série 0.3 ; elle reste chargée aussi longtemps que les pointeurs.
                unsafe {
                    let library = Library::new("libpipewire-0.3.so.0")
                        .context("PipeWire est absent : le partage d'écran en a besoin")?;
                    Ok(Self {
                        $($name: *library.get(stringify!($name).as_bytes())?,)*
                        _library: library,
                    })
                }
            }
        }
    };
}

library! {
    pw_init: fn(*mut c_int, *mut *mut *mut c_char);
    pw_thread_loop_new: fn(*const c_char, *const c_void) -> *mut Opaque;
    pw_thread_loop_destroy: fn(*mut Opaque);
    pw_thread_loop_start: fn(*mut Opaque) -> c_int;
    pw_thread_loop_stop: fn(*mut Opaque);
    pw_thread_loop_lock: fn(*mut Opaque);
    pw_thread_loop_unlock: fn(*mut Opaque);
    pw_thread_loop_get_loop: fn(*mut Opaque) -> *mut Opaque;
    pw_context_new: fn(*mut Opaque, *mut Opaque, usize) -> *mut Opaque;
    pw_context_destroy: fn(*mut Opaque);
    pw_context_connect_fd: fn(*mut Opaque, c_int, *mut Opaque, usize) -> *mut Opaque;
    pw_core_disconnect: fn(*mut Opaque) -> c_int;
    pw_properties_new_string: fn(*const c_char) -> *mut Opaque;
    pw_stream_new: fn(*mut Opaque, *const c_char, *mut Opaque) -> *mut Opaque;
    pw_stream_destroy: fn(*mut Opaque);
    pw_stream_add_listener: fn(*mut Opaque, *mut Hook, *const StreamEvents, *mut c_void);
    pw_stream_connect: fn(*mut Opaque, c_int, u32, c_int, *mut *const c_void, u32) -> c_int;
    pw_stream_update_params: fn(*mut Opaque, *mut *const c_void, u32) -> c_int;
    pw_stream_dequeue_buffer: fn(*mut Opaque) -> *mut Buffer;
    pw_stream_queue_buffer: fn(*mut Opaque, *mut Buffer) -> c_int;
}

/// Format retenu avec celui qui envoie les images.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Format {
    width: u32,
    height: u32,
    /// Rouge avant bleu.
    swapped: bool,
}

/// Ce que les rappels de PipeWire et l'enregistrement se partagent, sous le verrou de la boucle.
struct Shared {
    calls: Calls,
    stream: *mut Opaque,
    format: Option<Format>,
    /// Image la plus récente, et si l'enregistrement l'a déjà prise.
    newest: Option<(NonNull<Buffer>, bool)>,
    failure: Option<String>,
}

pub(super) struct Stream {
    shared: Box<std::cell::UnsafeCell<Shared>>,
    events: Box<StreamEvents>,
    hook: Box<Hook>,
    main: *mut Opaque,
    context: *mut Opaque,
    core: *mut Opaque,
}

/// Boucle verrouillée : ses rappels attendent, et ce qu'ils touchent est à nous.
struct Locked<'a> {
    stream: &'a Stream,
}

impl<'a> Locked<'a> {
    fn take(stream: &'a Stream) -> Self {
        // SAFETY: boucle vivante ; le verrou est levé par Drop.
        unsafe { ((*stream.shared.get()).calls.pw_thread_loop_lock)(stream.main) };
        Self { stream }
    }

    fn shared(&mut self) -> &mut Shared {
        // SAFETY: le verrou est tenu, et les rappels ne tournent que sans lui.
        unsafe { &mut *self.stream.shared.get() }
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        let main = self.stream.main;
        // SAFETY: verrou pris par ce fil.
        unsafe { (self.shared().calls.pw_thread_loop_unlock)(main) };
    }
}

impl Stream {
    pub fn open(remote: OwnedFd, node: u32, fps: u32) -> Result<Self> {
        let calls = Calls::load()?;
        let shared = Shared {
            calls,
            stream: null_mut(),
            format: None,
            newest: None,
            failure: None,
        };
        let events = StreamEvents {
            version: 2,
            destroy: None,
            state_changed: Some(state_changed),
            control_info: None,
            io_changed: None,
            param_changed: Some(param_changed),
            add_buffer: None,
            remove_buffer: Some(remove_buffer),
            process: Some(process),
            drained: None,
            command: None,
            trigger_done: None,
        };
        // Drop range ce qui a été ouvert, même si la suite échoue.
        let mut stream = Self {
            shared: Box::new(shared.into()),
            events: Box::new(events),
            hook: Box::new(Hook {
                links: [null_mut(); 2],
                funcs: null(),
                data: null_mut(),
                removed: null_mut(),
                private: null_mut(),
            }),
            main: null_mut(),
            context: null_mut(),
            core: null_mut(),
        };
        // SAFETY: suite d'appels décrite par la documentation de PipeWire. La boucle ne démarre
        // qu'à la fin : rien d'autre ne touche à `shared` d'ici là. Les adresses données au
        // guetteur sont dans des Box, stables jusqu'à Drop.
        unsafe {
            let shared = stream.shared.get();
            let calls = &(*shared).calls;
            (calls.pw_init)(null_mut(), null_mut());
            stream.main = (calls.pw_thread_loop_new)(c"memento-ecran".as_ptr(), null());
            ensure!(!stream.main.is_null(), "PipeWire ne démarre pas");
            let inner = (calls.pw_thread_loop_get_loop)(stream.main);
            stream.context = (calls.pw_context_new)(inner, null_mut(), 0);
            ensure!(!stream.context.is_null(), "PipeWire ne démarre pas");
            // La connexion devient propriétaire du descripteur.
            let remote = remote.into_raw_fd();
            stream.core = (calls.pw_context_connect_fd)(stream.context, remote, null_mut(), 0);
            ensure!(!stream.core.is_null(), "PipeWire refuse la connexion");
            let about = c"{ media.type = Video, media.category = Capture, media.role = Screen }";
            let about = (calls.pw_properties_new_string)(about.as_ptr());
            let made = (calls.pw_stream_new)(stream.core, c"Memento".as_ptr(), about);
            ensure!(!made.is_null(), "PipeWire refuse la vidéo");
            (*shared).stream = made;
            (calls.pw_stream_add_listener)(made, &mut *stream.hook, &*stream.events, shared.cast());
            let offer = offer(fps);
            let mut params = [offer.as_ptr().cast::<c_void>()];
            let connected = (calls.pw_stream_connect)(
                made,
                DIRECTION_INPUT,
                node,
                AUTOCONNECT | MAP_BUFFERS,
                params.as_mut_ptr(),
                1,
            );
            ensure!(connected >= 0, "PipeWire refuse la vidéo ({connected})");
            let started = (calls.pw_thread_loop_start)(stream.main);
            ensure!(started >= 0, "PipeWire ne démarre pas ({started})");
        }
        Ok(stream)
    }

    /// Taille de ce qui est partagé, une fois la première image arrivée.
    pub fn size(&self) -> Result<Option<(u32, u32)>> {
        let mut locked = Locked::take(self);
        let shared = locked.shared();
        if let Some(failure) = &shared.failure {
            bail!("partage d'écran : {failure}");
        }
        let (Some(format), Some((buffer, _))) = (shared.format, shared.newest) else {
            return Ok(None);
        };
        // SAFETY: `newest` est à nous tant qu'il n'est pas rendu à PipeWire.
        let area = unsafe { area(buffer, format) };
        Ok(Some((area.width, area.height)))
    }

    /// Montre à `look` l'image arrivée depuis la dernière fois, s'il y en a une.
    pub fn newest<T>(&self, look: impl FnOnce(&Shot<'_>) -> Result<T>) -> Result<Option<T>> {
        let mut locked = Locked::take(self);
        let shared = locked.shared();
        if let Some(failure) = &shared.failure {
            bail!("partage d'écran : {failure}");
        }
        let (Some(format), Some((buffer, false))) = (shared.format, shared.newest) else {
            return Ok(None);
        };
        shared.newest = Some((buffer, true));
        // SAFETY: `newest` est à nous tant qu'il n'est pas rendu à PipeWire, ce que le verrou
        // empêche pendant `look`.
        let shot = unsafe { shot(buffer, format) };
        shot.map(|shot| look(&shot)).transpose()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let shared = self.shared.get_mut();
        let calls = &shared.calls;
        // SAFETY: la boucle est arrêtée d'abord ; plus aucun rappel ne tourne quand le reste est
        // libéré, dans l'ordre inverse de l'ouverture.
        unsafe {
            if !self.main.is_null() {
                (calls.pw_thread_loop_stop)(self.main);
            }
            if !shared.stream.is_null() {
                (calls.pw_stream_destroy)(shared.stream);
            }
            if !self.core.is_null() {
                (calls.pw_core_disconnect)(self.core);
            }
            if !self.context.is_null() {
                (calls.pw_context_destroy)(self.context);
            }
            if !self.main.is_null() {
                (calls.pw_thread_loop_destroy)(self.main);
            }
        }
    }
}

/// Formats que Memento sait lire.
fn offer(fps: u32) -> Vec<u64> {
    let formats = [BGRX, BGRA, RGBX, RGBA].map(Value::Id);
    let rate = |fps| Value::Fraction(fps, 1);
    pod::object(
        OBJECT_FORMAT,
        PARAM_ENUM_FORMAT,
        &[
            (MEDIA_TYPE, Choice::One(VIDEO)),
            (MEDIA_SUBTYPE, Choice::One(RAW)),
            (VIDEO_FORMAT, Choice::Among(&formats)),
            (
                VIDEO_SIZE,
                Choice::Range([
                    Value::Rectangle(1920, 1080),
                    Value::Rectangle(1, 1),
                    Value::Rectangle(16384, 16384),
                ]),
            ),
            // Zéro : une image à chaque changement, sans cadence fixe.
            (
                VIDEO_FRAMERATE,
                Choice::Range([rate(0), rate(0), rate(1000)]),
            ),
            (
                VIDEO_MAX_FRAMERATE,
                Choice::Range([rate(fps), rate(1), rate(1000)]),
            ),
        ],
    )
}

/// Longueur en octets d'une valeur écrite par PipeWire, en-tête compris.
unsafe fn pod_bytes<'a>(pod: *const c_void) -> &'a [u8] {
    // SAFETY: l'appelant donne une valeur complète, qui commence par sa taille.
    unsafe {
        let length = pod.cast::<u32>().read_unaligned() as usize + 8;
        std::slice::from_raw_parts(pod.cast(), length)
    }
}

unsafe extern "C" fn state_changed(
    data: *mut c_void,
    old: c_int,
    state: c_int,
    error: *const c_char,
) {
    // SAFETY: `data` est le Shared de `Stream::open`, sous le verrou de la boucle.
    let shared = unsafe { &mut *data.cast::<Shared>() };
    if state == STATE_ERROR {
        let reason = (!error.is_null()).then(|| {
            // SAFETY: texte terminé par zéro, valable pendant l'appel.
            let text = unsafe { CStr::from_ptr(error) };
            text.to_string_lossy().into_owned()
        });
        shared.failure = Some(reason.unwrap_or_else(|| "interrompu".to_owned()));
    } else if state == STATE_UNCONNECTED && old > STATE_CONNECTING {
        shared.failure = Some("interrompu".to_owned());
    }
}

unsafe extern "C" fn param_changed(data: *mut c_void, id: u32, param: *const c_void) {
    if id != PARAM_FORMAT || param.is_null() {
        return;
    }
    // SAFETY: `data` est le Shared de `Stream::open`, sous le verrou de la boucle ; `param` est
    // une valeur complète, valable pendant l'appel.
    let (shared, chosen) = unsafe { (&mut *data.cast::<Shared>(), pod::read(pod_bytes(param))) };
    let value = |wanted: u32| {
        chosen
            .iter()
            .find(|(key, _)| *key == wanted)
            .map(|(_, v)| *v)
    };
    let (Some(Value::Id(format)), Some(Value::Rectangle(width, height))) =
        (value(VIDEO_FORMAT), value(VIDEO_SIZE))
    else {
        shared.failure = Some("format d'image inconnu".to_owned());
        return;
    };
    shared.format = Some(Format {
        width,
        height,
        swapped: matches!(format, RGBX | RGBA),
    });
    // De la mémoire ordinaire, et la partie utile de l'image quand c'est une fenêtre.
    let kinds = 1 << DATA_MEMORY | 1 << DATA_MEMORY_FILE;
    let buffers = pod::object(
        OBJECT_BUFFERS,
        PARAM_BUFFERS,
        &[
            (
                BUFFERS_COUNT,
                Choice::Range([Value::Int(4), Value::Int(2), Value::Int(16)]),
            ),
            (BUFFERS_DATA_TYPE, Choice::Flags(kinds)),
        ],
    );
    let crop = pod::object(
        OBJECT_META,
        PARAM_META,
        &[
            (META_TYPE, Choice::One(Value::Id(META_CROP))),
            (META_SIZE, Choice::One(Value::Int(size_of::<Crop>() as i32))),
        ],
    );
    let mut params = [buffers.as_ptr().cast(), crop.as_ptr().cast::<c_void>()];
    // SAFETY: flux vivant, valeurs lues pendant l'appel.
    unsafe {
        (shared.calls.pw_stream_update_params)(shared.stream, params.as_mut_ptr(), 2);
    }
}

unsafe extern "C" fn remove_buffer(data: *mut c_void, buffer: *mut Buffer) {
    // SAFETY: `data` est le Shared de `Stream::open`, sous le verrou de la boucle.
    let shared = unsafe { &mut *data.cast::<Shared>() };
    if shared
        .newest
        .is_some_and(|(held, _)| held.as_ptr() == buffer)
    {
        shared.newest = None;
    }
}

unsafe extern "C" fn process(data: *mut c_void) {
    // SAFETY: `data` est le Shared de `Stream::open`, sous le verrou de la boucle ; chaque image
    // reçue est gardée ou rendue une seule fois.
    unsafe {
        let shared = &mut *data.cast::<Shared>();
        while let Some(buffer) =
            NonNull::new((shared.calls.pw_stream_dequeue_buffer)(shared.stream))
        {
            // Une image vide ne porte que des nouvelles du curseur.
            let unwanted = if first_data(buffer).is_none() {
                Some(buffer)
            } else {
                shared.newest.replace((buffer, false)).map(|(old, _)| old)
            };
            if let Some(unwanted) = unwanted {
                (shared.calls.pw_stream_queue_buffer)(shared.stream, unwanted.as_ptr());
            }
        }
    }
}

/// Pixels d'une image, si elle en porte.
unsafe fn first_data<'a>(buffer: NonNull<Buffer>) -> Option<(&'a Data, &'a Chunk)> {
    // SAFETY: l'appelant possède cette image, dont PipeWire garantit la structure.
    unsafe {
        let content = buffer.as_ref().content.as_ref()?;
        if content.n_datas == 0 {
            return None;
        }
        let data = content.datas.as_ref()?;
        let chunk = data.chunk.as_ref()?;
        let usable = !data.data.is_null() && chunk.size > 0 && chunk.flags & CHUNK_CORRUPTED == 0;
        usable.then_some((data, chunk))
    }
}

/// Partie de l'image qui porte ce qui est partagé.
unsafe fn area(buffer: NonNull<Buffer>, format: Format) -> Area {
    let whole = Area {
        left: 0,
        top: 0,
        width: format.width,
        height: format.height,
    };
    // SAFETY: comme `first_data` ; la taille annoncée est vérifiée avant de lire.
    let crop = unsafe {
        let Some(content) = buffer.as_ref().content.as_ref() else {
            return whole;
        };
        if content.n_metas == 0 || content.metas.is_null() {
            return whole;
        }
        let metas = std::slice::from_raw_parts(content.metas, content.n_metas as usize);
        let crop = metas.iter().find(|meta| {
            meta.kind == META_CROP
                && meta.size as usize >= size_of::<Crop>()
                && !meta.data.is_null()
        });
        crop.map(|meta| meta.data.cast::<Crop>().read_unaligned())
    };
    crop.and_then(|crop| within(&crop, format)).unwrap_or(whole)
}

fn within(crop: &Crop, format: Format) -> Option<Area> {
    let (left, top) = (
        u32::try_from(crop.left).ok()?,
        u32::try_from(crop.top).ok()?,
    );
    let fits = left.checked_add(crop.width)? <= format.width
        && top.checked_add(crop.height)? <= format.height;
    (fits && crop.width > 1 && crop.height > 1).then_some(Area {
        left,
        top,
        width: crop.width,
        height: crop.height,
    })
}

unsafe fn shot<'a>(buffer: NonNull<Buffer>, format: Format) -> Option<Shot<'a>> {
    // SAFETY: comme `first_data` ; rien n'est lu au-delà de la taille annoncée.
    unsafe {
        let (data, chunk) = first_data(buffer)?;
        let area = area(buffer, format);
        let stride = usize::try_from(chunk.stride)
            .ok()
            .filter(|stride| *stride >= format.width as usize * 4)
            .unwrap_or(format.width as usize * 4);
        let start = chunk.offset as usize + area.top as usize * stride + area.left as usize * 4;
        let length = stride * (area.height as usize - 1) + area.width as usize * 4;
        if start + length > data.size as usize {
            return None;
        }
        Some(Shot {
            width: area.width,
            height: area.height,
            stride,
            swapped: format.swapped,
            data: std::slice::from_raw_parts(data.data.cast::<u8>().add(start), length),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_window_is_cut_out_of_its_picture() {
        let format = Format {
            width: 1920,
            height: 1080,
            swapped: false,
        };
        let crop = |left, top, width, height| Crop {
            left,
            top,
            width,
            height,
        };
        let window = within(&crop(10, 20, 800, 600), format).expect("fenêtre");
        assert_eq!((window.left, window.top), (10, 20));
        assert_eq!((window.width, window.height), (800, 600));
        assert_eq!(within(&crop(0, 0, 0, 0), format), None);
        assert_eq!(within(&crop(-1, 0, 10, 10), format), None);
        assert_eq!(within(&crop(1900, 0, 21, 10), format), None);
    }

    #[test]
    fn the_offer_names_every_property_once() {
        let words = offer(60);
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
        // Seules les valeurs arrêtées se relisent ; les choix restent ouverts.
        assert_eq!(
            pod::read(&bytes),
            [(MEDIA_TYPE, VIDEO), (MEDIA_SUBTYPE, RAW)]
        );
    }

    const SCREEN: (u32, u32) = (1280, 720);

    /// Dit à PipeWire la mémoire qu'il faut pour une image de `a_fake_screen`.
    unsafe extern "C" fn reserve(data: *mut c_void, id: u32, param: *const c_void) {
        if id != PARAM_FORMAT || param.is_null() {
            return;
        }
        const BLOCKS: u32 = 2;
        const SIZE: u32 = 3;
        const STRIDE: u32 = 4;
        let stride = SCREEN.0 as i32 * 4;
        let kinds = 1 << DATA_MEMORY_FILE;
        let buffers = pod::object(
            OBJECT_BUFFERS,
            PARAM_BUFFERS,
            &[
                (
                    BUFFERS_COUNT,
                    Choice::Range([Value::Int(4), Value::Int(2), Value::Int(16)]),
                ),
                (BLOCKS, Choice::One(Value::Int(1))),
                (SIZE, Choice::One(Value::Int(stride * SCREEN.1 as i32))),
                (STRIDE, Choice::One(Value::Int(stride))),
                (BUFFERS_DATA_TYPE, Choice::Flags(kinds)),
            ],
        );
        let mut params = [buffers.as_ptr().cast::<c_void>()];
        // SAFETY: `data` est le Shared de `a_fake_screen`, sous le verrou de la boucle.
        unsafe {
            let shared = &*data.cast::<Shared>();
            (shared.calls.pw_stream_update_params)(shared.stream, params.as_mut_ptr(), 1);
        }
    }

    unsafe extern "C" fn paint(data: *mut c_void) {
        // SAFETY: `data` est le Shared de `a_fake_screen`, sous le verrou de la boucle ; l'image
        // est à nous jusqu'à ce qu'on la rende, et a la taille demandée par `reserve`.
        unsafe {
            let shared = &*data.cast::<Shared>();
            let buffer = (shared.calls.pw_stream_dequeue_buffer)(shared.stream);
            let Some(buffer) = NonNull::new(buffer) else {
                return;
            };
            let inside = &*(*buffer.as_ref().content).datas;
            if !inside.data.is_null() {
                let length = SCREEN.0 as usize * SCREEN.1 as usize * 4;
                let pixels = std::slice::from_raw_parts_mut(inside.data.cast::<u8>(), length);
                for pixel in pixels.as_chunks_mut().0 {
                    *pixel = [0, 0, 255, 0];
                }
                *inside.chunk = Chunk {
                    offset: 0,
                    size: length as u32,
                    stride: SCREEN.0 as i32 * 4,
                    flags: 0,
                };
            }
            (shared.calls.pw_stream_queue_buffer)(shared.stream, buffer.as_ptr());
        }
    }

    /// Écran tout rouge, à la place de celui qu'un bureau partagerait. Les vieilles versions de
    /// GStreamer n'arrivent pas à en offrir un.
    #[test]
    #[ignore = "lancé par installeurs/essai-linux-clips.sh, avec MEMENTO_TEST_NAME"]
    fn a_fake_screen() {
        type Connect = unsafe extern "C" fn(*mut Opaque, *mut Opaque, usize) -> *mut Opaque;
        type Trigger = unsafe extern "C" fn(*mut Opaque) -> c_int;
        const DIRECTION_OUTPUT: c_int = 1;
        const DRIVER: c_int = 1 << 3;
        let name = std::env::var("MEMENTO_TEST_NAME").expect("MEMENTO_TEST_NAME");
        let about = format!("{{ media.class = Video/Source, node.name = {name} }}");
        let about = std::ffi::CString::new(about).expect("nom");
        let calls = Calls::load().expect("PipeWire");
        // SAFETY: mêmes appels que `Stream::open`, dans l'autre sens. Tout reste en vie jusqu'à
        // la fin du programme.
        unsafe {
            let connect: Connect = *calls._library.get(b"pw_context_connect").expect("PipeWire");
            let trigger: Trigger = *calls
                ._library
                .get(b"pw_stream_trigger_process")
                .expect("PipeWire");
            (calls.pw_init)(null_mut(), null_mut());
            let main = (calls.pw_thread_loop_new)(c"ecran".as_ptr(), null());
            let context =
                (calls.pw_context_new)((calls.pw_thread_loop_get_loop)(main), null_mut(), 0);
            let core = connect(context, null_mut(), 0);
            assert!(!core.is_null(), "PipeWire refuse la connexion");
            let about = (calls.pw_properties_new_string)(about.as_ptr());
            let stream = (calls.pw_stream_new)(core, c"Essai".as_ptr(), about);
            let shared = Box::leak(Box::new(Shared {
                calls,
                stream,
                format: None,
                newest: None,
                failure: None,
            }));
            let events = Box::leak(Box::new(StreamEvents {
                version: 2,
                destroy: None,
                state_changed: None,
                control_info: None,
                io_changed: None,
                param_changed: Some(reserve),
                add_buffer: None,
                remove_buffer: None,
                process: Some(paint),
                drained: None,
                command: None,
                trigger_done: None,
            }));
            let hook = Box::leak(Box::new(Hook {
                links: [null_mut(); 2],
                funcs: null(),
                data: null_mut(),
                removed: null_mut(),
                private: null_mut(),
            }));
            let data: *mut Shared = shared;
            (shared.calls.pw_stream_add_listener)(stream, hook, events, data.cast());
            let format = pod::object(
                OBJECT_FORMAT,
                PARAM_ENUM_FORMAT,
                &[
                    (MEDIA_TYPE, Choice::One(VIDEO)),
                    (MEDIA_SUBTYPE, Choice::One(RAW)),
                    (VIDEO_FORMAT, Choice::One(Value::Id(BGRX))),
                    (
                        VIDEO_SIZE,
                        Choice::One(Value::Rectangle(SCREEN.0, SCREEN.1)),
                    ),
                    (VIDEO_FRAMERATE, Choice::One(Value::Fraction(60, 1))),
                ],
            );
            let mut params = [format.as_ptr().cast::<c_void>()];
            let connected = (shared.calls.pw_stream_connect)(
                stream,
                DIRECTION_OUTPUT,
                u32::MAX,
                DRIVER | MAP_BUFFERS,
                params.as_mut_ptr(),
                1,
            );
            assert!(connected >= 0, "PipeWire refuse la vidéo ({connected})");
            assert!((shared.calls.pw_thread_loop_start)(main) >= 0);
            // Ne survit pas à un essai interrompu.
            for _ in 0..90 * 60 {
                (shared.calls.pw_thread_loop_lock)(main);
                trigger(stream);
                (shared.calls.pw_thread_loop_unlock)(main);
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
        }
    }
}
