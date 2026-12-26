//! Découpage d'un flux H.264 en unités.

use anyhow::{Result, bail};

/// Unités NAL d'un flux Annex B : (type, octets sans code de départ).
fn nal_units(data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i..].starts_with(&[0, 0, 1]) {
            starts.push(i + 3);
            // Les en-têtes sont au début ; inutile de parcourir les mégaoctets d'une image.
            if matches!(data.get(i + 3).map(|b| b & 0x1F), Some(1 | 5)) {
                break;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends: Vec<_> = starts
        .iter()
        .skip(1)
        .map(|&s| s - 3)
        .chain([data.len()])
        .collect();
    starts
        .into_iter()
        .zip(ends)
        .filter_map(move |(start, end)| {
            let unit = &data[start..end];
            let trimmed = unit.iter().rposition(|&b| b != 0).map_or(0, |p| p + 1);
            let unit = &unit[..trimmed];
            unit.first().map(|b| (b & 0x1F, unit))
        })
}

pub(super) fn contains_idr(data: &[u8]) -> bool {
    nal_units(data).any(|(kind, _)| kind == 5)
}

/// SPS et PPS d'une image clé, sans code de départ.
pub(super) fn parameter_sets(key_frame: &[u8]) -> Result<(&[u8], &[u8])> {
    let find = |wanted| {
        nal_units(key_frame)
            .find(|(kind, _)| *kind == wanted)
            .map(|(_, unit)| unit)
    };
    match (find(7), find(8)) {
        (Some(sps), Some(pps)) => Ok((sps, pps)),
        _ => bail!("en-tête H.264 absent de l'image clé"),
    }
}

/// Réécrit une image Annex B comme le MP4 la range : chaque unité précédée de sa taille. Les
/// en-têtes, déjà dans la description de la piste, sont retirés.
pub(super) fn to_length_prefixed(data: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(data.len() + 64);
    let mut start = next_start_code(data, 0);
    while let Some((_, begin)) = start {
        start = next_start_code(data, begin);
        let unit = &data[begin..start.map_or(data.len(), |(at, _)| at)];
        // Les zéros de fin sont du remplissage : une unité se termine toujours par un bit à 1.
        let length = unit.iter().rposition(|&b| b != 0).map_or(0, |p| p + 1);
        if length > 0 && !matches!(unit[0] & 0x1F, 7..=9) {
            out.extend_from_slice(&(length as u32).to_be_bytes());
            out.extend_from_slice(&unit[..length]);
        }
    }
}

/// Position du prochain code de départ et de ce qui le suit.
fn next_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from + 2;
    // On regarde le troisième octet : s'il dépasse 1, aucun code ne passe par lui.
    while let Some(&byte) = data.get(i) {
        match byte {
            0 => i += 1,
            1 if data[i - 1] == 0 && data[i - 2] == 0 => return Some((i - 2, i + 1)),
            _ => i += 3,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = &[
        0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 9, 9, 9,
    ];

    #[test]
    fn idr_is_detected_after_parameter_sets() {
        assert!(contains_idr(KEY));
        assert!(!contains_idr(&[0, 0, 0, 1, 0x41, 5, 5]));
    }

    #[test]
    fn parameter_sets_are_extracted_without_the_picture() {
        let (sps, pps) = parameter_sets(KEY).expect("SPS et PPS présents");
        assert_eq!((sps, pps), (&[0x67, 1, 2][..], &[0x68, 3][..]));
        assert!(parameter_sets(&[0, 0, 1, 0x65, 1]).is_err());
    }

    #[test]
    fn every_slice_of_a_picture_is_kept() {
        let mut out = Vec::new();
        to_length_prefixed(KEY, &mut out);
        assert_eq!(out, [0, 0, 0, 4, 0x65, 9, 9, 9]);
        let slices = [
            0, 0, 1, 0x09, 0x10, 0, 0, 0, 1, 0x41, 0, 0, 3, 1, 7, 0, 0, 1, 0x41, 8, 0, 0,
        ];
        to_length_prefixed(&slices, &mut out);
        assert_eq!(out, [0, 0, 0, 6, 0x41, 0, 0, 3, 1, 7, 0, 0, 0, 2, 0x41, 8]);
    }
}
