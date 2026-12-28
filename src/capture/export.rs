//! Assemble un clip MP4 à partir du tampon : la vidéo est recopiée telle quelle, le son encodé
//! en AAC sur plusieurs pistes (le mixage complet, puis chaque canal).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::Session;
use super::nal::{parameter_sets, to_length_prefixed};
use super::store::{Packet, Segment, Snapshot, Track};
use crate::audio::dsp::{Frame, Limiter};
use crate::config::{CaptureConfig, ChannelId};
use crate::library::LocalTime;
use crate::media::mp4::{self, Kind, MOVIE_TIMESCALE, NewTrack, Writer};
use crate::media::{AAC_FRAME, CHANNELS, FRAME_BYTES, MIX_NAME, OTHERS_NAME, SAMPLE_RATE, aac};
use crate::system::{self, MediaSession, TICKS_PER_SECOND};

/// Trames audio par bloc écrit : 100 ms.
const AUDIO_CHUNK: usize = SAMPLE_RATE as usize / 10;
/// Écart toléré entre l'horloge audio et l'horloge QPC avant de recaler le son : 30 ms.
const DRIFT_TOLERANCE: i64 = SAMPLE_RATE as i64 * 3 / 100;

/// Durée d'une tranche du fichier : images puis sons, pour une lecture sans à-coups.
const SLICE: i64 = TICKS_PER_SECOND / 2;
/// Blocs audio encodés d'avance pendant que les images s'écrivent.
const PACKETS_AHEAD: usize = 256;

/// Rend `None` si le tampon est encore vide.
pub(super) fn save_clip(
    session: &Session,
    config: &CaptureConfig,
    pressed: i64,
) -> Result<Option<(PathBuf, Duration)>> {
    system::step_aside();
    // Laisse à l'encodeur le temps de rendre les images de l'instant même de l'appui.
    std::thread::sleep(Duration::from_millis(150));
    let Some(snapshot) = session.store.snapshot()? else {
        return Ok(None);
    };
    let subject = session.subject.lock().clone();
    let folder = file_name(subject.as_deref().unwrap_or("Bureau"));
    let dir = config.clips_dir.join(&folder);
    std::fs::create_dir_all(&dir).with_context(|| format!("création de {}", dir.display()))?;
    let path = system::free_path(&dir, &format!("{folder} {}", timestamp()), "mp4");

    let start = pressed - i64::from(config.duration_secs) * TICKS_PER_SECOND;
    // Un nom provisoire : un clip inachevé n'apparaît jamais dans la bibliothèque.
    let partial = path.with_extension("partial");
    let names = session.roster.lock().names.clone();
    match write_mp4(&snapshot, &names, start, pressed, &partial) {
        Ok(Some(duration)) => {
            std::fs::rename(&partial, &path).context("mise en place du clip")?;
            Ok(Some((path, duration)))
        }
        other => {
            let _ = std::fs::remove_file(&partial);
            other.map(|_| None)
        }
    }
}

fn write_mp4(
    snapshot: &Snapshot,
    names: &[(ChannelId, String)],
    start: i64,
    end: i64,
    path: &Path,
) -> Result<Option<Duration>> {
    let mut video: Vec<Entry> = entries(&snapshot.segments, Track::Video)
        .filter(|e| e.packet.time <= end)
        .collect();
    // Une vidéo ne peut commencer que sur une image clé : la dernière avant le début voulu.
    let first = video
        .iter()
        .rposition(|e| e.packet.key && e.packet.time <= start)
        .or_else(|| video.iter().position(|e| e.packet.key));
    let Some(first) = first else { return Ok(None) };
    video.drain(..first);
    let origin = video[0].packet.time;
    let last = &video[video.len() - 1].packet;
    let length = last.time + last.duration - origin;
    let sounds = sounds(snapshot, names, origin, length);

    std::thread::scope(|scope| {
        let streams: Vec<Receiver<Result<Packets>>> = sounds
            .into_iter()
            .map(|sound| {
                let (sender, receiver) = mpsc::sync_channel(PACKETS_AHEAD);
                scope.spawn(move || {
                    system::step_aside();
                    if let Err(e) = sound.encode(length, &sender) {
                        // Si l'export a déjà échoué ailleurs, plus personne n'écoute.
                        let _ = sender.send(Err(e));
                    }
                });
                receiver
            })
            .collect();
        interleave(snapshot, &video, origin, length, &streams, path)
    })?;
    let ticks = u64::try_from(length).unwrap_or(0);
    Ok(Some(Duration::from_nanos(ticks * 100)))
}

