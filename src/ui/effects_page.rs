//! Page d'effets d'un canal : égaliseur, volume, largeur, et traitement de la voix pour le micro.

use eframe::egui::{
    self, Align, Align2, Color32, CursorIcon, Layout, Popup, Pos2, Rect, Role, ScrollArea, Sense,
    Shape, Stroke, Ui, WidgetInfo, pos2, vec2,
};

use super::App;
use super::theme::{self, icons, *};
use super::widgets::{self, format_gain, format_percent, hint, slider_row, switched_section};
use crate::audio::{dsp, is_virtual, own_microphone};
use crate::config::ChannelId;
use crate::effects::{
    BANDS, Band, Effects, FLAT, HIGHEST, LISTENING, LOWEST, MAX_BOOST, MAX_GAIN, MAX_Q, MIN_Q,
    Preset, SPEAKING,
};
use crate::system;

const GAP: f32 = 12.0;

impl App {
    pub(super) fn effects_page(&mut self, ui: &mut Ui, id: ChannelId) {
        let Some(mut effects) = self.config.channel(id).map(|c| c.effects.clone()) else {
            return;
        };
        let color = if id == ChannelId::MASTER {
            accent()
        } else {
            theme::channel_color(id)
        };
        // Le graphique prend la place que laissent les réglages autour de lui.
        let height = (ui.available_height() - 290.0).clamp(220.0, 460.0);
        ScrollArea::vertical()
            .id_salt(("effets", id))
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(GAP, GAP);
                let whole = ui.available_width();
                let side = (whole * 0.36).clamp(290.0, 400.0);
                ui.horizontal_top(|ui| {
                    ui.allocate_ui_with_layout(
                        vec2(whole - side - GAP, 0.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            let presets: &[Preset] = if id == ChannelId::MIC {
                                &SPEAKING
                            } else {
                                &LISTENING
                            };
                            equalizer(ui, &mut effects, presets, color, height);
                            if id != ChannelId::MIC {
                                note(ui, id);
                            }
                        },
                    );
                    ui.allocate_ui_with_layout(
                        vec2(side, 0.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            if id == ChannelId::MIC {
                                studio(ui, &mut effects, color);
                                self.microphone_route(ui);
                            }
                            dynamics(ui, &mut effects, id, color);
                        },
                    );
                });
            });
        if let Some(channel) = self.config.channel_mut(id) {
            channel.effects = effects;
        }
    }

    /// Où part le micro traité : les clips toujours, les autres applications par un câble virtuel.
    fn microphone_route(&mut self, ui: &mut Ui) {
        widgets::section(ui, "Où s'entend le micro traité", |ui| {
            if cfg!(windows) {
                hint(ui, "Dans les clips, sans rien faire de plus.");
            }
            widgets::switch(ui, &mut self.mixer_ui.monitor, "S'écouter, au casque");
            ui.separator();
            // Le micro de Memento reçoit la voix sans rien choisir ici.
            let is_shown = self.has_system_channels() && !cfg!(target_os = "macos");
            if is_shown {
                hint(
                    ui,
                    &format!(
                        "« Memento Micro » apparaît parmi les micros de {} : le choisir dans Discord ou le jeu.",
                        system::NAME
                    ),
                );
            }
            let own = own_microphone().filter(|_| !is_shown);
            let cables: Vec<_> = own
                .iter()
                .chain(self.audio.outputs.iter().filter(|d| is_virtual(d)))
                .collect();
            // Le câble virtuel gratuit le plus courant sur chaque système.
            let (cable, site) = if cfg!(target_os = "macos") {
                ("BlackHole", "https://existential.audio/blackhole/")
            } else {
                ("VB-CABLE", "https://vb-audio.com/Cable/")
            };
            if !is_shown && cables.is_empty() && self.config.microphone.cable.is_none() {
                hint(
                    ui,
                    &format!(
                        "Pour Discord ou un jeu, {} demande un micro virtuel{}. Installer {cable} (gratuit) fera apparaître ici le choix du câble.",
                        system::NAME,
                        if cfg!(windows) {
                            " : celui de Memento s'ajoute dans Réglages"
                        } else {
                            ", que Memento ne peut pas créer"
                        }
                    ),
                );
                let label = format!("Site de {cable}");
                if widgets::button(ui, Some(icons::ARROW_SQUARE_OUT), &label).clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(site));
                }
                return;
            }
            let route = &mut self.config.microphone;
            let name = |devices: &[crate::audio::Device], id: &Option<String>, none: &str| {
                let Some(id) = id else {
                    return none.to_owned();
                };
                let found = devices.iter().find(|d| d.id == *id);
                found.map_or_else(|| "Débranché".to_owned(), |d| d.name.clone())
            };
            let is_own = own
                .as_ref()
                .is_some_and(|d| route.cable.as_ref() == Some(&d.id));
            let shown = match &own {
                Some(own) if is_own => own.name.clone(),
                _ => name(&self.audio.outputs, &route.cable, "Aucun"),
            };
            let has_cables = !cables.is_empty();
            if has_cables {
                let button = widgets::dropdown_on(ui, "Envoyer aussi vers", &shown, TEXT, raised());
                Popup::menu(&button).show(|ui| {
                    theme::menu(ui);
                    if ui
                        .selectable_label(route.cable.is_none(), "Aucun")
                        .clicked()
                    {
                        route.cable = None;
                    }
                    for device in &cables {
                        let chosen = route.cable.as_ref() == Some(&device.id);
                        if ui.selectable_label(chosen, &device.name).clicked() {
                            route.cable = Some(device.id.clone());
                        }
                    }
                });
            }
            let default = format!("Celui de {}", system::NAME);
            let shown = name(&self.audio.inputs, &route.source, &default);
            let button = widgets::dropdown_on(ui, "Micro à traiter", &shown, TEXT, raised());
            Popup::menu(&button).show(|ui| {
                theme::menu(ui);
                let usual = route.source.is_none();
                if ui.selectable_label(usual, &default).clicked() {
                    route.source = None;
                }
                for device in self.audio.inputs.iter().filter(|d| !is_virtual(d)) {
                    let chosen = route.source.as_ref() == Some(&device.id);
                    if ui.selectable_label(chosen, &device.name).clicked() {
                        route.source = Some(device.id.clone());
                    }
                }
            });
            if !has_cables {
                return;
            }
            let next = if own.is_some() {
                "« Memento Micro » apparaît parmi les micros du système : le choisir ensuite dans Discord ou le jeu."
            } else {
                "Dans Discord ou le jeu, choisir ensuite la sortie du même câble comme micro."
            };
            hint(ui, next);
        });
    }
}

