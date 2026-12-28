//! Composants maison, peints directement pour garder un même vocabulaire visuel.

use std::ops::RangeInclusive;

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Frame, Layout, Margin, Rect, Response,
    RichText, Role, Sense, Stroke, StrokeKind, Ui, Vec2, WidgetInfo, pos2, vec2,
};

use super::theme::{self, icons, *};

/// Coupe un texte à la largeur donnée, avec des points de suspension.
pub fn elided(
    ui: &Ui,
    text: &str,
    font: FontId,
    color: Color32,
    width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(0.0));
    ui.painter().layout_job(job)
}

pub fn focus_ring(ui: &Ui, response: &Response, rect: Rect, radius: impl Into<CornerRadius>) {
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(2.0, accent()),
            StrokeKind::Outside,
        );
    }
}

/// Interrupteur animé.
pub fn toggle(ui: &mut Ui, on: &mut bool, label: &str) -> Response {
    toggle_at_work(ui, on, true, label)
}

/// Interrupteur qui reste éteint, cerclé, tant que ce qu'il permet attend encore.
pub fn toggle_at_work(ui: &mut Ui, on: &mut bool, at_work: bool, label: &str) -> Response {
    let (rect, mut response) = ui.allocate_exact_size(vec2(44.0, 24.0), Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| WidgetInfo::selected(Role::CheckBox, true, *on, label));
    let t = ui.ctx().animate_bool_responsive(response.id, *on);
    let lit = ui
        .ctx()
        .animate_bool_responsive(response.id.with("allumé"), *on && at_work);
    let painter = ui.painter();
    let track = theme::mix(
        if response.hovered() { faint() } else { line() },
        accent(),
        lit,
    );
    painter.rect_filled(rect, 12.0, track);
    let ring = Stroke::new(1.5, accent().gamma_multiply(t));
    painter.rect_stroke(rect, 12.0, ring, StrokeKind::Inside);
    let x = egui::lerp(rect.left() + 12.0..=rect.right() - 12.0, t);
    painter.circle_filled(
        pos2(x, rect.center().y),
        8.0,
        theme::mix(theme::mix(muted(), accent(), t), ON_ACCENT, lit),
    );
    focus_ring(ui, &response, rect, 12.0);
    response
}

/// Rangée de choix exclusifs. L'indicateur glisse d'une option à l'autre.
pub fn segmented<T: Copy + PartialEq>(
    ui: &mut Ui,
    id: &str,
    current: &mut T,
    options: &[(T, String)],
) -> bool {
    const HEIGHT: f32 = 36.0;
    let font = theme::text(14.0);
    let widths: Vec<f32> = options
        .iter()
        .map(|(_, label)| {
            let galley = ui
                .painter()
                .layout_no_wrap(label.clone(), font.clone(), TEXT);
            (galley.size().x + 26.0).max(48.0)
        })
        .collect();
    let total = widths.iter().sum::<f32>() + 6.0;
    let (rect, _) = ui.allocate_exact_size(vec2(total, HEIGHT), Sense::hover());
    ui.painter().rect_filled(rect, 10.0, sunken());

    let mut changed = false;
    let mut x = rect.left() + 3.0;
    let mut cells = Vec::with_capacity(options.len());
    for (index, ((value, label), width)) in options.iter().zip(&widths).enumerate() {
        let cell = Rect::from_min_size(pos2(x, rect.top() + 3.0), vec2(*width, HEIGHT - 6.0));
        x += width;
        let response = ui.interact(cell, ui.scope_id().with((id, index)), Sense::click());
        if response.clicked() && *current != *value {
            *current = *value;
            changed = true;
        }
        response.widget_info(|| {
            WidgetInfo::selected(Role::RadioButton, true, *current == *value, label)
        });
        cells.push((cell, response));
    }

    if let Some(selected) = options.iter().position(|(value, _)| *value == *current) {
        let target = cells[selected].0;
        let base = ui.scope_id().with((id, "indicateur"));
        let left = ui
            .ctx()
            .animate_value_with_time(base, target.left() - rect.left(), 0.16);
        let width = ui
            .ctx()
            .animate_value_with_time(base.with("largeur"), target.width(), 0.16);
        let indicator = Rect::from_min_size(
            pos2(rect.left() + left, target.top()),
            vec2(width, target.height()),
        );
        ui.painter().rect_filled(indicator, 8.0, TEXT);
    }
    for ((value, label), (cell, response)) in options.iter().zip(&cells) {
        let color = if *value == *current {
            bg()
        } else if response.hovered() {
            TEXT
        } else {
            muted()
        };
        ui.painter().text(
            cell.center(),
            Align2::CENTER_CENTER,
            label,
            font.clone(),
            color,
        );
        focus_ring(ui, response, *cell, 8.0);
    }
    changed
}

