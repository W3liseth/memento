//! Sortie audio par WASAPI.

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::media::{CHANNELS, FRAME_BYTES, SAMPLE_RATE};
use crate::system::TICKS_PER_SECOND;

/// Joue ce que `fill` écrit, voies entrelacées. `follow` reçoit la durée réellement sortie, en
/// unités de 100 ns, et rend `false` pour arrêter. `is_wanted` est relu juste avant le départ.
pub(in crate::media) fn play(
    fill: &mut dyn FnMut(&mut [i16]) -> Result<()>,
    follow: &dyn Fn(i64) -> bool,
    is_wanted: &dyn Fn() -> bool,
) -> Result<()> {
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * FRAME_BYTES as u32,
        nBlockAlign: FRAME_BYTES as u16,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    // SAFETY: séquence WASAPI documentée ; chaque tampon est rempli dans la limite des trames
    // demandées, puis rendu.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("aucune sortie audio")?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            TICKS_PER_SECOND / 16,
            0,
            &format,
            None,
        )?;
        let ready = Signal(CreateEventW(None, false, false, None)?);
        client.SetEventHandle(ready.0)?;
        let output: IAudioRenderClient = client.GetService()?;
        let clock: IAudioClock = client.GetService()?;
        let frequency = clock.GetFrequency()?.max(1);
        let capacity = client.GetBufferSize()?;
        let mut write = |frames: u32| -> Result<()> {
            if frames == 0 {
                return Ok(());
            }
            let buffer = output.GetBuffer(frames)?;
            let samples =
                std::slice::from_raw_parts_mut(buffer.cast::<i16>(), frames as usize * CHANNELS);
            let filled = fill(samples);
            output.ReleaseBuffer(frames, 0)?;
            filled
        };
        write(capacity)?;
        if !is_wanted() {
            return Ok(());
        }
        client.Start()?;
        loop {
            let mut played = 0;
            clock.GetPosition(&mut played, None)?;
            let played = i128::from(played) * i128::from(TICKS_PER_SECOND) / i128::from(frequency);
            if !follow(played as i64) {
                break;
            }
            WaitForSingleObject(ready.0, 100);
            write(capacity - client.GetCurrentPadding()?)?;
        }
        let _ = client.Stop();
    }
    Ok(())
}

struct Signal(HANDLE);

impl Drop for Signal {
    fn drop(&mut self) {
        // SAFETY: handle créé par CreateEventW et fermé une seule fois.
        let _ = unsafe { CloseHandle(self.0) };
    }
}
