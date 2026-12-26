//! Lecteur et éditeur de clips : la vidéo, sa frise, la coupe et le volume de chaque piste.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, CursorIcon, Frame, Key, Layout, Mesh, Modifiers,
    Rect, Role, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, UiBuilder,
    ViewportCommand, WidgetInfo, pos2, vec2,
};

use super::App;
use super::theme::{self, icons, icons_fill, *};
use super::widgets::{self, format_bytes, format_clock};
use crate::config::ChannelId;
use crate::library::{Clip, LocalTime};
use crate::media::cut::{self, Cut};
use crate::media::player::{Event, Info, Player, STRIP, Survey};
use crate::media::{MIX_NAME, OTHERS_NAME};
use crate::system::{self, TICKS_PER_SECOND};

const INFO_HEIGHT: f32 = 52.0;
const TRANSPORT_HEIGHT: f32 = 60.0;
const RULER_HEIGHT: f32 = 24.0;
const CLIP_HEIGHT: f32 = 48.0;
const LABELS_WIDTH: f32 = 262.0;
const MARGIN: f32 = 20.0;
const GAP: f32 = 5.0;
/// Coupe la plus courte acceptée.
const MIN_LENGTH: i64 = TICKS_PER_SECOND / 4;
const MAX_GAIN: f32 = 2.0;
/// En plein écran, les commandes s'effacent après ce délai sans bouger la souris.
const CONTROLS_DELAY: Duration = Duration::from_millis(2500);

/// Un volume de piste, tel que réglé dans l'éditeur.
#[derive(Clone, Copy)]
struct Fader {
    gain: f32,
    muted: bool,
}

impl Fader {
    fn applied(self) -> f32 {
        if self.muted { 0.0 } else { self.gain }
    }
}

pub(super) struct Editor {
    clip: Clip,
    player: Player,
    picture: Option<TextureHandle>,
    strip: Vec<Option<TextureHandle>>,
    /// Bornes de la coupe. `None` tant que rien n'est coupé de ce côté.
    from: Option<i64>,
    to: Option<i64>,
    faders: Vec<Fader>,
    silent: bool,
    /// Vrai si la lecture doit reprendre une fois la tête de lecture relâchée.
    resume: bool,
    /// Position avant de saisir une poignée : la poignée s'y aimante.
    anchor: i64,
    last_position: i64,
    fullscreen: bool,
    last_move: Instant,
}

/// Coupe en cours d'écriture. Elle continue même si l'on ferme l'éditeur.
pub(super) struct CutJob {
    /// De 0 à 100.
    progress: Arc<AtomicU32>,
    cancelled: Arc<AtomicBool>,
    result: Receiver<anyhow::Result<PathBuf>>,
    thread: JoinHandle<()>,
}

impl CutJob {
    /// Abandonne la coupe et attend que son fichier provisoire soit effacé.
    pub(super) fn cancel(self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let _ = self.thread.join();
    }
}

/// Ce que l'utilisateur vient de demander ; appliqué une fois l'image dessinée.
enum Action {
    Close,
    Show(PathBuf),
    SaveCut,
    Snapshot,
    Copy,
    Reveal,
    OpenElsewhere,
    Trash,
}

impl Editor {
    fn new(clip: Clip, volume: f32, ctx: &egui::Context) -> Self {
        let ctx = ctx.clone();
        let player = Player::open(&clip.path, volume, move || ctx.request_repaint());
        player.play();
        Self {
            clip,
            player,
            picture: None,
            strip: vec![None; STRIP],
            from: None,
            to: None,
            faders: Vec::new(),
            silent: false,
            resume: false,
            anchor: 0,
            last_position: 0,
            fullscreen: false,
            last_move: Instant::now(),
        }
    }

    fn range(&self, info: &Info) -> (i64, i64) {
        (self.from.unwrap_or(0), self.to.unwrap_or(info.duration))
    }

    fn gains(&self) -> Vec<f32> {
        self.faders.iter().map(|f| f.applied()).collect()
    }

    fn is_edited(&self) -> bool {
        self.from.is_some() || self.to.is_some() || self.faders.iter().any(|f| f.applied() != 1.0)
    }

    /// Place le début ou la fin de la coupe sur une image, sans croiser l'autre borne.
    fn set_from(&mut self, info: &Info, ticks: i64) {
        let limit = self.to.unwrap_or(info.duration) - MIN_LENGTH;
        let ticks = nearest(&info.frames, ticks.min(limit));
        self.from = (ticks > 0).then_some(ticks);
    }

    fn set_to(&mut self, info: &Info, ticks: i64) {
        let limit = self.from.unwrap_or(0) + MIN_LENGTH;
        let near_end = info.duration - TICKS_PER_SECOND / 100;
        self.to = (ticks < near_end).then(|| nearest(&info.frames, ticks.max(limit)));
    }

    pub(super) fn pause(&self) {
        self.player.pause();
    }

    fn toggle_play(&mut self, info: &Info) {
        if self.player.is_playing() {
            self.player.pause();
            return;
        }
        let (from, to) = self.range(info);
        let position = self.player.position();
        let at_end = position >= last_before(&info.frames, info.duration)
            || position == last_before(&info.frames, to);
        if at_end {
            self.player.seek(from);
        }
        self.player.play();
    }

    /// S'arrête à la fin de la coupe, quand la lecture y arrive d'elle-même.
    fn stop_at_the_end(&mut self, info: &Info) {
        let position = self.player.position();
        if let Some(to) = self.to
            && self.player.is_playing()
            && self.last_position < to
            && (to..to + TICKS_PER_SECOND / 2).contains(&position)
        {
            self.player.pause();
            self.player.seek(last_before(&info.frames, to));
        }
        self.last_position = self.player.position();
    }

    fn receive_pictures(&mut self, ctx: &egui::Context, info: &Info) {
        if let Some(picture) = self.player.take_picture() {
            let size = [picture.width as usize, picture.height as usize];
            let image = ColorImage::from_rgba_premultiplied(size, &picture.rgba);
            match &mut self.picture {
                Some(texture) => texture.set(image, TextureOptions::LINEAR),
                None => {
                    self.picture = Some(ctx.load_texture("video", image, TextureOptions::LINEAR));
                }
            }
        }
        for (index, picture) in info.survey.strip.lock().drain(..) {
            let size = [picture.width as usize, picture.height as usize];
            let image = ColorImage::from_rgba_premultiplied(size, &picture.rgba);
            let texture = ctx.load_texture("pellicule", image, TextureOptions::LINEAR);
            if let Some(slot) = self.strip.get_mut(index) {
                *slot = Some(texture);
            }
        }
    }

