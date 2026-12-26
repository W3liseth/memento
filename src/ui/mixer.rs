//! Page Mixage : une tranche par canal, applications à glisser d'un canal à l'autre.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, Layout, Popup, PopupCloseBehavior, Rect, RichText, Role,
    ScrollArea, Sense, Shape, Stroke, StrokeKind, Ui, UiBuilder, WidgetInfo, pos2, vec2,
};

use super::App;
use super::outputs::outputs_area;
use super::theme::{self, icons, *};
use super::widgets;
use crate::audio::{AudioApp, Device};
use crate::config::{AppRule, ChannelId};
use crate::system;

const GAP: f32 = 10.0;
const MIN_WIDTH: f32 = 125.0;
const MAX_WIDTH: f32 = 210.0;
const ADD_WIDTH: f32 = 52.0;
const CHATMIX_HEIGHT: f32 = 62.0;
const APPS_HEIGHT: f32 = 132.0;

#[derive(Default)]
pub(super) struct MixerUi {
    new_channel: String,
    new_icon: Option<String>,
    renaming: Option<(ChannelId, String)>,
    /// Canal dont la page d'effets est ouverte ; `None` montre toutes les tranches.
    pub open: Option<ChannelId>,
    /// Le micro traité s'entend dans la sortie de Windows.
    pub monitor: bool,
    /// Volumes de Master et du micro que Windows n'a pas encore confirmés.
    pending: BTreeMap<ChannelId, (f32, Instant)>,
}

/// Temps laissé à Windows pour relire un volume qu'on vient d'écrire.
const SETTLE: Duration = Duration::from_millis(300);

/// Application en cours de déplacement.
struct DraggedApp(String);

enum StripAction {
    Volume(f32),
    Mute(bool),
    Device(Option<String>),
    Rename(String),
    Icon(String),
    Remove,
}

struct Strip {
    id: ChannelId,
    name: String,
    volume: f32,
    muted: bool,
    icon: &'static str,
    /// Crête après volume, entre 0 et 1.
    level: f32,
    device: Option<String>,
}

impl App {
    pub(super) fn mixer_page(&mut self, ui: &mut Ui) {
        self.mixer_tabs(ui);
        ui.add_space(12.0);
        let open = self.mixer_ui.open;
        if let Some(id) = open.filter(|id| self.config.channel(*id).is_some()) {
            self.effects_page(ui, id);
        } else {
            self.mixer_ui.open = None;
            self.strips_page(ui);
        }
    }