/// Bouton carré ne portant qu'une icône. L'infobulle sert aussi de nom accessible.
pub fn icon_button(ui: &mut Ui, glyph: &str, tooltip: &str) -> Response {
    icon_button_styled(ui, glyph, theme::icon(18.0), muted(), tooltip)
}

pub fn icon_button_styled(
    ui: &mut Ui,
    glyph: &str,
    font: FontId,
    color: Color32,
    tooltip: &str,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, tooltip));
    let t = ui.ctx().animate_bool(response.id, response.hovered());
    ui.painter()
        .rect_filled(rect, RADIUS_SMALL, theme::alpha(line(), t));
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        glyph,
        font,
        theme::mix(color, TEXT, t * 0.8),
    );
    focus_ring(ui, &response, rect, RADIUS_SMALL);
    response.on_hover_text(tooltip)
}

/// Bouton de texte secondaire, avec une icône facultative.
pub fn button(ui: &mut Ui, glyph: Option<&str>, label: &str) -> Response {
    let font = theme::text(14.0);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, TEXT);
    let icon_width = if glyph.is_some() { 24.0 } else { 0.0 };
    let size = vec2(galley.size().x + icon_width + 26.0, 34.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    let t = ui.ctx().animate_bool(response.id, response.hovered());
    let painter = ui.painter();
    painter.rect_filled(rect, RADIUS_SMALL, theme::mix(raised(), line(), t));
    let mut x = rect.left() + 13.0;
    if let Some(glyph) = glyph {
        painter.text(
            pos2(x + 8.0, rect.center().y),
            Align2::CENTER_CENTER,
            glyph,
            theme::icon(17.0),
            TEXT,
        );
        x += icon_width;
    }
    painter.galley(
        pos2(x, rect.center().y - galley.size().y / 2.0),
        galley,
        TEXT,
    );
    focus_ring(ui, &response, rect, RADIUS_SMALL);
    response
}

/// Action principale d'un écran, en couleur souci. Éteinte tant qu'elle n'a rien à faire.
pub fn primary_button(ui: &mut Ui, glyph: &str, label: &str, enabled: bool) -> Response {
    let color = if enabled { ON_ACCENT } else { faint() };
    let font = theme::strong(14.0);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, color);
    let size = vec2(galley.size().x + 50.0, 36.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
    let hover = ui.ctx().animate_bool(response.id, response.hovered());
    let fill = if enabled {
        theme::mix(accent(), Color32::WHITE, hover * 0.25)
    } else {
        surface()
    };
    let painter = ui.painter();
    painter.rect_filled(rect, RADIUS_SMALL, fill);
    painter.text(
        pos2(rect.left() + 22.0, rect.center().y),
        Align2::CENTER_CENTER,
        glyph,
        theme::icon_fill(17.0),
        color,
    );
    let at = pos2(rect.left() + 36.0, rect.center().y - galley.size().y / 2.0);
    painter.galley(at, galley, color);
    focus_ring(ui, &response, rect, RADIUS_SMALL);
    response
}

/// Réglage horizontal de 0 à `max`. Un double-clic revient à 100 %.
pub fn slider(
    ui: &mut Ui,
    width: f32,
    value: &mut f32,
    max: f32,
    color: Color32,
    label: &str,
) -> Response {
    range_slider(ui, width, value, 0.0..=max, 1.0, color, label)
}

/// Réglage horizontal. La valeur de repos accroche, et un double-clic y revient. Si zéro est
/// dans la course, la piste se remplit à partir de lui.
pub fn range_slider(
    ui: &mut Ui,
    width: f32,
    value: &mut f32,
    range: RangeInclusive<f32>,
    rest: f32,
    color: Color32,
    label: &str,
) -> Response {
    const KNOB: f32 = 6.0;
    let (min, max) = (*range.start(), *range.end());
    let span = max - min;
    let (rect, mut response) = ui.allocate_exact_size(vec2(width, 22.0), Sense::click_and_drag());
    let (left, right) = (rect.left() + KNOB, rect.right() - KNOB);
    let before = *value;
    if let Some(pointer) = response.interact_pointer_pos()
        && (response.dragged() || response.clicked())
    {
        *value = egui::remap_clamp(pointer.x, left..=right, range.clone());
        // La valeur de repos s'accroche, pour la retrouver sans viser.
        if (*value - rest).abs() < 0.04 * span {
            *value = rest;
        }
    }
    if response.double_clicked() {
        *value = rest;
    }
    if response.has_focus() {
        ui.memory_mut(|m| {
            let filter = egui::EventFilter {
                horizontal_arrows: true,
                ..Default::default()
            };
            m.set_focus_lock_filter(response.id, filter);
        });
        let step = ui.input(|i| {
            i.num_presses(egui::Key::ArrowRight) as f32 - i.num_presses(egui::Key::ArrowLeft) as f32
        });
        *value = (*value + step * span * 0.05).clamp(min, max);
    }
    if *value != before {
        response.mark_changed();
    }
    // Un volume ou une intensité s'annonce en pour cent, un gain en décibels.
    let spoken = if min < 0.0 || max > 2.0 {
        *value
    } else {
        *value * 100.0
    };
    response.widget_info(|| WidgetInfo::slider(true, f64::from(spoken), label));

    let y = rect.center().y;
    let x_of = |value: f32| egui::remap(value, range.clone(), left..=right);
    let (x, zero) = (x_of(*value), x_of(0.0f32.clamp(min, max)));
    let painter = ui.painter();
    let part = |from: f32, to: f32| {
        Rect::from_min_max(pos2(from.min(to), y - 2.0), pos2(from.max(to), y + 2.0))
    };
    painter.rect_filled(part(left, right), 2.0, line());
    painter.rect_filled(part(zero, x), 2.0, color);
    if rest > min && rest < max {
        painter.vline(x_of(rest), y + 5.0..=y + 9.0, Stroke::new(1.0, faint()));
    }
    let hover = ui
        .ctx()
        .animate_bool(response.id, response.hovered() || response.dragged());
    painter.circle_filled(pos2(x, y), KNOB + hover, TEXT);
    focus_ring(ui, &response, rect, 6.0);
    response
}

