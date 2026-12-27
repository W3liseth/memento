//! Passage d'une sortie à la suivante, commun aux systèmes.

use std::collections::BTreeSet;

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