/// Écrit le fichier par tranches : un peu d'image, puis le son qui l'accompagne.
fn interleave(
    snapshot: &Snapshot,
    video: &[Entry],
    origin: i64,
    length: i64,
    streams: &[Receiver<Result<Packets>>],
    path: &Path,
) -> Result<()> {
    let mut reader = Reader::default();
    let mut data = Vec::new();
    let mut picture = Vec::new();
    reader.read(&video[0], &mut data)?;
    let (sps, pps) = parameter_sets(&data)?;
    let format = &snapshot.format;
    let mut writer = Writer::create(path)?.discreetly();
    let picture_track = writer.add_track(NewTrack {
        kind: Kind::Video {
            width: format.width,
            height: format.height,
        },
        name: "Vidéo".to_owned(),
        timescale: MOVIE_TIMESCALE,
        start: 0,
        entry: mp4::avc_entry(format.width, format.height, sps, pps)?,
        enabled: true,
    });
    let mut sounds = Vec::with_capacity(streams.len());
    for (index, stream) in streams.iter().enumerate() {
        let Packets::Start {
            name,
            config,
            delay,
        } = next(stream)?
        else {
            bail!("piste audio sans en-tête");
        };
        let track = writer.add_track(NewTrack {
            kind: Kind::Audio,
            name,
            timescale: SAMPLE_RATE,
            start: delay,
            entry: mp4::aac_entry(&config, SAMPLE_RATE, aac::BITRATE),
            // Les autres lecteurs ne jouent que la première piste : le mixage complet.
            enabled: index == 0,
        });
        sounds.push((track, stream, 0i64));
    }

    let movie = |ticks: i64| mp4::rescale(ticks, TICKS_PER_SECOND, i64::from(MOVIE_TIMESCALE));
    let mut slice_end = SLICE;
    let mut index = 0;
    loop {
        while let Some(entry) = video.get(index)
            && entry.packet.time - origin < slice_end
        {
            reader.read(entry, &mut data)?;
            to_length_prefixed(&data, &mut picture);
            let time = entry.packet.time - origin;
            let end = video
                .get(index + 1)
                .map_or(length, |n| n.packet.time - origin);
            let duration = (movie(end) - movie(time)).max(0) as u32;
            writer.write(picture_track, &picture, duration, 0, entry.packet.key)?;
            index += 1;
        }
        let finished = index == video.len();
        for (track, stream, written) in &mut sounds {
            let wanted = if finished {
                i64::MAX
            } else {
                slice_end * i64::from(SAMPLE_RATE) / TICKS_PER_SECOND
            };
            while *written < wanted {
                match next(stream) {
                    Ok(Packets::Data(packets)) => {
                        for packet in &packets {
                            writer.write(*track, packet, AAC_FRAME as u32, 0, true)?;
                            *written += AAC_FRAME as i64;
                        }
                    }
                    Ok(Packets::End) => *written = i64::MAX,
                    Ok(Packets::Start { .. }) => bail!("piste audio incohérente"),
                    Err(e) => return Err(e),
                }
            }
        }
        if finished {
            return writer.finish(movie(length) as u32);
        }
        slice_end += SLICE;
    }
}

fn next(stream: &Receiver<Result<Packets>>) -> Result<Packets> {
    stream.recv().context("piste audio interrompue")?
}

/// Ce qu'un thread d'encodage du son envoie, dans l'ordre.
enum Packets {
    Start {
        name: String,
        config: Vec<u8>,
        delay: i64,
    },
    Data(Vec<Vec<u8>>),
    End,
}

/// Une piste audio du clip : une ou plusieurs prises à additionner.
struct Sound {
    name: String,
    takes: Vec<PcmTrack>,
}