    /// Toutes les tranches, puis une page d'effets par canal.
    fn mixer_tabs(&mut self, ui: &mut Ui) {
        const HEIGHT: f32 = 38.0;
        let mut tabs = vec![(None, "Mixage".to_owned(), icons::FADERS, TEXT, false)];
        tabs.extend(self.config.channels.iter().map(|c| {
            let icon = theme::channel_icon(c.id, c.icon.as_deref());
            let color = theme::channel_color(c.id);
            (
                Some(c.id),
                c.name.clone(),
                icon,
                color,
                c.effects.is_active(),
            )
        }));
        ScrollArea::horizontal()
            .id_salt("onglets")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.horizontal(|ui| {
                    for (id, name, glyph, color, active) in tabs {
                        let galley =
                            ui.painter()
                                .layout_no_wrap(name.clone(), theme::display(14.5), TEXT);
                        let size = vec2(galley.size().x + 50.0, HEIGHT);
                        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
                        let selected = self.mixer_ui.open == id;
                        response.widget_info(|| {
                            WidgetInfo::selected(
                                Role::Tab,
                                true,
                                selected,
                                match id {
                                    Some(_) => format!("Effets de {name}"),
                                    None => "Toutes les tranches".to_owned(),
                                },
                            )
                        });
                        let shown = ui.ctx().animate_bool(response.id.with("choisi"), selected);
                        let hover = ui.ctx().animate_bool(response.id, response.hovered());
                        let painter = ui.painter();
                        painter.rect_filled(
                            rect,
                            RADIUS_SMALL,
                            theme::alpha(surface(), shown.max(hover * 0.6)),
                        );
                        let edge = Rect::from_center_size(
                            rect.center_bottom() - vec2(0.0, 1.5),
                            vec2((rect.width() - 24.0) * shown, 3.0),
                        );
                        painter.rect_filled(edge, 1.5, color);
                        painter.text(
                            pos2(rect.left() + 22.0, rect.center().y),
                            Align2::CENTER_CENTER,
                            glyph,
                            theme::icon_fill(17.0),
                            theme::mix(theme::mix(muted(), color, 0.5), color, shown.max(hover)),
                        );
                        painter.galley_with_override_text_color(
                            pos2(rect.left() + 36.0, rect.center().y - galley.size().y / 2.0),
                            galley,
                            theme::mix(muted(), TEXT, shown.max(hover)),
                        );
                        if active {
                            // Des effets tournent sur ce canal.
                            painter.circle_filled(rect.right_top() + vec2(-9.0, 9.0), 3.0, color);
                        }
                        widgets::focus_ring(ui, &response, rect, RADIUS_SMALL);
                        if response.clicked() {
                            self.mixer_ui.open = id;
                        }
                    }
                });
            });
    }

    fn strips_page(&mut self, ui: &mut Ui) {
        let strips = self.strips();
        let area = ui.available_rect_before_wrap();
        let count = strips.len() as f32;
        let width = ((area.width() - ADD_WIDTH - GAP * count) / count).clamp(MIN_WIDTH, MAX_WIDTH);
        let total = (width + GAP) * count + ADD_WIDTH;
        ScrollArea::horizontal().auto_shrink(false).show(ui, |ui| {
            let (canvas, _) = ui.allocate_exact_size(vec2(total, area.height()), Sense::hover());
            let strip_height = canvas.height() - CHATMIX_HEIGHT - GAP;
            let mut left = canvas.left();
            let mut span: Option<Rect> = None;
            for strip in &strips {
                let rect = Rect::from_min_size(pos2(left, canvas.top()), vec2(width, strip_height));
                if matches!(strip.id, ChannelId::GAME | ChannelId::CHAT) {
                    span = Some(span.map_or(rect, |s| s.union(rect)));
                }
                self.strip(ui, rect, strip);
                left += width + GAP;
            }
            let add = Rect::from_min_size(pos2(left, canvas.top()), vec2(ADD_WIDTH, strip_height));
            self.add_channel(ui, add);
            if let Some(span) = span {
                let rect = Rect::from_min_size(
                    pos2(span.left(), span.bottom() + GAP),
                    vec2(span.width(), CHATMIX_HEIGHT),
                );
                self.chatmix(ui, rect);
                self.outputs_bar(ui, outputs_area(rect, left - GAP, GAP));
            }
        });
    }

    fn strips(&self) -> Vec<Strip> {
        self.config
            .channels
            .iter()
            .map(|channel| {
                let endpoint = match channel.id {
                    ChannelId::MASTER => Some(&self.audio.master),
                    ChannelId::MIC => Some(&self.audio.mic),
                    _ => None,
                };
                Strip {
                    id: channel.id,
                    name: channel.name.clone(),
                    volume: endpoint.map_or(channel.volume, |e| {
                        self.pending_volume(channel.id).unwrap_or(e.volume)
                    }),
                    icon: theme::channel_icon(channel.id, channel.icon.as_deref()),
                    muted: endpoint.map_or(channel.muted, |e| e.muted),
                    level: self.meters.get(&channel.id).copied().unwrap_or(0.0),
                    device: match endpoint {
                        Some(endpoint) => endpoint.device.as_ref().map(|d| d.id.clone()),
                        None => channel.device.clone(),
                    },
                }
            })
            .collect()
    }

    /// Un relevé lancé juste avant le réglage rendrait l'ancien volume : la poignée reculerait.
    fn pending_volume(&self, id: ChannelId) -> Option<f32> {
        let (volume, at) = self.mixer_ui.pending.get(&id)?;
        (at.elapsed() < SETTLE).then_some(*volume)
    }

    fn act(&mut self, id: ChannelId, action: StripAction) {
        if let StripAction::Volume(volume) = action
            && !id.holds_apps()
        {
            self.mixer_ui.pending.insert(id, (volume, Instant::now()));
        }
        match (id, action) {
            (ChannelId::MASTER, StripAction::Volume(v)) => self.mixer.set_master_volume(v),
            (ChannelId::MASTER, StripAction::Mute(m)) => self.mixer.set_master_mute(m),
            (ChannelId::MASTER, StripAction::Device(Some(d))) => self.mixer.set_default_output(d),
            (ChannelId::MIC, StripAction::Volume(v)) => self.mixer.set_mic_volume(v),
            (ChannelId::MIC, StripAction::Mute(m)) => self.mixer.set_mic_mute(m),
            (ChannelId::MIC, StripAction::Device(Some(d))) => self.mixer.set_default_input(d),
            (_, StripAction::Remove) => self.config.remove_channel(id),
            (_, action) => {
                let Some(channel) = self.config.channel_mut(id) else {
                    return;
                };
                match action {
                    StripAction::Volume(volume) => channel.volume = volume,
                    StripAction::Mute(muted) => channel.muted = muted,
                    StripAction::Device(device) => channel.device = device,
                    StripAction::Rename(name) => channel.name = name,
                    StripAction::Icon(icon) => channel.icon = Some(icon),
                    StripAction::Remove => {}
                }
            }
        }
    }

    fn strip(&mut self, ui: &mut Ui, rect: Rect, strip: &Strip) {
        let color = theme::channel_color(strip.id);
        // Toute la tranche accepte le dépôt : viser la liste serait trop exigeant.
        let accepts = strip.id != ChannelId::MIC;
        let target = ui.interact(
            rect,
            ui.scope_id().with(("depot", strip.id)),
            Sense::hover(),
        );
        let hovering = accepts && target.dnd_hover_payload::<DraggedApp>().is_some();
        let glow = ui.ctx().animate_bool(target.id, hovering);
        ui.painter()
            .rect_filled(rect, RADIUS, theme::mix(surface(), color, glow * 0.16));
        if glow > 0.0 {
            ui.painter().rect_stroke(
                rect,
                RADIUS,
                Stroke::new(1.5, theme::alpha(color, glow)),
                StrokeKind::Inside,
            );
        }

        let inner = rect.shrink(12.0);
        let mut child = ui.new_child(
            UiBuilder::new()
                .id_salt(("tranche", strip.id))
                .max_rect(inner)
                .layout(Layout::top_down(Align::Min)),
        );
        let ui = &mut child;
        ui.spacing_mut().item_spacing.y = 0.0;
        if let Some(action) = self.strip_header(ui, strip, color) {
            self.act(strip.id, action);
        }
        ui.add_space(10.0);

        let fader_height = (ui.available_height() - APPS_HEIGHT - 92.0).max(80.0);
        if let Some(volume) = fader(ui, strip, color, fader_height) {
            self.act(strip.id, StripAction::Volume(volume));
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.set_height(34.0);
            let is_mic = strip.id == ChannelId::MIC;
            let (glyph, tint, tooltip) = match (is_mic, strip.muted) {
                (false, true) => (icons::SPEAKER_SLASH, DANGER, "Rétablir le son"),
                (false, false) => (icons::SPEAKER_HIGH, muted(), "Couper le son"),
                (true, true) => (icons::MICROPHONE_SLASH, DANGER, "Rétablir le micro"),
                (true, false) => (icons::MICROPHONE, muted(), "Couper le micro"),
            };
            if widgets::icon_button_styled(ui, glyph, theme::icon(20.0), tint, tooltip).clicked() {
                self.act(strip.id, StripAction::Mute(!strip.muted));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let value = if strip.muted {
                    RichText::new("coupé")
                        .color(DANGER)
                        .font(theme::digits(19.0))
                } else {
                    RichText::new(format!("{:.0}", strip.volume * 100.0))
                        .color(TEXT)
                        .font(theme::digits(28.0))
                };
                ui.label(value);
            });
        });
        ui.add_space(6.0);
        if let Some(action) = self.device_row(ui, strip, color) {
            self.act(strip.id, action);
        }
        ui.add_space(10.0);
        self.app_list(ui, strip);

        if accepts && let Some(app) = target.dnd_release_payload::<DraggedApp>() {
            let channel = strip.id.holds_apps().then_some(strip.id);
            self.assign(&app.0, channel);
        }
    }

    fn strip_header(&mut self, ui: &mut Ui, strip: &Strip, color: Color32) -> Option<StripAction> {
        let mut action = None;
        ui.horizontal(|ui| {
            ui.set_height(32.0);
            ui.label(
                RichText::new(strip.icon)
                    .font(theme::icon_fill(20.0))
                    .color(color),
            );
            if let Some((id, name)) = &mut self.mixer_ui.renaming
                && *id == strip.id
            {
                let edit = ui.add(
                    egui::TextEdit::singleline(name)
                        .char_limit(20)
                        .margin(egui::Margin::symmetric(10, 7))
                        .desired_width(f32::INFINITY),
                );
                if edit.lost_focus() {
                    let cancelled = ui.input(|i| i.key_pressed(egui::Key::Escape));
                    let name = name.trim().to_owned();
                    self.mixer_ui.renaming = None;
                    if !cancelled && !name.is_empty() {
                        action = Some(StripAction::Rename(name));
                    }
                } else if !edit.has_focus() {
                    edit.request_focus();
                }
                return;
            }
            let menus = if strip.id.is_builtin() { 1.0 } else { 2.0 };
            let room = ui.available_width() - menus * 34.0;
            let galley = widgets::elided(ui, &strip.name, theme::display(17.0), TEXT, room);
            ui.label(galley);
            let active = self
                .config
                .channel(strip.id)
                .is_some_and(|c| c.effects.is_active());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let tint = if active { color } else { muted() };
                let glyph = icons::SLIDERS_HORIZONTAL;
                let tooltip = format!("Effets de {}", strip.name);
                let effects =
                    widgets::icon_button_styled(ui, glyph, theme::icon(18.0), tint, &tooltip);
                if effects.clicked() {
                    self.mixer_ui.open = Some(strip.id);
                }
                if !strip.id.is_builtin() {
                    let menu = widgets::icon_button(ui, icons::DOTS_THREE, "Gérer ce canal");
                    Popup::menu(&menu).show(|ui| {
                        theme::menu(ui);
                        ui.set_min_width(150.0);
                        if ui.button("Renommer").clicked() {
                            self.mixer_ui.renaming = Some((strip.id, strip.name.clone()));
                        }
                        let chosen = self
                            .config
                            .channel(strip.id)
                            .and_then(|c| c.icon.as_deref());
                        ui.menu_button("Changer l'icône", |ui| {
                            theme::menu(ui);
                            if let Some(icon) = icon_grid(ui, chosen, color) {
                                action = Some(StripAction::Icon(icon));
                                ui.close();
                            }
                        });
                        if ui
                            .button(RichText::new("Supprimer le canal").color(DANGER))
                            .on_hover_text("Ses applications repassent sous Master")
                            .clicked()
                        {
                            action = Some(StripAction::Remove);
                        }
                    });
                }
            });
        });
        action
    }

    /// Icône de lien, pour les canaux qui peuvent suivre Master, puis choix du périphérique.
    fn device_row(&self, ui: &mut Ui, strip: &Strip, color: Color32) -> Option<StripAction> {
        if !strip.id.holds_apps() {
            return self.device_menu(ui, strip);
        }
        // Même hauteur que le menu seul de Master et Micro.
        ui.spacing_mut().interact_size.y = 28.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            let link = self.link_button(ui, strip, color);
            self.device_menu(ui, strip).or(link)
        })
        .inner
    }

    fn link_button(&self, ui: &mut Ui, strip: &Strip, color: Color32) -> Option<StripAction> {
        let linked = strip.device.is_none();
        // Détacher fige la sortie du moment : rien ne change à l'oreille.
        let master = self.audio.master.device.as_ref().map(|d| d.id.clone());
        let enabled = !linked || master.is_some();
        let sense = if enabled {
            Sense::click()
        } else {
            Sense::hover()
        };
        let (rect, response) = ui.allocate_exact_size(vec2(28.0, 28.0), sense);
        let label = format!("Lier {} à Master", strip.name);
        response.widget_info(|| WidgetInfo::selected(Role::CheckBox, enabled, linked, &label));
        let hover = ui.ctx().animate_bool(response.id, response.hovered());
        let on = ui.ctx().animate_bool(response.id.with("lien"), linked);
        let rest = theme::mix(sunken(), theme::mix(surface(), color, 0.24), on);
        ui.painter()
            .rect_filled(rect, RADIUS_SMALL, theme::mix(rest, line(), hover * 0.7));
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            if linked {
                icons::LINK
            } else {
                icons::LINK_BREAK
            },
            theme::icon(17.0),
            theme::mix(muted(), color, on),
        );
        widgets::focus_ring(ui, &response, rect, RADIUS_SMALL);
        let clicked = response.clicked();
        response.on_hover_text(if linked {
            "Lié : ce canal suit la sortie de Master. Cliquer pour le détacher."
        } else {
            "Lier : utiliser la même sortie que Master"
        });
        clicked.then_some(StripAction::Device(if linked { master } else { None }))
    }

    fn device_menu(&self, ui: &mut Ui, strip: &Strip) -> Option<StripAction> {
        let linked = strip.id.holds_apps() && strip.device.is_none();
        let devices: &[Device] = if strip.id == ChannelId::MIC {
            &self.audio.inputs
        } else {
            &self.audio.outputs
        };
        let device = if linked {
            self.audio.master.device.as_ref().map(|d| &d.id)
        } else {
            strip.device.as_ref()
        };
        let current = device.and_then(|id| devices.iter().find(|d| d.id == *id));
        let label = match (current, device) {
            (Some(device), _) => device.name.as_str(),
            (None, Some(_)) => "Sortie débranchée",
            (None, None) => "Aucun périphérique",
        };

        let (rect, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::click());
        response.widget_info(|| {
            WidgetInfo::labeled(Role::ComboBox, true, format!("Périphérique : {label}"))
        });
        let hover = ui.ctx().animate_bool(response.id, response.hovered());
        ui.painter()
            .rect_filled(rect, RADIUS_SMALL, theme::mix(sunken(), raised(), hover));
        let ink = if linked { faint() } else { muted() };
        let galley = widgets::elided(ui, label, theme::text(12.5), ink, rect.width() - 30.0);
        ui.painter().galley(
            pos2(rect.left() + 9.0, rect.center().y - galley.size().y / 2.0),
            galley,
            ink,
        );
        ui.painter().text(
            pos2(rect.right() - 12.0, rect.center().y),
            Align2::CENTER_CENTER,
            icons::CARET_DOWN,
            theme::icon(13.0),
            muted(),
        );
        widgets::focus_ring(ui, &response, rect, RADIUS_SMALL);

        let mut action = None;
        Popup::menu(&response).show(|ui| {
            theme::menu(ui);
            ui.set_min_width(300.0);
            let title = match strip.id {
                ChannelId::MASTER => format!("Sortie par défaut de {}", system::NAME),
                ChannelId::MIC => format!("Micro par défaut de {}", system::NAME),
                _ => "Sortie des applications du canal".to_owned(),
            };
            ui.label(RichText::new(title).color(muted()).font(theme::text(12.5)));
            for device in devices {
                let selected = strip.device.as_ref() == Some(&device.id);
                if !selected && self.config.hidden_devices.contains_key(&device.id) {
                    continue;
                }
                if ui.selectable_label(selected, &device.name).clicked() && !selected {
                    action = Some(StripAction::Device(Some(device.id.clone())));
                }
            }
        });
        response.on_hover_text(if linked {
            format!("{label}, comme Master")
        } else {
            label.to_owned()
        });
        action
    }

    fn app_list(&mut self, ui: &mut Ui, strip: &Strip) {
        let caption = match strip.id {
            ChannelId::MASTER => "Sans canal",
            ChannelId::MIC if self.audio.mic_in_use => "Micro utilisé",
            ChannelId::MIC => "Micro en veille",
            _ => "Applications",
        };
        ui.label(
            RichText::new(caption)
                .font(theme::text(12.5))
                .color(faint()),
        );
        ui.add_space(5.0);
        if strip.id == ChannelId::MIC {
            return;
        }
        let wanted = strip.id.holds_apps().then_some(strip.id);
        let apps: Vec<AudioApp> = self
            .audio
            .apps
            .iter()
            .filter(|app| self.rule_of(app).channel == wanted)
            .cloned()
            .collect();
        if apps.is_empty() {
            let hint = if strip.id == ChannelId::MASTER {
                "Tout est rangé"
            } else {
                "Glisser une app ici"
            };
            ui.add(
                egui::Label::new(RichText::new(hint).font(theme::text(12.5)).color(muted())).wrap(),
            );
            return;
        }
        ScrollArea::vertical()
            .id_salt(("applications", strip.id))
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for app in &apps {
                    self.app_chip(ui, app);
                }
            });
    }

    fn rule_of(&self, app: &AudioApp) -> AppRule {
        self.config
            .apps
            .get(&app.exe)
            .cloned()
            .unwrap_or_else(|| app.rule.clone())
    }

    fn rule_mut(&mut self, exe: &str) -> &mut AppRule {
        let known = self.audio.apps.iter().find(|a| a.exe == exe);
        self.config
            .apps
            .entry(exe.to_owned())
            .or_insert_with(|| match known {
                Some(app) => app.rule.clone(),
                None => AppRule {
                    channel: None,
                    trim: 1.0,
                    routed: None,
                },
            })
    }

    fn assign(&mut self, exe: &str, channel: Option<ChannelId>) {
        self.rule_mut(exe).channel = channel;
    }

    fn app_chip(&mut self, ui: &mut Ui, app: &AudioApp) {
        let (rect, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::click_and_drag());
        response.widget_info(|| WidgetInfo::labeled(Role::Button, true, &app.name));
        response.dnd_set_drag_payload(DraggedApp(app.exe.clone()));
        let hover = ui
            .ctx()
            .animate_bool(response.id, response.hovered() || response.dragged());
        let opacity = if response.dragged() { 0.35 } else { 1.0 };
        ui.painter().rect_filled(
            rect,
            RADIUS_SMALL,
            theme::alpha(theme::mix(raised(), line(), hover), opacity),
        );
        self.app_face(ui, ui.painter(), rect, app, opacity);
        widgets::focus_ring(ui, &response, rect, RADIUS_SMALL);

        // L'application suit le pointeur pendant le déplacement.
        if response.dragged()
            && let Some(pointer) = ui.ctx().pointer_interact_pos()
        {
            let layer = egui::LayerId::new(egui::Order::Tooltip, response.id.with("glisse"));
            let painter = ui.ctx().layer_painter(layer);
            let ghost = Rect::from_center_size(pointer + vec2(0.0, -2.0), rect.size());
            painter.rect_filled(ghost, RADIUS_SMALL, line());
            self.app_face(ui, &painter, ghost, app, 1.0);
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        }

        Popup::menu(&response)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                theme::menu(ui);
                self.app_menu(ui, app);
            });
        if !response.dragged() {
            response.on_hover_text(format!(
                "{} — glisser vers un canal, cliquer pour régler",
                app.name
            ));
        }
    }

    fn app_face(
        &mut self,
        ui: &Ui,
        painter: &egui::Painter,
        rect: Rect,
        app: &AudioApp,
        opacity: f32,
    ) {
        let icon =
            Rect::from_center_size(pos2(rect.left() + 16.0, rect.center().y), vec2(16.0, 16.0));
        let library = &self.library;
        let texture = app
            .path
            .as_ref()
            .and_then(|path| self.pictures.get(path, |p| library.request_icon(p)));
        match texture {
            Some(texture) => {
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                painter.image(
                    texture.id(),
                    icon,
                    uv,
                    Color32::WHITE.gamma_multiply(opacity),
                );
            }
            None => {
                painter.circle_filled(icon.center(), 4.0, theme::alpha(faint(), opacity));
            }
        }
        let playing = app.peak > 0.0005;
        let color = theme::alpha(if app.active { TEXT } else { muted() }, opacity);
        let room = rect.width() - 32.0 - if playing { 18.0 } else { 8.0 };
        let galley = widgets::elided(ui, &app.name, theme::text(13.0), color, room);
        painter.galley(
            pos2(rect.left() + 29.0, rect.center().y - galley.size().y / 2.0),
            galley,
            color,
        );
        if playing {
            painter.circle_filled(
                pos2(rect.right() - 11.0, rect.center().y),
                3.0,
                theme::alpha(TEXT, opacity * (0.4 + 0.6 * widgets::meter_ratio(app.peak))),
            );
        }
    }

    fn app_menu(&mut self, ui: &mut Ui, app: &AudioApp) {
        ui.set_min_width(230.0);
        ui.label(RichText::new(&app.name).font(theme::strong(14.0)));
        let mut percent = self.rule_of(app).trim * 100.0;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Volume propre").color(muted()));
            let slider = egui::Slider::new(&mut percent, 0.0..=100.0)
                .fixed_decimals(0)
                .suffix(" %");
            if ui.add(slider).changed() {
                self.rule_mut(&app.exe).trim = percent / 100.0;
            }
        });
        ui.separator();
        ui.label(RichText::new("Envoyer vers").color(muted()));
        let current = self.rule_of(app).channel;
        let mut choices: Vec<(Option<ChannelId>, String)> = self
            .config
            .channels
            .iter()
            .filter(|c| c.id.holds_apps())
            .map(|c| (Some(c.id), c.name.clone()))
            .collect();
        choices.push((None, "Aucun canal".to_owned()));
        for (channel, name) in choices {
            if ui.selectable_label(current == channel, name).clicked() {
                self.assign(&app.exe, channel);
                ui.close();
            }
        }
    }

    fn add_channel(&mut self, ui: &mut Ui, rect: Rect) {
        let response = ui.interact(rect, ui.scope_id().with("ajout-canal"), Sense::click());
        response.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Ajouter un canal"));
        let hover = ui.ctx().animate_bool(response.id, response.hovered());
        ui.painter()
            .rect_filled(rect, RADIUS, theme::alpha(surface(), hover));
        ui.painter().extend(Shape::dashed_line(
            &rounded_outline(rect.shrink(1.0), 11.0),
            Stroke::new(1.5, theme::mix(line(), accent(), hover)),
            6.0,
            5.0,
        ));
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            icons::PLUS,
            theme::icon(22.0),
            theme::mix(muted(), accent(), hover),
        );
        widgets::focus_ring(ui, &response, rect, RADIUS);
        Popup::menu(&response)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                theme::menu(ui);
                ui.set_width(GRID_WIDTH);
                ui.label(RichText::new("Nouveau canal").font(theme::strong(14.0)));
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.mixer_ui.new_channel)
                        .hint_text("Musique, Stream, OBS…")
                        .char_limit(20)
                        .margin(egui::Margin::symmetric(10, 7))
                        .desired_width(f32::INFINITY),
                );
                if response.clicked() {
                    edit.request_focus();
                }
                let submitted = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.label(
                    RichText::new("Icône")
                        .font(theme::text(12.5))
                        .color(muted()),
                );
                if let Some(icon) = icon_grid(ui, self.mixer_ui.new_icon.as_deref(), accent()) {
                    self.mixer_ui.new_icon = Some(icon);
                }
                let clicked = widgets::button(ui, Some(icons::PLUS), "Ajouter le canal").clicked();
                let name = self.mixer_ui.new_channel.trim().to_owned();
                if (submitted || clicked) && !name.is_empty() {
                    let id = self.config.add_channel(&name);
                    let icon = self.mixer_ui.new_icon.take();
                    if let Some(channel) = self.config.channel_mut(id) {
                        channel.icon = icon;
                    }
                    self.mixer_ui.new_channel.clear();
                    ui.close();
                }
            });
        response.on_hover_text("Ajouter un canal");
    }

    /// Équilibre entre Game et Chat, posé sous les deux tranches qu'il relie.
    fn chatmix(&mut self, ui: &mut Ui, rect: Rect) {
        let (game, chat) = (
            theme::channel_color(ChannelId::GAME),
            theme::channel_color(ChannelId::CHAT),
        );
        ui.painter().rect_filled(rect, RADIUS, surface());
        let inner = rect.shrink2(vec2(14.0, 0.0));
        let mid = rect.center().y;
        for (x, id, color) in [
            (inner.left() + 9.0, ChannelId::GAME, game),
            (inner.right() - 9.0, ChannelId::CHAT, chat),
        ] {
            ui.painter().text(
                pos2(x, mid),
                Align2::CENTER_CENTER,
                theme::channel_icon(id, None),
                theme::icon_fill(19.0),
                color,
            );
        }
        let track = Rect::from_center_size(rect.center(), vec2(inner.width() - 68.0, 24.0));
        let mut response = ui.interact(
            track,
            ui.scope_id().with("chatmix"),
            Sense::click_and_drag(),
        );
        let mut value = self.config.chatmix;
        if let Some(pointer) = response.interact_pointer_pos()
            && (response.dragged() || response.clicked())
        {
            let raw = (pointer.x - track.center().x) / (track.width() / 2.0);
            // Le centre accroche : c'est la position que l'on cherche le plus souvent.
            value = if raw.abs() < 0.06 {
                0.0
            } else {
                raw.clamp(-1.0, 1.0)
            };
        }
        if response.double_clicked() {
            value = 0.0;
        }
        if response.has_focus() {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    response.id,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        ..Default::default()
                    },
                );
            });
            let step = ui.input(|i| {
                i.num_presses(egui::Key::ArrowRight) as f32
                    - i.num_presses(egui::Key::ArrowLeft) as f32
            });
            value = (value + step * 0.1).clamp(-1.0, 1.0);
        }
        if value != self.config.chatmix {
            self.config.chatmix = value;
            response.mark_changed();
        }
        response.widget_info(|| {
            WidgetInfo::slider(true, f64::from(value), "Équilibre entre jeu et chat")
        });

        let painter = ui.painter();
        let x = track.center().x + value * (track.width() / 2.0 - 8.0);
        let segment = |from: f32, to: f32, color: Color32| {
            painter.rect_filled(
                Rect::from_min_max(pos2(from, mid - 2.0), pos2(to, mid + 2.0)),
                2.0,
                color,
            );
        };
        // Chaque côté garde d'autant plus de couleur qu'il reste audible.
        segment(
            track.left(),
            x,
            theme::mix(line(), game, 1.0 - value.max(0.0)),
        );
        segment(
            x,
            track.right(),
            theme::mix(line(), chat, 1.0 + value.min(0.0)),
        );
        painter.rect_filled(
            Rect::from_center_size(pos2(x, mid), vec2(10.0, 24.0)),
            4.0,
            TEXT,
        );
        widgets::focus_ring(ui, &response, track, 6.0);
        response.on_hover_text("Équilibre entre jeu et chat. Double-clic pour recentrer.");
    }
}

