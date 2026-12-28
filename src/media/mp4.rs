//! Lecture et écriture de MP4 : juste ce qu'il faut pour copier des images sans les réencoder.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};

use crate::system::TICKS_PER_SECOND;

/// Échelle de temps des durées globales et de la vidéo.
pub(crate) const MOVIE_TIMESCALE: u32 = 90_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Video { width: u32, height: u32 },
    Audio,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sample {
    pub offset: u64,
    pub size: u32,
    /// Instant de décodage, dans l'échelle de la piste.
    pub time: i64,
    /// Écart entre décodage et affichage.
    pub shift: i32,
    pub key: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Track {
    pub kind: Kind,
    pub name: String,
    pub timescale: u32,
    /// Fin du dernier échantillon, dans l'échelle de la piste.
    pub end: i64,
    /// Instant de la piste qui correspond au début du film.
    pub start: i64,
    /// Description du format (`avc1`, `mp4a`…), recopiée telle quelle à la coupe.
    pub entry: Vec<u8>,
    pub samples: Vec<Sample>,
}

impl Track {
    /// Convertit un instant de la piste en temps du film (100 ns).
    pub fn to_ticks(&self, time: i64) -> i64 {
        rescale(
            time - self.start,
            i64::from(self.timescale),
            TICKS_PER_SECOND,
        )
    }

    pub fn scale_ticks(&self, ticks: i64) -> i64 {
        self.start + rescale(ticks, TICKS_PER_SECOND, i64::from(self.timescale))
    }

    pub fn format(&self) -> [u8; 4] {
        let mut format = [0; 4];
        if let Some(name) = self.entry.get(4..8) {
            format.copy_from_slice(name);
        }
        format
    }

    /// Contenu d'une boîte rangée dans la description (`avcC`, `esds`).
    pub fn config(&self, name: &[u8; 4]) -> Option<&[u8]> {
        let fixed = match self.kind {
            Kind::Video { .. } => 8 + 78,
            Kind::Audio => 8 + 28,
        };
        boxes(self.entry.get(fixed..)?)
            .find(|(kind, _)| kind == name)
            .map(|(_, body)| body)
    }

    /// Configuration AAC (`AudioSpecificConfig`).
    pub fn aac_config(&self) -> Option<&[u8]> {
        let mut rest = self.config(b"esds")?.get(4..)?;
        loop {
            let (&tag, after) = rest.split_first()?;
            let (length, body) = descriptor_length(after)?;
            match tag {
                // ES_Descriptor : identifiant et drapeaux, puis les descripteurs imbriqués.
                3 => rest = body.get(3..)?,
                // DecoderConfigDescriptor : 13 octets fixes avant la configuration.
                4 => rest = body.get(13..)?,
                5 => return body.get(..length),
                _ => rest = body.get(length..)?,
            }
        }
    }
}

fn descriptor_length(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let mut length = 0;
    for (index, &byte) in bytes.iter().take(4).enumerate() {
        length = length << 7 | usize::from(byte & 0x7F);
        if byte & 0x80 == 0 {
            return Some((length, &bytes[index + 1..]));
        }
    }
    None
}

pub(crate) fn rescale(value: i64, from: i64, to: i64) -> i64 {
    let (value, from, to) = (i128::from(value), i128::from(from.max(1)), i128::from(to));
    (value * to + from / 2).div_euclid(from) as i64
}

#[derive(Clone, Debug)]
pub(crate) struct Movie {
    pub tracks: Vec<Track>,
}

impl Movie {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("ouverture de {}", path.display()))?;
        let mut file = BufReader::new(file);
        let length = file.get_ref().metadata()?.len();
        let mut at = 0;
        while at + 8 <= length {
            file.seek(SeekFrom::Start(at))?;
            let mut head = [0; 16];
            file.read_exact(&mut head[..8])?;
            let mut size = u64::from(be32(&head));
            let mut header = 8;
            if size == 1 {
                file.read_exact(&mut head[8..])?;
                size = u64::from(be32(&head[8..])) << 32 | u64::from(be32(&head[12..]));
                header = 16;
            } else if size == 0 {
                size = length - at;
            }
            ensure!(size >= header && at + size <= length, "fichier MP4 tronqué");
            if &head[4..8] == b"moov" {
                // Les tables tiennent en quelques mégaoctets, même pour une longue vidéo.
                ensure!(size < 1 << 30, "index du MP4 démesuré");
                let mut body = vec![0; (size - header) as usize];
                file.read_exact(&mut body)?;
                return Self::parse(&body, length);
            }
            at += size;
        }
        bail!("index du MP4 introuvable");
    }

    fn parse(moov: &[u8], file_length: u64) -> Result<Self> {
        let header = child(moov, b"mvhd").context("en-tête du film absent")?;
        let timescale = be32(at(
            header,
            if header.first() == Some(&1) { 20 } else { 12 },
        )?);
        let mut tracks = Vec::new();
        for (kind, body) in boxes(moov) {
            // Une piste d'un type inconnu (sous-titres, métadonnées) est ignorée.
            if &kind == b"trak"
                && let Some(track) = parse_track(body, timescale)?
            {
                let fits = |s: &Sample| {
                    s.offset
                        .checked_add(u64::from(s.size))
                        .is_some_and(|end| end <= file_length)
                };
                ensure!(track.samples.iter().all(fits), "fichier MP4 tronqué");
                tracks.push(track);
            }
        }
        Ok(Self { tracks })
    }

    pub fn video(&self) -> Option<&Track> {
        self.tracks
            .iter()
            .find(|t| matches!(t.kind, Kind::Video { .. }) && !t.samples.is_empty())
    }

    pub fn audio(&self) -> impl Iterator<Item = &Track> {
        self.tracks
            .iter()
            .filter(|t| t.kind == Kind::Audio && !t.samples.is_empty())
    }
}

