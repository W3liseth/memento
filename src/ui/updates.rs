//! Mises à jour : bouton du menu latéral, fenêtre des nouveautés et réglages.

use std::path::PathBuf;

use eframe::egui::{
    self, Align, Align2, Frame, Layout, Margin, Modal, Popup, PopupCloseBehavior, ProgressBar,
    Rect, RichText, Role, ScrollArea, Sense, Stroke, Ui, ViewportCommand, WidgetInfo, pos2, vec2,
};

use super::App;
use super::theme::{self, icons, icons_fill, *};
use super::widgets::{self, button, format_bytes, hint, primary_button, switch, warning};
use crate::config::Config;
use crate::driver::{self, State};
use crate::system;
use crate::update::{self, Note, Stage, Status, VERSION};

const WIDTH: f32 = 500.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Window {
    /// Version proposée, puis son installation.
    Offer,
    /// Notes de toutes les versions.
    News,
}

pub(super) struct UpdatesUi {
    window: Option<Window>,
    /// Versions jusqu'à celle installée, la plus récente en premier.
    history: Vec<Note>,
    /// Emplacement du programme, relevé avant de le remplacer.
    program: Option<PathBuf>,
    /// Nouveau programme, à lancer en quittant.
    pub(super) successor: Option<PathBuf>,
}

impl UpdatesUi {
    /// Au premier lancement après une mise à jour, montre ce qu'elle apporte.
    pub(super) fn new(config: &mut Config) -> Self {
        let seen = config.seen_version.replace(VERSION.to_owned());
        let updated = seen.is_some_and(|seen| update::is_newer_than(&seen));
        Self {
            window: updated.then_some(Window::News),
            history: update::history(),
            program: None,
            successor: None,
        }
    }
}

impl App {
    /// Cherche de temps en temps, et redémarre une fois la nouvelle version en place.
    pub(super) fn follow_updates(&mut self, ctx: &egui::Context) {
        let status = self.updater.status();
        if self.config.check_updates && !status.is_busy() && status.stage != Stage::Installed {
            self.updater.check_regularly();
        }
        // Sans la fenêtre sous les yeux, c'est à l'utilisateur de choisir le moment.
        let watching = self.updates_ui.window == Some(Window::Offer) && !self.hidden;
        if status.stage == Stage::Installed && watching {
            self.restart_updated(ctx);
        }
    }

    fn restart_updated(&mut self, ctx: &egui::Context) {
        // Une coupe ou un clip en cours d'écriture passe avant.
        if self.quitting || self.cut.is_some() || self.status.saving {
            return;
        }
        self.updates_ui.successor = self.updates_ui.program.clone();
        self.quitting = true;
        ctx.send_viewport_cmd(ViewportCommand::Close);
        ctx.request_repaint();
    }

    /// Bouton en bas du menu latéral, tant qu'une version attend.
    pub(super) fn update_button(&mut self, ui: &mut Ui, sidebar: Rect) {
        let status = self.updater.status();
        if status.offer.is_none() {
            return;
        }
        let label = match status.stage {
            Stage::Downloading(_) | Stage::Installing => "En cours…",
            Stage::Installed => "Relancer",
            _ => "Mise à jour",
        };
        let hit = Rect::from_min_max(
            pos2(sidebar.left() + 6.0, sidebar.bottom() - 72.0),
            sidebar.max - vec2(7.0, 10.0),
        );
        let response = ui.interact(hit, ui.scope_id().with("mise à jour"), Sense::click());
        response.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
        let hover = ui.ctx().animate_bool(response.id, response.hovered());
        let painter = ui.painter();
        painter.rect_filled(hit, RADIUS, theme::alpha(accent(), 0.14 + 0.12 * hover));
        painter.text(
            hit.center() - vec2(0.0, 11.0),
            Align2::CENTER_CENTER,
            icons::DOWNLOAD_SIMPLE,
            theme::icon(22.0),
            accent(),
        );
        painter.text(
            hit.center() + vec2(0.0, 14.0),
            Align2::CENTER_CENTER,
            label,
            theme::text(12.5),
            TEXT,
        );
        widgets::focus_ring(ui, &response, hit, RADIUS);
        if response.clicked() {
            self.updates_ui.window = Some(Window::Offer);
        }
    }

