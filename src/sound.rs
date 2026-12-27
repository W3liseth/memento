//! Signal sonore joué quand un clip est enregistré.

#[cfg(windows)]
use std::sync::OnceLock;

const RATE: u32 = 48_000;

#[cfg(windows)]
fn chime() -> &'static [u8] {
    static WAV: OnceLock<Vec<u8>> = OnceLock::new();
    WAV.get_or_init(|| wav(&chime_samples()))
}

/// Deux notes graves qui se fondent l'une dans l'autre, sans attaque : on l'entend sans sursauter.
fn chime_samples() -> Vec<i16> {
    const SECONDS: f32 = 1.1;
    /// Montée en cosinus : c'est l'attaque brève, plus que le volume, qui agresse.
    const RISE: f32 = 0.045;
    let frames = (RATE as f32 * SECONDS) as usize;
    let note = |t: f32, start: f32, frequency: f32| {
        let local = t - start;
        if local <= 0.0 {
            return 0.0;
        }
        let rise = 0.5 - 0.5 * (std::f32::consts::PI * (local / RISE).min(1.0)).cos();
        let phase = std::f32::consts::TAU * frequency * local;
        // Une pointe d'octave garde la note audible sur de petites enceintes.
        rise * (-local * 5.0).exp() * (phase.sin() + 0.12 * (phase * 2.0).sin())
    };
    (0..frames)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            let end = ((SECONDS - t) * 8.0).min(1.0);
            let value = 0.085 * end * (note(t, 0.0, 392.0) + note(t, 0.14, 523.25));
            (value * f32::from(i16::MAX)) as i16
        })
        .collect()
}

#[cfg(windows)]
fn wav(samples: &[i16]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    out
}

/// Aucun clip à signaler tant que l'enregistrement n'existe pas sur ce système.
#[cfg(target_os = "macos")]
pub fn play_chime() {}

#[cfg(target_os = "linux")]
pub fn play_chime() {
    // Un signal manqué est sans gravité : le clip, lui, est enregistré.
    let _ = std::thread::Builder::new().name("signal".into()).spawn(|| {
        let samples: Vec<i16> = chime_samples().into_iter().flat_map(|s| [s, s]).collect();
        crate::audio::Loudspeaker::open("Clip enregistré")?.play(&samples)
    });
}

#[cfg(windows)]
pub fn play_chime() {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    use windows::core::PCWSTR;

    let wav = chime();
    // SAFETY: SND_MEMORY lit le tampon de façon asynchrone ; il est `'static`.
    let _ = unsafe {
        PlaySoundW(
            PCWSTR(wav.as_ptr().cast()),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chime_is_quiet_and_starts_and_ends_smoothly() {
        let samples = chime_samples();
        let peak = |part: &[i16]| part.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        // Sous −16 dB, et presque rien dans les 5 premières millisecondes.
        let highest = peak(&samples);
        assert!((1500..5200).contains(&highest), "{highest}");
        assert!(peak(&samples[..240]) < highest / 20);
        assert!(peak(&samples[samples.len() - 100..]) < 20);
    }
}
