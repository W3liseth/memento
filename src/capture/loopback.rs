//! Capture audio : tout le son du PC, ou le micro, en PCM 48 kHz stéréo 16 bits.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance};

use super::Session;
use super::store::Track;
use crate::audio::dsp::{Frame, Processor};
use crate::audio::tap::{Ready, process_loopback};
use crate::media::{CHANNELS, FRAME_BYTES, SAMPLE_RATE};
use crate::system::{self, ComGuard, TICKS_PER_SECOND};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AudioInput {
    System,
    Microphone,
    /// Une application et les processus qu'elle a lancés.
    Process(u32),
}

/// Une prise de son : d'où elle vient, où elle va, et quand l'arrêter.
pub(super) struct Take {
    pub input: AudioInput,
    pub track: Track,
    /// Case de `audio_warnings` où signaler une panne ; `None` pour rester discret.
    pub warning: Option<usize>,
    pub stop: Arc<AtomicBool>,
}

impl Take {
    fn is_stopping(&self, session: &Session) -> bool {
        session.is_stopping() || self.stop.load(Ordering::Relaxed)
    }

    fn report(&self, session: &Session, problem: Option<&anyhow::Error>) {
        if let Some(slot) = self.warning {
            session.audio_warnings.lock()[slot] =
                problem.map(|e| format!("{} : {e:#}", self.input.label()));
        }
    }
}

impl AudioInput {
    fn label(self) -> &'static str {
        match self {
            Self::System => "Son du PC",
            Self::Microphone => "Micro",
            Self::Process(_) => "Son d'une application",
        }
    }
}

/// Relance la capture après chaque coupure (casque débranché, micro changé…).
pub(super) fn run(session: &Session, take: &Take) {
    let _com = match ComGuard::new(COINIT_MULTITHREADED) {
        Ok(guard) => guard,
        Err(e) => {
            take.report(session, Some(&e));
            return;
        }
    };
    while !take.is_stopping(session) {
        if let Err(e) = capture(session, take) {
            take.report(session, Some(&e));
            let retry = Instant::now() + Duration::from_secs(1);
            while Instant::now() < retry && !take.is_stopping(session) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

pub(super) fn is_silent(pcm: &[u8]) -> bool {
    let samples = pcm.as_chunks::<2>().0.iter();
    samples
        .map(|b| i16::from_le_bytes(*b))
        .all(|s| (-4..=4).contains(&s))
}

/// Effets du canal Micro, appliqués à la piste enregistrée.
#[derive(Default)]
struct Studio {
    processor: Option<Processor>,
    frames: Vec<Frame>,
}

impl Studio {
    /// Son traité et retard qu'il a pris, ou `None` si le micro n'a pas d'effet.
    fn run(&mut self, session: &Session, pcm: &[u8]) -> Option<(Vec<u8>, i64)> {
        let Some(effects) = session.roster.microphone() else {
            self.processor = None;
            return None;
        };
        let processor = self.processor.get_or_insert_with(Processor::new);
        self.frames.clear();
        self.frames.extend(pcm.as_chunks::<4>().0.iter().map(|b| {
            [[b[0], b[1]], [b[2], b[3]]].map(|b| f32::from(i16::from_le_bytes(b)) / 32768.0)
        }));
        processor.run(&mut self.frames, std::iter::once(&effects), 1.0);
        let late = processor.latency() as i64 * TICKS_PER_SECOND / i64::from(SAMPLE_RATE);
        Some((to_pcm(&self.frames), late))
    }
}

pub(crate) fn to_pcm(frames: &[Frame]) -> Vec<u8> {
    let samples = frames.iter().flatten();
    samples
        .flat_map(|s| ((s * 32767.0).round() as i16).to_le_bytes())
        .collect()
}

/// Rend `Ok` à l'arrêt demandé ou quand le micro par défaut change.
fn capture(session: &Session, take: &Take) -> Result<()> {
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * FRAME_BYTES as u32,
        nBlockAlign: FRAME_BYTES as u16,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    // SAFETY: séquence WASAPI documentée ; les tampons lus sont bornés par le nombre de trames
    // annoncé, et rendus avant la lecture suivante.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let (client, mut flags, device_id) = match take.input {
            AudioInput::System => (system_client()?, AUDCLNT_STREAMFLAGS_LOOPBACK, None),
            AudioInput::Process(pid) => (
                process_loopback(pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE)?,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                None,
            ),
            AudioInput::Microphone => {
                let device = enumerator
                    .GetDefaultAudioEndpoint(eCapture, eConsole)
                    .map_err(|_| anyhow!("aucun micro détecté"))?;
                let id = system::take_com_string(device.GetId()?);
                (
                    device.Activate::<IAudioClient>(CLSCTX_ALL, None)?,
                    0,
                    Some(id),
                )
            }
        };
        flags |= AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                TICKS_PER_SECOND / 5,
                0,
                &format,
                None,
            )
            .context("ouverture du flux audio")?;
        let ready = Ready::new()?;
        client.SetEventHandle(ready.handle())?;
        let reader: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        take.report(session, None);

        let mut studio = Studio::default();
        let mut next_check = Instant::now() + Duration::from_secs(2);
        while !take.is_stopping(session) {
            ready.wait(200);
            while reader.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0;
                let mut status = 0;
                let mut captured_at = 0;
                reader.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut status,
                    None,
                    Some(&mut captured_at),
                )?;
                let duration = i64::from(frames) * TICKS_PER_SECOND / i64::from(SAMPLE_RATE);
                let unreliable = status & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0;
                let time = match i64::try_from(captured_at) {
                    Ok(time) if time > 0 && !unreliable => time,
                    _ => system::now_ticks() - duration,
                };
                // Un silence n'est pas stocké : l'export comble les trous.
                let silent = status & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                let stored = if silent || frames == 0 {
                    Ok(())
                } else {
                    let bytes = std::slice::from_raw_parts(data, frames as usize * FRAME_BYTES);
                    // Une application muette livre des zéros, au bruit d'arrondi près : inutile
                    // de les garder, l'export comble les trous.
                    let voice = (take.input == AudioInput::Microphone)
                        .then(|| studio.run(session, bytes))
                        .flatten();
                    let (bytes, time) = match &voice {
                        Some((bytes, late)) => (bytes.as_slice(), time - late),
                        None => (bytes, time),
                    };
                    if is_silent(bytes) {
                        Ok(())
                    } else {
                        session.store.push(take.track, time, duration, false, bytes)
                    }
                };
                reader.ReleaseBuffer(frames)?;
                stored?;
            }
            if let Some(id) = &device_id
                && Instant::now() >= next_check
            {
                next_check = Instant::now() + Duration::from_secs(2);
                let current = enumerator
                    .GetDefaultAudioEndpoint(eCapture, eConsole)
                    .and_then(|d| d.GetId())
                    .map(system::take_com_string);
                if current.is_ok_and(|current| current != *id) {
                    break;
                }
            }
        }
        let _ = client.Stop();
        Ok(())
    }
}

