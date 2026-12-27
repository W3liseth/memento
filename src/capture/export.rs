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
    let mut writer = Writer::create(path)?;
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
    fn encode(mut self, length: i64, sender: &SyncSender<Result<Packets>>) -> Result<()> {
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
        let mut mix = vec![0i32; AUDIO_CHUNK * CHANNELS];
        let mut chunk = vec![0i16; mix.len()];
        let total = length * i64::from(SAMPLE_RATE) / TICKS_PER_SECOND;
        let mut done = 0;
        while done < total {
            mix.fill(0);
            for take in &mut self.takes {
                take.fill(&mut chunk, &mut |entry, out| reader.read(entry, out))?;
                for (sum, &sample) in mix.iter_mut().zip(&chunk) {
                    *sum += i32::from(sample);
                }
            }
            for (sample, &sum) in chunk.iter_mut().zip(&mix) {
                *sample = sum.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            }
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
                out[written..written + frames * channels].fill(0);
                self.gap -= frames as i64;
                self.position += frames as i64;
                written += frames * channels;
            } else if self.pending_at < self.pending.len() {
                let count = (self.pending.len() - self.pending_at).min(room);
                out[written..written + count]
                    .copy_from_slice(&self.pending[self.pending_at..self.pending_at + count]);
                self.pending_at += count;
                self.position += (count / channels) as i64;
                written += count;
            } else if !self.load_next(read)? {
                out[written..].fill(0);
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
            return Ok(true);
        }
        Ok(false)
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
    use crate::capture::store::VideoFormat;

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

    /// Valeur de chaque tranche de 10 ms produite.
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
        out.chunks(960).map(|c| c[0]).collect()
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

    #[test]
    #[ignore = "à analyser avec ffmpeg : le bip doit tomber à 1,000 s"]
    fn sound_lands_at_its_timestamp() {
        println!(
            "{}",
            export_fake("decalage", 180, 2000, TICKS_PER_SECOND).display()
        );
    }
}
