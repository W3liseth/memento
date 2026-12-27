//! Fichiers MP4, son AAC et décodage vidéo, partagés par l'export, le lecteur et la coupe.

pub(crate) mod aac;
#[cfg(target_os = "macos")]
pub(crate) mod converter;
pub(crate) mod cut;
#[cfg(windows)]
pub(crate) mod gpu;
pub(crate) mod mp4;
pub(crate) mod picture;
pub(crate) mod player;
pub(crate) mod sound;
mod speaker;
mod survey;

#[cfg(target_os = "macos")]
pub(crate) use speaker::play_once;

/// Format unique du son dans tout Memento : 48 kHz, stéréo, 16 bits.
pub(crate) const SAMPLE_RATE: u32 = 48_000;
pub(crate) const CHANNELS: usize = 2;
pub(crate) const FRAME_BYTES: usize = CHANNELS * size_of::<i16>();
/// Trames par paquet AAC.
pub(crate) const AAC_FRAME: usize = 1024;

/// Piste qui contient tout, la seule que jouent les autres lecteurs.
pub(crate) const MIX_NAME: &str = "Mixage";
/// Piste des applications sans canal.
pub(crate) const OTHERS_NAME: &str = "Autres";
