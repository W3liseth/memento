//! Une prise de son par application, pour garder chaque canal sur sa propre piste.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::Session;
use super::loopback::{self, AudioInput, Take};
use super::store::Track;
#[cfg(windows)]
use crate::audio::processes::Family;
use crate::audio::{Processed, Voice};
use crate::config::ChannelId;
use crate::media::SAMPLE_RATE;
use crate::system::TICKS_PER_SECOND;

/// Sous Linux, un son bref n'a que ce délai pour être remarqué ; ailleurs, l'application l'est
/// d'avance.
const POLL: Duration = Duration::from_millis(if cfg!(target_os = "linux") { 20 } else { 100 });

/// Prises à ouvrir : une par application, ou par son.
#[cfg(windows)]
fn select(voices: &[Voice]) -> BTreeMap<u32, ChannelId> {
    Family::now().select(voices, std::process::id())
}

#[cfg(target_os = "linux")]
fn select(voices: &[Voice]) -> BTreeMap<u32, ChannelId> {
    voices.iter().map(|v| (v.stream, v.channel)).collect()
}

/// Le mixeur, qui écoute déjà chaque application, donne tout lui-même.
#[cfg(target_os = "macos")]
fn select(_voices: &[Voice]) -> BTreeMap<u32, ChannelId> {
    BTreeMap::new()
}

struct Running {
    channel: ChannelId,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Running {
    fn finish(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.join();
    }
}

/// Suit les applications qui font du son jusqu'à l'arrêt de la session.
pub(super) fn run(session: &Arc<Session>) {
    // Le son des canaux à effets (sous macOS, de tous) ne sort plus des applications mais de
    // Memento, que les prises ordinaires ignorent : le mixeur le donne ici.
    let (sender, processed) = mpsc::sync_channel(256);
    session.roster.listen(Some(sender));
    let mut running: BTreeMap<u32, Running> = BTreeMap::new();
    let mut known = Default::default();
    let mut next_look = Instant::now();
    while !session.is_stopping() {
        match processed.recv_timeout(POLL) {
            Ok(block) => keep(session, &block),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(POLL),
        }
        if Instant::now() < next_look {
            continue;
        }
        next_look = Instant::now() + POLL;
        let state = {
            let roster = session.roster.lock();
            (roster.voices.clone(), roster.lanes.clone())
        };
        if state != known {
            let mut wanted = select(&state.0);
            wanted.retain(|pid, _| !state.1.contains(pid));
            let gone: Vec<u32> = running
                .iter()
                .filter(|(pid, r)| wanted.get(pid) != Some(&r.channel))
                .map(|(&pid, _)| pid)
                .collect();
            for pid in gone {
                if let Some(old) = running.remove(&pid) {
                    old.finish();
                }
            }
            for (pid, channel) in wanted {
                if let std::collections::btree_map::Entry::Vacant(slot) = running.entry(pid)
                    && let Some(started) = start(session, pid, channel)
                {
                    slot.insert(started);
                }
            }
            known = state;
        }
    }
    session.roster.listen(None);
    for (_, old) in running {
        old.finish();
    }
}

/// Range un bloc de son traité. Une panne du tampon est déjà signalée par la vidéo.
fn keep(session: &Session, block: &Processed) {
    let bytes = loopback::to_pcm(&block.frames);
    if !loopback::is_silent(&bytes) {
        let duration = block.frames.len() as i64 * TICKS_PER_SECOND / i64::from(SAMPLE_RATE);
        let track = Track::Processed {
            channel: block.channel,
            pid: block.pid,
        };
        let _ = session
            .store
            .push(track, block.time, duration, false, &bytes);
    }
}

fn start(session: &Arc<Session>, pid: u32, channel: ChannelId) -> Option<Running> {
    let stop = Arc::new(AtomicBool::new(false));
    let take = Take {
        input: AudioInput::Process(pid),
        track: Track::App { channel, pid },
        warning: None,
        stop: Arc::clone(&stop),
    };
    let session = Arc::clone(session);
    let thread = std::thread::Builder::new()
        .name("capture-app".into())
        .spawn(move || loopback::run(&session, &take))
        .ok()?;
    Some(Running {
        channel,
        stop,
        thread,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Roster;
    use crate::capture::store::{Store, VideoFormat};
    use crate::config::CaptureConfig;

    #[test]
    fn the_sound_of_a_channel_with_effects_is_recorded() {
        let dir = std::env::temp_dir().join(format!("memento-stems-{}", std::process::id()));
        let session = Arc::new(Session {
            config: CaptureConfig::default(),
            store: Store::create(&dir, Duration::from_secs(60)).expect("tampon"),
            stop: AtomicBool::new(false),
            fps_milli: Default::default(),
            live: Default::default(),
            failure: Default::default(),
            audio_warnings: Default::default(),
            subject: Default::default(),
            game: Default::default(),
            game_over: Default::default(),
            roster: Roster::default(),
        });
        session.store.set_format(VideoFormat {
            width: 2,
            height: 2,
            fps: 60,
            bitrate: 1,
        });
        let push = |time, key| session.store.push(Track::Video, time, 1, key, &[0]);
        push(1000, true).expect("image");

        let block = |level: f32| Processed {
            channel: ChannelId::MEDIA,
            pid: 7,
            time: 2000,
            frames: vec![[level; 2]; 480],
        };
        let recording = Arc::clone(&session);
        let thread = std::thread::spawn(move || run(&recording));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut kept = Vec::new();
        while kept.is_empty() && Instant::now() < deadline {
            session.roster.hand_over(|| block(0.0));
            session.roster.hand_over(|| block(0.5));
            std::thread::sleep(Duration::from_millis(20));
            if let Some(snapshot) = session.store.snapshot().expect("tampon") {
                let packets = snapshot.segments.iter().flat_map(|s| s.packets.clone());
                kept = packets.filter(|p| p.track != Track::Video).collect();
            }
        }
        session.stop.store(true, Ordering::Relaxed);
        thread.join().expect("enregistrement");

        let channel = ChannelId::MEDIA;
        assert_eq!(kept[0].track, Track::Processed { channel, pid: 7 });
        assert_eq!((kept[0].time, kept[0].len), (2000, 1920));
        drop(session);
        let _ = std::fs::remove_dir(&dir);
    }
}