const ICONS_PER_ROW: usize = 7;
const GRID_WIDTH: f32 = ICONS_PER_ROW as f32 * 36.0;

/// Grille des icônes de canal ; rend le nom de celle qu'on vient de choisir.
fn icon_grid(ui: &mut Ui, chosen: Option<&str>, color: Color32) -> Option<String> {
    let mut picked = None;
    // Sans choix, c'est la première qui servira.
    let chosen = chosen.unwrap_or(theme::CHANNEL_ICONS[0].0);
    ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
    for row in theme::CHANNEL_ICONS.chunks(ICONS_PER_ROW) {
        ui.horizontal(|ui| {
            for (name, glyph, label) in row {
                let (rect, response) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
                let selected = *name == chosen;
                response.widget_info(|| {
                    WidgetInfo::selected(Role::RadioButton, true, selected, *label)
                });
                let hover = ui.ctx().animate_bool(response.id, response.hovered());
                let rest = if selected {
                    theme::mix(raised(), color, 0.3)
                } else {
                    raised()
                };
                ui.painter()
                    .rect_filled(rect, RADIUS_SMALL, theme::mix(rest, line(), hover * 0.8));
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    glyph,
                    theme::icon_fill(19.0),
                    if selected {
                        color
                    } else {
                        theme::mix(muted(), TEXT, hover)
                    },
                );
                widgets::focus_ring(ui, &response, rect, RADIUS_SMALL);
                if response.clicked() {
                    picked = Some((*name).to_owned());
                }
                response.on_hover_text(*label);
            }
        });
    }
    picked
}