    fn shortcuts(&mut self, ui: &Ui, info: &Info) -> Option<Action> {
        // Un contrôle sélectionné au clavier garde ses propres touches.
        if ui.memory(|m| m.focused().is_some()) || egui::Popup::is_any_open(ui.ctx()) {
            return None;
        }
        let pressed = |modifiers, key| ui.input_mut(|i| i.consume_key(modifiers, key));
        let second = TICKS_PER_SECOND;
        let position = self.player.position();
        let (from, to) = self.range(info);
        if pressed(Modifiers::NONE, Key::Space) {
            self.toggle_play(info);
        }
        for (key, way) in [(Key::ArrowLeft, -1), (Key::ArrowRight, 1)] {
            if pressed(Modifiers::SHIFT, key) {
                self.player.seek(position + 5 * second * way);
            } else if pressed(Modifiers::NONE, key) {
                self.player.step(way as isize);
            }
        }
        if pressed(Modifiers::NONE, Key::Home) {
            self.player.seek(from);
        }
        if pressed(Modifiers::NONE, Key::End) {
            self.player.seek(last_before(&info.frames, to));
        }
        if pressed(Modifiers::NONE, Key::I) {
            self.set_from(info, position);
        }
        if pressed(Modifiers::NONE, Key::O) {
            self.set_to(info, position);
        }
        if pressed(Modifiers::NONE, Key::M) {
            self.silent = !self.silent;
        }
        if pressed(Modifiers::NONE, Key::F) {
            self.set_fullscreen(ui.ctx(), !self.fullscreen);
        }
        if pressed(Modifiers::NONE, Key::Escape) {
            if !self.fullscreen {
                return Some(Action::Close);
            }
            self.set_fullscreen(ui.ctx(), false);
        }
        None
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        self.fullscreen = on;
        self.last_move = Instant::now();
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(on));
    }

    /// Déplace la tête de lecture à la souris ; la lecture reprend au relâchement.
    fn scrub(&mut self, response: &egui::Response, info: &Info, lane: Rect) {
        if response.drag_started() || response.clicked() {
            self.resume = self.player.is_playing();
            self.player.pause();
        }
        if let Some(pointer) = response.interact_pointer_pos()
            && (response.dragged() || response.clicked())
        {
            let ticks = nearest(&info.frames, time_at(pointer.x, lane, info.duration));
            if ticks != self.player.position() {
                self.player.seek(ticks);
            }
        }
        if (response.drag_stopped() || response.clicked()) && self.resume {
            self.player.play();
        }
    }

    fn video(&mut self, ui: &mut Ui, rect: Rect, info: Option<&Info>) {
        let response = ui.interact(rect, ui.scope_id().with("video"), Sense::click());
        response.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Vidéo"));
        let Some(info) = info else { return };
        let size = vec2(info.width as f32, info.height as f32);
        let scale = (rect.width() / size.x).min(rect.height() / size.y);
        let shown = Rect::from_center_size(rect.center(), size * scale);
        let pixels = shown.size() * ui.ctx().pixels_per_point();
        self.player
            .set_view((pixels.x.round() as u32, pixels.y.round() as u32));
        if let Some(texture) = &self.picture {
            egui::Image::from_texture((texture.id(), shown.size())).paint_at(ui, shown);
        }
        if response.clicked() {
            self.toggle_play(info);
        }
        if response.double_clicked() {
            self.set_fullscreen(ui.ctx(), !self.fullscreen);
        }
    }

    fn times(&self, ui: &Ui, rect: Rect, info: &Info) {
        let now = ui.painter().text(
            rect.left_center(),
            Align2::LEFT_CENTER,
            format_precise(self.player.position()),
            theme::digits(22.0),
            TEXT,
        );
        ui.painter().text(
            pos2(now.right() + 7.0, rect.center().y + 1.0),
            Align2::LEFT_CENTER,
            format!("/ {}", format_precise(info.duration)),
            theme::digits(16.0),
            faint(),
        );
    }

    fn controls(&mut self, ui: &mut Ui, info: &Info, volume: &mut f32) -> Option<Action> {
        const SPACING: f32 = 4.0;
        let mut action = None;
        ui.spacing_mut().item_spacing.x = SPACING;
        let (from, to) = self.range(info);
        if widgets::icon_button(ui, icons::CAMERA, "Enregistrer cette image").clicked() {
            action = Some(Action::Snapshot);
        }
        if widgets::icon_button(ui, icons::SKIP_BACK, "Aller au début (Origine)").clicked() {
            self.player.seek(from);
        }
        if widgets::icon_button(ui, icons::CARET_LEFT, "Image précédente (←)").clicked() {
            self.player.step(-1);
        }
        ui.add_space(4.0);
        if play_button(ui, self.player.is_playing()).clicked() {
            self.toggle_play(info);
        }
        ui.add_space(4.0);
        if widgets::icon_button(ui, icons::CARET_RIGHT, "Image suivante (→)").clicked() {
            self.player.step(1);
        }
        if widgets::icon_button(ui, icons::SKIP_FORWARD, "Aller à la fin (Fin)").clicked() {
            self.player.seek(last_before(&info.frames, to));
        }
        let (glyph, tooltip) = if self.fullscreen {
            (icons::CORNERS_IN, "Quitter le plein écran (F)")
        } else {
            (icons::CORNERS_OUT, "Plein écran (F)")
        };
        if widgets::icon_button(ui, glyph, tooltip).clicked() {
            self.set_fullscreen(ui.ctx(), !self.fullscreen);
        }
        ui.add_space(6.0);
        let (glyph, tooltip) = if self.silent {
            (icons::SPEAKER_SLASH, "Rétablir le son (M)")
        } else {
            (icons::SPEAKER_HIGH, "Couper le son (M)")
        };
        if widgets::icon_button(ui, glyph, tooltip).clicked() {
            self.silent = !self.silent;
        }
        let shade = if self.silent { faint() } else { TEXT };
        if widgets::slider(ui, 74.0, volume, 1.0, shade, "Volume de lecture").changed() {
            self.silent = false;
        }
        self.player
            .set_volume(if self.silent { 0.0 } else { *volume });
        action
    }

    /// Règle, pellicule avec ses poignées, puis une bande par piste audio.
    fn timeline(&mut self, ui: &mut Ui, rect: Rect, info: &Info, tracks: &[Label], row: f32) {
        let lane_left = rect.left() + MARGIN + LABELS_WIDTH;
        let lanes = Rect::from_min_max(
            pos2(lane_left, rect.top()),
            pos2(rect.right() - MARGIN, rect.bottom()),
        );
        let ruler = Rect::from_min_size(lanes.min, vec2(lanes.width(), RULER_HEIGHT));
        let film = Rect::from_min_size(ruler.left_bottom(), vec2(lanes.width(), CLIP_HEIGHT));
        let bottom = film.bottom() + tracks.len() as f32 * (row + GAP);

        let surface = Rect::from_min_max(lanes.min, pos2(lanes.right(), bottom));
        let id = ui.scope_id().with("frise");
        let response = ui.interact(surface, id, Sense::click_and_drag());
        response.widget_info(|| {
            let seconds = self.player.position() as f64 / TICKS_PER_SECOND as f64;
            WidgetInfo::slider(true, seconds, "Position de lecture")
        });
        self.scrub(&response, info, lanes);

        draw_ruler(ui, ruler, info.duration);
        self.draw_film(ui, film);
        self.film_label(ui, film, info);
        for (index, label) in tracks.iter().enumerate() {
            let top = film.bottom() + GAP + index as f32 * (row + GAP);
            let lane = Rect::from_min_size(pos2(lanes.left(), top), vec2(lanes.width(), row));
            self.draw_wave(ui, lane, info, index, label.color);
            let left = pos2(rect.left() + MARGIN, top);
            let cell = Rect::from_min_size(left, vec2(LABELS_WIDTH - 14.0, row));
            self.track_label(ui, cell, index, label);
        }
        self.player.set_gains(&self.gains());

        // Ce qui sera coupé s'efface.
        let (from, to) = self.range(info);
        let x = |ticks| x_at(ticks, lanes, info.duration);
        let shade = theme::alpha(bg(), 0.78);
        for (left, right) in [(lanes.left(), x(from)), (x(to), lanes.right())] {
            if right > left {
                let hidden = Rect::from_min_max(pos2(left, film.top()), pos2(right, bottom));
                ui.painter().rect_filled(hidden, 0.0, shade);
            }
        }
        let kept = Rect::from_min_max(pos2(x(from), film.top()), pos2(x(to), film.bottom()));
        let edge = Stroke::new(2.0, accent());
        ui.painter()
            .rect_stroke(kept, 6.0, edge, StrokeKind::Inside);
        self.handle(ui, kept, info, lanes, true);
        self.handle(ui, kept, info, lanes, false);

        let head = x(self.player.position());
        let line = Rect::from_min_max(
            pos2(head - 1.0, ruler.bottom() - 6.0),
            pos2(head + 1.0, bottom),
        );
        ui.painter().rect_filled(line, 0.0, TEXT);
        let top = ruler.bottom() - 8.0;
        let marker = vec![
            pos2(head - 6.0, top - 6.0),
            pos2(head + 6.0, top - 6.0),
            pos2(head + 6.0, top),
            pos2(head, top + 6.0),
            pos2(head - 6.0, top),
        ];
        ui.painter()
            .add(egui::Shape::convex_polygon(marker, TEXT, Stroke::NONE));
    }

    fn handle(&mut self, ui: &mut Ui, kept: Rect, info: &Info, lane: Rect, start: bool) {
        const WIDTH: f32 = 11.0;
        let (name, left) = if start {
            ("Début de la coupe", kept.left())
        } else {
            ("Fin de la coupe", kept.right() - WIDTH)
        };
        let grip = Rect::from_min_size(pos2(left, kept.top()), vec2(WIDTH, kept.height()));
        let hit = grip.expand2(vec2(5.0, 0.0));
        let response = ui
            .interact(
                hit,
                ui.scope_id().with(name),
                Sense::drag() | Sense::focusable_noninteractive(),
            )
            .on_hover_cursor(CursorIcon::ResizeHorizontal);
        let bound = |editor: &Self| {
            let (from, to) = editor.range(info);
            if start { from } else { to }
        };
        let mut wanted = None;
        if response.drag_started() {
            self.anchor = self.player.position();
            self.player.pause();
        }
        if response.dragged()
            && let Some(pointer) = response.interact_pointer_pos()
        {
            let near = (pointer.x - x_at(self.anchor, lane, info.duration)).abs() < 7.0;
            wanted = Some(if near {
                self.anchor
            } else {
                time_at(pointer.x, lane, info.duration)
            });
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
                i.num_presses(Key::ArrowRight) as i64 - i.num_presses(Key::ArrowLeft) as i64
            });
            if step != 0 {
                let frame = (TICKS_PER_SECOND as f64 / info.fps.max(1.0)) as i64;
                wanted = Some(bound(self) + step * frame);
            }
        }
        if let Some(ticks) = wanted {
            let before = bound(self);
            if start {
                self.set_from(info, ticks);
            } else {
                self.set_to(info, ticks);
            }
            let after = bound(self);
            if after != before {
                // L'image suit la poignée : on voit où l'on coupe.
                let shown = if start {
                    after
                } else {
                    last_before(&info.frames, after)
                };
                self.player.seek(shown);
            }
        }
        response.widget_info(|| {
            WidgetInfo::slider(true, bound(self) as f64 / TICKS_PER_SECOND as f64, name)
        });
        let hover = ui
            .ctx()
            .animate_bool(response.id, response.hovered() || response.dragged());
        ui.painter().rect_filled(
            grip,
            5.0,
            theme::mix(accent(), Color32::WHITE, hover * 0.35),
        );
        let notch = Rect::from_center_size(grip.center(), vec2(2.0, 16.0));
        ui.painter().rect_filled(notch, 1.0, ON_ACCENT);
        widgets::focus_ring(ui, &response, grip, 5.0);
    }

    fn draw_film(&self, ui: &Ui, film: Rect) {
        ui.painter().rect_filled(film, 6.0, sunken());
        let width = film.width() / STRIP as f32;
        for (index, texture) in self.strip.iter().enumerate() {
            let Some(texture) = texture else { continue };
            let left = film.left() + index as f32 * width;
            let cell = Rect::from_min_size(pos2(left, film.top()), vec2(width, film.height()));
            let size = texture.resolution_vec2();
            let (target, source) = (cell.width() / cell.height(), size.x / size.y);
            let part = if source > target {
                vec2(target / source, 1.0)
            } else {
                vec2(1.0, source / target)
            };
            let uv = Rect::from_center_size(pos2(0.5, 0.5), part);
            ui.painter()
                .image(texture.id(), cell, uv, Color32::from_gray(215));
        }
    }

    fn film_label(&mut self, ui: &mut Ui, film: Rect, info: &Info) {
        let left = film.left() - LABELS_WIDTH;
        let cell = Rect::from_min_max(
            pos2(left, film.top()),
            pos2(film.left() - 14.0, film.bottom()),
        );
        let (from, to) = self.range(info);
        let trimmed = self.from.is_some() || self.to.is_some();
        let (title, detail) = if trimmed {
            ("Coupe", format_precise(to - from))
        } else {
            ("Clip entier", "Tirer les poignées pour couper".to_owned())
        };
        let painter = ui.painter();
        painter.text(
            cell.left_top() + vec2(4.0, 6.0),
            Align2::LEFT_TOP,
            title,
            theme::display(15.0),
            if trimmed { accent() } else { TEXT },
        );
        let font = if trimmed {
            theme::digits(14.0)
        } else {
            theme::text(12.0)
        };
        painter.text(
            cell.left_bottom() + vec2(4.0, -5.0),
            Align2::LEFT_BOTTOM,
            detail,
            font,
            muted(),
        );
        if trimmed {
            let corner = pos2(cell.right() - 32.0, cell.center().y - 16.0);
            let place = Rect::from_min_size(corner, vec2(32.0, 32.0));
            ui.scope_builder(UiBuilder::new().max_rect(place), |ui| {
                let undo = icons::ARROW_COUNTER_CLOCKWISE;
                if widgets::icon_button(ui, undo, "Reprendre le clip entier").clicked() {
                    self.from = None;
                    self.to = None;
                }
            });
        }
    }

    fn draw_wave(&self, ui: &Ui, lane: Rect, info: &Info, index: usize, color: Color32) {
        const STEP: f32 = 2.0;
        let gain = self.faders.get(index).map_or(1.0, |f| f.applied());
        let color = if gain > 0.0 { color } else { faint() };
        ui.painter()
            .rect_filled(lane, 5.0, theme::mix(sunken(), color, 0.16));
        let Some(peaks) = info.survey.peaks.get(index) else {
            return;
        };
        let peaks = peaks.lock();
        let mut mesh = Mesh::default();
        let count = (lane.width() / STEP) as usize;
        let tint = theme::alpha(color, if gain > 0.0 { 0.95 } else { 0.4 });
        for column in 0..count {
            let x = lane.left() + column as f32 * STEP;
            let from = time_at(x, lane, info.duration);
            let to = time_at(x + STEP, lane, info.duration);
            let peak = Survey::peak(&peaks, from, to);
            // Une voix normale plafonne vers 0,2 : la racine la rend lisible.
            let level = (peak * gain.max(0.15)).min(1.0).sqrt();
            let half = (level * (lane.height() / 2.0 - 3.0)).max(0.5);
            let bar = Rect::from_min_max(
                pos2(x, lane.center().y - half),
                pos2(x + STEP, lane.center().y + half),
            );
            mesh.add_colored_rect(bar, tint);
        }
        ui.painter().add(mesh);
    }

    fn track_label(&mut self, ui: &mut Ui, cell: Rect, index: usize, label: &Label) {
        let Some(fader) = self.faders.get_mut(index) else {
            return;
        };
        ui.scope_builder(
            UiBuilder::new()
                .id_salt(("piste", index))
                .max_rect(cell)
                .layout(Layout::left_to_right(Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (glyph, tooltip) = if fader.muted {
                    (icons::SPEAKER_SLASH, format!("Rétablir {}", label.name))
                } else {
                    (icons::SPEAKER_HIGH, format!("Couper {}", label.name))
                };
                let color = if fader.muted { faint() } else { label.color };
                let font = theme::icon(17.0);
                if widgets::icon_button_styled(ui, glyph, font, color, &tooltip).clicked() {
                    fader.muted = !fader.muted;
                }
                let name = widgets::elided(ui, &label.name, theme::strong(13.5), color, 66.0);
                let (place, _) = ui.allocate_exact_size(vec2(66.0, 20.0), Sense::hover());
                let at = place.left_center() - vec2(0.0, name.size().y / 2.0);
                ui.painter().galley(at, name, color);
                let title = format!("Volume {}", label.name);
                if widgets::slider(ui, 82.0, &mut fader.gain, MAX_GAIN, color, &title).changed() {
                    fader.muted = false;
                }
                let percent = format!("{:.0} %", fader.applied() * 100.0);
                let (place, _) = ui.allocate_exact_size(vec2(40.0, 20.0), Sense::hover());
                ui.painter().text(
                    place.right_center(),
                    Align2::RIGHT_CENTER,
                    percent,
                    theme::digits(13.0),
                    muted(),
                );
            },
        );
    }
}