/// Boîtes d'un même niveau. S'arrête à la première incohérence.
fn boxes(mut data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        let size = be32(data.get(..4)?) as usize;
        let kind = data.get(4..8)?.try_into().ok()?;
        let size = if size == 0 { data.len() } else { size };
        let body = data.get(8..size)?;
        data = &data[size..];
        Some((kind, body))
    })
}

fn child<'a>(data: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(data).find(|(kind, _)| kind == name).map(|b| b.1)
}

fn at(data: &[u8], offset: usize) -> Result<&[u8]> {
    data.get(offset..offset + 4).context("index du MP4 tronqué")
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn be64(bytes: &[u8]) -> u64 {
    u64::from(be32(bytes)) << 32 | u64::from(be32(&bytes[4..]))
}

/// Entrées de taille fixe d'une table, après `skip` octets d'en-tête.
fn table<const N: usize>(body: &[u8], skip: usize) -> Result<&[[u8; N]]> {
    let count = be32(at(body, skip - 4)?) as usize;
    let rows = body.get(skip..).unwrap_or_default().as_chunks::<N>().0;
    rows.get(..count).context("index du MP4 tronqué")
}

fn parse_track(trak: &[u8], movie_timescale: u32) -> Result<Option<Track>> {
    let missing = "description de piste incomplète";
    let media = child(trak, b"mdia").context(missing)?;
    let header = child(media, b"mdhd").context(missing)?;
    let timescale = be32(at(
        header,
        if header.first() == Some(&1) { 20 } else { 12 },
    )?);
    ensure!(timescale > 0, "échelle de temps nulle");
    let handler = child(media, b"hdlr").context(missing)?;
    let name = handler.get(24..).unwrap_or_default();
    let name = name.split(|&b| b == 0).next().unwrap_or_default();
    let table_box = child(media, b"minf")
        .and_then(|b| child(b, b"stbl"))
        .context(missing)?;
    let descriptions = child(table_box, b"stsd").context(missing)?;
    let entry = descriptions.get(8..).context(missing)?;
    let entry_size = be32(at(entry, 0)?) as usize;
    let entry = entry.get(..entry_size).context(missing)?.to_vec();
    let kind = match handler.get(8..12) {
        Some(b"vide") => {
            let size = be32(at(&entry, 32)?);
            Kind::Video {
                width: size >> 16,
                height: size & 0xFFFF,
            }
        }
        Some(b"soun") => Kind::Audio,
        _ => return Ok(None),
    };
    let (samples, end) = parse_samples(table_box)?;
    let start = child(trak, b"edts")
        .and_then(|b| child(b, b"elst"))
        .map_or(Ok(0), |b| edit_start(b, movie_timescale, timescale))?;
    Ok(Some(Track {
        kind,
        name: String::from_utf8_lossy(name).into_owned(),
        timescale,
        end,
        start,
        entry,
        samples,
    }))
}

/// Ne gère que la forme courante : un éventuel délai, puis un seul extrait.
fn edit_start(list: &[u8], movie_timescale: u32, timescale: u32) -> Result<i64> {
    let mut delay = 0;
    let edits: Vec<(i64, i64)> = if list.first() == Some(&1) {
        table::<20>(list, 8)?
            .iter()
            .map(|e| (be64(e) as i64, be64(&e[8..]) as i64))
            .collect()
    } else {
        table::<12>(list, 8)?
            .iter()
            .map(|e| (i64::from(be32(e)), i64::from(be32(&e[4..]) as i32)))
            .collect()
    };
    for (duration, media_time) in edits {
        if media_time >= 0 {
            return Ok(media_time - delay);
        }
        delay += rescale(duration, i64::from(movie_timescale), i64::from(timescale));
    }
    Ok(0)
}

fn parse_samples(table_box: &[u8]) -> Result<(Vec<Sample>, i64)> {
    let part = |name: &[u8; 4]| child(table_box, name);
    let sizes = part(b"stsz").context("tailles absentes")?;
    let uniform = be32(at(sizes, 4)?);
    let count = be32(at(sizes, 8)?) as usize;
    ensure!(count < 1 << 26, "index du MP4 démesuré");
    let sizes: Vec<u32> = if uniform > 0 {
        vec![uniform; count]
    } else {
        table::<4>(sizes, 12)?.iter().map(|r| be32(r)).collect()
    };

    let chunks: Vec<u64> = match (part(b"stco"), part(b"co64")) {
        (Some(body), _) => table::<4>(body, 8)?
            .iter()
            .map(|r| be32(r).into())
            .collect(),
        (None, Some(body)) => table::<8>(body, 8)?.iter().map(|r| be64(r)).collect(),
        (None, None) => bail!("positions absentes"),
    };
    let mut samples = Vec::with_capacity(count);
    let groups = table::<12>(part(b"stsc").context("groupes absents")?, 8)?;
    for (index, group) in groups.iter().enumerate() {
        let first = (be32(group) as usize).max(1) - 1;
        let last = groups
            .get(index + 1)
            .map_or(chunks.len(), |next| (be32(next) as usize).max(1) - 1);
        let per_chunk = be32(&group[4..]) as usize;
        for &chunk in chunks.get(first..last).unwrap_or_default() {
            let mut offset = chunk;
            for _ in 0..per_chunk {
                let Some(&size) = sizes.get(samples.len()) else {
                    break;
                };
                samples.push(Sample {
                    offset,
                    size,
                    time: 0,
                    shift: 0,
                    key: true,
                });
                offset += u64::from(size);
            }
        }
    }
    ensure!(samples.len() == count, "index du MP4 incohérent");

    let mut time = 0;
    let mut remaining = samples.iter_mut();
    for row in table::<8>(part(b"stts").context("durées absentes")?, 8)? {
        let duration = i64::from(be32(&row[4..]));
        for sample in remaining.by_ref().take(be32(row) as usize) {
            sample.time = time;
            time += duration;
        }
    }
    if let Some(body) = part(b"ctts") {
        let mut remaining = samples.iter_mut();
        for row in table::<8>(body, 8)? {
            let shift = be32(&row[4..]) as i32;
            for sample in remaining.by_ref().take(be32(row) as usize) {
                sample.shift = shift;
            }
        }
    }
    if let Some(body) = part(b"stss") {
        for sample in &mut samples {
            sample.key = false;
        }
        for row in table::<4>(body, 8)? {
            if let Some(sample) = samples.get_mut((be32(row) as usize).wrapping_sub(1)) {
                sample.key = true;
            }
        }
    }
    Ok((samples, time))
}

/// Lit des échantillons dans un fichier ouvert une seule fois.
pub(crate) struct SampleReader(File);

impl SampleReader {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("ouverture de {}", path.display()))?;
        Ok(Self(file))
    }

    pub fn read(&mut self, sample: &Sample, out: &mut Vec<u8>) -> Result<()> {
        out.resize(sample.size as usize, 0);
        self.0.seek(SeekFrom::Start(sample.offset))?;
        self.0.read_exact(out).context("lecture de la vidéo")
    }
}

