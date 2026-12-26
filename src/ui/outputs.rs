//! Sous les tranches : raccourci pour changer de sortie, et périphériques à masquer.

use eframe::egui::{
    self, Align, Layout, Popup, PopupCloseBehavior, Rect, RichText, ScrollArea, Ui, UiBuilder,
    pos2, vec2,
};

use super::App;
use super::theme::{self, icons, *};
use super::widgets;
use crate::audio::Device;
use crate::config::ChannelId;
use crate::hotkey::Action;
use crate::system;

const MENU_WIDTH: f32 = 380.0;

impl App {
    pub(super) fn outputs_bar(&mut self, ui: &mut Ui, rect: Rect) {
        ui.painter().rect_filled(rect, RADIUS, surface());
        let mut child = ui.new_child(
            UiBuilder::new()
                .id_salt("sorties")
                .max_rect(rect.shrink2(vec2(14.0, 0.0)))
                .layout(Layout::right_to_left(Align::Center)),
        );
        let ui = &mut child;
        let button = widgets::button(ui, Some(icons::HEADPHONES), "Périphériques");
        Popup::menu(&button)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                theme::menu(ui);
                self.devices_menu(ui);
            });
        button.on_hover_text("Choisir les périphériques proposés par Memento");
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            self.output_shortcut(ui);
        });
    }

    fn output_shortcut(&mut self, ui: &mut Ui) {
        if let Some(entry) = self.hotkey_entry(Action::NextOutput) {
            let (message, color) = match &entry.refused {
                Some(reason) => (reason.as_str(), DANGER),
                None => ("Appuyer sur les touches, Échap pour annuler", accent()),
            };
            let galley =
                widgets::elided(ui, message, theme::text(13.0), color, ui.available_width());
            ui.label(galley).on_hover_text(message);
            return;
        }
        let Some(hotkey) = self.config.output_hotkey else {
            let add = widgets::button(ui, Some(icons::PLUS), "Raccourci de sortie");
            if add.clicked() {
                self.record_hotkey(Action::NextOutput);
            }
            add.on_hover_text(
                "Choisir les touches qui passent Master à la sortie suivante, même en jeu",
            );
            return;
        };
        let error = self.hotkey_error(Action::NextOutput);
        let (caption, color) = match &error {
            Some(_) => ("Déjà pris", DANGER),
            None => ("Sortie suivante", muted()),
        };
        let caption = ui.label(RichText::new(caption).font(theme::text(13.0)).color(color));
        caption.on_hover_text(
            error.as_deref().unwrap_or(
                "Passe Master à la sortie suivante, en sautant les périphériques masqués",
            ),
        );
        let change = widgets::button(ui, None, &hotkey.to_string());
        if change.clicked() {
            self.record_hotkey(Action::NextOutput);
        }
        change.on_hover_text("Changer le raccourci");
        ui.spacing_mut().item_spacing.x = 2.0;
        if widgets::icon_button(ui, icons::X, "Retirer le raccourci").clicked() {
            self.config.output_hotkey = None;
        }
    }

    fn devices_menu(&mut self, ui: &mut Ui) {
        ui.set_width(MENU_WIDTH);
        ui.label(RichText::new("Périphériques proposés").font(theme::strong(14.0)));
        let note = format!(
            "Un périphérique masqué disparaît des menus et le raccourci le saute. {}, lui, le garde.",
            system::NAME
        );
        ui.add(egui::Label::new(RichText::new(note).font(theme::text(12.5)).color(muted())).wrap());
        let (outputs, inputs) = (self.audio.outputs.clone(), self.audio.inputs.clone());
        let unplugged: Vec<Device> = self
            .config
            .hidden_devices
            .iter()
            .filter(|(id, _)| !outputs.iter().chain(&inputs).any(|d| d.id == **id))
            .map(|(id, name)| Device {
                id: id.clone(),
                name: name.clone(),
            })
            .collect();
        ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
            for (title, devices) in [
                ("Sorties", &outputs),
                ("Micros", &inputs),
                ("Masqués et débranchés", &unplugged),
            ] {
                if devices.is_empty() {
                    continue;
                }
                ui.add_space(6.0);
                ui.label(RichText::new(title).font(theme::text(12.5)).color(faint()));
                for device in devices {
                    self.device_switch(ui, device);
                }
            }
        });
    }

    fn device_switch(&mut self, ui: &mut Ui, device: &Device) {
        let mut shown = !self.config.hidden_devices.contains_key(&device.id);
        // Masquer une sortie en service laisserait un canal sur un choix invisible.
        let user = self.device_user(&device.id).filter(|_| shown);
        let row = ui.horizontal(|ui| {
            let label = format!("Proposer {}", device.name);
            let toggle = ui
                .add_enabled_ui(user.is_none(), |ui| widgets::toggle(ui, &mut shown, &label))
                .inner;
            if toggle.changed() {
                if shown {
                    self.config.hidden_devices.remove(&device.id);
                } else {
                    self.config
                        .hidden_devices
                        .insert(device.id.clone(), device.name.clone());
                }
            }
            let used = user.as_ref().map(|name| format!("utilisé par {name}"));
            let used = used.map(|text| {
                ui.painter()
                    .layout_no_wrap(text, theme::text(12.5), faint())
            });
            let taken = used.as_ref().map_or(0.0, |g| g.size().x + 8.0);
            let color = if shown { TEXT } else { muted() };
            let room = ui.available_width() - taken;
            ui.label(widgets::elided(
                ui,
                &device.name,
                theme::text(13.5),
                color,
                room,
            ));
            if let Some(used) = used {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| ui.label(used));
            }
        });
        let hint = match user {
            Some(name) => format!(
                "{} : choisir d'abord un autre périphérique pour {name}",
                device.name
            ),
            None => device.name.clone(),
        };
        row.response.on_hover_text(hint);
    }

    /// Premier canal qui se sert de ce périphérique en ce moment.
    fn device_user(&self, id: &str) -> Option<String> {
        self.config
            .channels
            .iter()
            .find(|channel| {
                let device = match channel.id {
                    ChannelId::MASTER => self.audio.master.device.as_ref().map(|d| &d.id),
                    ChannelId::MIC => self.audio.mic.device.as_ref().map(|d| &d.id),
                    _ => channel.device.as_ref(),
                };
                device.is_some_and(|used| used == id)
            })
            .map(|channel| channel.name.clone())
    }
}

/// Place du panneau : sous les tranches qui suivent Chat.
pub(super) fn outputs_area(span: Rect, right: f32, gap: f32) -> Rect {
    const WIDEST: f32 = 560.0;
    let left = span.right() + gap;
    Rect::from_min_max(
        pos2(left, span.top()),
        pos2(right.min(left + WIDEST), span.bottom()),
    )
}