/// Nom et couleur d'une piste, repris du canal du même nom.
struct Label {
    name: String,
    color: Color32,
}

impl App {
    pub(super) fn open_clip(&mut self, ctx: &egui::Context, path: &Path) {
        // Le lecteur intégré décode avec Windows ; ailleurs, celui du bureau prend le relais.
        if cfg!(not(windows)) {
            self.library.open(path);
            return;
        }
        let known = self.clips.iter().flatten().find(|c| c.path == path);
        let clip = known.cloned().unwrap_or_else(|| Clip::at(path));
        let fullscreen = self.editor.as_ref().is_some_and(|e| e.fullscreen);
        let mut editor = Editor::new(clip, self.config.player_volume, ctx);
        editor.fullscreen = fullscreen;
        self.editor = Some(editor);
    }

    fn track_labels(&self, info: &Info) -> Vec<Label> {
        let channel = |name: &str| self.config.channels.iter().find(|c| c.name == name);
        info.tracks
            .iter()
            .enumerate()
            .map(|(index, name)| match channel(name) {
                Some(channel) => Label {
                    name: name.clone(),
                    color: theme::channel_color(channel.id),
                },
                None if name == OTHERS_NAME => Label {
                    name: name.clone(),
                    color: muted(),
                },
                // Une piste d'un autre logiciel porte souvent un nom technique.
                None if name.is_empty() || name.contains("Handler") || name == MIX_NAME => Label {
                    name: match info.tracks.len() {
                        1 => "Son".to_owned(),
                        _ => format!("Piste {}", index + 1),
                    },
                    color: theme::channel_color(ChannelId(index as u32 + 1)),
                },
                None => Label {
                    name: name.clone(),
                    color: theme::channel_color(ChannelId(index as u32 + 6)),
                },
            })
            .collect()
    }