/// Description d'une piste à écrire.
pub(crate) struct NewTrack {
    pub kind: Kind,
    pub name: String,
    pub timescale: u32,
    pub start: i64,
    pub entry: Vec<u8>,
    /// Une piste non activée reste muette dans les lecteurs ordinaires.
    pub enabled: bool,
}

struct Written {
    track: NewTrack,
    sizes: Vec<u32>,
    durations: Vec<u32>,
    shifts: Vec<i32>,
    keys: Vec<u32>,
    /// Position de chaque groupe et nombre d'échantillons qu'il contient.
    chunks: Vec<(u64, u32)>,
}

/// Laisse le disque aux autres un tiers du temps, quelle que soit sa vitesse.
struct Pace {
    unsaved: usize,
    since: Instant,
}

impl Pace {
    /// Octets écrits entre deux pauses.
    const STEP: usize = 64 << 20;
    const LONGEST: Duration = Duration::from_millis(500);
}

pub(crate) struct Writer {
    file: BufWriter<File>,
    position: u64,
    data_start: u64,
    tracks: Vec<Written>,
    last_track: Option<usize>,
    pace: Option<Pace>,
}

impl Writer {
    pub fn create(path: &Path) -> Result<Self> {
        let file = File::create(path).with_context(|| format!("création de {}", path.display()))?;
        let mut file = BufWriter::with_capacity(4 << 20, file);
        let mut head = boxed(b"ftyp", b"isom\x00\x00\x02\x00isomiso2avc1mp41");
        let data_start = head.len() as u64;
        // Taille sur 64 bits, complétée à la fin : un clip dépasse vite 4 Go.
        head.extend_from_slice(&[0, 0, 0, 1]);
        head.extend_from_slice(b"mdat");
        head.extend_from_slice(&[0; 8]);
        file.write_all(&head)?;
        Ok(Self {
            file,
            position: head.len() as u64,
            data_start,
            tracks: Vec::new(),
            last_track: None,
            pace: None,
        })
    }

