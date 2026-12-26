//! Un canal à effets : capte une application, traite son son et le rejoue sur la bonne sortie.
//! Le micro suit le même chemin, vers un câble virtuel ou vers le casque.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};
use windows::core::{HSTRING, w};

use super::dsp::{self, Drift, Frame, Processor};
use super::guard::MAKEUP;
use super::tap::{Ready, process_loopback};
use super::{Processed, Roster};
use crate::config::ChannelId;
use crate::effects::Effects;
use crate::media::SAMPLE_RATE;
use crate::system::{self, ComGuard, TICKS_PER_SECOND};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Source {
    /// Une application et les processus qu'elle a lancés.
    App {
        pid: u32,
        channel: ChannelId,
    },
    Microphone {
        device: String,
    },
}

/// Ce qui oblige à rouvrir les flux quand il change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Route {
    pub source: Source,
    pub output: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Settings {
    pub effects: Vec<Effects>,
    pub volume: f32,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    /// Les deux flux tournent : l'application peut être atténuée.
    ready: AtomicBool,
    /// L'application est atténuée : ce qui est capté doit être remonté.
    armed: AtomicBool,
    /// Crête depuis la dernière lecture, en bits de f32.
    peak: AtomicU32,
    settings: Mutex<Settings>,
    failure: Mutex<Option<String>>,
}

pub(super) struct Lane {
    pub route: Route,
    settings: Settings,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Lane {
    pub fn start(route: Route, settings: Settings, roster: Roster) -> Result<Self> {
        let shared = Arc::new(Shared {
            settings: Mutex::new(settings.clone()),
            ..Shared::default()
        });
        let (inner, wanted) = (Arc::clone(&shared), route.clone());
        let thread = std::thread::Builder::new()
            .name("effets".into())
            .spawn(move || {
                let result = ComGuard::new(COINIT_MULTITHREADED)
                    .and_then(|_com| play(&wanted, &inner, &roster));
                inner.ready.store(false, Ordering::Release);
                if let Err(e) = result {
                    *inner.failure.lock() = Some(format!("{e:#}"));
                }
            })
            .context("démarrage des effets")?;
        Ok(Self {
            route,
            settings,
            shared,
            thread: Some(thread),
        })
    }

    pub fn is_ready(&self) -> bool {
        self.shared.ready.load(Ordering::Acquire)
    }

    pub fn failure(&self) -> Option<String> {
        self.shared.failure.lock().clone()
    }

    pub fn arm(&self, on: bool) {
        self.shared.armed.store(on, Ordering::Release);
    }

    pub fn tune(&mut self, settings: Settings) {
        if self.settings != settings {
            self.shared.settings.lock().clone_from(&settings);
            self.settings = settings;
        }
    }

    pub fn peak(&self) -> f32 {
        f32::from_bits(self.shared.peak.swap(0, Ordering::Relaxed))
    }

    /// Attend la fin des flux. Sans cet appel, le thread s'arrête seul un peu plus tard.
    pub fn finish(mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

/// Stéréo 48 kHz en virgule flottante : le format dans lequel Windows mélange lui-même.
fn format() -> WAVEFORMATEX {
    const IEEE_FLOAT: u16 = 3;
    let block = size_of::<Frame>() as u16;
    WAVEFORMATEX {
        wFormatTag: IEEE_FLOAT,
        nChannels: 2,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * u32::from(block),
        nBlockAlign: block,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

/// Priorité que Windows réserve au son : un jeu gourmand ne fait pas craquer le canal.
struct Priority(windows::Win32::Foundation::HANDLE);

impl Priority {
    fn raise() -> Option<Self> {
        let mut index = 0;
        // SAFETY: nom de tâche connu de Windows, index local.
        unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) }
            .ok()
            .map(Self)
    }
}

impl Drop for Priority {
    fn drop(&mut self) {
        // SAFETY: rendu sur le thread qui l'a pris.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

fn play(route: &Route, shared: &Shared, roster: &Roster) -> Result<()> {
    let _priority = Priority::raise();
    // SAFETY: séquence WASAPI documentée ; les tampons lus sont bornés par le nombre de trames
    // annoncé, et rendus avant la lecture suivante.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let (client, flags): (IAudioClient, u32) = match &route.source {
            Source::App { pid, .. } => (
                process_loopback(*pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE)?,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
            ),
            Source::Microphone { device } => (
                enumerator
                    .GetDevice(&HSTRING::from(device))?
                    .Activate(CLSCTX_ALL, None)?,
                0,
            ),
        };
        let format = format();
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                TICKS_PER_SECOND / 10,
                0,
                &format,
                None,
            )
            .context("ouverture du son à traiter")?;
        let ready = Ready::new()?;
        client.SetEventHandle(ready.handle())?;
        let reader: IAudioCaptureClient = client.GetService()?;
        let mut speaker = Speaker::open(&enumerator, &route.output)?;
        client.Start()?;
        shared.ready.store(true, Ordering::Release);

        let mut processor = Processor::new();
        let mut gate = Gate::default();
        let mut block: Vec<Frame> = Vec::with_capacity(960);
        while !shared.stop.load(Ordering::Relaxed) {
            ready.wait(100);
            while reader.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let (mut count, mut status, mut at) = (0, 0, 0);
                reader.GetBuffer(&mut data, &mut count, &mut status, None, Some(&mut at))?;
                block.clear();
                if status & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    block.resize(count as usize, [0.0; 2]);
                } else {
                    let raw = std::slice::from_raw_parts(data.cast::<Frame>(), count as usize);
                    block.extend_from_slice(raw);
                }
                reader.ReleaseBuffer(count)?;
                if block.is_empty() {
                    continue;
                }
                if matches!(route.source, Source::App { .. }) {
                    gate.run(&mut block, shared.armed.load(Ordering::Acquire));
                }

                let settings = shared.settings.lock().clone();
                processor.run(&mut block, settings.effects.iter(), settings.volume);
                let peak = dsp::peak(&block);
                // Les bits de deux f32 positifs se rangent dans le même ordre que leurs valeurs.
                shared.peak.fetch_max(peak.to_bits(), Ordering::Relaxed);
                if let Source::App { pid, channel } = route.source
                    && peak > 0.0
                {
                    let ticks = |frames| frames as i64 * TICKS_PER_SECOND / i64::from(SAMPLE_RATE);
                    let captured = match i64::try_from(at) {
                        Ok(time) if time > 0 => time,
                        _ => system::now_ticks() - ticks(block.len()),
                    };
                    roster.hand_over(|| Processed {
                        channel,
                        pid,
                        time: captured - ticks(processor.latency()),
                        frames: block.clone(),
                    });
                }
                speaker.play(&block)?;
            }
        }
        let _ = client.Stop();
        Ok(())
    }
}