    pub(super) fn editor_screen(&mut self, ui: &mut Ui) {
        let Some(mut editor) = self.editor.take() else {
            return;
        };
        let action = egui::CentralPanel::default()
            .frame(Frame::new().fill(if editor.fullscreen {
                Color32::BLACK
            } else {
                background()
            }))
            .show(ui, |ui| self.editor_content(ui, &mut editor))
            .inner;
        self.editor = Some(editor);
        if let Some(action) = action {
            self.editor_action(ui.ctx(), action);
        }
    }

    fn editor_content(&mut self, ui: &mut Ui, editor: &mut Editor) -> Option<Action> {
        let full = ui.max_rect();
        let info = editor.player.info();
        let mut action = None;
        if let Some(info) = &info {
            if editor.faders.len() != info.tracks.len() {
                let fader = Fader {
                    gain: 1.0,
                    muted: false,
                };
                editor.faders = vec![fader; info.tracks.len()];
            }
            action = editor.shortcuts(ui, info);
            editor.stop_at_the_end(info);
            editor.receive_pictures(ui.ctx(), info);
        } else if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            action = Some(Action::Close);
        }
        while let Some(event) = editor.player.poll_event() {
            match event {
                Event::PictureSaved(path) => {
                    self.notify("Image enregistrée à côté du clip".into(), Some(path));
                }
                Event::Failed(reason) => self.notify_error(format!("Lecteur : {reason}")),
            }
        }
        if editor.player.is_playing() {
            ui.ctx().request_repaint();
        }