fn note(ui: &mut Ui, id: ChannelId) {
    let text = if id == ChannelId::MASTER {
        "Les effets de Master s'ajoutent à ceux de chaque canal. Les sons système n'y passent pas."
    } else {
        if cfg!(windows) {
            "Un effet allumé retarde le son du canal de 50 à 100 ms, selon la sortie. Tout éteindre rend le son direct."
        } else if cfg!(target_os = "linux") {
            "Un effet allumé retarde le son du canal d'environ 50 ms, plus selon la sortie. Tout éteindre rend le son direct."
        } else {
            "Un effet allumé retarde un peu le son du canal. Tout éteindre, volumes à 100 %, rend le son direct."
        }
    };
    hint(ui, text);
}

fn studio(ui: &mut Ui, effects: &mut Effects, color: Color32) {
    let detail =
        "Nettoie le bruit de fond, réchauffe la voix, adoucit les S et tient un volume constant.";
    let mut on = effects.studio;
    switched_section(ui, "Micro Studio", detail, &mut on, |ui| {
        let amount = &mut effects.studio_amount;
        slider_row(
            ui,
            "Intensité",
            amount,
            0.0..=1.0,
            0.7,
            color,
            format_percent,
        );
        widgets::switch(ui, &mut effects.denoise, "Réduction de bruit");
    });
    effects.studio = on;
}

