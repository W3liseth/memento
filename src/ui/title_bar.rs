//! Barre de titre de l'application. Windows gère le déplacement et le bouton Agrandir : voir
//! `window::frame`.

use eframe::egui::{
    Align2, Color32, Rect, Role, Sense, Stroke, StrokeKind, Ui, ViewportCommand, WidgetInfo, pos2,
    vec2,
};

use super::App;
use super::theme::{self, icons, *};
use crate::window::frame::{self, BUTTON_WIDTH};

pub(super) use crate::window::frame::BAR_HEIGHT;

#[derive(Clone, Copy, PartialEq)]
enum Button {
    Minimize,
    Maximize,
    Close,
}

impl App {
    pub(super) fn title_bar(&self, ui: &mut Ui) {
        let rect = ui.max_rect();
        let ctx = ui.ctx().clone();
        frame::set_scale(ctx.pixels_per_point());
        let (focused, maximized) =
            ctx.input(|i| (i.focused, i.viewport().maximized.unwrap_or(false)));
        let ink = if focused { TEXT } else { muted() };

        logo(ui, pos2(rect.left() + 26.0, rect.center().y), 0.62);
        ui.painter().text(
            pos2(rect.left() + 46.0, rect.center().y),
            Align2::LEFT_CENTER,
            super::TITLE,
            theme::display(14.5),
            ink,
        );

        for (index, button) in [Button::Close, Button::Maximize, Button::Minimize]
            .into_iter()
            .enumerate()
        {
            let right = rect.right() - index as f32 * BUTTON_WIDTH;
            let area = Rect::from_min_max(
                pos2(right - BUTTON_WIDTH, rect.top()),
                pos2(right, rect.bottom()),
            );
            let label = match button {
                Button::Minimize => "Réduire",
                Button::Maximize if maximized => "Rétablir",
                Button::Maximize => "Agrandir",
                Button::Close => "Fermer la fenêtre",
            };
            let response = ui.interact(area, ui.scope_id().with(index), Sense::click());
            response.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
            let over = match button {
                Button::Maximize => frame::is_over_maximize(),
                _ => response.hovered(),
            };
            let hover = ctx.animate_bool(response.id, over);
            let (fill, lit) = match button {
                Button::Close => (Color32::from_rgb(0xD8, 0x3A, 0x34), Color32::WHITE),
                _ => (LINE_ON_BAR, TEXT),
            };
            ui.painter()
                .rect_filled(area, 0.0, theme::alpha(fill, hover));
            let color = theme::mix(ink, lit, hover);
            glyph(ui, area, button, maximized, color);
            if response.clicked() {
                match (button, self.window) {
                    (Button::Close, _) => ctx.send_viewport_cmd(ViewportCommand::Close),
                    (Button::Minimize, Some(window)) => frame::minimize(window),
                    (Button::Maximize, Some(window)) => frame::toggle_maximized(window),
                    (_, None) => {}
                }
            }
        }
    }
}

/// Voile clair, lisible sur tous les fonds et à travers la transparence.
const LINE_ON_BAR: Color32 = Color32::from_rgba_unmultiplied_const(0xFF, 0xFF, 0xFF, 0x20);

fn glyph(ui: &Ui, area: Rect, button: Button, maximized: bool, color: Color32) {
    let center = area.center();
    let stroke = Stroke::new(1.1, color);
    let painter = ui.painter();
    match button {
        Button::Minimize => {
            painter.hline(center.x - 5.0..=center.x + 5.0, center.y, stroke);
        }
        Button::Maximize if maximized => {
            let front = Rect::from_center_size(center + vec2(-1.0, 1.0), vec2(8.0, 8.0));
            painter.rect_stroke(front, 1.5, stroke, StrokeKind::Middle);
            painter.line(
                vec![
                    pos2(front.left() + 2.5, front.top() - 2.5),
                    pos2(front.right() + 2.5, front.top() - 2.5),
                    pos2(front.right() + 2.5, front.bottom() - 2.5),
                ],
                stroke,
            );
        }
        Button::Maximize => {
            let square = Rect::from_center_size(center, vec2(10.0, 10.0));
            painter.rect_stroke(square, 1.5, stroke, StrokeKind::Middle);
        }
        Button::Close => {
            painter.text(
                center,
                Align2::CENTER_CENTER,
                icons::X,
                theme::icon(15.0),
                color,
            );
        }
    }
}

/// Même dessin que l'icône de la fenêtre.
fn logo(ui: &Ui, center: eframe::egui::Pos2, scale: f32) {
    let painter = ui.painter();
    let bar = |x: f32, half: f32, width: f32, color| {
        let bar = Rect::from_center_size(
            center + vec2(x * scale, 0.0),
            vec2(width, half * 2.0) * scale,
        );
        painter.rect_filled(bar, 1.0, color);
    };
    bar(-10.5, 6.0, 3.5, TEXT);
    bar(-4.5, 11.0, 3.5, TEXT);
    bar(1.5, 4.5, 3.5, TEXT);
    bar(9.0, 14.0, 3.0, accent());
}