pub const DROPDOWN_HEIGHT: f32 = 50.0;

/// Menu déroulant : son nom au-dessus du choix en cours.
pub fn dropdown(ui: &mut Ui, label: &str, value: &str, color: Color32) -> Response {
    dropdown_on(ui, label, value, color, surface())
}

/// Le même, avec son propre fond pour ressortir sur une carte.
pub fn dropdown_on(
    ui: &mut Ui,
    label: &str,
    value: &str,
    color: Color32,
    fill: Color32,
) -> Response {
    let size = vec2(ui.available_width(), DROPDOWN_HEIGHT);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response
        .widget_info(|| WidgetInfo::labeled(Role::ComboBox, true, format!("{label} : {value}")));
    let hover = ui.ctx().animate_bool(response.id, response.hovered());
    let painter = ui.painter();
    let lit = if fill == raised() { line() } else { raised() };
    painter.rect_filled(rect, RADIUS, theme::mix(fill, lit, hover));
    let left = rect.left() + 14.0;
    painter.text(
        pos2(left, rect.top() + 16.0),
        Align2::LEFT_CENTER,
        label,
        theme::text(12.5),
        muted(),
    );
    let galley = elided(ui, value, theme::strong(14.0), color, rect.width() - 26.0);
    painter.galley(
        pos2(left, rect.top() + 34.0 - galley.size().y / 2.0),
        galley,
        TEXT,
    );
    painter.text(
        pos2(rect.right() - 16.0, rect.top() + 16.0),
        Align2::CENTER_CENTER,
        icons::CARET_DOWN,
        theme::icon(14.0),
        muted(),
    );
    focus_ring(ui, &response, rect, RADIUS);
    response
}

/// Bloc titré.
pub fn section(ui: &mut Ui, title: &str, content: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(surface())
        .corner_radius(RADIUS)
        .inner_margin(Margin::symmetric(18, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.label(RichText::new(title).font(theme::display(16.0)));
            content(ui);
        });
}

/// Bloc qui s'allume : l'interrupteur est au bout du titre, et le contenu s'estompe s'il est
/// éteint. Il reste réglable, pour préparer le son avant de l'allumer.
pub fn switched_section(
    ui: &mut Ui,
    title: &str,
    detail: &str,
    on: &mut bool,
    content: impl FnOnce(&mut Ui),
) {
    Frame::new()
        .fill(surface())
        .corner_radius(RADIUS)
        .inner_margin(Margin::symmetric(18, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).font(theme::display(16.0)));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    toggle(ui, on, title);
                });
            });
            if !detail.is_empty() {
                hint(ui, detail);
            }
            let strength = ui.ctx().animate_bool(ui.scope_id().with(title), *on);
            ui.scope(|ui| {
                ui.multiply_opacity(0.45 + 0.55 * strength);
                content(ui);
            });
        });
}

/// Nom, réglage et valeur sur une ligne.
pub fn slider_row(
    ui: &mut Ui,
    label: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    rest: f32,
    color: Color32,
    shown: impl FnOnce(f32) -> String,
) -> Response {
    ui.horizontal(|ui| {
        const NAME: f32 = 74.0;
        const VALUE: f32 = 62.0;
        let (rect, _) = ui.allocate_exact_size(vec2(NAME, 22.0), Sense::hover());
        let galley = elided(ui, label, theme::text(13.5), muted(), NAME);
        ui.painter().galley(
            pos2(rect.left(), rect.center().y - galley.size().y / 2.0),
            galley,
            muted(),
        );
        ui.spacing_mut().item_spacing.x = 8.0;
        let width = (ui.available_width() - VALUE - 8.0).max(60.0);
        let response = range_slider(ui, width, value, range, rest, color, label);
        let (rect, _) = ui.allocate_exact_size(vec2(VALUE, 22.0), Sense::hover());
        ui.painter().text(
            rect.right_center(),
            Align2::RIGHT_CENTER,
            shown(*value),
            theme::digits(15.0),
            TEXT,
        );
        response
    })
    .inner
}

