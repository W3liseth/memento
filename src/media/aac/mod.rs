//! Encodeur et décodeur AAC : ceux du système, ou celui de Fraunhofer sous Linux.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use self::linux::{Decoder, Encoder};
#[cfg(target_os = "macos")]
pub(crate) use self::macos::{Decoder, Encoder};
#[cfg(windows)]
pub(crate) use self::windows::{Decoder, Encoder, sample_from};

/// 192 kbit/s, le maximum de l'encodeur de Windows.
pub(crate) const BITRATE: u32 = 192_000;

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;
    use crate::media::AAC_FRAME;
    use crate::system::MediaSession;

    /// Un clic à l'instant 48 000 doit ressortir à ce même instant, au retard annoncé près.
    #[test]
    fn a_click_keeps_its_place_through_the_codec() {
        let _codecs = MediaSession::start().expect("codecs");
        const CLICK: usize = 48_000;
        let mut pcm = vec![0i16; 2 * CLICK * 2];
        for frame in CLICK..CLICK + 8 {
            pcm[frame * 2] = 25_000;
            pcm[frame * 2 + 1] = 25_000;
        }
        let mut encoder = Encoder::new().expect("encodeur");
        let mut packets: Vec<Vec<u8>> = Vec::new();
        for part in pcm.chunks(4800 * 2) {
            encoder
                .push(part, &mut |p| packets.push(p.to_vec()))
                .expect("encodage");
        }
        encoder
            .finish(&mut |p| packets.push(p.to_vec()))
            .expect("fin");

        let mut decoder = Decoder::new(&encoder.config).expect("décodeur");
        let mut heard = Vec::new();
        for packet in &packets {
            decoder.decode(packet, &mut heard).expect("décodage");
        }
        decoder.finish(&mut heard).expect("fin");
        println!("{} paquets, {} trames", packets.len(), heard.len() / 2);
        let loudest = heard
            .iter()
            .step_by(2)
            .enumerate()
            .max_by_key(|(_, s)| s.unsigned_abs())
            .map(|(i, _)| i as i64)
            .expect("son");
        let offset = loudest - CLICK as i64 - encoder.delay;
        assert!((0..8).contains(&offset), "décalage de {offset} trames");
        assert_eq!(heard.len() / 2, packets.len() * AAC_FRAME);
    }
}