/// Client qui capte tout le son du PC, quelle que soit la sortie, sauf celui de Memento.
///
/// Demande Windows 10 2004. Avant, on se rabat sur la sortie par défaut.
unsafe fn system_client() -> Result<IAudioClient> {
    // SAFETY: voir les deux fonctions appelées.
    unsafe {
        let own = std::process::id();
        match process_loopback(own, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE) {
            Ok(client) => Ok(client),
            Err(_) => {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let device = enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(|_| anyhow!("aucune sortie audio détectée"))?;
                Ok(device.Activate(CLSCTX_ALL, None)?)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Roster;
    use crate::capture::store::{Store, VideoFormat};
    use crate::config::CaptureConfig;
    use crate::effects::Effects;

    /// Seuls les instants et la taille des paquets sont lus ; le dossier est effacé aussitôt.
    #[test]
    #[ignore = "utilise le micro"]
    fn the_recorded_microphone_goes_through_its_effects() {
        let dir = std::env::temp_dir().join(format!("memento-micro-{}", std::process::id()));
        let session = Arc::new(Session {
            config: CaptureConfig::default(),
            store: Store::create(&dir, Duration::from_secs(60)).expect("tampon"),
            stop: AtomicBool::new(false),
            fps_milli: Default::default(),
            live: Default::default(),
            failure: Default::default(),
            audio_warnings: Default::default(),
            subject: Default::default(),
            game: Default::default(),
            game_over: Default::default(),
            roster: Roster::default(),
        });
        // Un fort boost garde le souffle du micro au-dessus du seuil de silence.
        session.roster.lock().microphone = Some(Effects {
            studio: true,
            denoise: false,
            boost: true,
            boost_gain: 12.0,
            ..Effects::default()
        });
        session.store.set_format(VideoFormat {
            width: 2,
            height: 2,
            fps: 60,
            bitrate: 1,
        });
        let start = system::now_ticks();
        let image = session.store.push(Track::Video, start, 1, true, &[0]);
        image.expect("image");
        let recording = Arc::clone(&session);
        let thread = std::thread::spawn(move || {
            let take = Take {
                input: AudioInput::Microphone,
                track: Track::Mic,
                warning: Some(0),
                stop: Arc::default(),
            };
            run(&recording, &take);
        });
        std::thread::sleep(Duration::from_secs(2));
        session.stop.store(true, Ordering::Relaxed);
        thread.join().expect("prise de son");

        let snapshot = session.store.snapshot().expect("tampon").expect("images");
        let packets = snapshot.segments.iter().flat_map(|s| s.packets.clone());
        let times: Vec<_> = packets
            .filter(|p| p.track == Track::Mic)
            .map(|p| p.time - start)
            .collect();
        let warnings = session.audio_warnings.lock().clone();
        drop((snapshot, session));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(warnings.iter().all(Option::is_none), "{warnings:?}");
        assert!(times.len() > 50, "{} paquets", times.len());
        assert!(times.is_sorted());
    }
}