/// Remonte le son d'une application atténuée, et se tait dès qu'elle ne l'est pas : on l'entend
/// alors directement, et l'amplifier serait assourdissant.
#[derive(Default)]
struct Gate {
    /// Blocs à taire encore après un bloc trop fort.
    closed: u8,
}

impl Gate {
    /// Marge pour les applications qui dépassent un peu le maximum.
    const LOUDEST: f32 = 2.0;

    fn run(&mut self, block: &mut [Frame], armed: bool) {
        if !armed || dsp::peak(block) * MAKEUP > Self::LOUDEST {
            self.closed = 3;
        }
        let gain = if self.closed > 0 {
            self.closed -= 1;
            0.0
        } else {
            MAKEUP
        };
        for sample in block.iter_mut().flatten() {
            *sample *= gain;
        }
    }
}

/// Sortie où rejouer le son, avec juste assez d'avance pour ne jamais manquer.
struct Speaker {
    client: IAudioClient,
    writer: IAudioRenderClient,
    capacity: usize,
    /// Trames d'avance voulues juste après une écriture.
    target: usize,
    drift: Drift,
    /// Avance moyenne juste avant une écriture.
    average: f32,
    /// Dernière écriture ; `None` tant que rien n'a été joué.
    last: Option<Instant>,
    ready: Vec<Frame>,
}

impl Speaker {
    /// 20 ms au départ, 60 au plus si la sortie manque de son.
    const TARGET: usize = 960;
    const MOST: usize = 2880;
    const STEP: usize = 480;