    /// Écrit sans gêner un jeu en cours. Le système garde sinon des gigaoctets à écrire, puis
    /// fait attendre tous les programmes le temps de s'en défaire.
    pub fn discreetly(mut self) -> Self {
        self.pace = Some(Pace {
            unsaved: 0,
            since: Instant::now(),
        });
        self
    }

    fn rest(&mut self, written: usize) -> Result<()> {
        let Some(pace) = &mut self.pace else {
            return Ok(());
        };
        pace.unsaved += written;
        if pace.unsaved >= Pace::STEP {
            self.file.flush()?;
            self.file.get_ref().sync_data()?;
            std::thread::sleep((pace.since.elapsed() / 2).min(Pace::LONGEST));
            *pace = Pace {
                unsaved: 0,
                since: Instant::now(),
            };
        }
        Ok(())
    }

    pub fn add_track(&mut self, track: NewTrack) -> usize {
        self.tracks.push(Written {
            track,
            sizes: Vec::new(),
            durations: Vec::new(),
            shifts: Vec::new(),
            keys: Vec::new(),
            chunks: Vec::new(),
        });
        self.tracks.len() - 1
    }

    pub fn write(
        &mut self,
        track: usize,
        data: &[u8],
        duration: u32,
        shift: i32,
        key: bool,
    ) -> Result<()> {
        let written = &mut self.tracks[track];
        written
            .sizes
            .push(u32::try_from(data.len()).context("image trop volumineuse")?);
        written.durations.push(duration);
        written.shifts.push(shift);
        if key {
            written.keys.push(written.sizes.len() as u32);
        }
        match written.chunks.last_mut() {
            Some((_, count)) if self.last_track == Some(track) => *count += 1,
            _ => written.chunks.push((self.position, 1)),
        }
        self.last_track = Some(track);
        self.file
            .write_all(data)
            .context("écriture du clip (disque plein ?)")?;
        self.position += data.len() as u64;
        self.rest(data.len())
            .context("écriture du clip (disque plein ?)")
    }

    /// `duration` : durée du film, en unités de [`MOVIE_TIMESCALE`].
    pub fn finish(mut self, duration: u32) -> Result<()> {
        let mut body = full_box(b"mvhd", 0, |out| {
            let now = seconds_since_1904();
            put32(out, &[now, now, MOVIE_TIMESCALE, duration]);
            put32(out, &[0x0001_0000, 0x0100_0000, 0, 0]);
            put_matrix(out);
            put32(out, &[0; 6]);
            put32(out, &[self.tracks.len() as u32 + 1]);
        });
        for (index, written) in self.tracks.iter().enumerate() {
            body.extend(written.describe(index as u32 + 1, duration));
        }
        let context = "écriture du clip (disque plein ?)";
        self.file
            .write_all(&boxed(b"moov", &body))
            .context(context)?;
        self.file.seek(SeekFrom::Start(self.data_start + 8))?;
        let size = self.position - self.data_start;
        self.file.write_all(&size.to_be_bytes()).context(context)?;
        self.file.flush().context(context)
    }
}