const HANDLE: egui::Vec2 = vec2(28.0, 18.0);

/// Fader fin : la piste se remplit jusqu'au niveau qui sort vraiment du canal, volume compris.
/// Niveau et poignée partagent la même échelle, si bien que le premier ne dépasse jamais la
/// seconde.
fn fader(ui: &mut Ui, strip: &Strip, color: Color32, height: f32) -> Option<f32> {
    const TRACK: f32 = 6.0;
    const GRIP: f32 = 56.0;
    let (area, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let rect = Rect::from_center_size(area.center(), vec2(GRIP.min(area.width()), height));
    let id = ui.scope_id().with("fader");
    let mut response = ui.interact(rect, id, Sense::click_and_drag());
    let travel = Rect::from_center_size(rect.center(), vec2(TRACK, (height - HANDLE.y).max(1.0)));
    let y_of = |volume: f32| travel.bottom() - volume * travel.height();

    let mut volume = strip.volume;
    // Dès l'appui, sans attendre de savoir si c'est un clic ou un glissement.
    let held = response.is_pointer_button_down_on();
    let grip = id.with("prise");
    if held && let Some(pointer) = ui.ctx().pointer_interact_pos() {
        // Saisir la poignée ailleurs qu'en son centre ne doit pas la faire sauter.
        let offset = ui.data(|d| d.get_temp::<f32>(grip)).unwrap_or_else(|| {
            let offset = pointer.y - y_of(volume);
            if offset.abs() <= HANDLE.y / 2.0 {
                offset
            } else {
                0.0
            }
        });
        ui.data_mut(|d| d.insert_temp(grip, offset));
        volume = (travel.bottom() - (pointer.y - offset)) / travel.height();
    } else {
        ui.data_mut(|d| d.remove_temp::<f32>(grip));
    }
    if response.double_clicked() {
        volume = 1.0;
    }
    if response.hovered() {
        let scroll = ui.input(|i| i.smooth_scroll_delta().y);
        volume += scroll / 1200.0;
    }
    if response.has_focus() {
        // Sans ce filtre, les flèches changeraient de contrôle au lieu de régler le volume.
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                response.id,
                egui::EventFilter {
                    vertical_arrows: true,
                    ..Default::default()
                },
            );
        });
        let step = ui.input(|i| {
            i.num_presses(egui::Key::ArrowUp) as f32 - i.num_presses(egui::Key::ArrowDown) as f32
        });
        volume += step * 0.05;
    }
    let volume = volume.clamp(0.0, 1.0);
    let changed = (volume - strip.volume).abs() > 0.0005;
    if changed {
        response.mark_changed();
    }
    response.widget_info(|| {
        WidgetInfo::slider(
            true,
            f64::from(volume * 100.0),
            format!("Volume {}", strip.name),
        )
    });

    // Durée nulle sous la souris : l'animation suit la poignée, et n'a rien à rattraper quand
    // on la relâche.
    let time = if held { 0.0 } else { 0.08 };
    let shown = ui
        .ctx()
        .animate_value_with_time(id.with("position"), volume, time);
    let tint = if strip.muted { faint() } else { color };
    let hover = ui
        .ctx()
        .animate_bool(response.id, response.hovered() || held);
    let painter = ui.painter();
    for quarter in 0..=4 {
        let y = y_of(quarter as f32 / 4.0);
        for side in [-1.0, 1.0] {
            let from = travel.center().x + side * 20.0;
            painter.line_segment(
                [pos2(from, y), pos2(from + side * 5.0, y)],
                Stroke::new(1.0, line()),
            );
        }
    }
    let track = travel.expand2(vec2(0.0, TRACK / 2.0));
    painter.rect_filled(track, TRACK / 2.0, sunken());
    let below = Rect::from_min_max(pos2(track.left(), y_of(shown)), track.max);
    painter.rect_filled(below, TRACK / 2.0, theme::alpha(tint, 0.2));
    let level = strip.level.min(shown);
    if level > 0.002 && !strip.muted {
        let lit = Rect::from_min_max(pos2(track.left(), y_of(level)), track.max);
        painter.rect_filled(lit, TRACK / 2.0, tint);
    }
    let handle = Rect::from_center_size(
        pos2(travel.center().x, y_of(shown)),
        HANDLE + vec2(hover * 4.0, 0.0),
    );
    painter.rect_filled(handle.expand(3.0), 8.0, surface());
    painter.rect_filled(handle, 6.0, if strip.muted { muted() } else { TEXT });
    let mark = Rect::from_center_size(handle.center(), vec2(12.0, 2.5));
    painter.rect_filled(mark, 1.0, theme::mix(tint, sunken(), 0.35));
    widgets::focus_ring(ui, &response, rect, RADIUS_SMALL);
    response.on_hover_cursor(egui::CursorIcon::ResizeVertical);
    changed.then_some(volume)
}

