//! Encodeur et décodeur AAC du système.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(crate) use self::unix::{Decoder, Encoder};
#[cfg(windows)]
pub(crate) use self::windows::{Decoder, Encoder, sample_from};

/// 192 kbit/s, le maximum de l'encodeur de Windows.
pub(crate) const BITRATE: u32 = 192_000;