        if editor.fullscreen {
            let done = self.fullscreen_content(ui, editor, full, info.as_deref());
            return action.or(done);
        }

        let bar = Rect::from_min_size(full.min, vec2(full.width(), INFO_HEIGHT));
        action = action.or(self.info_bar(ui, editor, bar, info.as_deref()));

        let labels = info
            .as_deref()
            .map_or_else(Vec::new, |i| self.track_labels(i));
        // Beaucoup de pistes se serrent, pour laisser la place à l'image.
        let count = labels.len().max(1) as f32;
        let row = (full.height() * 0.26 / count - GAP)
            .clamp(22.0, 40.0)
            .floor();
        let timeline_height = RULER_HEIGHT + CLIP_HEIGHT + count * (row + GAP) + 14.0;
        let timeline =
            Rect::from_min_max(pos2(full.left(), full.bottom() - timeline_height), full.max);
        let transport = Rect::from_min_size(
            pos2(full.left(), timeline.top() - TRANSPORT_HEIGHT),
            vec2(full.width(), TRANSPORT_HEIGHT),
        );
        let video = Rect::from_min_max(bar.left_bottom(), transport.right_top());
        ui.painter().rect_filled(video, 0.0, sunken());

        if let Some(reason) = editor.player.failure() {
            return action.or(unreadable(ui, video, &reason));
        }
        editor.video(ui, video, info.as_deref());
        let Some(info) = info else {
            return action;
        };
        let done = self.transport(ui, editor, transport, &info);
        editor.timeline(ui, timeline, &info, &labels, row);
        action.or(done)
    }

    fn info_bar(
        &self,
        ui: &mut Ui,
        editor: &Editor,
        bar: Rect,
        info: Option<&Info>,
    ) -> Option<Action> {
        let mut action = None;
        let clip = &editor.clip;
        let (newer, older) = self.neighbours(&clip.path);
        let inside = bar.shrink2(vec2(MARGIN - 6.0, 0.0));
        ui.scope_builder(
            UiBuilder::new()
                .max_rect(inside)
                .layout(Layout::left_to_right(Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (glyph, tooltip, target) in [
                    (icons::CARET_LEFT, "Clip précédent", newer),
                    (icons::CARET_RIGHT, "Clip suivant", older),
                ] {
                    ui.add_enabled_ui(target.is_some(), |ui| {
                        if widgets::icon_button(ui, glyph, tooltip).clicked() {
                            action = target.map(Action::Show);
                        }
                    });
                }
                ui.add_space(8.0);
                let title = widgets::elided(ui, &clip.heading(), theme::display(17.0), TEXT, 280.0);
                let (place, _) = ui.allocate_exact_size(title.size(), Sense::hover());
                // Bahnschrift est dessinée un peu haut dans sa ligne.
                ui.painter().galley(place.min + vec2(0.0, 2.0), title, TEXT);
                ui.add_space(12.0);

                let when = clip.modified.day_label(&LocalTime::now());
                let mut details = vec![format!(
                    "{when}, {:02}:{:02}",
                    clip.modified.hour, clip.modified.minute
                )];
                if let Some(info) = info {
                    details.push(format!("{}p, {:.0} i/s", info.height, info.fps));
                }
                details.push(format_bytes(clip.bytes));
                for detail in details {
                    ui.label(egui::RichText::new(detail).color(muted()));
                    ui.add_space(5.0);
                    let (dot, _) = ui.allocate_exact_size(vec2(4.0, 4.0), Sense::hover());
                    ui.painter().circle_filled(dot.center(), 1.5, faint());
                    ui.add_space(5.0);
                }
                let path = clip.path.to_string_lossy();
                let room = ui.available_width() - 48.0;
                let text = widgets::elided(ui, &path, theme::text(13.5), TEXT, room);
                let (rect, response) = ui.allocate_exact_size(text.size(), Sense::click());
                response.widget_info(|| WidgetInfo::labeled(Role::Link, true, "Emplacement"));
                let color = if response.hovered() {
                    accent()
                } else {
                    muted()
                };
                ui.painter()
                    .galley_with_override_text_color(rect.min, text, color);
                widgets::focus_ring(ui, &response, rect, 3.0);
                if response
                    .on_hover_text("Montrer dans l'explorateur")
                    .clicked()
                {
                    action = Some(Action::Reveal);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::icon_button(ui, icons::X, "Fermer (Échap)").clicked() {
                        action = Some(Action::Close);
                    }
                });
            },
        );
        action
    }

    /// Clips voisins dans l'ordre affiché par la bibliothèque.
    fn neighbours(&self, path: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
        let Some(clips) = &self.clips else {
            return (None, None);
        };
        let shown = self.filtered(clips);
        let Some(index) = shown.iter().position(|c| c.path == path) else {
            return (None, None);
        };
        let at = |index: usize| shown.get(index).map(|c| c.path.clone());
        (index.checked_sub(1).and_then(at), at(index + 1))
    }

    fn transport(
        &mut self,
        ui: &mut Ui,
        editor: &mut Editor,
        rect: Rect,
        info: &Info,
    ) -> Option<Action> {
        const CONTROLS: f32 = 412.0;
        let mut action = None;
        let inside = rect.shrink2(vec2(MARGIN, 0.0));
        editor.times(ui, inside, info);

        let right = ui.scope_builder(
            UiBuilder::new()
                .max_rect(inside)
                .layout(Layout::right_to_left(Align::Center)),
            |ui| {
                action = self.clip_menu(ui);
                if widgets::button(ui, Some(icons::COPY), "Copier")
                    .on_hover_text("Copie le fichier, à coller dans Discord ou un dossier")
                    .clicked()
                {
                    action = Some(Action::Copy);
                }
                let (label, enabled) = match &self.cut {
                    Some(job) => {
                        let done = job.progress.load(Ordering::Relaxed);
                        (format!("Coupe : {done} %"), false)
                    }
                    None => ("Enregistrer la coupe".to_owned(), editor.is_edited()),
                };
                let save = widgets::primary_button(ui, icons_fill::SCISSORS, &label, enabled);
                if save.clicked() {
                    action = Some(Action::SaveCut);
                }
            },
        );
        let limit = right.response.rect.left() - 10.0 - CONTROLS;
        let left = (rect.center().x - CONTROLS / 2.0).min(limit);
        let place = Rect::from_min_size(pos2(left, rect.top()), vec2(CONTROLS, rect.height()));
        let done = ui.scope_builder(
            UiBuilder::new()
                .max_rect(place)
                .layout(Layout::left_to_right(Align::Center)),
            |ui| editor.controls(ui, info, &mut self.config.player_volume),
        );
        action.or(done.inner)
    }

    fn clip_menu(&self, ui: &mut Ui) -> Option<Action> {
        let mut action = None;
        let button = widgets::icon_button(ui, icons::DOTS_THREE_VERTICAL, "Autres actions");
        egui::Popup::menu(&button).show(|ui| {
            theme::menu(ui);
            for (label, choice) in [
                ("Montrer dans l'explorateur", Action::Reveal),
                ("Ouvrir avec le lecteur de Windows", Action::OpenElsewhere),
                ("Mettre à la corbeille", Action::Trash),
            ] {
                if ui.button(label).clicked() {
                    action = Some(choice);
                }
            }
        });
        action
    }

    fn fullscreen_content(
        &mut self,
        ui: &mut Ui,
        editor: &mut Editor,
        full: Rect,
        info: Option<&Info>,
    ) -> Option<Action> {
        if let Some(reason) = editor.player.failure() {
            return unreadable(ui, full, &reason);
        }
        editor.video(ui, full, info);
        let info = info?;
        let (moved, over_controls) = ui.input(|i| {
            let position = i.pointer.hover_pos();
            (
                i.pointer.delta() != egui::Vec2::ZERO || i.pointer.any_down(),
                position.is_some_and(|p| p.y > full.bottom() - 90.0),
            )
        });
        if moved || over_controls {
            editor.last_move = Instant::now();
        }
        let visible = editor.last_move.elapsed() < CONTROLS_DELAY;
        let shown = ui
            .ctx()
            .animate_bool(ui.scope_id().with("commandes"), visible);
        if shown == 0.0 {
            ui.ctx().set_cursor_icon(CursorIcon::None);
            return None;
        }
        let panel = Rect::from_min_max(pos2(full.left(), full.bottom() - 84.0), full.max);
        ui.scope(|ui| {
            ui.set_opacity(shown);
            ui.painter()
                .rect_filled(panel, 0.0, theme::alpha(sunken(), 0.86));
            let bar = Rect::from_min_max(
                panel.min + vec2(MARGIN, 8.0),
                pos2(panel.right() - MARGIN, panel.top() + 24.0),
            );
            let id = ui.scope_id().with("progression");
            let response = ui.interact(bar, id, Sense::click_and_drag());
            editor.scrub(&response, info, bar);
            let track = Rect::from_center_size(bar.center(), vec2(bar.width(), 4.0));
            ui.painter().rect_filled(track, 2.0, line());
            let head = x_at(editor.player.position(), bar, info.duration);
            let done = Rect::from_min_max(track.min, pos2(head, track.bottom()));
            ui.painter().rect_filled(done, 2.0, accent());
            ui.painter()
                .circle_filled(pos2(head, bar.center().y), 6.0, TEXT);

            let row = Rect::from_min_max(pos2(panel.left() + MARGIN, bar.bottom()), panel.max);
            editor.times(ui, row, info);
            let place = Rect::from_center_size(row.center(), vec2(412.0, row.height()));
            ui.scope_builder(
                UiBuilder::new()
                    .max_rect(place)
                    .layout(Layout::left_to_right(Align::Center)),
                |ui| editor.controls(ui, info, &mut self.config.player_volume),
            )
            .inner
        })
        .inner
    }

    fn editor_action(&mut self, ctx: &egui::Context, action: Action) {
        let Some(editor) = &self.editor else { return };
        let path = editor.clip.path.clone();
        match action {
            Action::Close => self.close_editor(ctx),
            Action::Show(path) => self.open_clip(ctx, &path),
            Action::SaveCut => self.save_cut(ctx),
            Action::Snapshot => {
                let time = format_precise(editor.player.position()).replace([':', ','], ".");
                let stem = format!("{} à {time}", editor.clip.title);
                let dir = path.parent().unwrap_or(Path::new("."));
                editor
                    .player
                    .save_picture(system::free_path(dir, &stem, "png"));
            }
            Action::Copy => self.library.copy(&path),
            Action::Reveal => self.library.reveal(&path),
            Action::OpenElsewhere => {
                editor.player.pause();
                self.library.open(&path);
            }
            Action::Trash => {
                let (newer, older) = self.neighbours(&path);
                match older.or(newer) {
                    Some(next) => self.open_clip(ctx, &next),
                    None => self.close_editor(ctx),
                }
                self.library.trash(&path);
            }
        }
    }

    pub(super) fn close_editor(&mut self, ctx: &egui::Context) {
        if let Some(mut editor) = self.editor.take()
            && editor.fullscreen
        {
            editor.set_fullscreen(ctx, false);
        }
    }

    fn save_cut(&mut self, ctx: &egui::Context) {
        let Some(editor) = &self.editor else { return };
        let Some(info) = editor.player.info() else {
            return;
        };
        if self.cut.is_some() {
            return;
        }
        let (from, to) = editor.range(&info);
        let cut = Cut {
            from,
            to,
            gains: editor.gains(),
        };
        let source = editor.clip.path.clone();
        let dir = source.parent().unwrap_or(Path::new("."));
        let target = system::free_path(dir, &format!("{} (coupe)", editor.clip.title), "mp4");
        let progress = Arc::new(AtomicU32::new(0));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (sender, result) = mpsc::channel();
        let (thread_progress, thread_cancelled) = (Arc::clone(&progress), Arc::clone(&cancelled));
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("coupe".into())
            .spawn(move || {
                let partial = target.with_extension("partial");
                let mut report = |done: f32| {
                    thread_progress.store((done * 100.0) as u32, Ordering::Relaxed);
                    ctx.request_repaint();
                    !thread_cancelled.load(Ordering::Relaxed)
                };
                let saved = cut::save(&source, &cut, &partial, &mut report).and_then(|()| {
                    std::fs::rename(&partial, &target).context("mise en place de la coupe")
                });
                if saved.is_err() {
                    let _ = std::fs::remove_file(&partial);
                }
                // L'application peut s'être fermée entre-temps.
                let _ = sender.send(saved.map(|()| target));
                ctx.request_repaint();
            });
        match spawned {
            Ok(thread) => {
                self.cut = Some(CutJob {
                    progress,
                    cancelled,
                    result,
                    thread,
                });
            }
            Err(e) => self.notify_error(format!("Coupe impossible : {e}")),
        }
    }

    pub(super) fn receive_cut(&mut self) {
        let Some(job) = &self.cut else { return };
        match job.result.try_recv() {
            Ok(Ok(path)) => {
                self.notify("Coupe enregistrée".into(), Some(path));
                self.rescan();
            }
            Ok(Err(e)) => self.notify_error(format!("Coupe impossible : {e:#}")),
            Err(TryRecvError::Disconnected) => {
                self.notify_error("Coupe impossible : arrêt inattendu".into());
            }
            Err(TryRecvError::Empty) => return,
        }
        self.cut = None;
    }
}

