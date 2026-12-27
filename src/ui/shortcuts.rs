//! Saisie des raccourcis globaux, commune aux pages qui en proposent un.

use eframe::egui::Ui;

use super::{App, Page};
use crate::hotkey::{self, Action, Bindings, Hotkey};

/// Saisie d'un nouveau raccourci en cours.
pub(super) struct HotkeyEntry {
    pub action: Action,
    /// Vrai une fois toutes les touches relâchées : ignore le clic ou l'Entrée de départ.
    armed: bool,
    /// Pourquoi la dernière combinaison essayée ne convient pas.
    pub refused: Option<String>,
}

impl App {
    pub(super) fn bindings(&self) -> Bindings {
        if self.recording_hotkey.is_some() {
            // Une combinaison déjà attribuée doit pouvoir être saisie sans se déclencher.
            return Bindings::default();
        }
        [Some(self.config.capture.hotkey), self.config.output_hotkey]
    }

    pub(super) fn hotkey_error(&self, action: Action) -> Option<String> {
        self.hotkey_failure
            .clone()
            .or_else(|| self.hotkey.as_ref().and_then(|l| l.error(action)))
    }

    pub(super) fn record_hotkey(&mut self, action: Action) {
        self.recording_hotkey = Some(HotkeyEntry {
            action,
            armed: false,
            refused: None,
        });
    }

    /// Saisie en cours pour cette action.
    pub(super) fn hotkey_entry(&self, action: Action) -> Option<&HotkeyEntry> {
        self.recording_hotkey
            .as_ref()
            .filter(|entry| entry.action == action)
    }

    pub(super) fn read_hotkey_entry(&mut self, ui: &Ui) {
        let Some(entry) = &mut self.recording_hotkey else {
            return;
        };
        ui.ctx().request_repaint();
        let page = match entry.action {
            Action::Clip => Page::Clips,
            Action::NextOutput => Page::Mixer,
        };
        // La saisie s'abandonne dès que son écran n'est plus sous les yeux.
        if self.page != page || self.editor.is_some() || !ui.input(|i| i.focused) {
            self.recording_hotkey = None;
            return;
        }
        const ESCAPE: u32 = 0x1B;
        let taken = match entry.action {
            Action::Clip => (self.config.output_hotkey, "changer de sortie"),
            Action::NextOutput => (Some(self.config.capture.hotkey), "clipper"),
        };
        match hotkey::pressed_combination(ui.ctx()) {
            None => entry.armed = true,
            Some(_) if !entry.armed => {}
            Some(pressed) if pressed.vk == ESCAPE => self.recording_hotkey = None,
            Some(pressed) => match refusal(pressed, taken) {
                Some(reason) => entry.refused = Some(reason),
                None => {
                    match entry.action {
                        Action::Clip => self.config.capture.hotkey = pressed,
                        Action::NextOutput => self.config.output_hotkey = Some(pressed),
                    }
                    self.recording_hotkey = None;
                }
            },
        }
    }

    pub(super) fn apply_bindings(&mut self) {
        let bindings = self.bindings();
        if bindings != self.applied_bindings {
            self.hotkey.iter().for_each(|l| l.set(bindings));
            self.applied_bindings = bindings;
        }
    }
}

fn refusal(pressed: Hotkey, (other, purpose): (Option<Hotkey>, &str)) -> Option<String> {
    if !pressed.is_safe() {
        return Some(format!(
            "{pressed} gênerait la frappe : ajouter Ctrl ou Alt, ou prendre une touche F1 à F24."
        ));
    }
    (other == Some(pressed)).then(|| format!("{pressed} sert déjà à {purpose}."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shortcut_cannot_serve_two_actions() {
        let clip = Hotkey::default();
        assert!(refusal(clip, (Some(clip), "clipper")).is_some());
        assert_eq!(refusal(clip, (None, "changer de sortie")), None);
        let other = Hotkey { alt: true, ..clip };
        assert_eq!(refusal(other, (Some(clip), "clipper")), None);
    }
}