impl Sound {
    fn encode(self, length: i64, sender: &SyncSender<Result<Packets>>) -> Result<()> {
        let _codecs = MediaSession::start()?;
        let mut encoder = aac::Encoder::new()?;
        let start = Packets::Start {
            name: self.name,
            config: encoder.config.clone(),
            delay: encoder.delay,
        };
        // Un envoi échoue si l'écriture du fichier s'est arrêtée : inutile de continuer.
        if sender.send(Ok(start)).is_err() {
            return Ok(());
        }
        let mut reader = Reader::default();
        let mut mix = Mix::new(self.takes);
        let mut chunk = vec![0i16; AUDIO_CHUNK * CHANNELS];
        let total = length * i64::from(SAMPLE_RATE) / TICKS_PER_SECOND;
        let mut done = 0;
        while done < total {
            mix.fill(&mut chunk, &mut |entry, out| reader.read(entry, out))?;
            let mut packets = Vec::new();
            encoder.push(&chunk, &mut |p| packets.push(p.to_vec()))?;
            if sender.send(Ok(Packets::Data(packets))).is_err() {
                return Ok(());
            }
            done += AUDIO_CHUNK as i64;
        }
        let mut packets = Vec::new();
        encoder.finish(&mut |p| packets.push(p.to_vec()))?;
        let _ = sender.send(Ok(Packets::Data(packets)));
        let _ = sender.send(Ok(Packets::End));
        Ok(())
    }
}

/// Additionne des prises. Leur somme dépasse vite le maximum, un jeu et une voix forte suffisent :
/// coupée net, elle craquerait.
struct Mix {
    takes: Vec<PcmTrack>,
    /// Inutile à une prise seule, recopiée telle quelle.
    limiter: Option<Limiter>,
    /// Trames à jeter pour rattraper le retard du limiteur.
    ahead: usize,
    sum: Vec<Frame>,
}

impl Mix {
    fn new(takes: Vec<PcmTrack>) -> Self {
        let limiter = (takes.len() > 1).then(|| Limiter::new(f64::from(SAMPLE_RATE)));
        Self {
            ahead: if limiter.is_some() {
                Limiter::LATENCY
            } else {
                0
            },
            takes,
            limiter,
            sum: Vec::new(),
        }
    }

