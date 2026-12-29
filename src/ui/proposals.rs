//! Bandeau en haut des pages : ce qui manque pour que les canaux servent partout.

use std::time::{Duration, Instant};

use eframe::egui::{Align, Frame, Label, Layout, Margin, RichText, Stroke, Ui};

use super::App;
use super::theme::{self, icons, icons_fill, *};
use super::widgets::{button, icon_button, primary_button};
use crate::driver::State;

/// Au démarrage, le système met un moment à reprendre « Memento Game » comme sortie.
const SETTLING: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Proposal {
    /// Le pilote sans lequel Windows ne montre pas les canaux.
    Driver,
    GameByDefault,
}

#[derive(Default)]
pub(super) struct Proposals {
    /// Depuis quand la sortie par défaut du système n'est pas « Memento Game ».
    aside: Option<Instant>,
    /// Remise à la prochaine ouverture.
    postponed: Option<Proposal>,
}

impl Proposals {
    pub fn follow(&mut self, game_by_default: Option<bool>) {
        self.aside = match game_by_default {
            Some(false) => self.aside.or_else(|| Some(Instant::now())),
            _ => None,
        };
    }

    /// Le pilote installé attend le redémarrage de l'ordinateur.
    pub fn wait_for_restart(&mut self) {
        self.postponed = Some(Proposal::Driver);
    }

    fn current(&self, driver: State, propose_game: bool) -> Option<Proposal> {
        let is_aside = || self.aside.is_some_and(|at| at.elapsed() >= SETTLING);
        let due = match driver {
            State::Missing => Some(Proposal::Driver),
            State::Ready if propose_game && is_aside() => Some(Proposal::GameByDefault),
            State::Ready | State::Unsupported(_) => None,
        };
        due.filter(|due| self.postponed != Some(*due))
    }
}

/// Place à laisser aux boutons.
fn answers_width(proposal: Proposal) -> f32 {
    match proposal {
        Proposal::Driver => 220.0,
        Proposal::GameByDefault => 370.0,
    }
}

impl App {
    pub(super) fn proposal(&mut self, ui: &mut Ui) {
        let current = self
            .proposals
            .current(self.driver, self.config.propose_game);
        let Some(proposal) = current else {
            return;
        };
        let (title, detail) = match proposal {
            Proposal::Driver if self.installing.is_some() => (
                "Installation du pilote audio…",
                "Windows demande l'accord d'un administrateur.",
            ),
            Proposal::Driver => (
                "Les canaux ne sont pas encore dans Windows",
                "Il leur faut un pilote audio, installé une fois pour toutes. Windows demande l'accord d'un administrateur.",
            ),
            Proposal::GameByDefault => (
                "« Memento Game » n'est pas la sortie par défaut",
                // Là, les applications jouent directement dans la vraie sortie.
                if cfg!(target_os = "macos") {
                    "Il recevrait les jeux et ce qui n'a pas encore de canal. Votre casque ou vos enceintes ne changent pas."
                } else {
                    "Il recevrait les jeux et ce qui n'a pas encore de canal, avec un léger retard. Votre casque ou vos enceintes ne changent pas."
                },
            ),
        };
        let frame = Frame::new()
            .fill(surface())
            .stroke(Stroke::new(1.0, theme::mix(line(), accent(), 0.5)))
            .corner_radius(RADIUS)
            .inner_margin(Margin::symmetric(14, 9));
        frame.show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let glyph = RichText::new(icons::SPEAKER_HIGH);
                ui.label(glyph.font(theme::icon(20.0)).color(accent()));
                // Le texte d'abord : c'est lui qui donne sa hauteur au bandeau.
                let width = ui.available_width() - answers_width(proposal);
                ui.vertical(|ui| {
                    ui.set_width(width.max(160.0));
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.add(Label::new(RichText::new(title).font(theme::strong(14.0))).wrap());
                    let detail = RichText::new(detail).font(theme::text(13.0));
                    ui.add(Label::new(detail.color(muted())).wrap());
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    self.answers(ui, proposal);
                });
            });
        });
        ui.add_space(10.0);
    }

    fn answers(&mut self, ui: &mut Ui, proposal: Proposal) {
        if self.installing.is_some() {
            return;
        }
        if icon_button(ui, icons::X, "Plus tard").clicked() {
            self.proposals.postponed = Some(proposal);
        }
        match proposal {
            Proposal::Driver => {
                let label = "Installer le pilote";
                if primary_button(ui, icons_fill::DOWNLOAD_SIMPLE, label, true).clicked() {
                    self.install_driver(ui.ctx());
                }
            }
            Proposal::GameByDefault => {
                if button(ui, None, "Ne plus proposer").clicked() {
                    self.config.propose_game = false;
                }
                if primary_button(ui, icons_fill::CHECK, "Mettre par défaut", true).clicked() {
                    self.mixer.put_game_by_default();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_output_is_proposed_once_the_system_has_settled() {
        let long_ago = Instant::now().checked_sub(SETTLING);
        let mut proposals = Proposals::default();
        let game = Some(Proposal::GameByDefault);
        proposals.follow(Some(false));
        assert_eq!(proposals.current(State::Ready, true), None, "trop tôt");
        proposals.aside = long_ago;
        proposals.follow(Some(false));
        assert_eq!(proposals.current(State::Ready, true), game);
        assert_eq!(proposals.current(State::Ready, false), None, "refusé");
        proposals.follow(Some(true));
        assert_eq!(proposals.current(State::Ready, true), None, "accepté");
        proposals.aside = long_ago;
        proposals.postponed = game;
        assert_eq!(proposals.current(State::Ready, true), None, "plus tard");
    }

    #[test]
    fn the_driver_comes_first() {
        let mut proposals = Proposals::default();
        let driver = Some(Proposal::Driver);
        assert_eq!(proposals.current(State::Missing, true), driver);
        assert_eq!(proposals.current(State::Unsupported(""), true), None);
        proposals.wait_for_restart();
        assert_eq!(proposals.current(State::Missing, true), None);
    }
}