fn dynamics(ui: &mut Ui, effects: &mut Effects, id: ChannelId, color: Color32) {
    let mut on = effects.boost;
    let detail = "Plus fort que le maximum, sans saturer.";
    switched_section(ui, "Boost de volume", detail, &mut on, |ui| {
        let gain = &mut effects.boost_gain;
        slider_row(ui, "Gain", gain, 0.0..=MAX_BOOST, 6.0, color, format_gain);
    });
    effects.boost = on;

    let mut on = effects.leveler;
    let detail = "Remonte les passages discrets et retient les trop forts.";
    switched_section(ui, "Volume régulier", detail, &mut on, |ui| {
        let amount = &mut effects.leveler_amount;
        slider_row(
            ui,
            "Intensité",
            amount,
            0.0..=1.0,
            0.5,
            color,
            format_percent,
        );
    });
    effects.leveler = on;

    if id == ChannelId::MIC {
        return;
    }
    let mut on = effects.wide;
    let detail = "Écarte ou rapproche la gauche et la droite.";
    switched_section(ui, "Largeur stéréo", detail, &mut on, |ui| {
        let width = &mut effects.width;
        slider_row(ui, "Largeur", width, 0.0..=2.0, 1.0, color, format_percent);
    });
    effects.wide = on;
}

fn equalizer(ui: &mut Ui, effects: &mut Effects, presets: &[Preset], color: Color32, height: f32) {
    let mut on = effects.equalizer;
    let before = (effects.bands, effects.tone);
    switched_section(ui, "Égaliseur", "", &mut on, |ui| {
        ui.horizontal(|ui| {
            preset_menu(ui, effects, presets);
            let untouched = effects.bands == FLAT && effects.tone == [0.0; 3];
            if !untouched && widgets::button(ui, None, "Remettre à plat").clicked() {
                effects.bands = FLAT;
                effects.tone = [0.0; 3];
            }
        });
        graph(ui, effects, color, height);
        for (gain, name) in effects.tone.iter_mut().zip(["Basses", "Voix", "Aigus"]) {
            slider_row(
                ui,
                name,
                gain,
                -MAX_GAIN..=MAX_GAIN,
                0.0,
                color,
                format_gain,
            );
        }
    });
    // Toucher à un réglage éteint, c'est vouloir l'entendre.
    effects.equalizer = on || before != (effects.bands, effects.tone);
}

fn preset_menu(ui: &mut Ui, effects: &mut Effects, presets: &[Preset]) {
    let current = presets.iter().find(|p| p.bands == effects.bands);
    let name = current.map_or("Personnalisé", |p| p.name);
    let width = 250.0f32.min(ui.available_width());
    let button = ui
        .allocate_ui(vec2(width, widgets::DROPDOWN_HEIGHT), |ui| {
            ui.set_width(width);
            widgets::dropdown_on(ui, "Préréglage", name, TEXT, raised())
        })
        .inner;
    Popup::menu(&button).show(|ui| {
        theme::menu(ui);
        ui.set_min_width(330.0);
        for preset in presets {
            let selected = current.is_some_and(|c| c.name == preset.name);
            let mut text = egui::text::LayoutJob::default();
            let part = |font, color| egui::TextFormat::simple(font, color);
            text.append(preset.name, 0.0, part(theme::strong(14.0), TEXT));
            text.append(preset.detail, 10.0, part(theme::text(12.5), muted()));
            if ui.selectable_label(selected, text).clicked() {
                effects.bands = preset.bands;
            }
        }
    });
}

/// Couleur de chaque point, du grave à l'aigu.
const POINTS: [Color32; BANDS] = [
    Color32::from_rgb(0xFF, 0x8A, 0x65),
    Color32::from_rgb(0xFF, 0xCB, 0x52),
    Color32::from_rgb(0x7F, 0xDB, 0x8E),
    Color32::from_rgb(0x67, 0xC3, 0xF3),
    Color32::from_rgb(0xC5, 0x9B, 0xFF),
];

const ZONES: [(&str, f32, f32); 6] = [
    ("Infra", 20.0, 60.0),
    ("Basses", 60.0, 200.0),
    ("Bas-médiums", 200.0, 600.0),
    ("Médiums", 600.0, 2000.0),
    ("Présence", 2000.0, 6000.0),
    ("Aigus", 6000.0, 20_000.0),
];

