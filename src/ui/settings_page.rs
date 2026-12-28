//! Page Réglages : apparence, fermeture et démarrage de l'application.

use eframe::egui::{
    Align2, Color32, Popup, PopupCloseBehavior, Response, RichText, Role, ScrollArea, Sense,
    Stroke, Ui, Vec2, WidgetInfo, color_picker,
};

use super::App;
use super::theme::{self, icons, *};
use super::widgets::{button, focus_ring, hint, section, slider, switch, warning};
use crate::driver::{self, State};
use crate::{autostart, system};

impl App {
    pub(super) fn settings_page(&mut self, ui: &mut Ui) {
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.set_max_width(720.0);
            ui.spacing_mut().item_spacing.y = 10.0;
            section(ui, "Apparence", |ui| self.appearance(ui));
            let title = format!("Canaux dans {}", system::NAME);
            section(ui, &title, |ui| self.system_channels(ui));
            if cfg!(windows) {
                self.windows_settings(ui);
            }
            section(ui, "Version", |ui| self.version_settings(ui));
        });
    }

    fn system_channels(&mut self, ui: &mut Ui) {
        if let State::Unsupported(reason) = self.driver {
            hint(ui, reason);
            return;
        }
        let before = self.config.system_channels;
        let label = format!("Ajouter les canaux aux périphériques de {}", system::NAME);
        switch(ui, &mut self.config.system_channels, &label);
        if self.installing.is_some() {
            hint(ui, "Installation du pilote audio…");
            return;
        }
        if !self.config.system_channels {
            hint(
                ui,
                "Les canaux n'existent que dans Memento, qui y range les applications.",
            );
            return;
        }
        if self.driver == State::Missing {
            hint(
                ui,
                "Il faut un pilote audio, installé une fois pour toutes. Windows demande l'accord d'un administrateur.",
            );
            let asked = button(ui, Some(icons::DOWNLOAD_SIMPLE), "Installer le pilote").clicked();
            if asked || !before {
                self.install_driver(ui.ctx());
            }
            return;
        }
        let example = if cfg!(target_os = "macos") {
            "Chaque canal est une sortie, « Memento Game » par exemple. Une application qui la choisit est rangée dans ce canal, sauf si une autre y joue déjà : la ranger alors dans Mixage. Ces sorties disparaissent quand Memento se ferme."
        } else {
            "Chaque canal est une sortie, « Memento Game » par exemple. Une application qui la choisit est rangée dans ce canal, avec un léger retard du son. « Memento Micro » est le micro traité. Ces périphériques disparaissent quand Memento se ferme."
        };
        hint(ui, example);
        if cfg!(windows) {
            let link = ui.link(RichText::new("Licence du pilote audio").color(muted()));
            Popup::menu(&link)
                .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| {
                    ui.set_max_width(520.0);
                    hint(ui, driver::LICENSE);
                });
        }
    }

    fn windows_settings(&mut self, ui: &mut Ui) {
        section(ui, "Fermeture", |ui| {
            switch(
                ui,
                &mut self.config.close_to_tray,
                "Garder Memento dans la zone de notification",
            );
            hint(
                ui,
                if self.config.close_to_tray {
                    "Fermer la fenêtre laisse tourner le tampon, les raccourcis et les canaux. Cliquer sur l'icône pour la rouvrir, clic droit pour quitter."
                } else {
                    "Fermer la fenêtre arrête Memento, tampon compris."
                },
            );
            if let Some(error) = &self.tray_failure {
                warning(ui, error);
            }
        });
        section(ui, "Démarrage", |ui| {
            let before = self.autostart;
            switch(ui, &mut self.autostart, "Démarrer avec Windows");
            if self.autostart != before {
                if let Err(e) = autostart::set(self.autostart) {
                    self.notify_error(format!("Démarrage inchangé : {e:#}"));
                }
                self.autostart = autostart::is_enabled();
            }
            hint(
                ui,
                if self.config.close_to_tray {
                    "Memento s'ouvre directement dans la zone de notification, sans fenêtre, tampon actif."
                } else {
                    "La fenêtre s'ouvre avec la session, tampon actif."
                },
            );
        });
    }

    fn appearance(&mut self, ui: &mut Ui) {
        let look = &mut self.config.appearance;
        hint(ui, "Couleur d'accentuation");
        let darkened = "Une couleur trop sombre est éclaircie.";
        color_choice(ui, &mut look.accent, &ACCENTS, accent(), darkened);
        ui.add_space(2.0);
        hint(ui, "Couleur de fond");
        let lightened = "Une couleur trop claire est assombrie.";
        color_choice(ui, &mut look.background, &BACKGROUNDS, bg(), lightened);
        ui.add_space(2.0);
        if !self.can_see_through {
            #[cfg(windows)]
            hint(
                ui,
                "L'effet de transparence demande Windows 11 et une carte graphique compatible DirectX 12.",
            );
            return;
        }
        switch(ui, &mut look.transparency, "Effet de transparence");
        if look.transparency {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Intensité").color(muted()));
                let mut level = f32::from(look.transparency_level) / 100.0;
                if slider(ui, 260.0, &mut level, 1.0, accent(), "Intensité").changed() {
                    look.transparency_level = (level * 100.0).round().max(10.0) as u8;
                }
                ui.label(format!("{} %", look.transparency_level));
            });
        }
        hint(
            ui,
            "Laisse voir, floue, ce qui se trouve derrière la fenêtre. « Effets de transparence » doit être activé dans Windows.",
        );
    }
}