fn unreadable(ui: &mut Ui, rect: Rect, reason: &str) -> Option<Action> {
    let place = Rect::from_center_size(rect.center(), vec2(460.0, 150.0));
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(place)
            .layout(Layout::top_down(Align::Center)),
        |ui| {
            ui.label(egui::RichText::new("Lecture impossible ici").font(theme::display(20.0)));
            ui.label(egui::RichText::new(reason).color(muted()));
            ui.add_space(10.0);
            let label = "Ouvrir avec le lecteur de Windows";
            widgets::button(ui, Some(icons::ARROW_SQUARE_OUT), label)
                .clicked()
                .then_some(Action::OpenElsewhere)
        },
    )
    .inner
}

fn play_button(ui: &mut Ui, playing: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(44.0, 44.0), Sense::click());
    let (glyph, label, nudge) = if playing {
        (icons_fill::PAUSE, "Pause", 0.0)
    } else {
        (icons_fill::PLAY, "Lire", 1.5)
    };
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    let hover = ui.ctx().animate_bool(response.id, response.hovered());
    ui.painter().circle_filled(
        rect.center(),
        20.0 + hover,
        theme::mix(TEXT, accent(), hover),
    );
    ui.painter().text(
        rect.center() + vec2(nudge, 0.0),
        Align2::CENTER_CENTER,
        glyph,
        theme::icon_fill(20.0),
        ON_ACCENT,
    );
    widgets::focus_ring(ui, &response, rect, 22.0);
    response.on_hover_text(format!("{label} (Espace)"))
}

