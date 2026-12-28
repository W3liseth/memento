//! Barre du bas : état du tampon, et le bouton qui garde les dernières minutes.

use std::time::Duration;

use eframe::egui::{self, Align2, Color32, Rect, Role, Sense, Stroke, Ui, WidgetInfo, pos2, vec2};

use super::App;
use super::theme::{self, icons_fill, *};
use super::widgets::{self, format_duration};
use crate::capture::State;
use crate::config::Source;
use crate::hotkey::Action;

pub const HEIGHT: f32 = 84.0;

impl App {
    pub(super) fn status_bar(&mut self, ui: &mut Ui) {
        let rect = ui.max_rect();
        ui.painter()
            .hline(rect.x_range(), rect.top(), Stroke::new(1.0, line()));
        let inner = rect.shrink2(vec2(20.0, 12.0));
        let button = Rect::from_min_max(pos2(inner.right() - 190.0, inner.top()), inner.max);
        let state = Rect::from_min_max(inner.min, pos2(button.left() - 24.0, inner.bottom()));
        self.buffer_state(ui, state);
        self.clip_button(ui, button);
    }

    fn buffer_state(&mut self, ui: &mut Ui, rect: Rect) {
        let status = &self.status;
        let follows_game = self.config.capture.source == Source::Auto;
        let (title, detail, color) = match &status.state {
            State::Off => (
                "Tampon en pause".to_owned(),
                "Rien n'est enregistré".to_owned(),
                muted(),
            ),
            State::Waiting => (
                "En attente d'un jeu".to_owned(),
                "Rien n'est enregistré · le tampon démarre avec le jeu".to_owned(),
                muted(),
            ),
            State::Starting => ("Tampon".to_owned(), "Démarrage…".to_owned(), muted()),
            State::Running(live) => (
                if follows_game {
                    format!("Tampon actif sur {}", live.source)
                } else {
                    "Tampon actif".to_owned()
                },
                format!(
                    "{} · {}p · {:.0} i/s · {} sur {} · {}",
                    live.process
                        .as_ref()
                        .filter(|_| follows_game)
                        .unwrap_or(&live.source),
                    live.height,
                    status.measured_fps,
                    widgets::format_clock(status.buffered.as_secs_f64()),
                    format_duration(self.config.capture.duration_secs),
                    widgets::format_bytes(status.buffer_bytes),
                ),
                TEXT,
            ),
            State::Failed { reason, retry } => (
                "Tampon arrêté".to_owned(),
                if *retry {
                    format!("{reason} · nouvel essai automatique")
                } else {
                    reason.clone()
                },
                DANGER,
            ),
        };
        let warning = match (&status.state, &status.audio_warning) {
            (State::Running(_), Some(warning)) => Some(warning.clone()),
            _ => None,
        };
        let mut on = self.replay_on;
        let switch =
            Rect::from_center_size(pos2(rect.left() + 22.0, rect.center().y), vec2(44.0, 24.0));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(switch));
        let at_work = status.state != State::Waiting;
        if widgets::toggle_at_work(&mut child, &mut on, at_work, "Tampon").changed() {
            self.set_replay(on);
        }

        let left = switch.right() + 16.0;
        // Un titre de jeu peut être long : l'alerte garde sa place.
        let kept = if warning.is_some() { 160.0 } else { 0.0 };
        let room = rect.right() - left - kept;
        let title = widgets::elided(ui, &title, theme::display(16.0), color, room);
        let line = rect.center().y - 12.0;
        let end = left + title.size().x;
        ui.painter()
            .galley(pos2(left, line - title.size().y / 2.0), title, color);
        if let Some(warning) = warning {
            let room = rect.right() - end - 14.0;
            let galley = widgets::elided(ui, &warning, theme::text(13.0), DANGER, room);
            let at = pos2(end + 14.0, line - galley.size().y / 2.0);
            let hover = Rect::from_min_size(at, galley.size());
            ui.painter().galley(at, galley, DANGER);
            ui.interact(hover, ui.scope_id().with("alerte-son"), Sense::hover())
                .on_hover_text(warning);
        }
        let galley = widgets::elided(ui, &detail, theme::text(13.0), muted(), rect.right() - left);
        let at = pos2(left, rect.center().y + 12.0 - galley.size().y / 2.0);
        let hover = Rect::from_min_size(at, galley.size());
        ui.painter().galley(at, galley, muted());
        ui.interact(hover, ui.scope_id().with("detail-tampon"), Sense::hover())
            .on_hover_text(&detail);
    }

    fn clip_button(&mut self, ui: &mut Ui, rect: Rect) {
        let ready = self.status.buffered > Duration::ZERO && !self.status.saving;
        let sense = if ready {
            Sense::click()
        } else {
            Sense::hover()
        };
        let response = ui.interact(rect, ui.scope_id().with("clipper"), sense);
        response.widget_info(|| WidgetInfo::labeled(Role::Button, ready, "Clipper"));
        let hover = ui
            .ctx()
            .animate_bool(response.id, response.hovered() && ready);
        let pressed = ui.ctx().animate_bool_with_time(
            response.id.with("appui"),
            response.is_pointer_button_down_on(),
            0.06,
        );
        let enabled = ui
            .ctx()
            .animate_bool(response.id.with("actif"), ready || self.status.saving);
        let face = rect.shrink(pressed * 2.0);
        let fill = theme::mix(
            surface(),
            theme::mix(accent(), Color32::WHITE, hover * 0.25),
            enabled,
        );
        let ink = theme::mix(faint(), ON_ACCENT, enabled);
        let painter = ui.painter();
        painter.rect_filled(face, 14.0, fill);
        let title = if self.status.saving {
            "Enregistrement…"
        } else {
            "Clipper"
        };
        let title = painter.layout_no_wrap(title.to_owned(), theme::display(20.0), ink);
        let show_icon = !self.status.saving;
        let icon_width = if show_icon { 30.0 } else { 0.0 };
        let left = face.center().x - (title.size().x + icon_width) / 2.0;
        let line = face.center().y - 13.0;
        if show_icon {
            painter.text(
                pos2(left + 11.0, line),
                Align2::CENTER_CENTER,
                icons_fill::SCISSORS,
                theme::icon_fill(22.0),
                ink,
            );
        }
        painter.galley(
            pos2(left + icon_width, line - title.size().y / 2.0),
            title,
            ink,
        );
        let hint = if self.hotkey_error(Action::Clip).is_some() {
            "raccourci indisponible".to_owned()
        } else {
            self.config.capture.hotkey.to_string()
        };
        painter.text(
            face.center() + vec2(0.0, 17.0),
            Align2::CENTER_CENTER,
            hint,
            theme::digits(14.0),
            ink,
        );
        widgets::focus_ring(ui, &response, rect, 14.0);
        if response.clicked() {
            self.replay.clip();
        }
        response.on_hover_text(format!(
            "Garde les dernières {} dans un fichier vidéo",
            format_duration(self.config.capture.duration_secs)
        ));
    }
}
