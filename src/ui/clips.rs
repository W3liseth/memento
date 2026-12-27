//! Page Clips : la bibliothèque, groupée par jour, en grille ou en liste, sous les réglages de
//! capture.

use std::path::PathBuf;

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Layout, Popup, Rect, Response, RichText, Role,
    ScrollArea, Sense, Ui, UiBuilder, WidgetInfo, pos2, vec2,
};

use super::theme::{self, icons, icons_fill, *};
use super::widgets::{self, format_bytes, format_clock};
use super::{App, favorite_key};
use crate::capture::State;
use crate::config::ClipsView;
use crate::library::{Clip, LocalTime};

const CARD_MIN: f32 = 250.0;
const CARD_GAP: f32 = 14.0;
const CARD_FOOTER: f32 = 62.0;
const ROW_HEIGHT: f32 = 76.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Order {
    #[default]
    Newest,
    Oldest,
    Largest,
}

impl Order {
    const ALL: [(Self, &'static str); 3] = [
        (Self::Newest, "Plus récents"),
        (Self::Oldest, "Plus anciens"),
        (Self::Largest, "Plus lourds"),
    ];
}

#[derive(Default)]
pub(super) struct ClipsUi {
    search: String,
    game: Option<String>,
    favorites_only: bool,
    order: Order,
    renaming: Option<(PathBuf, String)>,
}

enum ClipAction {
    Open(PathBuf),
    Reveal(PathBuf),
    Trash(PathBuf),
    Star(PathBuf),
    StartRename(PathBuf, String),
    FinishRename(PathBuf, String),
    CancelRename,
}

/// Ce qui reste visible sous le curseur : dans une zone qui défile, la hauteur est infinie.
fn rest_of_page(ui: &Ui) -> Rect {
    let area = ui.available_rect_before_wrap();
    let bottom = ui.clip_rect().bottom().max(area.top() + 180.0);
    Rect::from_min_max(area.min, pos2(area.right(), bottom))
}

impl App {
    pub(super) fn clips_page(&mut self, ui: &mut Ui) {
        // Relevé avant les menus : le clic qui en ferme un ne doit pas ouvrir le clip dessous.
        let closing_menu = Popup::is_any_open(ui.ctx());
        // Les réglages défilent avec les clips : dans une petite fenêtre, ils laissent la place.
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            // Place pour le contour de focus, coupé au bord de la zone.
            ui.add_space(3.0);
            self.capture_panel(ui);
            ui.add_space(12.0);
            self.library_view(ui, closing_menu);
        });
    }

    fn library_view(&mut self, ui: &mut Ui, closing_menu: bool) {
        let Some(clips) = self.clips.take() else {
            ui.scope_builder(UiBuilder::new().max_rect(rest_of_page(ui)), |ui| {
                ui.centered_and_justified(|ui| {
                    ui.label(RichText::new("Lecture de la bibliothèque…").color(muted()));
                });
            });
            return;
        };
        self.clips_toolbar(ui, &clips);
        let shown = self.filtered(&clips);
        let mut action = None;
        if shown.is_empty() {
            self.empty_library(ui, clips.is_empty());
        } else {
            let grouped = self.clips_ui.order != Order::Largest;
            let today = LocalTime::now();
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing = vec2(CARD_GAP, 0.0);
                let same_day =
                    |a: &&Clip, b: &&Clip| a.modified.day_number() == b.modified.day_number();
                let groups: Vec<&[&Clip]> = if grouped {
                    shown.chunk_by(same_day).collect()
                } else {
                    vec![shown.as_slice()]
                };
                for group in groups {
                    if grouped {
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new(group[0].modified.day_label(&today))
                                .font(theme::display(16.0))
                                .color(TEXT),
                        );
                        ui.add_space(8.0);
                    }
                    let done = match self.config.clips_view {
                        ClipsView::Grid => self.clip_grid(ui, group),
                        ClipsView::List => self.clip_list(ui, group),
                    };
                    action = action.take().or(done);
                }
                ui.add_space(16.0);
            });
        }
        self.clips = Some(clips);
        if let Some(action) = action
            && !(closing_menu && matches!(action, ClipAction::Open(_)))
        {
            self.clip_action(ui.ctx(), action);
        }
    }

    pub(super) fn filtered<'a>(&self, clips: &'a [Clip]) -> Vec<&'a Clip> {
        let filter = &self.clips_ui;
        let search = filter.search.trim().to_lowercase();
        let mut shown: Vec<&Clip> = clips
            .iter()
            .filter(|c| filter.game.as_ref().is_none_or(|g| *g == c.game))
            .filter(|c| !filter.favorites_only || self.is_favorite(c))
            .filter(|c| {
                search.is_empty()
                    || c.title.to_lowercase().contains(&search)
                    || c.game.to_lowercase().contains(&search)
            })
            .collect();
        match filter.order {
            Order::Newest => {}
            Order::Oldest => shown.reverse(),
            Order::Largest => shown.sort_by_key(|c| std::cmp::Reverse(c.bytes)),
        }
        shown
    }

    fn is_favorite(&self, clip: &Clip) -> bool {
        self.config.favorites.contains(&favorite_key(&clip.path))
    }

    fn clip_action(&mut self, ctx: &egui::Context, action: ClipAction) {
        match action {
            ClipAction::Open(path) => self.open_clip(ctx, &path),
            ClipAction::Reveal(path) => self.library.reveal(&path),
            ClipAction::Trash(path) => self.library.trash(&path),
            ClipAction::Star(path) => {
                let key = favorite_key(&path);
                if !self.config.favorites.remove(&key) {
                    self.config.favorites.insert(key);
                }
            }
            ClipAction::StartRename(path, title) => self.clips_ui.renaming = Some((path, title)),
            ClipAction::FinishRename(path, title) => {
                self.library.rename(&path, &title);
                self.clips_ui.renaming = None;
            }
            ClipAction::CancelRename => self.clips_ui.renaming = None,
        }
    }

    fn clips_toolbar(&mut self, ui: &mut Ui, clips: &[Clip]) {
        let bytes: u64 = clips.iter().map(|c| c.bytes).sum();
        ui.horizontal(|ui| {
            ui.set_height(38.0);
            let title = match clips.len() {
                0 => "Aucun clip".to_owned(),
                1 => "1 clip".to_owned(),
                n => format!("{n} clips"),
            };
            ui.label(RichText::new(title).font(theme::display(22.0)));
            if !clips.is_empty() {
                ui.label(RichText::new(format_bytes(bytes)).color(muted()));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (glyph, tooltip, other) = match self.config.clips_view {
                    ClipsView::Grid => (icons::LIST, "Afficher en liste", ClipsView::List),
                    ClipsView::List => (icons::GRID_FOUR, "Afficher en grille", ClipsView::Grid),
                };
                if widgets::icon_button(ui, glyph, tooltip).clicked() {
                    self.config.clips_view = other;
                }
                if widgets::icon_button(ui, icons::FOLDER_OPEN, "Ouvrir le dossier des clips")
                    .clicked()
                {
                    let dir = self.config.capture.clips_dir.clone();
                    // Le dossier n'existe pas avant le premier clip.
                    match std::fs::create_dir_all(&dir) {
                        Ok(()) => self.library.reveal(&dir),
                        Err(e) => self.notify_error(format!("Dossier inaccessible : {e}")),
                    }
                }
                let starred = self.clips_ui.favorites_only;
                let (glyph, font, color) = star_style(starred);
                if widgets::icon_button_styled(ui, glyph, font, color, "Favoris seulement")
                    .clicked()
                {
                    self.clips_ui.favorites_only = !starred;
                }
                let order = self.clips_ui.order;
                let label = Order::ALL.iter().find(|o| o.0 == order).map_or("", |o| o.1);
                egui::ComboBox::from_id_salt("tri")
                    .width(130.0)
                    .selected_text(label)
                    .show_ui(ui, |ui| {
                        for (value, label) in Order::ALL {
                            ui.selectable_value(&mut self.clips_ui.order, value, label);
                        }
                    });

                let mut games: Vec<&String> = clips.iter().map(|c| &c.game).collect();
                games.sort();
                games.dedup();
                // Un jeu dont le dernier clip vient de partir ne doit pas vider la page.
                if self
                    .clips_ui
                    .game
                    .as_ref()
                    .is_some_and(|g| !games.contains(&g))
                {
                    self.clips_ui.game = None;
                }
                let selected = self.clips_ui.game.clone();
                egui::ComboBox::from_id_salt("jeu")
                    .width(170.0)
                    .truncate()
                    .selected_text(selected.as_deref().unwrap_or("Tous les jeux"))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.clips_ui.game, None, "Tous les jeux");
                        for game in games {
                            ui.selectable_value(&mut self.clips_ui.game, Some(game.clone()), game);
                        }
                    });
                ui.add(
                    egui::TextEdit::singleline(&mut self.clips_ui.search)
                        .hint_text("Rechercher")
                        .desired_width(170.0)
                        .margin(egui::Margin::symmetric(10, 7)),
                );
                ui.label(
                    RichText::new(icons::MAGNIFYING_GLASS)
                        .font(theme::icon(17.0))
                        .color(muted()),
                );
            });
        });
    }

    fn empty_library(&mut self, ui: &mut Ui, no_clip_at_all: bool) {
        let content = Rect::from_center_size(rest_of_page(ui).center(), vec2(460.0, 170.0));
        ui.scope_builder(
            UiBuilder::new()
                .max_rect(content)
                .layout(Layout::top_down(Align::Center)),
            |ui| {
                ui.label(
                    RichText::new(icons_fill::FILM_STRIP)
                        .font(theme::icon_fill(44.0))
                        .color(line()),
                );
                ui.add_space(6.0);
                if !no_clip_at_all {
                    ui.label(RichText::new("Aucun clip ne correspond").font(theme::display(20.0)));
                    if widgets::button(ui, None, "Effacer les filtres").clicked() {
                        self.clips_ui.search.clear();
                        self.clips_ui.game = None;
                        self.clips_ui.favorites_only = false;
                    }
                    return;
                }
                ui.label(RichText::new("Les clips arriveront ici").font(theme::display(20.0)));
                let how = if self.status.state == State::Waiting {
                    "Lancer un jeu : le tampon démarre tout seul.".to_owned()
                } else if self.replay_on {
                    format!(
                        "Appuyer sur {} pour garder les dernières {}.",
                        self.config.capture.hotkey,
                        widgets::format_duration(self.config.capture.duration_secs)
                    )
                } else {
                    "Activer le tampon, puis clipper quand il se passe quelque chose.".to_owned()
                };
                ui.label(RichText::new(how).color(muted()));
                if !self.replay_on {
                    ui.add_space(8.0);
                    if widgets::button(ui, None, "Activer le tampon").clicked() {
                        self.set_replay(true);
                    }
                }
            },
        );
    }

    fn clip_grid(&mut self, ui: &mut Ui, clips: &[&Clip]) -> Option<ClipAction> {
        let available = ui.available_width();
        let columns = ((available + CARD_GAP) / (CARD_MIN + CARD_GAP))
            .floor()
            .max(1.0);
        let width = ((available - CARD_GAP * (columns - 1.0)) / columns).floor();
        let picture = (width * 9.0 / 16.0).round();
        let mut action = None;
        for row in clips.chunks(columns as usize) {
            ui.horizontal(|ui| {
                for clip in row {
                    let size = vec2(width, picture + CARD_FOOTER);
                    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
                    if ui.is_rect_visible(rect) {
                        let done = self.clip_card(ui, rect, picture, response, clip);
                        action = action.take().or(done);
                    }
                }
            });
            ui.add_space(CARD_GAP);
        }
        action
    }

    fn clip_card(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        picture: f32,
        response: Response,
        clip: &Clip,
    ) -> Option<ClipAction> {
        response.widget_info(|| WidgetInfo::labeled(Role::Button, true, &clip.title));
        let hovered = response.contains_pointer();
        let hover = ui.ctx().animate_bool(response.id, hovered);
        ui.painter()
            .rect_filled(rect, RADIUS, theme::mix(surface(), raised(), hover));
        let image = Rect::from_min_size(rect.min, vec2(rect.width(), picture));
        self.clip_picture(ui, image, top_corners(12), clip, hover);
        play_mark(ui, image.center(), hover);
        badge(
            ui,
            image.right_bottom() - vec2(8.0, 8.0),
            &format_clock(clip.seconds),
        );
        widgets::focus_ring(ui, &response, rect, RADIUS);

        let mut action = None;
        let footer = Rect::from_min_max(pos2(rect.left(), image.bottom()), rect.max)
            .shrink2(vec2(12.0, 8.0));
        let mut child = ui.new_child(
            UiBuilder::new()
                .id_salt(&clip.path)
                .max_rect(footer)
                .layout(Layout::top_down(Align::Min)),
        );
        let ui = &mut child;
        ui.spacing_mut().item_spacing = vec2(2.0, 2.0);
        if let Some(done) = self.clip_title(ui, clip, footer.width()) {
            return done;
        }
        if hover > 0.5 {
            ui.horizontal(|ui| action = self.clip_buttons(ui, clip));
        } else {
            let detail = format!(
                "{:02}:{:02} · {} · {}",
                clip.modified.hour,
                clip.modified.minute,
                picture_format(clip),
                format_bytes(clip.bytes)
            );
            ui.label(RichText::new(detail).font(theme::text(12.5)).color(muted()));
        }
        // Une étoile acquise reste visible sans survol.
        if hover <= 0.5 && self.is_favorite(clip) {
            ui.painter().text(
                footer.right_bottom() + vec2(-4.0, -9.0),
                Align2::CENTER_CENTER,
                icons_fill::STAR,
                theme::icon_fill(15.0),
                accent(),
            );
        }
        if response.clicked() {
            action = action.or_else(|| Some(ClipAction::Open(clip.path.clone())));
        }
        action
    }

    fn clip_list(&mut self, ui: &mut Ui, clips: &[&Clip]) -> Option<ClipAction> {
        let mut action = None;
        for clip in clips {
            let size = vec2(ui.available_width(), ROW_HEIGHT);
            let (rect, response) = ui.allocate_exact_size(size, Sense::click());
            ui.add_space(6.0);
            if !ui.is_rect_visible(rect) {
                continue;
            }
            response.widget_info(|| WidgetInfo::labeled(Role::Button, true, &clip.title));
            let hover = ui
                .ctx()
                .animate_bool(response.id, response.contains_pointer());
            ui.painter()
                .rect_filled(rect, RADIUS, theme::mix(surface(), raised(), hover));
            let image = Rect::from_min_size(rect.min, vec2(ROW_HEIGHT * 16.0 / 9.0, ROW_HEIGHT));
            self.clip_picture(ui, image, left_corners(12), clip, hover);
            play_mark(ui, image.center(), hover);
            widgets::focus_ring(ui, &response, rect, RADIUS);

            const BUTTONS: f32 = 150.0;
            let text = Rect::from_min_max(
                pos2(image.right() + 16.0, rect.top() + 16.0),
                pos2(rect.right() - BUTTONS - 16.0, rect.bottom() - 12.0),
            );
            let mut child = ui.new_child(
                UiBuilder::new()
                    .id_salt(&clip.path)
                    .max_rect(text)
                    .layout(Layout::top_down(Align::Min)),
            );
            child.spacing_mut().item_spacing.y = 4.0;
            if let Some(done) = self.clip_title(&mut child, clip, text.width()) {
                action = action.take().or(done);
                continue;
            }
            let detail = format!(
                "{:02}:{:02} · {} · {} · {}",
                clip.modified.hour,
                clip.modified.minute,
                format_clock(clip.seconds),
                picture_format(clip),
                format_bytes(clip.bytes)
            );
            child.label(RichText::new(detail).font(theme::text(12.5)).color(muted()));

            let buttons = Rect::from_min_max(
                pos2(rect.right() - BUTTONS - 8.0, rect.top()),
                pos2(rect.right() - 12.0, rect.bottom()),
            );
            let mut child = ui.new_child(
                UiBuilder::new()
                    .id_salt((&clip.path, "actions"))
                    .max_rect(buttons)
                    .layout(Layout::left_to_right(Align::Center)),
            );
            child.spacing_mut().item_spacing.x = 2.0;
            let mut done = self.clip_buttons(&mut child, clip);
            if response.clicked() {
                done = done.or_else(|| Some(ClipAction::Open(clip.path.clone())));
            }
            action = action.take().or(done);
        }
        action
    }

    /// Titre, ou champ de saisie si le clip est en cours de renommage. Dans ce second cas,
    /// rend `Some` pour que l'appelant n'affiche rien d'autre.
    fn clip_title(&mut self, ui: &mut Ui, clip: &Clip, width: f32) -> Option<Option<ClipAction>> {
        if let Some((path, title)) = &mut self.clips_ui.renaming
            && *path == clip.path
        {
            let edit = ui.add(egui::TextEdit::singleline(title).desired_width(width));
            if edit.lost_focus() {
                let cancelled = ui.input(|i| i.key_pressed(egui::Key::Escape));
                let unchanged = *title == clip.heading();
                return Some(Some(if cancelled || unchanged {
                    ClipAction::CancelRename
                } else {
                    ClipAction::FinishRename(path.clone(), title.clone())
                }));
            }
            if !edit.has_focus() {
                edit.request_focus();
            }
            return Some(None);
        }
        let galley = widgets::elided(ui, &clip.heading(), theme::strong(14.0), TEXT, width);
        ui.label(galley);
        None
    }

    fn clip_buttons(&self, ui: &mut Ui, clip: &Clip) -> Option<ClipAction> {
        let path = || clip.path.clone();
        let mut action = None;
        let (glyph, font, color) = star_style(self.is_favorite(clip));
        if widgets::icon_button_styled(ui, glyph, font, color, "Favori").clicked() {
            action = Some(ClipAction::Star(path()));
        }
        if widgets::icon_button(ui, icons::PENCIL_SIMPLE, "Renommer").clicked() {
            action = Some(ClipAction::StartRename(path(), clip.heading().into_owned()));
        }
        if widgets::icon_button(ui, icons::ARROW_SQUARE_OUT, "Montrer dans l'explorateur").clicked()
        {
            action = Some(ClipAction::Reveal(path()));
        }
        if widgets::icon_button(ui, icons::TRASH, "Mettre à la corbeille").clicked() {
            action = Some(ClipAction::Trash(path()));
        }
        action
    }

    fn clip_picture(
        &mut self,
        ui: &Ui,
        rect: Rect,
        corners: CornerRadius,
        clip: &Clip,
        hover: f32,
    ) {
        ui.painter().rect_filled(rect, corners, sunken());
        let library = &self.library;
        let texture = self
            .pictures
            .get(&clip.path, |path| library.request_thumbnail(path));
        let Some(texture) = texture else {
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                icons_fill::FILM_STRIP,
                theme::icon_fill(24.0),
                theme::alpha(line(), 1.0 - hover),
            );
            return;
        };
        // Recadre pour remplir, avec un léger zoom au survol.
        let size = texture.resolution_vec2();
        let (target, source) = (rect.width() / rect.height(), size.x / size.y);
        let mut half = if source > target {
            vec2(0.5 * target / source, 0.5)
        } else {
            vec2(0.5, 0.5 * source / target)
        };
        half *= 1.0 - 0.04 * hover;
        let uv = Rect::from_center_size(pos2(0.5, 0.5), half * 2.0);
        egui::Image::from_texture((texture.id(), rect.size()))
            .uv(uv)
            .corner_radius(corners)
            .tint(theme::mix(Color32::WHITE, Color32::from_gray(150), hover))
            .paint_at(ui, rect);
    }
}