    fn fill(
        &mut self,
        out: &mut [i16],
        read: &mut dyn FnMut(&Entry, &mut Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        let Some(limiter) = &mut self.limiter else {
            return match self.takes.first_mut() {
                Some(only) => only.fill(out, read),
                None => {
                    out.fill(0);
                    Ok(())
                }
            };
        };
        let skipped = std::mem::take(&mut self.ahead);
        self.sum.clear();
        self.sum.resize(out.len() / CHANNELS + skipped, [0.0; 2]);
        let mut heard = vec![0i16; self.sum.len() * CHANNELS];
        for take in &mut self.takes {
            take.fill(&mut heard, read)?;
            for (sum, sample) in self.sum.as_flattened_mut().iter_mut().zip(&heard) {
                *sum += f32::from(*sample) / 32768.0;
            }
        }
        limiter.run(&mut self.sum);
        for (sample, sum) in out.iter_mut().zip(self.sum[skipped..].as_flattened()) {
            *sample = (sum * 32767.0).round() as i16;
        }
        Ok(())
    }
}

/// Le mixage complet d'abord, puis une piste par canal qui a fait du bruit pendant le clip.
fn sounds(
    snapshot: &Snapshot,
    names: &[(ChannelId, String)],
    origin: i64,
    length: i64,
) -> Vec<Sound> {
    let mut takes: BTreeMap<Track, Vec<Entry>> = BTreeMap::new();
    for segment in &snapshot.segments {
        for &packet in &segment.packets {
            let inside = packet.time + packet.duration > origin && packet.time < origin + length;
            if packet.track != Track::Video && inside {
                takes.entry(packet.track).or_default().push(Entry {
                    segment: Arc::clone(segment),
                    packet,
                });
            }
        }
    }
    let track = |entries: &Vec<Entry>| PcmTrack::new(entries.clone(), origin);
    // Sans prise de tout le son du PC, comme sous Linux, le mixage additionne les applications.
    let is_split = !takes.contains_key(&Track::System);
    let in_mix = |track: &Track| match track {
        Track::System | Track::Mic | Track::Processed { .. } => true,
        Track::App { .. } => is_split,
        Track::Video => false,
    };
    let whole: Vec<PcmTrack> = takes
        .iter()
        .filter(|(track, _)| in_mix(track))
        .map(|(_, entries)| track(entries))
        .collect();
    if whole.is_empty() {
        return Vec::new();
    }
    let mut sounds = vec![Sound {
        name: MIX_NAME.to_owned(),
        takes: whole,
    }];
    // Master sert de repli aux applications sans canal : elles passent en dernier.
    let label = |id: ChannelId| match id {
        ChannelId::MASTER => OTHERS_NAME.to_owned(),
        _ => names
            .iter()
            .find(|(known, _)| *known == id)
            .map_or_else(|| "Canal supprimé".to_owned(), |(_, name)| name.clone()),
    };
    let mut channels: BTreeMap<(bool, ChannelId), Vec<PcmTrack>> = BTreeMap::new();
    for (key, entries) in &takes {
        let channel = match key {
            Track::App { channel, .. } | Track::Processed { channel, .. } => *channel,
            Track::Mic => ChannelId::MIC,
            Track::System | Track::Video => continue,
        };
        channels
            .entry((channel == ChannelId::MASTER, channel))
            .or_default()
            .push(track(entries));
    }
    sounds.extend(channels.into_iter().map(|((_, channel), takes)| Sound {
        name: label(channel),
        takes,
    }));
    sounds
}

#[derive(Clone)]
struct Entry {
    segment: Arc<Segment>,
    packet: Packet,
}

fn entries(segments: &[Arc<Segment>], track: Track) -> impl Iterator<Item = Entry> {
    segments.iter().flat_map(move |segment| {
        segment
            .packets
            .iter()
            .filter(move |p| p.track == track)
            .map(|&packet| Entry {
                segment: Arc::clone(segment),
                packet,
            })
    })
}

/// Garde ouvert le dernier segment lu : les paquets se suivent presque toujours.
#[derive(Default)]
struct Reader {
    current: Option<(PathBuf, File)>,
}

impl Reader {
    fn read(&mut self, entry: &Entry, out: &mut Vec<u8>) -> Result<()> {
        let path = &entry.segment.path;
        if self.current.as_ref().is_none_or(|(open, _)| open != path) {
            let file = File::open(path)
                .with_context(|| format!("lecture du tampon {}", path.display()))?;
            self.current = Some((path.clone(), file));
        }
        if let Some((_, file)) = &mut self.current {
            out.resize(entry.packet.len as usize, 0);
            file.seek(SeekFrom::Start(entry.packet.offset))?;
            file.read_exact(out).context("lecture du tampon")?;
        }
        Ok(())
    }
}

/// Reconstitue une piste continue à partir de paquets horodatés, silences compris.
struct PcmTrack {
    entries: std::vec::IntoIter<Entry>,
    origin: i64,
    /// Trames déjà produites depuis l'origine.
    position: i64,
    pending: Vec<i16>,
    pending_at: usize,
    /// Silence à produire avant `pending`.
    gap: i64,
    synced: bool,
    bytes: Vec<u8>,
    joint: Joint,
}

/// Adoucit les coupures : passer d'un coup d'une valeur à une autre s'entend comme un claquement.
#[derive(Default)]
struct Joint {
    /// Dernière trame produite.
    last: [i16; CHANNELS],
    /// Saut à résorber, et trames déjà passées depuis.
    jump: [i32; CHANNELS],
    done: i32,
}

impl Joint {
    /// 3 ms : trop bref pour s'entendre.
    const LENGTH: i32 = SAMPLE_RATE as i32 * 3 / 1000;

    /// Le son reprend à `next`, sans suivre ce qui précède.
    fn cut(&mut self, next: [i16; CHANNELS]) {
        self.jump = std::array::from_fn(|c| i32::from(self.last[c]) - i32::from(next[c]));
        self.done = 0;
    }