impl Written {
    fn describe(&self, id: u32, movie_duration: u32) -> Vec<u8> {
        let now = seconds_since_1904();
        let video = matches!(self.track.kind, Kind::Video { .. });
        // Dans le film : 2 ; activée : 1.
        let flags = 2 + u32::from(self.track.enabled);
        let mut trak = full_box(b"tkhd", flags, |out| {
            put32(out, &[now, now, id, 0, movie_duration, 0, 0]);
            put16(
                out,
                &[0, u16::from(!video), if video { 0 } else { 0x0100 }, 0],
            );
            put_matrix(out);
            match self.track.kind {
                Kind::Video { width, height } => put32(out, &[width << 16, height << 16]),
                Kind::Audio => put32(out, &[0, 0]),
            }
        });
        let edit = full_box(b"elst", 0, |out| {
            put32(
                out,
                &[1, movie_duration, self.track.start as u32, 0x0001_0000],
            );
        });
        trak.extend(boxed(b"edts", &edit));

        let media_duration: u32 = self.durations.iter().sum();
        let mut mdia = full_box(b"mdhd", 0, |out| {
            put32(out, &[now, now, self.track.timescale, media_duration]);
            put16(out, &[0x55C4, 0]); // langue indéterminée
        });
        mdia.extend(full_box(b"hdlr", 0, |out| {
            put32(out, &[0]);
            out.extend_from_slice(if video { b"vide" } else { b"soun" });
            put32(out, &[0; 3]);
            out.extend_from_slice(self.track.name.as_bytes());
            out.push(0);
        }));
        let mut minf = if video {
            full_box(b"vmhd", 1, |out| put32(out, &[0, 0]))
        } else {
            full_box(b"smhd", 0, |out| put32(out, &[0]))
        };
        let url = full_box(b"url ", 1, |_| {});
        let references = full_box(b"dref", 0, |out| {
            put32(out, &[1]);
            out.extend_from_slice(&url);
        });
        minf.extend(boxed(b"dinf", &references));
        minf.extend(boxed(b"stbl", &self.sample_table(video)));
        mdia.extend(boxed(b"minf", &minf));
        trak.extend(boxed(b"mdia", &mdia));
        boxed(b"trak", &trak)
    }

    fn sample_table(&self, video: bool) -> Vec<u8> {
        let mut stbl = full_box(b"stsd", 0, |out| {
            put32(out, &[1]);
            out.extend_from_slice(&self.track.entry);
        });
        stbl.extend(full_box(b"stts", 0, |out| put_runs(out, &self.durations)));
        if self.shifts.iter().any(|&s| s != 0) {
            let shifts: Vec<u32> = self.shifts.iter().map(|&s| s as u32).collect();
            // La version 1 autorise les écarts négatifs.
            let mut ctts = full_box(b"ctts", 0, |out| put_runs(out, &shifts));
            ctts[8] = 1;
            stbl.extend(ctts);
        }
        if video {
            stbl.extend(full_box(b"stss", 0, |out| {
                put32(out, &[self.keys.len() as u32]);
                put32(out, &self.keys);
            }));
        }
        let mut groups: Vec<[u32; 3]> = Vec::new();
        for (index, &(_, count)) in self.chunks.iter().enumerate() {
            if groups.last().is_none_or(|g| g[1] != count) {
                groups.push([index as u32 + 1, count, 1]);
            }
        }
        stbl.extend(full_box(b"stsc", 0, |out| {
            put32(out, &[groups.len() as u32]);
            put32(out, groups.as_flattened());
        }));
        stbl.extend(full_box(b"stsz", 0, |out| {
            put32(out, &[0, self.sizes.len() as u32]);
            put32(out, &self.sizes);
        }));
        let far = self
            .chunks
            .last()
            .is_some_and(|c| u32::try_from(c.0).is_err());
        let name = if far { b"co64" } else { b"stco" };
        stbl.extend(full_box(name, 0, |out| {
            put32(out, &[self.chunks.len() as u32]);
            for &(offset, _) in &self.chunks {
                if far {
                    out.extend_from_slice(&offset.to_be_bytes());
                } else {
                    put32(out, &[offset as u32]);
                }
            }
        }));
        stbl
    }
}

