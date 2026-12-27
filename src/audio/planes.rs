//! Tampons de Core Audio : chaque flux arrive entrelacé, avec son nombre de voies.

use super::dsp::Frame;

/// Un flux. Vide quand macOS ne le donne pas.
#[derive(Default)]
pub(super) struct Plane<T> {
    pub samples: T,
    pub channels: usize,
}

/// Lit les deux premières voies ; une voie seule va des deux côtés.
pub(super) fn read(planes: &[Plane<&[f32]>], block: &mut Vec<Frame>) {
    block.clear();
    let mut voices = planes
        .iter()
        .filter(|p| !p.samples.is_empty())
        .flat_map(|p| (0..p.channels).map(move |at| p.samples.iter().skip(at).step_by(p.channels)));
    let Some(left) = voices.next() else {
        return;
    };
    match voices.next() {
        Some(right) => block.extend(left.zip(right).map(|(l, r)| [*l, *r])),
        None => block.extend(left.map(|s| [*s; 2])),
    }
}

/// Écrit sur les voies `stereo`, comptées à partir de zéro d'un flux à l'autre. Le reste se tait.
/// Une sortie à une seule voie reçoit la moyenne des deux côtés.
pub(super) fn write(planes: &mut [Plane<&mut [f32]>], block: &[Frame], stereo: [usize; 2]) {
    let total: usize = planes.iter().map(|p| p.channels).sum();
    let mut first = 0;
    for plane in planes {
        plane.samples.fill(0.0);
        for at in 0..plane.channels {
            let side = |frame: &Frame| {
                if total == 1 {
                    Some((frame[0] + frame[1]) / 2.0)
                } else {
                    let side = stereo.iter().position(|voice| *voice == first + at)?;
                    Some(frame[side])
                }
            };
            let voice = plane.samples.iter_mut().skip(at).step_by(plane.channels);
            for (sample, frame) in voice.zip(block) {
                *sample = side(frame).unwrap_or(0.0);
            }
        }
        first += plane.channels;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heard(planes: &[(&[f32], usize)]) -> Vec<Frame> {
        let planes: Vec<_> = planes
            .iter()
            .map(|&(samples, channels)| Plane { samples, channels })
            .collect();
        let mut block = vec![[9.0; 2]];
        read(&planes, &mut block);
        block
    }

    #[test]
    fn any_layout_is_heard_in_stereo() {
        let expected = [[1.0, 2.0], [3.0, 4.0]];
        assert_eq!(heard(&[(&[1.0, 2.0, 3.0, 4.0], 2)]), expected);
        assert_eq!(heard(&[(&[1.0, 3.0], 1), (&[2.0, 4.0], 1)]), expected);
        assert_eq!(heard(&[(&[1.0, 2.0, 8.0, 3.0, 4.0, 8.0], 3)]), expected);
        assert_eq!(heard(&[(&[1.0, 3.0], 1)]), [[1.0; 2], [3.0; 2]]);
        assert_eq!(heard(&[(&[], 2), (&[5.0], 1)]), [[5.0; 2]]);
        assert_eq!(heard(&[(&[], 2)]), [[0.0; 2]; 0]);
    }

    fn played(layout: &[usize], stereo: [usize; 2]) -> Vec<Vec<f32>> {
        let mut buffers: Vec<_> = layout.iter().map(|n| vec![9.0; n * 2]).collect();
        let mut planes: Vec<_> = buffers
            .iter_mut()
            .zip(layout)
            .map(|(samples, &channels)| Plane {
                samples: samples.as_mut_slice(),
                channels,
            })
            .collect();
        // Une trame de moins que la place : la fin du tampon doit se taire.
        write(&mut planes, &[[1.0, 3.0]], stereo);
        buffers
    }

    #[test]
    fn the_sound_goes_to_the_stereo_pair_and_nowhere_else() {
        assert_eq!(played(&[2], [0, 1]), [[1.0, 3.0, 0.0, 0.0]]);
        assert_eq!(played(&[1], [0, 1]), [[2.0, 0.0]]);
        assert_eq!(played(&[1, 1], [0, 1]), [[1.0, 0.0], [3.0, 0.0]]);
        let surround = played(&[2, 2], [2, 3]);
        assert_eq!(surround, [[0.0; 4], [1.0, 3.0, 0.0, 0.0]]);
    }
}
