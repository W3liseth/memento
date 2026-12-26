//! Images d'un clip, décodées par le système.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use anyhow::{Context, Result, ensure};

#[cfg(unix)]
pub(crate) use self::unix::Film;
#[cfg(windows)]
pub(crate) use self::windows::Film;

/// Image RGBA opaque, ligne par ligne.
pub(crate) struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Plus grande taille aux mêmes proportions, sans agrandir l'image.
fn fit(source: (u32, u32), bounds: (u32, u32)) -> (u32, u32) {
    let ratio = (f64::from(bounds.0) / f64::from(source.0))
        .min(f64::from(bounds.1) / f64::from(source.1))
        .min(1.0);
    let scaled = |v: u32| ((f64::from(v) * ratio).round() as u32).max(16);
    (scaled(source.0), scaled(source.1))
}

/// SPS et PPS de la boîte `avcC`, avec des codes de départ.
fn headers(config: &[u8]) -> Result<Vec<u8>> {
    let broken = "en-tête H.264 incomplet";
    ensure!(
        config.get(4).is_some_and(|b| b & 3 == 3),
        "longueurs d'unités H.264 inhabituelles"
    );
    let mut out = Vec::with_capacity(config.len() + 16);
    let mut rest = config.get(5..).context(broken)?;
    // D'abord les SPS (5 bits de compte), puis les PPS.
    for mask in [0x1F, 0xFF] {
        let (&count, mut after) = rest.split_first().context(broken)?;
        for _ in 0..count & mask {
            let (length, body) = after.split_first_chunk::<2>().context(broken)?;
            let length = usize::from(u16::from_be_bytes(*length));
            let unit = body.get(..length).context(broken)?;
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(unit);
            after = &body[length..];
        }
        rest = after;
    }
    Ok(out)
}

/// Remplace les tailles du MP4 par des codes de départ.
fn to_annex_b(mut data: &[u8], out: &mut Vec<u8>) -> Result<()> {
    out.reserve(data.len() + 16);
    while let Some((length, rest)) = data.split_first_chunk::<4>() {
        let length = u32::from_be_bytes(*length) as usize;
        let unit = rest.get(..length).context("image H.264 abîmée")?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
        data = &rest[length..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_fit_without_being_enlarged() {
        assert_eq!(fit((2560, 1440), (1280, 1000)), (1280, 720));
        assert_eq!(fit((1280, 720), (2560, 1440)), (1280, 720));
        assert_eq!(fit((1920, 1080), (1920, 540)), (960, 540));
    }

    #[test]
    fn h264_headers_and_units_get_start_codes() {
        let config = [
            1, 100, 0, 51, 0xFF, 0xE1, 0, 2, 0x67, 9, 1, 0, 1, 0x68, 0xFD,
        ];
        assert_eq!(
            headers(&config).expect("en-têtes"),
            [0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68]
        );
        assert!(headers(&config[..7]).is_err());
        let mut out = Vec::new();
        to_annex_b(&[0, 0, 0, 2, 0x65, 1, 0, 0, 0, 1, 0x41], &mut out).expect("unités");
        assert_eq!(out, [0, 0, 0, 1, 0x65, 1, 0, 0, 0, 1, 0x41]);
        assert!(to_annex_b(&[0, 0, 0, 9, 1], &mut out).is_err());
    }
}