/// « +3,5 dB ».
pub fn format_gain(db: f32) -> String {
    // Sans quoi un réglage presque nul s'écrirait « -0,0 ».
    let db = if db.abs() < 0.05 { 0.0 } else { db };
    let sign = if db > 0.0 { "+" } else { "" };
    format!("{sign}{db:.1} dB")
        .replace('.', ",")
        .replace('-', "−")
}

pub fn format_percent(value: f32) -> String {
    format!("{:.0} %", value * 100.0)
}

pub fn switch(ui: &mut Ui, on: &mut bool, label: &str) {
    ui.horizontal(|ui| {
        toggle(ui, on, label);
        // Le libellé aussi est cliquable, comme partout dans Windows.
        let text = ui.add(egui::Label::new(label).wrap().sense(Sense::click()));
        if text.clicked() {
            *on = !*on;
        }
    });
}

pub fn hint(ui: &mut Ui, text: &str) {
    paragraph(ui, text, muted());
}

pub fn warning(ui: &mut Ui, text: &str) {
    paragraph(ui, text, DANGER);
}

fn paragraph(ui: &mut Ui, text: &str, color: Color32) {
    let text = RichText::new(text).font(theme::text(13.0)).color(color);
    // Un menu justifie ses lignes, ce qui étire les mots d'une phrase.
    ui.with_layout(Layout::top_down(Align::Min), |ui| {
        ui.add(egui::Label::new(text).wrap());
    });
}

/// Touches de clavier dessinées côte à côte.
pub fn key_caps(ui: &mut Ui, keys: &[String]) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        for key in keys {
            let galley = ui
                .painter()
                .layout_no_wrap(key.clone(), theme::digits(15.0), TEXT);
            let size = vec2((galley.size().x + 18.0).max(32.0), 32.0);
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 7.0, line());
            let face = Rect::from_min_max(rect.min, rect.max - vec2(0.0, 3.0));
            painter.rect_filled(face, 7.0, surface());
            painter.galley(face.center() - galley.size() / 2.0, galley, TEXT);
        }
    });
}

/// Convertit un niveau linéaire en hauteur de vumètre, sur une plage de 50 dB.
pub fn meter_ratio(level: f32) -> f32 {
    if level <= 0.0 {
        return 0.0;
    }
    ((20.0 * level.log10() + 50.0) / 50.0).clamp(0.0, 1.0)
}

pub fn format_bytes(bytes: u64) -> String {
    let megabytes = bytes as f64 / 1e6;
    if megabytes >= 1000.0 {
        format!("{:.2} Go", megabytes / 1000.0).replace('.', ",")
    } else if megabytes >= 10.0 {
        format!("{megabytes:.0} Mo")
    } else if megabytes >= 1.0 {
        format!("{megabytes:.1} Mo").replace('.', ",")
    } else {
        format!("{:.0} Ko", megabytes * 1000.0)
    }
}

/// 90 → « 1:30 ».
pub fn format_clock(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as u64;
    let (hours, minutes, seconds) = (total / 3600, total / 60 % 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// 90 → « 1 min 30 », 15 → « 15 s ».
pub fn format_duration(seconds: u32) -> String {
    match (seconds / 60, seconds % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s:02}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_and_sizes_read_naturally() {
        assert_eq!(format_duration(15), "15 s");
        assert_eq!(format_duration(300), "5 min");
        assert_eq!(format_duration(90), "1 min 30");
        assert_eq!(format_clock(298.6), "4:59");
        assert_eq!(format_clock(3725.0), "1:02:05");
        assert_eq!(format_bytes(3_210_000_000), "3,21 Go");
        assert_eq!(format_bytes(590_130_000), "590 Mo");
        assert_eq!(format_bytes(38_400), "38 Ko");
        assert_eq!(format_gain(3.46), "+3,5 dB");
        assert_eq!(format_gain(-12.0), "−12,0 dB");
        assert_eq!(format_gain(-0.01), "0,0 dB");
    }

    #[test]
    fn meter_covers_fifty_decibels() {
        assert_eq!(meter_ratio(0.0), 0.0);
        assert_eq!(meter_ratio(1.0), 1.0);
        assert!((meter_ratio(0.1) - 0.6).abs() < 1e-4);
        assert_eq!(meter_ratio(0.001), 0.0);
    }
}