/// Rangée de couleurs proposées, puis la sienne. `shown` est la couleur réellement appliquée.
fn color_choice(
    ui: &mut Ui,
    value: &mut [u8; 3],
    proposed: &[([u8; 3], &str)],
    shown: Color32,
    note: &str,
) {
    ui.horizontal(|ui| {
        for (color, name) in proposed {
            let [red, green, blue] = *color;
            let fill = Color32::from_rgb(red, green, blue);
            let chosen = *value == *color;
            if swatch(ui, fill, name, chosen.then_some(icons::CHECK)).clicked() {
                *value = *color;
            }
        }
        let [red, green, blue] = *value;
        let mut color = Color32::from_rgb(red, green, blue);
        let own = proposed.iter().all(|(preset, _)| *preset != *value);
        let (fill, glyph) = if own {
            (shown, icons::CHECK)
        } else {
            (line(), icons::PLUS)
        };
        let button = swatch(ui, fill, "Autre couleur", Some(glyph));
        Popup::menu(&button)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.spacing_mut().slider_width = 240.0;
                let alpha = color_picker::Alpha::Opaque;
                if color_picker::color_picker_color32(ui, &mut color, alpha) {
                    *value = [color.r(), color.g(), color.b()];
                }
                hint(ui, note);
            });
    });
}

/// Pastille de couleur, marquée d'un dessin.
fn swatch(ui: &mut Ui, fill: Color32, name: &str, glyph: Option<&str>) -> Response {
    const SIDE: f32 = 36.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(SIDE), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
    let hover = ui.ctx().animate_bool(response.id, response.hovered());
    let painter = ui.painter();
    let radius = SIDE / 2.0 - 3.0 + hover * 1.5;
    let dark = fill.intensity() < 0.4;
    painter.circle_filled(rect.center(), radius, fill);
    if dark {
        // Un fond sombre se perdrait dans la carte.
        painter.circle_stroke(rect.center(), radius, Stroke::new(1.0, faint()));
    }
    if let Some(glyph) = glyph {
        let ring = if dark { TEXT } else { fill };
        if glyph == icons::CHECK {
            painter.circle_stroke(rect.center(), SIDE / 2.0, Stroke::new(1.5, ring));
        }
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            glyph,
            theme::icon(16.0),
            if dark { TEXT } else { ON_ACCENT },
        );
    }
    focus_ring(ui, &response, rect, SIDE / 2.0);
    response.on_hover_text(name)
}
