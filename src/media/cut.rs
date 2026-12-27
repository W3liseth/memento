//! Coupe d'un clip sans réencoder l'image.
//!
//! Une vidéo ne peut commencer que sur une image clé : la coupe copie donc depuis l'image clé
//! précédente, et une liste de montage fait démarrer la lecture à l'instant exact.

use std::path::Path;

use anyhow::{Context, Result, ensure};

use super::mp4::{
    MOVIE_TIMESCALE, Movie, NewTrack, Sample, SampleReader, Track, Writer, aac_entry, rescale,
};
use super::sound::{Mixdown, is_untouched};
use super::{AAC_FRAME, CHANNELS, MIX_NAME, SAMPLE_RATE, aac};
use crate::system::{MediaSession, TICKS_PER_SECOND};

/// Durée d'une tranche du fichier : images puis sons.
const SLICE: i64 = TICKS_PER_SECOND / 2;

pub(crate) struct Cut {
    pub from: i64,
    pub to: i64,
    /// Volume de chaque piste réglable.
    pub gains: Vec<f32>,
}

/// Échantillons d'une piste à recopier, dans l'ordre du fichier.
struct Copy {
    target: usize,
    track: Track,
    first: usize,
    last: usize,
}

impl Copy {
    fn time(&self, index: usize) -> i64 {
        self.track.to_ticks(self.track.samples[index].time)
    }
}

/// `progress` reçoit l'avancement de 0 à 1 et rend `false` pour abandonner.
pub(crate) fn save(
    source: &Path,
    cut: &Cut,
    target: &Path,
    progress: &mut dyn FnMut(f32) -> bool,
) -> Result<()> {
    let _codecs = MediaSession::start()?;
    let movie = Movie::open(source)?;
    let video = movie
        .video()
        .context("ce fichier ne contient pas d'image")?;
    let (first, last) = video_range(video, cut)?;
    let copy_from = video.to_ticks(video.samples[first].time);

    let mut writer = Writer::create(target)?;
    let mut copies = Vec::new();
    let mut add = |writer: &mut Writer, track: &Track, first: usize, last: usize, enabled| {
        let base = track.samples[first].time;
        let target = writer.add_track(NewTrack {
            kind: track.kind,
            name: track.name.clone(),
            timescale: track.timescale,
            start: track.scale_ticks(cut.from) - base,
            entry: track.entry.clone(),
            enabled,
        });
        copies.push(Copy {
            target,
            track: track.clone(),
            first,
            last,
        });
    };
    add(&mut writer, video, first, last, true);

    // Volumes d'origine : toutes les pistes sont recopiées telles quelles. Sinon il ne reste
    // que le nouveau mixage, pour qu'une piste coupée ne soit plus nulle part dans le fichier.
    let mut mixed = None;
    if is_untouched(&cut.gains) {
        for (index, track) in movie.audio().enumerate() {
            if let Some((first, last)) = audio_range(track, copy_from, cut.to) {
                add(&mut writer, track, first, last, index == 0);
            }
        }
    } else {
        let packets = mix(source, &movie, cut, copy_from)?;
        let track = writer.add_track(NewTrack {
            kind: super::mp4::Kind::Audio,
            name: MIX_NAME.to_owned(),
            timescale: SAMPLE_RATE,
            start: frames(cut.from - copy_from) + packets.delay,
            entry: aac_entry(&packets.config, SAMPLE_RATE, aac::BITRATE),
            enabled: true,
        });
        mixed = Some((track, packets.data.into_iter()));
    }

    let mut reader = SampleReader::open(source)?;
    let mut data = Vec::new();
    let mut slice_end = copy_from + SLICE;
    let mut written = 0i64;
    loop {
        let mut finished = true;
        for copy in &mut copies {
            while copy.first <= copy.last && copy.time(copy.first) < slice_end {
                let sample = copy.track.samples[copy.first];
                reader.read(&sample, &mut data)?;
                let duration = duration(&copy.track, copy.first);
                writer.write(copy.target, &data, duration, sample.shift, sample.key)?;
                copy.first += 1;
            }
            finished &= copy.first > copy.last;
        }
        if let Some((track, packets)) = &mut mixed {
            let wanted = if finished {
                i64::MAX
            } else {
                frames(slice_end - copy_from)
            };
            while written < wanted {
                let Some(packet) = packets.next() else { break };
                writer.write(*track, &packet, AAC_FRAME as u32, 0, true)?;
                written += AAC_FRAME as i64;
            }
        }
        if finished {
            break;
        }
        slice_end += SLICE;
        let done = (slice_end - copy_from) as f32 / (cut.to - copy_from) as f32;
        ensure!(progress(done.min(1.0)), "coupe annulée");
    }
    let length = rescale(
        cut.to - cut.from,
        TICKS_PER_SECOND,
        i64::from(MOVIE_TIMESCALE),
    );
    writer.finish(length as u32)
}

fn frames(ticks: i64) -> i64 {
    rescale(ticks, TICKS_PER_SECOND, i64::from(SAMPLE_RATE))
}

fn duration(track: &Track, index: usize) -> u32 {
    let end = track.samples.get(index + 1).map_or(track.end, |s| s.time);
    (end - track.samples[index].time).max(0) as u32
}

/// De l'image clé qui précède le début à la dernière image avant la fin.
fn video_range(track: &Track, cut: &Cut) -> Result<(usize, usize)> {
    let shown = |s: &Sample| track.to_ticks(s.time + i64::from(s.shift));
    let samples = &track.samples;
    let first = samples
        .iter()
        .rposition(|s| s.key && shown(s) <= cut.from + 2)
        .unwrap_or(0);
    let last = samples
        .iter()
        .rposition(|s| shown(s) < cut.to - 2)
        .context("coupe vide")?;
    ensure!(first <= last && cut.from < cut.to, "coupe vide");
    Ok((first, last))
}

/// Un paquet AAC a besoin du précédent pour sonner juste : on en prend un de plus.
fn audio_range(track: &Track, from: i64, to: i64) -> Option<(usize, usize)> {
    let (from, to) = (track.scale_ticks(from), track.scale_ticks(to));
    let first = track.samples.partition_point(|s| s.time <= from);
    let end = track.samples.partition_point(|s| s.time < to);
    let first = first.saturating_sub(2);
    (first < end).then(|| (first, end - 1))
}

struct Packets {
    config: Vec<u8>,
    delay: i64,
    data: Vec<Vec<u8>>,
}

fn mix(source: &Path, movie: &Movie, cut: &Cut, from: i64) -> Result<Packets> {
    let mut mixdown = Mixdown::open(source, movie)?;
    mixdown.seek(from)?;
    let mut encoder = aac::Encoder::new()?;
    let mut data = Vec::new();
    let mut left = usize::try_from(frames(cut.to - from)).unwrap_or(0) * CHANNELS;
    let mut block = vec![0i16; SAMPLE_RATE as usize / 10 * CHANNELS];
    while left > 0 {
        let count = left.min(block.len());
        mixdown.read(&cut.gains, 1.0, &mut block[..count])?;
        encoder.push(&block[..count], &mut |p| data.push(p.to_vec()))?;
        left -= count;
    }
    encoder.finish(&mut |p| data.push(p.to_vec()))?;
    Ok(Packets {
        config: encoder.config.clone(),
        delay: encoder.delay,
        data,
    })
}
