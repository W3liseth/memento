//! Haut de la page Clips : ce que le tampon enregistre, et comment.

use eframe::egui::{
    self, Align, Layout, Popup, PopupCloseBehavior, RectAlign, Response, RichText, ScrollArea, Ui,
    vec2,
};

use super::App;
use super::theme::{self, icons, *};
use super::widgets::{self, format_bytes, format_duration, hint, switch, warning};
use crate::capture::State;
use crate::config::{CaptureConfig, DURATION_CHOICES, FPS_CHOICES, Quality, Resolution, Source};
use crate::hotkey::Action;
use crate::library;

const GAP: f32 = 8.0;

/// Dessine un menu et son bouton.
type Menu = fn(&mut App, &mut Ui);

impl App {
    /// Tous les réglages sur une seule ligne, chacun dans son menu.
    pub(super) fn capture_panel(&mut self, ui: &mut Ui) {
        // Largeur utile à la valeur la plus longue de chacun ; le reste se partage au prorata.
        let menus: [(f32, Menu); 6] = [
            (158.0, Self::source_menu),
            (146.0, Self::duration_menu),
            (222.0, Self::picture_menu),
            (112.0, Self::sound_menu),
            (134.0, Self::hotkey_menu),
            (106.0, Self::files_menu),
        ];
        let wanted: f32 = menus.iter().map(|(width, _)| width).sum();
        let room = ui.available_width() - GAP * (menus.len() - 1) as f32;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = GAP;
            for (width, menu) in menus {
                let size = vec2(width / wanted * room, widgets::DROPDOWN_HEIGHT);
                ui.allocate_ui_with_layout(size, Layout::top_down(Align::Min), |ui| {
                    menu(self, ui);
                });
            }
        });
    }

    fn source_menu(&mut self, ui: &mut Ui) {
        let label = match &self.config.capture.source {
            Source::Auto => "Jeu au premier plan".to_owned(),
            Source::Monitor { device } => self
                .monitors
                .iter()
                .find(|m| m.device == *device)
                .map_or_else(|| "Écran débranché".to_owned(), |m| m.label()),
            Source::Window { title, .. } => title.clone(),
        };
        let button = widgets::dropdown(ui, "Source", &label, TEXT);
        if button.clicked() {
            self.refresh_sources();
        }
        let current = &self.config.capture.source;
        let mut picked = None;
        menu(&button).show(|ui| {
            theme::menu(ui);
            ui.set_width(340.0);
            ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
                let mut choice = |ui: &mut Ui, source: Source, label: String| {
                    let selected = *current == source;
                    let row = egui::Button::selectable(selected, label).truncate();
                    if ui.add(row).clicked() {
                        picked = Some(source);
                        // Au clavier, le menu ne se ferme pas de lui-même.
                        ui.close();
                    }
                };
                choice(ui, Source::Auto, "Jeu au premier plan".to_owned());
                hint(
                    ui,
                    "Le tampon démarre avec le jeu et s'arrête quand il se ferme. Un jeu en \
                     fenêtre qui n'est pas reconnu l'est une fois rangé dans le canal Game.",
                );
                caption(ui, "Écrans");
                for monitor in &self.monitors {
                    let source = Source::Monitor {
                        device: monitor.device.clone(),
                    };
                    let label = if monitor.is_chooser() {
                        "Choisir un écran ou une fenêtre…".to_owned()
                    } else {
                        format!("{} · {}×{}", monitor.label(), monitor.width, monitor.height)
                    };
                    choice(ui, source, label);
                }
                if self.monitors.iter().any(|m| m.is_chooser()) {
                    hint(
                        ui,
                        "Votre bureau ne montre à Memento que les jeux qui passent par XWayland, \
                         comme ceux de Proton. Pour un autre, le choisir ici.",
                    );
                }
                caption(ui, "Fenêtres");
                // La fenêtre choisie reste proposée quand elle est fermée : le tampon l'attend.
                if let Source::Window { exe, title } = current
                    && !self
                        .windows
                        .iter()
                        .any(|w| w.exe == *exe && w.title == *title)
                {
                    choice(ui, current.clone(), format!("{title} (fermée)"));
                }
                for window in &self.windows {
                    let source = Source::Window {
                        exe: window.exe.clone(),
                        title: window.title.clone(),
                    };
                    choice(ui, source, window.title.clone());
                }
            });
        });
        if let Some(source) = picked {
            self.pick_source(source);
        }
    }

    fn pick_source(&mut self, source: Source) {
        #[cfg(target_os = "linux")]
        if let Source::Monitor { device } = &source
            && let Some(monitor) = self.monitors.iter().find(|m| m.device == *device)
            && monitor.is_chooser()
        {
            // Le système garde le dernier choix : le demander à nouveau, c'est vouloir en changer.
            crate::capture::forget_choice();
            if self.config.capture.source == source && self.replay_on {
                self.replay.stop();
                self.replay.start();
            }
        }
        self.config.capture.source = source;
    }

    fn duration_menu(&mut self, ui: &mut Ui) {
        let label = format_duration(self.config.capture.duration_secs);
        let button = widgets::dropdown(ui, "Durée du tampon", &label, TEXT);
        let rate = self.bytes_per_second();
        let duration = &mut self.config.capture.duration_secs;
        menu(&button).show(|ui| {
            theme::menu(ui);
            ui.set_width(270.0);
            for seconds in DURATION_CHOICES {
                let weight = format!("≈ {}", format_bytes(rate * u64::from(seconds)));
                let row = egui::Button::selectable(*duration == seconds, format_duration(seconds))
                    .right_text(RichText::new(weight).color(muted()));
                if ui.add(row).clicked() {
                    *duration = seconds;
                    ui.close();
                }
            }
            hint(ui, "Poids maximal d'un clip, et place prise par le tampon.");
        });
    }

    fn picture_menu(&mut self, ui: &mut Ui) {
        let (width, height) = self.expected_size(&self.config.capture);
        let rate = self.bytes_per_second();
        let encoder = match &self.status.state {
            State::Running(live) => Some(live.encoder.clone()),
            _ => None,
        };
        let capture = &mut self.config.capture;
        let label = format!(
            "{} · {} · {} i/s",
            capture.quality.label(),
            capture.resolution.label(),
            capture.fps
        );
        let button = widgets::dropdown(ui, "Image", &label, TEXT);
        panel(&button).show(|ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            field(ui, "Qualité", |ui| {
                let options = Quality::ALL.map(|q| (q, q.label().to_owned()));
                widgets::segmented(ui, "qualite", &mut capture.quality, &options);
            });
            field(ui, "Résolution", |ui| {
                let options = Resolution::ALL.map(|r| (r, r.label().to_owned()));
                widgets::segmented(ui, "resolution", &mut capture.resolution, &options);
            });
            field(ui, "Images/s", |ui| {
                let options = FPS_CHOICES.map(|fps| (fps, fps.to_string()));
                widgets::segmented(ui, "cadence", &mut capture.fps, &options);
            });
            switch(
                ui,
                &mut capture.show_cursor,
                "Montrer le curseur de la souris",
            );
            let mut detail = format!("{width}×{height} · {} Mbit/s", rate * 8 / 1_000_000);
            if let Some(encoder) = encoder {
                detail = format!("{detail} · {encoder}");
            }
            hint(ui, &detail);
        });
    }

    fn sound_menu(&mut self, ui: &mut Ui) {
        let capture = &mut self.config.capture;
        let label = match (capture.record_system_audio, capture.record_mic) {
            (true, true) => "PC + micro",
            (true, false) => "PC",
            (false, true) => "Micro",
            (false, false) => "Aucun",
        };
        let button = widgets::dropdown(ui, "Son", label, TEXT);
        panel(&button).show(|ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            switch(
                ui,
                &mut capture.record_system_audio,
                "Enregistrer le son du PC",
            );
            switch(ui, &mut capture.record_mic, "Enregistrer le micro");
        });
    }

    fn hotkey_menu(&mut self, ui: &mut Ui) {
        let entry = self
            .hotkey_entry(Action::Clip)
            .map(|entry| entry.refused.clone());
        let error = self.hotkey_error(Action::Clip);
        let hotkey = self.config.capture.hotkey;
        let color = if error.is_some() { DANGER } else { TEXT };
        let button = widgets::dropdown(ui, "Raccourci", &hotkey.to_string(), color);
        let mut change = false;
        let shown = panel(&button).show(|ui| {
            ui.set_width(250.0);
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.label(RichText::new("Raccourci pour clipper").font(theme::display(16.0)));
            let Some(refused) = &entry else {
                ui.horizontal(|ui| {
                    widgets::key_caps(ui, &hotkey.keys());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        change =
                            widgets::icon_button(ui, icons::PENCIL_SIMPLE, "Modifier le raccourci")
                                .clicked();
                    });
                });
                if let Some(error) = &error {
                    warning(ui, error);
                }
                return;
            };
            ui.label(
                RichText::new("Appuyer sur les touches…")
                    .font(theme::strong(14.0))
                    .color(accent()),
            );
            match refused {
                Some(reason) => warning(ui, reason),
                None => hint(ui, "Échap pour annuler"),
            }
        });
        if change {
            self.record_hotkey(Action::Clip);
        } else if shown.is_none() && entry.is_some() {
            // Menu refermé : la saisie n'est plus sous les yeux.
            self.recording_hotkey = None;
        }
    }

    fn files_menu(&mut self, ui: &mut Ui) {
        let busy = self.folder_choice.is_some();
        let mut change = false;
        let capture = &mut self.config.capture;
        let path = capture.clips_dir.display().to_string();
        let folder = capture
            .clips_dir
            .file_name()
            .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned());
        let button = widgets::dropdown(ui, "Clips", &folder, TEXT);
        panel(&button).show(|ui| {
            ui.set_width(300.0);
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    change = ui
                        .add_enabled_ui(!busy, |ui| {
                            widgets::icon_button(ui, icons::PENCIL_SIMPLE, "Changer de dossier")
                        })
                        .inner
                        .clicked();
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let room = ui.available_width();
                        let galley = widgets::elided(ui, &path, theme::text(14.0), TEXT, room);
                        ui.label(galley).on_hover_text(path);
                    });
                });
            });
            switch(ui, &mut capture.chime, "Son de confirmation");
            switch(ui, &mut capture.overlay, "Annonce par-dessus le jeu");
            hint(
                ui,
                "Signale le démarrage du tampon, les clips et les changements de sortie audio, sans jamais apparaître dans \
                 les vidéos. Un jeu en plein écran exclusif la masque : préférer le plein écran \
                 fenêtré.",
            );
            if cfg!(target_os = "linux") {
                hint(
                    ui,
                    "Sous Linux, aucune annonce ne se montre tant qu'un écran entier est filmé : \
                     elle serait dans la vidéo.",
                );
            }
        });
        if change {
            let ctx = ui.ctx().clone();
            self.folder_choice = Some(library::pick_folder(move || ctx.request_repaint()));
        }
    }

    /// Débit visé, image et son.
    fn bytes_per_second(&self) -> u64 {
        const AUDIO_BITS: u64 = 192_000;
        let capture = &self.config.capture;
        let (width, height) = self.expected_size(capture);
        let video = u64::from(capture.quality.bitrate(width, height, capture.fps));
        (video + AUDIO_BITS) / 8
    }

    /// Taille de l'image encodée : la vraie si la capture tourne, sinon celle de l'écran visé.
    fn expected_size(&self, capture: &CaptureConfig) -> (u32, u32) {
        if let State::Running(live) = &self.status.state
            && *capture == self.applied_capture
        {
            return (live.width, live.height);
        }
        let monitor = match &capture.source {
            Source::Monitor { device } => self.monitors.iter().find(|m| m.device == *device),
            Source::Auto | Source::Window { .. } => None,
        }
        .or_else(|| self.monitors.iter().find(|m| m.primary));
        let source = monitor.map_or((1920, 1080), |m| (m.width, m.height));
        capture.resolution.output_size(source)
    }
}

fn menu(button: &Response) -> Popup<'_> {
    Popup::menu(button).align(RectAlign::BOTTOM_START)
}

/// Plusieurs réglages à la suite : le menu reste ouvert entre deux.
fn panel(button: &Response) -> Popup<'_> {
    menu(button).close_behavior(PopupCloseBehavior::CloseOnClickOutside)
}

fn caption(ui: &mut Ui, text: &str) {
    ui.add_space(6.0);
    ui.label(RichText::new(text).font(theme::text(12.5)).color(muted()));
}

fn field(ui: &mut Ui, label: &str, content: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            vec2(84.0, 36.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_min_width(84.0);
                ui.label(RichText::new(label).color(muted()));
            },
        );
        content(ui);
    });
}