    pub(super) fn updates_window(&mut self, ctx: &egui::Context) {
        let Some(window) = self.updates_ui.window else {
            return;
        };
        let height = (ctx.content_rect().height() - 300.0).clamp(140.0, 420.0);
        let frame = Frame::new()
            .fill(surface())
            .stroke(Stroke::new(1.0, line()))
            .corner_radius(RADIUS)
            .inner_margin(Margin::same(22));
        let modal = Modal::new(egui::Id::unique("mise à jour"))
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width(WIDTH);
                ui.spacing_mut().item_spacing.y = 10.0;
                match window {
                    Window::Offer => self.offer(ui, height),
                    Window::News => self.news(ui, height),
                }
            });
        if modal.inner || modal.should_close() {
            self.updates_ui.window = None;
        }
    }

    /// Rend `true` pour fermer la fenêtre.
    fn news(&self, ui: &mut Ui, height: f32) -> bool {
        title(ui, &format!("Memento {VERSION}"));
        hint(ui, "Ce que chaque version a apporté.");
        notes(ui, &self.updates_ui.history, height);
        let close = |ui: &mut Ui| primary_button(ui, icons_fill::CHECK, "Continuer", true);
        ui.with_layout(Layout::right_to_left(Align::Center), close)
            .inner
            .clicked()
    }

    fn offer(&mut self, ui: &mut Ui, height: f32) -> bool {
        let Status { stage, offer } = self.updater.status();
        let Some(offer) = offer else {
            return true;
        };
        title(ui, &format!("Memento {} est disponible", offer.version));
        let size = format_bytes(offer.size);
        hint(ui, &format!("Version installée : {VERSION} · {size}"));
        notes(
            ui,
            offer.notes.iter().chain(&self.updates_ui.history),
            height,
        );
        let progress = match &stage {
            Stage::Downloading(part) => Some((*part, "Téléchargement…")),
            Stage::Installing => Some((1.0, "Installation…")),
            Stage::Installed => Some((1.0, "Redémarrage…")),
            _ => None,
        };
        if let Some((part, label)) = progress {
            hint(ui, label);
            let bar = ProgressBar::new(part).desired_height(6.0).fill(accent());
            ui.add(bar);
        } else if let Stage::Failed(reason) = &stage {
            warning(ui, &format!("Mise à jour impossible : {reason}"));
        } else if !self.status.buffered.is_zero() {
            hint(
                ui,
                "Memento se ferme et se rouvre tout seul. Le tampon en cours sera perdu.",
            );
        } else {
            hint(ui, "Memento se ferme et se rouvre tout seul.");
        }
        let mut close = false;
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let glyph = icons_fill::DOWNLOAD_SIMPLE;
            let ready = progress.is_none();
            if primary_button(ui, glyph, "Mettre à jour et redémarrer", ready).clicked() {
                self.updates_ui.program = update::successor();
                self.updater.install();
            }
            let later = if ready { "Plus tard" } else { "Masquer" };
            close = button(ui, None, later).clicked();
        });
        close
    }

    pub(super) fn version_settings(&mut self, ui: &mut Ui) {
        let status = self.updater.status();
        ui.label(format!("Memento {VERSION}"));
        match (&status.stage, &status.offer) {
            (Stage::Checking, _) => hint(ui, "Recherche en cours…"),
            (Stage::UpToDate, _) => hint(ui, "C'est la version la plus récente."),
            (Stage::Failed(reason), None) => {
                warning(ui, &format!("Recherche impossible : {reason}"));
            }
            (_, Some(offer)) => {
                hint(ui, &format!("La version {} est disponible.", offer.version));
            }
            _ => {}
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            if status.offer.is_some() {
                if button(ui, Some(icons::DOWNLOAD_SIMPLE), "Voir la mise à jour").clicked() {
                    self.updates_ui.window = Some(Window::Offer);
                }
            } else if button(ui, None, "Chercher une mise à jour").clicked() {
                self.updater.check();
            }
            if button(ui, None, "Notes de version").clicked() {
                self.updates_ui.window = Some(Window::News);
            }
        });
        switch(
            ui,
            &mut self.config.check_updates,
            "Chercher les mises à jour automatiquement",
        );
        hint(
            ui,
            "À l'ouverture puis toutes les 6 heures, auprès de GitHub. Rien ne s'installe sans votre accord.",
        );
        if let State::Unsupported(reason) = self.driver {
            hint(ui, reason);
        }
        if cfg!(windows) {
            let link = ui.link(RichText::new("Licence du pilote audio").color(muted()));
            Popup::menu(&link)
                .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| {
                    ui.set_max_width(520.0);
                    hint(ui, driver::LICENSE);
                });
        }
        if cfg!(not(windows)) {
            let missing = format!(
                "La zone de notification et le démarrage avec la session n'existent pour l'instant que sous Windows. Sur {}, Memento enregistre tant que sa fenêtre est ouverte, même réduite.",
                system::NAME
            );
            hint(ui, &missing);
        }
    }
}

fn title(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).font(theme::display(20.0)));
}

fn notes<'a>(ui: &mut Ui, notes: impl IntoIterator<Item = &'a Note>, height: f32) {
    ScrollArea::vertical()
        .max_height(height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            for (index, note) in notes.into_iter().enumerate() {
                ui.add_space(if index == 0 { 4.0 } else { 14.0 });
                let installed = note.version == VERSION;
                let mark = if installed { " · installée" } else { "" };
                let version = format!("Version {}{mark}", note.version);
                ui.label(
                    RichText::new(version)
                        .font(theme::display(15.0))
                        .color(accent()),
                );
                note.text.lines().for_each(|line| markdown(ui, line));
            }
        });
}

/// Le peu de Markdown qu'emploie `CHANGELOG.md`.
fn markdown(ui: &mut Ui, line: &str) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    if let Some(heading) = line.strip_prefix("### ") {
        ui.add_space(4.0);
        ui.label(RichText::new(heading).font(theme::strong(14.5)));
        return;
    }
    let item = line.strip_prefix("- ").or_else(|| line.strip_prefix("* "));
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if item.is_some() {
            ui.label(RichText::new("•").color(accent()));
        }
        let mut text = egui::text::LayoutJob::default();
        // Un morceau sur deux se trouve entre deux « ** ».
        let line = item.unwrap_or(line).replace('`', "");
        for (index, part) in line.split("**").enumerate() {
            let font = if index % 2 == 1 {
                theme::strong(14.0)
            } else {
                theme::text(14.0)
            };
            text.append(part, 0.0, egui::TextFormat::simple(font, TEXT));
        }
        ui.add(egui::Label::new(text).wrap());
    });
}