    unsafe fn open(enumerator: &IMMDeviceEnumerator, device: &str) -> Result<Self> {
        let format = format();
        // SAFETY: séquence WASAPI documentée, format valide pendant l'appel.
        unsafe {
            let client: IAudioClient = enumerator
                .GetDevice(&HSTRING::from(device))?
                .Activate(CLSCTX_ALL, None)?;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    TICKS_PER_SECOND / 10,
                    0,
                    &format,
                    None,
                )
                .context("ouverture de la sortie des effets")?;
            let writer = client.GetService()?;
            let capacity = client.GetBufferSize()? as usize;
            client.Start()?;
            Ok(Self {
                client,
                writer,
                capacity,
                target: Self::TARGET.min(capacity),
                drift: Drift::new(),
                average: Self::TARGET as f32 / 2.0,
                last: None,
                ready: Vec::with_capacity(960),
            })
        }
    }

    fn play(&mut self, block: &[Frame]) -> Result<()> {
        // SAFETY: client ouvert et démarré par `open`.
        let waiting = unsafe { self.client.GetCurrentPadding()? } as usize;
        if waiting == 0 {
            // Un vrai manque, pas une application qui reprend après un silence.
            let recent = |last: Instant| last.elapsed() < Duration::from_millis(60);
            if self.last.is_some_and(recent) {
                self.target = (self.target + Self::STEP / 2).min(Self::MOST.min(self.capacity));
            }
            self.write(&vec![[0.0; 2]; self.target.saturating_sub(block.len())])?;
            self.average = (self.target as f32 - Self::STEP as f32 * 1.25).max(0.0);
        } else {
            self.average += (waiting as f32 - self.average) * 0.02;
        }
        self.last = Some(Instant::now());
        // Avance normale avant une écriture, selon l'instant où elle tombe.
        let high = (self.target - Self::STEP / 2) as f32;
        let low = (self.target.saturating_sub(Self::STEP * 2)) as f32;
        if self.average > high {
            self.drift.aim(Some(true));
        } else if self.average < low {
            self.drift.aim(Some(false));
        } else if self.drift.is_correcting()
            && (self.average - (high + low) / 2.0).abs() < (high - low) / 6.0
        {
            self.drift.aim(None);
        }
        let mut ready = std::mem::take(&mut self.ready);
        ready.clear();
        self.drift.run(block, &mut ready);
        let written = self.write(&ready);
        self.ready = ready;
        written
    }

    fn write(&mut self, frames: &[Frame]) -> Result<()> {
        // SAFETY: on n'écrit que la place annoncée libre, dans le tampon rendu par WASAPI.
        unsafe {
            let room = self.capacity - self.client.GetCurrentPadding()? as usize;
            let count = frames.len().min(room);
            if count > 0 {
                let data = self.writer.GetBuffer(count as u32)?;
                std::ptr::copy_nonoverlapping(frames.as_ptr(), data.cast::<Frame>(), count);
                self.writer.ReleaseBuffer(count as u32, 0)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sound_that_is_not_attenuated_is_never_amplified() {
        let mut gate = Gate::default();
        let mut heard = |level: f32, armed| {
            let mut block = vec![[level; 2]; 480];
            gate.run(&mut block, armed);
            block[0][0]
        };
        assert_eq!(heard(0.3, false), 0.0);
        assert_eq!(heard(0.3, true), 0.0);
        // Le temps que l'atténuation prenne partout.
        assert_eq!(heard(0.3e-4, true), 0.0);
        assert_eq!(heard(0.3e-4, true), 0.0);
        assert!((heard(0.3e-4, true) - 0.3).abs() < 1e-5);
        assert_eq!(heard(0.3, true), 0.0);
    }

    /// Ouvre le vrai micro et la vraie sortie, sans rien garder ni rien faire entendre.
    #[test]
    #[ignore = "utilise le micro"]
    fn the_microphone_runs_through_the_studio() {
        let _com = ComGuard::new(COINIT_MULTITHREADED).expect("COM");
        let device = |flow| {
            // SAFETY: appels COM standard sur un thread initialisé.
            unsafe {
                let all: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).expect("audio");
                let device = all
                    .GetDefaultAudioEndpoint(flow, eConsole)
                    .expect("appareil");
                system::take_com_string(device.GetId().expect("identifiant"))
            }
        };
        let route = Route {
            source: Source::Microphone {
                device: device(eCapture),
            },
            output: device(eRender),
        };
        let effects = Effects {
            studio: true,
            ..Effects::default()
        };
        let settings = Settings {
            effects: vec![effects],
            volume: 0.0,
        };
        let lane = Lane::start(route, settings, Roster::default()).expect("flux");
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(lane.failure(), None);
        assert!(lane.is_ready());
        lane.finish();
    }
}