fn star_style(starred: bool) -> (&'static str, egui::FontId, Color32) {
    if starred {
        (icons_fill::STAR, theme::icon_fill(18.0), accent())
    } else {
        (icons::STAR, theme::icon(18.0), muted())
    }
}

fn picture_format(clip: &Clip) -> String {
    if clip.height == 0 {
        "Format inconnu".to_owned()
    } else {
        format!("{}p {} i/s", clip.height, clip.fps)
    }
}

fn play_mark(ui: &Ui, center: egui::Pos2, hover: f32) {
    if hover <= 0.0 {
        return;
    }
    ui.painter()
        .circle_filled(center, 17.0 + 4.0 * hover, theme::alpha(accent(), hover));
    ui.painter().text(
        center + vec2(1.0, 0.0),
        Align2::CENTER_CENTER,
        icons_fill::PLAY,
        theme::icon_fill(18.0),
        theme::alpha(ON_ACCENT, hover),
    );
}

fn badge(ui: &Ui, corner: egui::Pos2, text: &str) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), theme::digits(14.0), TEXT);
    let size = galley.size() + vec2(14.0, 6.0);
    let rect = Rect::from_min_size(corner - size, size);
    ui.painter()
        .rect_filled(rect, 6.0, theme::alpha(sunken(), 0.88));
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, TEXT);
}

fn top_corners(radius: u8) -> CornerRadius {
    CornerRadius {
        nw: radius,
        ne: radius,
        sw: 0,
        se: 0,
    }
}

fn left_corners(radius: u8) -> CornerRadius {
    CornerRadius {
        nw: radius,
        sw: radius,
        ne: 0,
        se: 0,
    }
}