fn draw_ruler(ui: &Ui, ruler: Rect, duration: i64) {
    const STEPS: [i64; 10] = [1, 2, 5, 10, 15, 30, 60, 120, 300, 600];
    let per_second = ruler.width() as f64 * TICKS_PER_SECOND as f64 / duration as f64;
    let step = STEPS
        .into_iter()
        .find(|&s| s as f64 * per_second >= 80.0)
        .unwrap_or(1200);
    let painter = ui.painter();
    let seconds = duration / TICKS_PER_SECOND;
    for index in 0..=seconds * 5 / step {
        let x = ruler.left() + (index * step) as f32 / 5.0 * per_second as f32;
        if x > ruler.right() {
            break;
        }
        let major = index % 5 == 0;
        let height = if major { 7.0 } else { 3.0 };
        painter.vline(
            x,
            ruler.bottom() - 2.0 - height..=ruler.bottom() - 2.0,
            Stroke::new(1.0, if major { faint() } else { line() }),
        );
        // Le dernier repère n'a plus la place d'écrire son nombre.
        if major && x + 40.0 < ruler.right() {
            painter.text(
                pos2(x + 5.0, ruler.top()),
                Align2::LEFT_TOP,
                format_clock((index / 5 * step) as f64),
                theme::digits(12.5),
                faint(),
            );
        }
    }
}

