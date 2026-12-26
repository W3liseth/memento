//! Arbre des processus : Windows capte toujours un processus avec ceux qu'il a lancés.

use std::collections::{BTreeMap, HashMap};

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

use super::Voice;
use crate::config::ChannelId;

pub(crate) struct Family {
    parents: HashMap<u32, u32>,
}

impl Family {
    pub fn now() -> Self {
        Self { parents: parents() }
    }

    /// Le processus, puis ses ancêtres du plus proche au plus lointain.
    pub fn line(&self, pid: u32) -> impl Iterator<Item = u32> {
        // Borné : un identifiant réutilisé par Windows peut former une boucle.
        let ancestors = std::iter::successors(Some(pid), |pid| self.parents.get(pid).copied());
        let start = pid;
        ancestors
            .take(32)
            .enumerate()
            .take_while(move |(depth, pid)| *depth == 0 || *pid != start)
            .map(|(_, pid)| pid)
    }

    /// Choisit les processus à écouter : écouter un processus et son enfant ferait entendre
    /// l'enfant deux fois. `own` est Memento : écouter un de ses ancêtres le ferait s'entendre
    /// lui-même.
    pub fn select(&self, voices: &[Voice], own: u32) -> BTreeMap<u32, ChannelId> {
        let mut chosen: BTreeMap<u32, ChannelId> =
            voices.iter().map(|v| (v.pid, v.channel)).collect();
        for pid in self.line(own) {
            chosen.remove(&pid);
        }
        for voice in voices {
            for ancestor in self.line(voice.pid).skip(1) {
                match chosen.get(&ancestor) {
                    Some(&channel) if channel == voice.channel => {
                        chosen.remove(&voice.pid);
                        break;
                    }
                    // Un lanceur qui a démarré un jeu : seul le jeu garde sa piste.
                    Some(_) => {
                        chosen.remove(&ancestor);
                    }
                    None => {}
                }
            }
        }
        chosen
    }
}

fn parents() -> HashMap<u32, u32> {
    let mut parents = HashMap::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: structure de taille annoncée, handle fermé avant la sortie.
    unsafe {
        let Ok(list) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return parents;
        };
        let mut more = Process32FirstW(list, &mut entry).is_ok();
        while more {
            if entry.th32ParentProcessID != 0 {
                parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
            }
            more = Process32NextW(list, &mut entry).is_ok();
        }
        let _ = CloseHandle(list);
    }
    parents
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice(pid: u32, channel: ChannelId) -> Voice {
        Voice { pid, channel }
    }

    #[test]
    fn a_child_is_not_heard_twice() {
        let family = Family {
            parents: HashMap::from([(20, 10), (30, 20), (99, 98), (98, 99), (7, 5)]),
        };
        let same = [voice(10, ChannelId::MEDIA), voice(30, ChannelId::MEDIA)];
        assert_eq!(
            family.select(&same, 1),
            BTreeMap::from([(10, ChannelId::MEDIA)])
        );
        let launcher = [voice(10, ChannelId::MASTER), voice(30, ChannelId::GAME)];
        assert_eq!(
            family.select(&launcher, 1),
            BTreeMap::from([(30, ChannelId::GAME)])
        );
        let looped = [voice(99, ChannelId::CHAT), voice(5, ChannelId::GAME)];
        assert_eq!(family.select(&looped, 1).len(), 2);
        // Memento, lancé par l'application du canal Game.
        assert_eq!(family.select(&looped, 7).len(), 1);
    }
}
