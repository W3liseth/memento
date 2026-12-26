//! Menu latéral : une icône et un nom par section.

use eframe::egui::{Align2, Rect, Role, Sense, Stroke, Ui, WidgetInfo, pos2, vec2};

use super::theme::{self, icons, icons_fill, *};
use super::{App, Page, widgets};
use crate::autostart;

pub(super) const WIDTH: f32 = 92.0;
const ITEM: f32 = 72.0;

impl Page {
    const ALL: [Self; 3] = [Self::Mixer, Self::Clips, Self::Settings];

    fn label(self) -> &'static str {
        match self {
            Self::Mixer => "Mixage",
            Self::Clips => "Clips",
            Self::Settings => "Réglages",
        }
    }

    /// Icône au repos, puis icône de la section ouverte.
    fn icons(self) -> (&'static str, &'static str) {
        match self {
            Self::Mixer => (icons::FADERS, icons_fill::FADERS),
            Self::Clips => (icons::FILM_STRIP, icons_fill::FILM_STRIP),
            Self::Settings => (icons::GEAR_SIX, icons_fill::GEAR_SIX),
        }
    }
}

impl App {
    pub(super) fn sidebar(&mut self, ui: &mut Ui) {
        let rect = ui.max_rect();
        ui.painter()
            .vline(rect.right() - 0.5, rect.y_range(), Stroke::new(1.0, line()));

        let item = |index: usize| {
            Rect::from_min_size(
                pos2(
                    rect.left() + 10.0,
                    rect.top() + 12.0 + index as f32 * (ITEM + 6.0),
                ),
                vec2(rect.width() - 20.0, ITEM),
            )
        };
        // Le fond glisse d'une section à l'autre.
        let current = Page::ALL.iter().position(|p| *p == self.page).unwrap_or(0);
        let top = ui.ctx().animate_value_with_time(
            ui.scope_id().with("section"),
            item(current).top(),
            0.16,
        );
        let marker = Rect::from_min_size(pos2(item(0).left(), top), item(0).size());
        ui.painter().rect_filled(marker, RADIUS, surface());
        let edge =
            Rect::from_center_size(pos2(rect.left() + 2.0, marker.center().y), vec2(4.0, 32.0));
        ui.painter().rect_filled(edge, 2.0, accent());

        for (index, page) in Page::ALL.into_iter().enumerate() {
            let hit = item(index);
            let active = self.page == page;
            let label = page.label();
            let response = ui.interact(hit, ui.scope_id().with(label), Sense::click());
            response.widget_info(|| WidgetInfo::selected(Role::Tab, true, active, label));
            if response.clicked() {
                self.page = page;
                match page {
                    Page::Clips => self.refresh_sources(),
                    // Le Gestionnaire des tâches a pu le changer.
                    Page::Settings => self.autostart = autostart::is_enabled(),
                    Page::Mixer => {}
                }
            }
            let hover = ui
                .ctx()
                .animate_bool(response.id, response.hovered() || active);
            let ink = theme::mix(muted(), TEXT, hover);
            let (idle, open) = page.icons();
            let (glyph, font) = if active {
                (open, theme::icon_fill(27.0))
            } else {
                (idle, theme::icon(27.0))
            };
            let painter = ui.painter();
            painter.text(
                hit.center() - vec2(0.0, 11.0),
                Align2::CENTER_CENTER,
                glyph,
                font,
                ink,
            );
            painter.text(
                hit.center() + vec2(0.0, 19.0),
                Align2::CENTER_CENTER,
                label,
                theme::display(13.5),
                ink,
            );
            widgets::focus_ring(ui, &response, hit, RADIUS);
        }
        self.update_button(ui, rect);
    }
}