fn boxed(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 8);
    put32(&mut out, &[body.len() as u32 + 8]);
    out.extend_from_slice(name);
    out.extend_from_slice(body);
    out
}

fn full_box(name: &[u8; 4], flags: u32, fill: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut body = flags.to_be_bytes().to_vec();
    fill(&mut body);
    boxed(name, &body)
}

fn put32(out: &mut Vec<u8>, values: &[u32]) {
    out.extend(values.iter().flat_map(|v| v.to_be_bytes()));
}

fn put16(out: &mut Vec<u8>, values: &[u16]) {
    out.extend(values.iter().flat_map(|v| v.to_be_bytes()));
}

fn put_matrix(out: &mut Vec<u8>) {
    put32(
        out,
        &[0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000],
    );
}

/// Table « nombre, valeur » qui regroupe les valeurs identiques consécutives.
fn put_runs(out: &mut Vec<u8>, values: &[u32]) {
    let runs: Vec<[u32; 2]> = values
        .chunk_by(|a, b| a == b)
        .map(|run| [run.len() as u32, run[0]])
        .collect();
    put32(out, &[runs.len() as u32]);
    put32(out, runs.as_flattened());
}

fn seconds_since_1904() -> u32 {
    const EPOCH_GAP: u64 = 2_082_844_800;
    let unix = SystemTime::now().duration_since(UNIX_EPOCH);
    (unix.unwrap_or_default().as_secs() + EPOCH_GAP) as u32
}

/// Description d'une piste H.264, à partir de ses SPS et PPS sans code de départ.
pub(crate) fn avc_entry(width: u32, height: u32, sps: &[u8], pps: &[u8]) -> Result<Vec<u8>> {
    ensure!(sps.len() >= 4 && !pps.is_empty(), "en-tête H.264 incomplet");
    let mut config = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
    put16(&mut config, &[sps.len() as u16]);
    config.extend_from_slice(sps);
    config.push(1);
    put16(&mut config, &[pps.len() as u16]);
    config.extend_from_slice(pps);
    if sps[1] >= 100 {
        // Profils High : 4:2:0, 8 bits, aucune extension.
        config.extend_from_slice(&[0xFD, 0xF8, 0xF8, 0]);
    }
    let mut body = Vec::with_capacity(160);
    put32(&mut body, &[0, 1, 0, 0, 0, 0]);
    put16(&mut body, &[width as u16, height as u16]);
    put32(&mut body, &[0x0048_0000, 0x0048_0000, 0]);
    put16(&mut body, &[1]);
    body.extend_from_slice(&[0; 32]);
    put16(&mut body, &[0x0018, 0xFFFF]);
    body.extend(boxed(b"avcC", &config));
    // BT.709, plage 16-235.
    body.extend(boxed(b"colr", b"nclx\x00\x01\x00\x01\x00\x01\x00"));
    Ok(boxed(b"avc1", &body))
}