    fn smooth(&mut self, out: &mut [i16]) {
        let (frames, _) = out.as_chunks_mut::<CHANNELS>();
        if self.jump != [0; CHANNELS] {
            for frame in frames.iter_mut() {
                let left = Self::LENGTH - self.done;
                if left <= 0 {
                    self.jump = [0; CHANNELS];
                    break;
                }
                for (sample, jump) in frame.iter_mut().zip(self.jump) {
                    let bent = i32::from(*sample) + jump * left / Self::LENGTH;
                    *sample = bent.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                }
                self.done += 1;
            }
        }
        if let Some(last) = frames.last() {
            self.last = *last;
        }
    }
}

impl PcmTrack {
    fn new(entries: Vec<Entry>, origin: i64) -> Self {
        Self {
            entries: entries.into_iter(),
            origin,
            position: 0,
            pending: Vec::new(),
            pending_at: 0,
            gap: 0,
            synced: false,
            bytes: Vec::new(),
            joint: Joint::default(),
        }
    }

    fn fill(
        &mut self,
        out: &mut [i16],
        read: &mut dyn FnMut(&Entry, &mut Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        let channels = CHANNELS;
        let mut written = 0;
        while written < out.len() {
            let room = out.len() - written;
            if self.gap > 0 {
                let frames = (self.gap as usize).min(room / channels);
                let silence = &mut out[written..written + frames * channels];
                silence.fill(0);
                self.joint.smooth(silence);
                self.gap -= frames as i64;
                self.position += frames as i64;
                written += frames * channels;
                if self.gap == 0 {
                    self.joint.cut(self.upcoming());
                }
            } else if self.pending_at < self.pending.len() {
                let count = (self.pending.len() - self.pending_at).min(room);
                out[written..written + count]
                    .copy_from_slice(&self.pending[self.pending_at..self.pending_at + count]);
                self.joint.smooth(&mut out[written..written + count]);
                self.pending_at += count;
                self.position += (count / channels) as i64;
                written += count;
            } else if !self.load_next(read)? {
                if self.synced {
                    self.synced = false;
                    self.joint.cut([0; CHANNELS]);
                }
                out[written..].fill(0);
                self.joint.smooth(&mut out[written..]);
                self.position += (room / channels) as i64;
                written = out.len();
            }
        }
        Ok(())
    }

    /// Charge le prochain paquet utile ; `false` à la fin de la piste.
    fn load_next(
        &mut self,
        read: &mut dyn FnMut(&Entry, &mut Vec<u8>) -> Result<()>,
    ) -> Result<bool> {
        for entry in self.entries.by_ref() {
            let expected =
                (entry.packet.time - self.origin) * i64::from(SAMPLE_RATE) / TICKS_PER_SECOND;
            let frames = i64::from(entry.packet.len) / FRAME_BYTES as i64;
            let drift = expected - self.position;
            let tolerance = if self.synced { DRIFT_TOLERANCE } else { 0 };
            let late = if drift < -tolerance { -drift } else { 0 };
            if late >= frames {
                continue;
            }
            self.gap = if drift > tolerance { drift } else { 0 };
            let follows = self.synced && self.gap == 0 && late == 0;
            self.synced = true;
            read(&entry, &mut self.bytes)?;
            self.pending.clear();
            self.pending.extend(
                self.bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes([b[0], b[1]])),
            );
            self.pending_at = late as usize * CHANNELS;
            if self.gap > 0 {
                self.joint.cut([0; CHANNELS]);
            } else if !follows {
                self.joint.cut(self.upcoming());
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// Première trame de ce qui reste à jouer.
    fn upcoming(&self) -> [i16; CHANNELS] {
        let left = self.pending.get(self.pending_at..).unwrap_or_default();
        left.first_chunk().copied().unwrap_or_default()
    }
}

fn timestamp() -> String {
    let t = LocalTime::now();
    format!(
        "{:04}-{:02}-{:02} {:02}h{:02}m{:02}",
        t.year, t.month, t.day, t.hour, t.minute, t.second
    )
}

/// Retire d'un nom de jeu ce que Windows interdit dans un nom de fichier.
pub(crate) fn file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            ':' | '/' | '\\' | '|' => ' ',
            '<' | '>' | '"' | '?' | '*' => '_',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let mut cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    cleaned = cleaned.chars().take(80).collect();
    let cleaned = cleaned.trim_end_matches(['.', ' ']);
    let reserved = ["con", "prn", "aux", "nul"].contains(&cleaned.to_lowercase().as_str());
    if cleaned.is_empty() || reserved {
        format!("Clip {cleaned}").trim_end().to_owned()
    } else {
        cleaned.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::capture::store::{Store, VideoFormat};

    /// Construit des paquets de 480 trames dont chaque échantillon vaut le numéro du paquet.
    fn track(starts_ms: &[i64]) -> (PcmTrack, HashMap<i64, i16>) {
        let segment = Arc::new(Segment::detached());
        let mut values = HashMap::new();
        let entries = starts_ms
            .iter()
            .zip(1i16..)
            .map(|(&ms, value)| {
                let time = ms * TICKS_PER_SECOND / 1000;
                values.insert(time, value);
                Entry {
                    segment: Arc::clone(&segment),
                    packet: Packet {
                        track: Track::Mic,
                        time,
                        duration: TICKS_PER_SECOND / 100,
                        key: false,
                        offset: 0,
                        len: 480 * FRAME_BYTES as u32,
                    },
                }
            })
            .collect();
        (PcmTrack::new(entries, 0), values)
    }

    /// Un son continu fort, coupé net au milieu, ne doit claquer ni à la coupure ni à la reprise.
    #[test]
    fn a_cut_does_not_pop() {
        let (mut track, _) = track(&[0, 10, 100, 110]);
        let mut out = vec![0i16; 15 * 960];
        track
            .fill(&mut out, &mut |_, bytes| {
                bytes.clear();
                bytes.extend(std::iter::repeat_n(12_000i16.to_le_bytes(), 960).flatten());
                Ok(())
            })
            .expect("lecture simulée");
        let left: Vec<i32> = out.iter().step_by(2).map(|s| i32::from(*s)).collect();
        let steepest = left.windows(2).map(|w| (w[1] - w[0]).abs()).max();
        assert!(steepest.expect("son") <= 100, "{steepest:?}");
        // Seules les trois millisecondes de chaque raccord changent.
        assert_eq!(left[480], 12_000);
        assert_eq!(left[960 + 200], 0);
        assert_eq!(left[4800 + 200], 12_000);
    }

    /// Valeur au milieu de chaque tranche de 10 ms produite.
    fn render(starts_ms: &[i64], slices: usize) -> Vec<i16> {
        let (mut track, values) = track(starts_ms);
        let mut out = vec![0i16; slices * 960];
        track
            .fill(&mut out, &mut |entry, bytes| {
                bytes.clear();
                for _ in 0..960 {
                    bytes.extend_from_slice(&values[&entry.packet.time].to_le_bytes());
                }
                Ok(())
            })
            .expect("lecture simulée");
        out.chunks(960).map(|c| c[480]).collect()
    }

    #[test]
    fn contiguous_packets_play_back_to_back() {
        assert_eq!(render(&[0, 10, 20], 4), [1, 2, 3, 0]);
    }

    #[test]
    fn gaps_become_silence() {
        assert_eq!(render(&[20, 100], 12), [0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2, 0]);
    }

    #[test]
    fn sound_before_the_clip_is_dropped() {
        assert_eq!(render(&[-30, -10, 0, 10], 2), [3, 4]);
    }

    #[test]
    fn small_jitter_does_not_cut_the_sound() {
        assert_eq!(render(&[0, 12, 18, 31], 4), [1, 2, 3, 4]);
    }

    /// Deux sons forts ensemble doivent baisser, pas saturer, et rester à leur place.
    #[test]
    fn a_loud_mix_does_not_crackle() {
        let wave = |at: i64| (at as f64 * std::f64::consts::TAU * 220.0 / 48_000.0).sin();
        let starts: Vec<i64> = (0..50).map(|i| i * 10).collect();
        let takes = vec![track(&starts).0, track(&starts).0];
        let mut mix = Mix::new(takes);
        let mut out = vec![0i16; 48_000 / 2 * CHANNELS];
        let (first, second) = out.split_at_mut(9600);
        for part in [first, second] {
            mix.fill(part, &mut |entry, bytes| {
                bytes.clear();
                let start = entry.packet.time * 48_000 / TICKS_PER_SECOND;
                for at in start..start + 480 {
                    let sample = ((wave(at) * 26_000.0) as i16).to_le_bytes();
                    bytes.extend([sample, sample].as_flattened());
                }
                Ok(())
            })
            .expect("lecture simulée");
        }
        let left: Vec<f64> = out.iter().step_by(2).map(|s| f64::from(*s)).collect();
        let peak = left.iter().fold(0.0f64, |a, b| a.max(b.abs()));
        assert!((30_000.0..32_000.0).contains(&peak), "{peak}");
        for (at, sample) in left.iter().enumerate().skip(4800).take(14_400) {
            let error = (sample - wave(at as i64) * peak).abs();
            assert!(error < 200.0, "trame {at} : {error}");
        }
    }

    /// L'enregistrement du PC n'entend pas ce que Memento rejoue : le mixage doit l'ajouter.
    #[test]
    fn a_channel_with_effects_is_in_the_mix_and_on_its_own_track() {
        let mut segment = Segment::detached();
        let (channel, pid) = (ChannelId::MEDIA, 7);
        for track in [Track::System, Track::Processed { channel, pid }] {
            segment.packets.push(Packet {
                track,
                time: 0,
                duration: TICKS_PER_SECOND / 100,
                key: false,
                offset: 0,
                len: 1920,
            });
        }
        let snapshot = Snapshot {
            segments: vec![Arc::new(segment)],
            format: VideoFormat {
                width: 2,
                height: 2,
                fps: 60,
                bitrate: 1,
            },
        };
        let names = [(channel, "Media".to_owned())];
        let found: Vec<_> = sounds(&snapshot, &names, 0, TICKS_PER_SECOND)
            .into_iter()
            .map(|s| (s.name, s.takes.len()))
            .collect();
        let expected = [(MIX_NAME.to_owned(), 2), ("Media".to_owned(), 1)];
        assert_eq!(found, expected);
    }

    #[test]
    fn game_names_become_valid_file_names() {
        assert_eq!(file_name("Hunt: Showdown 1896"), "Hunt Showdown 1896");
        assert_eq!(file_name("Qui? <test>."), "Qui_ _test_");
        assert_eq!(file_name("  "), "Clip");
        assert_eq!(file_name("CON"), "Clip CON");
    }

    /// En-tête H.264 réel (2560×1440, profil High) suivi d'une fausse image clé.
    fn fake_key_frame(size: usize) -> Vec<u8> {
        let mut frame = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x33, 0xac, 0x2b, 0x40, 0x14, 0x00, 0x5a, 0xd8, 0x0b,
            0x50, 0x10, 0x10, 0x14, 0x00, 0x00, 0x0f, 0xa0, 0x00, 0x07, 0x53, 0x00, 0x3c, 0x70,
            0xaa, 0x80, 0, 0, 0, 1, 0x68, 0xee, 0x3c, 0xb0, 0, 0, 0, 1, 0x65, 0xb8,
        ];
        frame.resize(size, 0x5A);
        frame
    }

    /// Exporte un segment où chaque image relit les mêmes octets, avec un bip sur le micro.
    fn export_fake(name: &str, frames: i64, frame_size: usize, click_at: i64) -> PathBuf {
        let dir =
            std::env::var_os("MEMENTO_DATA_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        std::fs::create_dir_all(&dir).expect("dossier de test");
        let source = dir.join(format!("{name}.seg"));
        let mut bytes = fake_key_frame(frame_size);
        let click_offset = bytes.len() as u64;
        bytes.extend(std::iter::repeat_n(20_000i16.to_le_bytes(), 960).flatten());
        std::fs::write(&source, bytes).expect("segment de test");

        let step = TICKS_PER_SECOND / 60;
        let mut segment = Segment::detached();
        segment.path = source;
        segment.packets = (0..frames)
            .map(|i| Packet {
                track: Track::Video,
                time: i * step,
                duration: step,
                key: true,
                offset: 0,
                len: frame_size as u32,
            })
            .collect();
        segment.packets.push(Packet {
            track: Track::Mic,
            time: click_at,
            duration: TICKS_PER_SECOND / 100,
            key: false,
            offset: click_offset,
            len: 1920,
        });
        let snapshot = Snapshot {
            segments: vec![Arc::new(segment)],
            format: VideoFormat {
                width: 2560,
                height: 1440,
                fps: 60,
                bitrate: 60_000_000,
            },
        };
        let path = dir.join(format!("{name}.mp4"));
        write_mp4(&snapshot, &[], 0, frames * step, &path)
            .expect("export")
            .expect("images");
        path
    }

    #[test]
    #[ignore = "écrit 5 Go sur le disque"]
    fn clips_larger_than_four_gigabytes_are_complete() {
        let path = export_fake("gros", 1000, 5 << 20, 0);
        let size = std::fs::metadata(&path).expect("clip").len();
        assert!(size > 1000 * (5 << 20), "{size}");
    }

    /// Écrit un gros clip pendant que l'image et le son continuent d'arriver.
    #[test]
    #[ignore = "écrit 4 Go sur le disque et dure une demi-minute"]
    fn an_export_does_not_hold_up_the_recording() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Instant;
        const PICTURE: usize = 270_000;
        let dir = std::env::var_os("MEMENTO_DATA_DIR")
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join(format!("memento-export-{}", std::process::id()));
        let store = Store::create(&dir, Duration::from_secs(300)).expect("tampon");
        store.set_format(VideoFormat {
            width: 2560,
            height: 1440,
            fps: 60,
            bitrate: 130_000_000,
        });
        let picture = fake_key_frame(PICTURE);
        let step = TICKS_PER_SECOND / 60;
        let push = |index: i64| {
            let pushed = store.push(Track::Video, index * step, step, index % 120 == 0, &picture);
            pushed.expect("image");
        };
        let ready = 18_000;
        (0..ready).for_each(push);
        let snapshot = store.snapshot().expect("tampon").expect("images");
        // Le système finit d'écrire ce remplissage, bien plus rapide qu'une vraie partie.
        std::thread::sleep(Duration::from_secs(12));

        let over = AtomicBool::new(false);
        let (images, sounds, took) = std::thread::scope(|scope| {
            // Plus longue attente imposée à qui dépose un paquet à heure fixe.
            let (over, store) = (&over, &store);
            let worst = move |every: Duration, deposit: &dyn Fn(i64)| {
                let start = Instant::now();
                let mut worst = Duration::ZERO;
                for turn in 0u32.. {
                    if over.load(Ordering::Relaxed) {
                        break;
                    }
                    crate::capture::sleep_until(start + every * turn);
                    let asked = Instant::now();
                    deposit(i64::from(turn));
                    worst = worst.max(asked.elapsed());
                }
                worst
            };
            let images =
                scope.spawn(move || worst(Duration::from_secs(1) / 60, &|turn| push(ready + turn)));
            let sounds = scope.spawn(move || {
                worst(Duration::from_millis(10), &|turn| {
                    let time = ready * step + turn * TICKS_PER_SECOND / 100;
                    let pushed =
                        store.push(Track::Mic, time, TICKS_PER_SECOND / 100, false, &[1; 1920]);
                    pushed.expect("son");
                })
            });
            println!("\nexport commence");
            let begun = Instant::now();
            write_mp4(&snapshot, &[], 0, ready * step, &dir.join("clip.mp4"))
                .expect("export")
                .expect("images");
            let took = begun.elapsed();
            println!("export finit");
            over.store(true, Ordering::Relaxed);
            (
                images.join().expect("image"),
                sounds.join().expect("son"),
                took,
            )
        });
        println!("clip écrit en {took:?} ; attente au pire : image {images:?}, son {sounds:?}");
        drop((snapshot, store));
        std::fs::remove_dir_all(&dir).expect("ménage");
        assert!(
            images < Duration::from_millis(20),
            "image en attente : {images:?}"
        );
        assert!(
            sounds < Duration::from_millis(20),
            "son en attente : {sounds:?}"
        );
    }

    #[test]
    #[ignore = "à analyser avec ffmpeg : le bip doit tomber à 1,000 s"]
    fn sound_lands_at_its_timestamp() {
        println!(
            "{}",
            export_fake("decalage", 180, 2000, TICKS_PER_SECOND).display()
        );
    }
}