/// Passage entre les réglages et l'écran : octaves en largeur, décibels en hauteur.
struct Scale(Rect);

impl Scale {
    /// Un peu plus que la course des points, pour que la courbe ne touche pas le bord.
    const TOP: f32 = 15.0;

    fn x(&self, frequency: f32) -> f32 {
        let t = (frequency / LOWEST).ln() / (HIGHEST / LOWEST).ln();
        self.0.left() + t * self.0.width()
    }

    fn y(&self, gain: f32) -> f32 {
        self.0.center().y - gain / Self::TOP * self.0.height() / 2.0
    }

    fn frequency(&self, x: f32) -> f32 {
        let t = ((x - self.0.left()) / self.0.width()).clamp(0.0, 1.0);
        LOWEST * (HIGHEST / LOWEST).powf(t)
    }

    fn gain(&self, y: f32) -> f32 {
        let gain = (self.0.center().y - y) / (self.0.height() / 2.0) * Self::TOP;
        gain.clamp(-MAX_GAIN, MAX_GAIN)
    }
}

fn graph(ui: &mut Ui, effects: &mut Effects, color: Color32, height: f32) {
    let (area, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let plot = Rect::from_min_max(area.min + vec2(38.0, 24.0), area.max - vec2(12.0, 22.0));
    let scale = Scale(plot);
    grid(ui, area, &scale);

    let base = ui.scope_id().with("point");
    for (index, band) in effects.bands.iter_mut().enumerate() {
        point_input(ui, base.with(index), &scale, band, index);
    }

    let points = plot.width().max(2.0) as usize / 3;
    let xs = (0..=points).map(|i| egui::lerp(plot.x_range(), i as f32 / points as f32));
    let xs: Vec<f32> = xs.collect();
    let frequencies: Vec<f32> = xs.iter().map(|x| scale.frequency(*x)).collect();
    let line: Vec<Pos2> = xs
        .iter()
        .zip(dsp::curve(effects, &frequencies))
        .map(|(x, gain)| pos2(*x, scale.y(gain).clamp(plot.top(), plot.bottom())))
        .collect();
    let painter = ui.painter();
    // Aire entre la courbe et zéro, en bandes verticales : elle n'est pas convexe.
    let zero = scale.y(0.0);
    let fill = theme::alpha(color, 0.16);
    for pair in line.windows(2) {
        let quad = vec![
            pair[0],
            pair[1],
            pos2(pair[1].x, zero),
            pos2(pair[0].x, zero),
        ];
        let mut mesh = egui::Mesh::default();
        for corner in quad {
            mesh.colored_vertex(corner, fill);
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        painter.add(Shape::mesh(mesh));
    }
    painter.line(line, Stroke::new(2.5, color));

    for (index, band) in effects.bands.iter().enumerate() {
        let id = base.with(index);
        let center = pos2(scale.x(band.frequency), scale.y(band.gain));
        let response = ui.ctx().read_response(id);
        let busy = response.is_some_and(|r| r.hovered() || r.dragged() || r.has_focus());
        let near = ui.ctx().animate_bool(id.with("proche"), busy);
        let painter = ui.painter();
        painter.circle_filled(center, 13.0 * near, theme::alpha(POINTS[index], 0.25));
        painter.circle_filled(center, 8.5, sunken().to_opaque());
        painter.circle_filled(center, 7.0, POINTS[index]);
        painter.text(
            center,
            Align2::CENTER_CENTER,
            index + 1,
            theme::digits(11.5),
            ON_ACCENT,
        );
        if busy {
            reading(ui, area, center, band);
        }
    }
}

fn grid(ui: &Ui, area: Rect, scale: &Scale) {
    let plot = scale.0;
    let painter = ui.painter();
    painter.rect_filled(area, RADIUS_SMALL, sunken());
    let thin = Stroke::new(1.0, theme::alpha(line(), 0.6));
    let small = theme::digits(12.0);
    for gain in [-12.0, -6.0, 0.0, 6.0, 12.0] {
        let y = scale.y(gain);
        let stroke = if gain == 0.0 {
            Stroke::new(1.0, faint())
        } else {
            thin
        };
        painter.hline(plot.x_range(), y, stroke);
        painter.text(
            pos2(plot.left() - 8.0, y),
            Align2::RIGHT_CENTER,
            format!("{gain:+.0}").replace("+0", "0").replace('-', "−"),
            small.clone(),
            muted(),
        );
    }
    for (frequency, label) in [
        (20.0, "20 Hz"),
        (50.0, "50"),
        (100.0, "100"),
        (200.0, "200"),
        (500.0, "500"),
        (1000.0, "1k"),
        (2000.0, "2k"),
        (5000.0, "5k"),
        (10_000.0, "10k"),
        (20_000.0, "20 kHz"),
    ] {
        let x = scale.x(frequency);
        painter.vline(x, plot.y_range(), thin);
        let align = match label {
            "20 Hz" => Align2::LEFT_CENTER,
            "20 kHz" => Align2::RIGHT_CENTER,
            _ => Align2::CENTER_CENTER,
        };
        painter.text(
            pos2(x, area.bottom() - 11.0),
            align,
            label,
            small.clone(),
            muted(),
        );
    }
    for (name, from, to) in ZONES {
        let x = (scale.x(from) + scale.x(to)) / 2.0;
        let galley = painter.layout_no_wrap(name.to_owned(), theme::text(11.5), faint());
        // Sur une petite fenêtre, un nom trop long mordrait sur son voisin.
        if galley.size().x < scale.x(to) - scale.x(from) - 4.0 {
            let at = pos2(x - galley.size().x / 2.0, area.top() + 6.0);
            painter.galley(at, galley, faint());
        }
    }
}

/// Glisser déplace le point, la molette change sa finesse, un double-clic le remet à zéro.
fn point_input(ui: &Ui, id: egui::Id, scale: &Scale, band: &mut Band, index: usize) {
    let center = pos2(scale.x(band.frequency), scale.y(band.gain));
    let hit = Rect::from_center_size(center, vec2(26.0, 26.0));
    let response = ui.interact(hit, id, Sense::click_and_drag());
    if response.dragged()
        && let Some(pointer) = response.interact_pointer_pos()
    {
        band.frequency = scale.frequency(pointer.x);
        band.gain = scale.gain(pointer.y);
        if band.gain.abs() < 0.3 {
            band.gain = 0.0;
        }
    }
    if response.double_clicked() {
        *band = Band { ..FLAT[index] };
    }
    if response.hovered() {
        let scroll = ui.input(|i| i.smooth_scroll_delta().y);
        if scroll != 0.0 {
            band.q = (band.q * (scroll / 300.0).exp()).clamp(MIN_Q, MAX_Q);
            // La page ne doit pas défiler sous le point.
            ui.input_mut(|i| i.smooth_scroll_delta.y = 0.0);
        }
    }
    if response.has_focus() {
        ui.memory_mut(|m| {
            let filter = egui::EventFilter {
                horizontal_arrows: true,
                vertical_arrows: true,
                ..Default::default()
            };
            m.set_focus_lock_filter(id, filter);
        });
        let (across, up) = ui.input(|i| {
            let presses = |key| i.num_presses(key) as f32;
            (
                presses(egui::Key::ArrowRight) - presses(egui::Key::ArrowLeft),
                presses(egui::Key::ArrowUp) - presses(egui::Key::ArrowDown),
            )
        });
        band.gain = (band.gain + up * 0.5).clamp(-MAX_GAIN, MAX_GAIN);
        band.frequency = (band.frequency * 1.06f32.powf(across)).clamp(LOWEST, HIGHEST);
    }
    response.widget_info(|| {
        let label = format!("Bande {}, {}", index + 1, format_frequency(band.frequency));
        let mut info = WidgetInfo::slider(true, f64::from(band.gain), label);
        info.role = Role::Slider;
        info
    });
    response.on_hover_cursor(CursorIcon::Grab);
}

/// Étiquette du point que l'on tient.
fn reading(ui: &Ui, area: Rect, point: Pos2, band: &Band) {
    let text = format!(
        "{}   {}   finesse {:.1}",
        format_frequency(band.frequency),
        format_gain(band.gain),
        band.q
    )
    .replace('.', ",");
    let painter = ui.painter();
    let galley = painter.layout_no_wrap(text, theme::digits(13.5), TEXT);
    let size = galley.size() + vec2(18.0, 10.0);
    let below = point.y - size.y - 14.0 < area.top();
    let y = if below {
        point.y + 14.0
    } else {
        point.y - size.y - 14.0
    };
    let x = (point.x - size.x / 2.0).clamp(area.left() + 4.0, area.right() - size.x - 4.0);
    let rect = Rect::from_min_size(pos2(x, y), size);
    painter.rect_filled(rect, RADIUS_SMALL, raised());
    painter.galley(rect.min + vec2(9.0, 5.0), galley, TEXT);
}

fn format_frequency(frequency: f32) -> String {
    if frequency < 1000.0 {
        format!("{frequency:.0} Hz")
    } else {
        format!("{:.1} kHz", frequency / 1000.0).replace('.', ",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_graph_reads_back_what_it_draws() {
        let scale = Scale(Rect::from_min_size(pos2(40.0, 20.0), vec2(500.0, 200.0)));
        for (frequency, gain) in [(20.0, -12.0), (440.0, 3.5), (20_000.0, 12.0)] {
            let read = scale.frequency(scale.x(frequency));
            assert!((read / frequency - 1.0).abs() < 1e-3, "{read}");
            assert!((scale.gain(scale.y(gain)) - gain).abs() < 1e-3);
        }
        assert_eq!(format_frequency(3460.0), "3,5 kHz");
    }

    /// Rejoue des gestes sur le graphique, une image par groupe d'événements.
    fn play(effects: &mut Effects, frames: &[&[egui::Event]]) {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        for (index, events) in frames.iter().enumerate() {
            let input = egui::RawInput {
                screen_rect: Some(AREA),
                time: Some(index as f64 / 60.0),
                events: events.to_vec(),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| graph(ui, effects, TEXT, AREA.height()))
                .textures_delta
                .clear();
        }
    }

    const AREA: Rect = Rect::from_min_max(Pos2::ZERO, pos2(650.0, 300.0));

    fn button(pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn points_follow_the_mouse() {
        let plot = Rect::from_min_max(AREA.min + vec2(38.0, 24.0), AREA.max - vec2(12.0, 22.0));
        let scale = Scale(plot);
        let mut effects = Effects::default();
        let from = pos2(scale.x(FLAT[2].frequency), scale.y(0.0));
        let to = pos2(scale.x(2000.0), scale.y(6.0));
        let hover = |at| egui::Event::PointerMoved(at);
        let half = from + (to - from) / 2.0;
        play(
            &mut effects,
            &[
                &[],
                &[hover(from)],
                &[button(from, true)],
                &[hover(half)],
                &[hover(to)],
                &[button(to, false)],
                &[],
            ],
        );
        let moved = effects.bands[2];
        assert!((moved.frequency / 2000.0 - 1.0).abs() < 0.01, "{moved:?}");
        assert!((moved.gain - 6.0).abs() < 0.1, "{moved:?}");
        assert_eq!(effects.bands[1], FLAT[1]);

        let wheel = egui::Event::MouseWheel {
            source: egui::MouseWheelSource::Wheel,
            unit: egui::MouseWheelUnit::Line,
            delta: vec2(0.0, 1.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        };
        let still: &[egui::Event] = &[];
        let mut frames = vec![still, &[]];
        let (over, turn) = ([hover(to)], [wheel]);
        frames.extend([&over[..], &turn[..]]);
        frames.extend([still; 20]);
        play(&mut effects, &frames);
        assert!(effects.bands[2].q > moved.q, "{:?}", effects.bands[2]);

        let (down, up) = ([button(to, true)], [button(to, false)]);
        play(&mut effects, &[&[], &over, &down, &up, &down, &up, &[]]);
        assert_eq!(effects.bands[2], FLAT[2]);
    }
}