fn x_at(ticks: i64, lane: Rect, duration: i64) -> f32 {
    lane.left() + (ticks as f64 / duration as f64) as f32 * lane.width()
}

fn time_at(x: f32, lane: Rect, duration: i64) -> i64 {
    let ratio = f64::from((x - lane.left()) / lane.width()).clamp(0.0, 1.0);
    (ratio * duration as f64) as i64
}

/// Instant de l'image la plus proche.
fn nearest(frames: &[i64], ticks: i64) -> i64 {
    let after = frames.partition_point(|&t| t < ticks);
    let candidates = [after.checked_sub(1), Some(after)];
    candidates
        .into_iter()
        .flatten()
        .filter_map(|i| frames.get(i).copied())
        .min_by_key(|t| (t - ticks).abs())
        .unwrap_or(0)
}

/// Dernière image visible avant cet instant.
fn last_before(frames: &[i64], ticks: i64) -> i64 {
    let count = frames.partition_point(|&t| t < ticks - 2);
    frames
        .get(count.saturating_sub(1))
        .copied()
        .unwrap_or_default()
}

/// « 2:36,40 » : au centième, pour couper à l'image près.
fn format_precise(ticks: i64) -> String {
    let hundredths = ticks.max(0) / (TICKS_PER_SECOND / 100);
    let (seconds, rest) = (hundredths / 100, hundredths % 100);
    format!("{},{rest:02}", format_clock(seconds as f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAMES: [i64; 4] = [0, 166_667, 333_333, 500_000];

    /// Fait glisser la souris d'un point à un autre, comme le ferait une vraie fenêtre.
    fn drag(ctx: &egui::Context, from: egui::Pos2, to: egui::Pos2, mut draw: impl FnMut(&mut Ui)) {
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let mut steps = vec![
            vec![egui::Event::PointerMoved(from)],
            vec![],
            vec![button(from, true)],
        ];
        steps.extend((1..=8).map(|i| {
            vec![egui::Event::PointerMoved(
                from + (to - from) * (i as f32 / 8.0),
            )]
        }));
        steps.extend([vec![button(to, false)], vec![]]);
        for events in steps {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1240.0, 800.0))),
                events,
                ..Default::default()
            };
            ctx.run_ui(input, &mut draw).textures_delta.clear();
        }
    }

    #[test]
    #[ignore = "a besoin d'un clip (MEMENTO_TEST_CLIP) et d'une carte graphique"]
    fn handles_faders_and_playhead_follow_the_mouse() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let path = PathBuf::from(std::env::var("MEMENTO_TEST_CLIP").expect("MEMENTO_TEST_CLIP"));
        let mut editor = Editor::new(Clip::at(&path), 0.0, &ctx);
        let started = Instant::now();
        let info = loop {
            if let Some(info) = editor.player.info() {
                break info;
            }
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(5));
        };
        editor.player.pause();
        let fader = Fader {
            gain: 1.0,
            muted: false,
        };
        editor.faders = vec![fader; info.tracks.len()];
        let labels: Vec<Label> = info
            .tracks
            .iter()
            .map(|name| Label {
                name: name.clone(),
                color: TEXT,
            })
            .collect();
        let rect = Rect::from_min_size(pos2(0.0, 500.0), vec2(1240.0, 300.0));
        let lanes = Rect::from_x_y_ranges(MARGIN + LABELS_WIDTH..=1240.0 - MARGIN, 500.0..=800.0);
        let film = 500.0 + RULER_HEIGHT + CLIP_HEIGHT / 2.0;
        let at = |tenths: i64| x_at(info.duration * tenths / 10, lanes, info.duration);
        let near = |ticks: Option<i64>, tenths: i64| {
            let wanted = info.duration * tenths / 10;
            ticks.is_some_and(|t| (t - wanted).abs() < info.duration / 50)
        };

        let mut go = |from, to| {
            drag(&ctx, from, to, |ui| {
                editor.timeline(ui, rect, &info, &labels, 40.0)
            })
        };
        go(pos2(lanes.left() + 5.0, film), pos2(at(2), film));
        go(pos2(lanes.right() - 5.0, film), pos2(at(7), film));
        go(pos2(at(4), 505.0), pos2(at(5), 505.0));
        // Le volume de la première piste, tiré jusqu'à zéro.
        let row = 500.0 + RULER_HEIGHT + CLIP_HEIGHT + GAP + 20.0;
        go(pos2(MARGIN + 151.0, row), pos2(MARGIN + 90.0, row));
        assert!(near(editor.from, 2), "{:?}", editor.from);
        assert!(near(editor.to, 7), "{:?}", editor.to);
        assert!(near(Some(editor.player.position()), 5));
        assert_eq!(editor.gains()[0], 0.0);
        assert!(editor.gains()[1..].iter().all(|&g| g == 1.0));

        // Les bornes ne se croisent jamais.
        let mut go = |from, to| {
            drag(&ctx, from, to, |ui| {
                editor.timeline(ui, rect, &info, &labels, 40.0)
            })
        };
        go(pos2(at(2) + 5.0, film), pos2(at(9), film));
        let (from, to) = editor.range(&info);
        assert!(to - from >= MIN_LENGTH - 200_000 && to - from < info.duration / 20);
    }

    #[test]
    fn times_snap_to_real_pictures() {
        assert_eq!(nearest(&FRAMES, -5), 0);
        assert_eq!(nearest(&FRAMES, 240_000), 166_667);
        assert_eq!(nearest(&FRAMES, 260_000), 333_333);
        assert_eq!(nearest(&FRAMES, 9_000_000), 500_000);
        assert_eq!(nearest(&[], 7), 0);
    }

    #[test]
    fn the_last_picture_of_a_cut_is_the_one_before_its_end() {
        assert_eq!(last_before(&FRAMES, 666_667), 500_000);
        assert_eq!(last_before(&FRAMES, 333_333), 166_667);
        assert_eq!(last_before(&FRAMES, 0), 0);
    }

    #[test]
    fn precise_times_never_round_up() {
        assert_eq!(format_precise(1_564_099_999), "2:36,40");
        assert_eq!(format_precise(599_999_999), "0:59,99");
        assert_eq!(format_precise(-3), "0:00,00");
    }
}
