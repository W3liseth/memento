//! Choix de la vraie sortie et passage à la suivante, communs aux systèmes.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use super::Device;
use crate::config::{Channel, ChannelId};

/// Canaux que déplace un changement de la sortie par défaut : Master, ceux qui lui sont liés et
/// ceux dont le périphérique est débranché.
pub(super) fn followers(channels: &[Channel], outputs: &[Device]) -> String {
    let follows = |channel: &&Channel| {
        let plugged = |id: &String| outputs.iter().any(|o| o.id == *id);
        channel.id == ChannelId::MASTER
            || channel.id.holds_apps() && !channel.device.as_ref().is_some_and(plugged)
    };
    let names: Vec<_> = channels
        .iter()
        .filter(follows)
        .map(|c| c.name.as_str())
        .collect();
    match names.split_last() {
        Some((last, [])) => (*last).to_owned(),
        Some((last, others)) => format!("{} et {last}", others.join(", ")),
        None => String::new(),
    }
}

/// Sortie qui suit `current` dans la liste, en sautant celles que l'utilisateur a masquées.
/// `None` s'il n'y a rien d'autre à proposer.
pub(super) fn next_output<'a>(
    outputs: &'a [Device],
    current: Option<&str>,
    hidden: &BTreeSet<String>,
) -> Option<&'a Device> {
    let start = current
        .and_then(|id| outputs.iter().position(|o| o.id == id))
        .map_or(0, |at| at + 1);
    let (before, after) = outputs.split_at(start);
    after
        .iter()
        .chain(before)
        .find(|o| !hidden.contains(&o.id) && Some(o.id.as_str()) != current)
}

/// Vrai périphérique à prendre quand celui par défaut du système est celui d'un canal : le choix
/// fait dans Memento, sinon le dernier utilisé, sinon le premier venu.
pub(super) fn behind<'a, T>(
    real: &'a [T],
    id: impl Fn(&T) -> &str,
    chosen: Option<&str>,
    last: Option<&str>,
) -> Option<&'a T> {
    let find = |wanted: Option<&str>| real.iter().find(|device| Some(id(device)) == wanted);
    find(chosen).or_else(|| find(last)).or(real.first())
}

/// Le système quitte un instant le périphérique d'un canal quand Memento démarre ou le recrée.
const FOR_GOOD: Duration = Duration::from_secs(3);

/// Oublie le choix fait dans Memento une fois que le système a repris un vrai périphérique :
/// c'est de nouveau lui qui décide.
#[derive(Default)]
pub(super) struct Forgetting(Option<Instant>);

impl Forgetting {
    /// `is_back` : le périphérique par défaut est un vrai, alors que ceux des canaux existent.
    pub fn tend(&mut self, choice: &mut Option<String>, is_back: bool, now: Instant) {
        if !is_back || choice.is_none() {
            self.0 = None;
        } else if now - *self.0.get_or_insert(now) >= FOR_GOOD {
            *choice = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(current: Option<&str>, hidden: &[&str]) -> Option<String> {
        let outputs = ["casque", "ecran", "enceintes"].map(|id| Device {
            id: id.to_owned(),
            name: id.to_uppercase(),
        });
        let hidden = hidden.iter().map(|&id| id.to_owned()).collect();
        next_output(&outputs, current, &hidden).map(|d| d.id.clone())
    }

    #[test]
    fn next_output_goes_round_the_list_and_skips_hidden_devices() {
        assert_eq!(next(Some("casque"), &[]).as_deref(), Some("ecran"));
        assert_eq!(next(Some("enceintes"), &[]).as_deref(), Some("casque"));
        let hidden = &["ecran"];
        assert_eq!(next(Some("casque"), hidden).as_deref(), Some("enceintes"));
        assert_eq!(next(Some("ecran"), hidden).as_deref(), Some("enceintes"));
        assert_eq!(next(Some("débranchée"), hidden).as_deref(), Some("casque"));
        assert_eq!(next(None, &["casque"]).as_deref(), Some("ecran"));
    }

    #[test]
    fn a_channel_by_default_plays_where_memento_was_told() {
        let real = ["casque", "ecran", "enceintes"];
        let output = |chosen, last| behind(&real, |id| id, chosen, last).copied();
        assert_eq!(output(Some("ecran"), Some("enceintes")), Some("ecran"));
        assert_eq!(output(Some("débranché"), Some("ecran")), Some("ecran"));
        assert_eq!(output(None, Some("débranché")), Some("casque"));
        assert_eq!(behind(&[], |id: &&str| id, Some("casque"), None), None);
    }

    #[test]
    fn a_choice_lasts_until_the_system_takes_over() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut forgetting = Forgetting::default();
        let mut choice = Some("ecran".to_owned());
        forgetting.tend(&mut choice, true, at(0));
        forgetting.tend(&mut choice, true, at(2));
        forgetting.tend(&mut choice, false, at(3));
        forgetting.tend(&mut choice, true, at(4));
        forgetting.tend(&mut choice, true, at(6));
        assert!(choice.is_some(), "les canaux étaient seulement recréés");
        forgetting.tend(&mut choice, true, at(7));
        assert_eq!(choice, None);
    }

    #[test]
    fn a_new_output_names_the_channels_it_moves() {
        let outputs = [Device {
            id: "casque".to_owned(),
            name: "Casque".to_owned(),
        }];
        let mut channels = crate::config::Config::default().channels;
        assert_eq!(
            followers(&channels, &outputs),
            "Master, Game, Chat, Media et Aux"
        );
        for channel in &mut channels {
            channel.device = Some("casque".to_owned());
        }
        assert_eq!(followers(&channels, &outputs), "Master");
        channels[2].device = None;
        channels[3].device = Some("débranchée".to_owned());
        assert_eq!(followers(&channels, &outputs), "Master, Chat et Media");
    }

    #[test]
    fn next_output_is_none_when_every_other_device_is_hidden() {
        assert_eq!(next(Some("casque"), &["ecran", "enceintes"]), None);
        assert_eq!(next(None, &["casque", "ecran", "enceintes"]), None);
    }
}