fn rounded_outline(rect: Rect, radius: f32) -> Vec<egui::Pos2> {
    let mut points = Vec::with_capacity(33);
    let corners = [
        (pos2(rect.right() - radius, rect.top() + radius), -90.0f32),
        (pos2(rect.right() - radius, rect.bottom() - radius), 0.0),
        (pos2(rect.left() + radius, rect.bottom() - radius), 90.0),
        (pos2(rect.left() + radius, rect.top() + radius), 180.0),
    ];
    for (center, start) in corners {
        for step in 0..=7 {
            let angle = (start + 90.0 * step as f32 / 7.0).to_radians();
            points.push(center + radius * vec2(angle.cos(), angle.sin()));
        }
    }
    points.push(points[0]);
    points
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ctx: &egui::Context, strip: &mut Strip, events: Vec<egui::Event>) -> f32 {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(200.0, 400.0))),
            // Une image de 4 ms : une animation en retard se verrait.
            predicted_dt: 0.004,
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            if let Some(volume) = fader(ui, strip, accent(), 318.0) {
                strip.volume = volume;
            }
        });
        output.textures_delta.clear();
        let handle = output.shapes.iter().rev().find_map(|s| match &s.shape {
            Shape::Rect(r) if r.fill == TEXT => Some(r.rect.center().y),
            _ => None,
        });
        handle.expect("poignée")
    }

    fn press(at: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Le défaut signalé : la poignée repartait de son ancienne place au relâchement.
    #[test]
    fn the_handle_follows_the_mouse_and_stays_put_when_released() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut strip = Strip {
            id: ChannelId::GAME,
            name: "Game".to_owned(),
            icon: "",
            volume: 1.0,
            muted: false,
            level: 0.0,
            device: None,
        };
        let top = frame(&ctx, &mut strip, vec![]);
        // Saisie près du bord de la poignée : elle ne saute pas.
        let grab = pos2(100.0, top + 6.0);
        frame(&ctx, &mut strip, vec![egui::Event::PointerMoved(grab)]);
        frame(&ctx, &mut strip, vec![]);
        let pressed = frame(&ctx, &mut strip, vec![press(grab, true)]);
        assert!((pressed - top).abs() < 0.5, "{pressed} au lieu de {top}");
        for step in 1..=5 {
            let at = grab + vec2(0.0, 30.0 * step as f32);
            let y = frame(&ctx, &mut strip, vec![egui::Event::PointerMoved(at)]);
            assert!((y - (at.y - 6.0)).abs() < 0.5, "{y} pour {}", at.y);
        }
        let end = grab + vec2(0.0, 150.0);
        for events in [vec![press(end, false)], vec![], vec![]] {
            let y = frame(&ctx, &mut strip, events);
            assert!((y - (top + 150.0)).abs() < 0.5, "{y} après le relâchement");
        }
        assert!((strip.volume - 0.5).abs() < 0.01, "{}", strip.volume);
    }

    /// Un appui sur la piste règle le volume tout de suite, avant même le relâchement.
    #[test]
    fn pressing_the_track_moves_the_handle_at_once() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut strip = Strip {
            id: ChannelId::GAME,
            name: "Game".to_owned(),
            icon: "",
            volume: 1.0,
            muted: false,
            level: 0.0,
            device: None,
        };
        let top = frame(&ctx, &mut strip, vec![]);
        let at = pos2(100.0, top + 225.0);
        frame(&ctx, &mut strip, vec![egui::Event::PointerMoved(at)]);
        frame(&ctx, &mut strip, vec![]);
        let y = frame(&ctx, &mut strip, vec![press(at, true)]);
        assert!((y - at.y).abs() < 0.5, "{y} au lieu de {}", at.y);
        assert!((strip.volume - 0.25).abs() < 0.01, "{}", strip.volume);
    }
}