/// Description d'une piste AAC stéréo.
pub(crate) fn aac_entry(config: &[u8], rate: u32, bitrate: u32) -> Vec<u8> {
    let descriptor = |tag: u8, body: &[u8]| {
        let mut out = vec![tag, body.len() as u8];
        out.extend_from_slice(body);
        out
    };
    let mut decoder = vec![0x40, 0x15, 0, 0x18, 0];
    put32(&mut decoder, &[bitrate, bitrate]);
    decoder.extend(descriptor(5, config));
    let mut stream = vec![0, 0, 0];
    stream.extend(descriptor(4, &decoder));
    stream.extend(descriptor(6, &[2]));
    let esds = full_box(b"esds", 0, |out| out.extend(descriptor(3, &stream)));

    let mut body = Vec::with_capacity(80);
    put32(&mut body, &[0, 1, 0, 0]);
    put16(&mut body, &[2, 16, 0, 0]);
    put32(&mut body, &[rate << 16]);
    body.extend(esds);
    boxed(b"mp4a", &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x33, 0xac];
    const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0xb0];

    #[test]
    fn a_file_written_discreetly_is_the_same() {
        let write = |name: &str, discreetly: bool| {
            let name = format!("memento-rythme-{name}-{}.mp4", std::process::id());
            let path = std::env::temp_dir().join(name);
            let mut writer = Writer::create(&path).expect("création");
            if discreetly {
                writer = writer.discreetly();
            }
            // Assez pour une pause au milieu.
            for piece in 0..5u8 {
                let data = vec![piece; Pace::STEP / 4];
                writer.file.write_all(&data).expect("écriture");
                writer.rest(data.len()).expect("pause");
            }
            writer.finish(0).expect("fin");
            let written = std::fs::read(&path).expect("lecture");
            std::fs::remove_file(&path).expect("ménage");
            written
        };
        let (quick, discreet) = (write("vite", false), write("doux", true));
        assert!(quick.len() > Pace::STEP);
        // L'en-tête final porte l'heure : seules les données comptent.
        assert!(quick[..Pace::STEP] == discreet[..Pace::STEP]);
        assert_eq!(quick.len(), discreet.len());
    }

    #[test]
    fn a_written_file_reads_back_identically() {
        let path = std::env::temp_dir().join(format!("memento-mp4-{}.mp4", std::process::id()));
        let mut writer = Writer::create(&path).expect("création");
        let video = writer.add_track(NewTrack {
            kind: Kind::Video {
                width: 2560,
                height: 1440,
            },
            name: "Vidéo".into(),
            timescale: MOVIE_TIMESCALE,
            start: 3000,
            entry: avc_entry(2560, 1440, SPS, PPS).expect("description"),
            enabled: true,
        });
        let audio = writer.add_track(NewTrack {
            kind: Kind::Audio,
            name: "Game".into(),
            timescale: 48_000,
            start: 1024,
            entry: aac_entry(&[0x11, 0x90], 48_000, 192_000),
            enabled: false,
        });
        for i in 0..7u8 {
            let duration = if i == 3 { 3000 } else { 1500 };
            let shift = if i == 2 { -10 } else { 0 };
            writer
                .write(
                    video,
                    &vec![i; 10 + usize::from(i)],
                    duration,
                    shift,
                    i % 4 == 0,
                )
                .expect("image");
            if i % 2 == 1 {
                writer
                    .write(audio, &[100 + i; 5], 1024, 0, true)
                    .expect("son");
                writer
                    .write(audio, &[200 + i; 6], 1024, 0, true)
                    .expect("son");
            }
        }
        writer.finish(90_000).expect("fin");

        let movie = Movie::open(&path).expect("lecture");
        let picture = movie.video().expect("vidéo");
        assert_eq!(&picture.format(), b"avc1");
        assert_eq!((picture.start, picture.end), (3000, 12_000));
        assert_eq!(
            picture.config(b"avcC").map(|c| c[8..13].to_vec()),
            Some(SPS.to_vec())
        );
        let times: Vec<i64> = picture.samples.iter().map(|s| s.time).collect();
        assert_eq!(times, [0, 1500, 3000, 4500, 7500, 9000, 10_500]);
        let keys: Vec<bool> = picture.samples.iter().map(|s| s.key).collect();
        assert_eq!(keys, [true, false, false, false, true, false, false]);
        assert_eq!(picture.samples[2].shift, -10);
        assert_eq!(picture.to_ticks(3000 + 90_000), TICKS_PER_SECOND);

        let sound = movie.audio().next().expect("son");
        assert_eq!(sound.name, "Game");
        assert_eq!(sound.aac_config(), Some(&[0x11u8, 0x90][..]));
        let mut reader = SampleReader::open(&path).expect("ouverture");
        let mut data = Vec::new();
        reader.read(&sound.samples[3], &mut data).expect("lecture");
        assert_eq!(data, [203; 6]);
        reader
            .read(&picture.samples[6], &mut data)
            .expect("lecture");
        assert_eq!(data, [6; 16]);
        drop(reader);
        std::fs::remove_file(&path).expect("nettoyage");
    }

    #[test]
    fn damaged_files_are_refused_without_panicking() {
        let path = std::env::temp_dir().join(format!("memento-abime-{}.mp4", std::process::id()));
        for bytes in [
            &b""[..],
            b"\x00\x00\x00\x08free",
            b"\x00\x00\x01\x00moov",
            b"\x00\x00\x00\x10moov\x00\x00\x00\x09mvhd",
            b"\x00\x00\x00\x02moov\xFF\xFF\xFF\xFFtrak",
        ] {
            std::fs::write(&path, bytes).expect("fichier de test");
            assert!(Movie::open(&path).is_err());
        }
        std::fs::remove_file(&path).expect("nettoyage");
    }
}
