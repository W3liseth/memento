//! Identité visuelle : os et souci sur fond aubergine, avec une couleur par canal. Le fond et
//! l'accent se règlent ; les autres teintes en découlent.

use std::cell::Cell;
use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, FontTweak, Margin,
    Rgba, Shadow, Stroke, TextStyle, epaint::text::VariationCoords,
};
use egui_phosphor::{fill, regular};

use crate::config::{ChannelId, DEFAULT_ACCENT, DEFAULT_BACKGROUND};

pub const TEXT: Color32 = Color32::from_rgb(0xF4, 0xEA, 0xDC);
/// Texte et dessins posés sur la couleur d'accentuation.
pub const ON_ACCENT: Color32 = Color32::from_rgb(0x2B, 0x16, 0x06);
pub const DANGER: Color32 = Color32::from_rgb(0xFF, 0x7A, 0x6B);

/// Couleurs d'accentuation proposées ; la première est celle du logo.
pub const ACCENTS: [([u8; 3], &str); 8] = [
    (DEFAULT_ACCENT, "Souci"),
    ([0xFF, 0x6B, 0x57], "Corail"),
    ([0xFF, 0x7A, 0xB6], "Rose"),
    ([0xB7, 0x94, 0xFF], "Lavande"),
    ([0x6C, 0xAE, 0xFF], "Azur"),
    ([0x45, 0xD3, 0xD0], "Lagon"),
    ([0x63, 0xD9, 0x8B], "Menthe"),
    ([0xD6, 0xE3, 0x4F], "Citron"),
];

/// Couleurs de fond proposées.
pub const BACKGROUNDS: [([u8; 3], &str); 8] = [
    (DEFAULT_BACKGROUND, "Aubergine"),
    ([0x15, 0x19, 0x2C], "Nuit"),
    ([0x0E, 0x20, 0x28], "Abysse"),
    ([0x13, 0x22, 0x1A], "Forêt"),
    ([0x27, 0x1B, 0x14], "Cacao"),
    ([0x2B, 0x12, 0x18], "Grenat"),
    ([0x1D, 0x1E, 0x21], "Graphite"),
    ([0x0A, 0x0A, 0x0C], "Noir"),
];

thread_local! {
    /// Partie de la palette que l'utilisateur règle. L'interface n'a qu'un thread.
    static CHOSEN: Cell<Palette> = const { Cell::new(Palette::UNSET) };
}

/// Teintes tirées du fond et de l'accent choisis.
#[derive(Clone, Copy)]
struct Palette {
    accent: Color32,
    bg: Color32,
    sunken: Color32,
    surface: Color32,
    raised: Color32,
    line: Color32,
    muted: Color32,
    faint: Color32,
    /// Intensité de la transparence, de 0 (opaque) à 1.
    clear: f32,
}

impl Palette {
    const UNSET: Self = Self {
        accent: Color32::WHITE,
        bg: Color32::BLACK,
        sunken: Color32::BLACK,
        surface: Color32::BLACK,
        raised: Color32::BLACK,
        line: Color32::BLACK,
        muted: Color32::WHITE,
        faint: Color32::WHITE,
        clear: 0.0,
    };

    fn new(accent: [u8; 3], background: [u8; 3]) -> Self {
        let tint = Tint::of(background);
        let surface = tint.lighter(0.055, 0.9);
        Self {
            accent: legible(Color32::from_rgb(accent[0], accent[1], accent[2]), surface),
            bg: tint.lighter(0.0, 1.0),
            sunken: tint.lighter(-0.035, 1.15),
            surface,
            raised: tint.lighter(0.118, 0.83),
            line: tint.lighter(0.177, 0.76),
            muted: tint.at(0.75, 0.26),
            faint: tint.at(0.65, 0.32),
            clear: 0.0,
        }
    }
}

/// Teinte d'un fond, dont on fait varier la clarté.
struct Tint {
    value: f32,
    /// Part de chaque composante par rapport à la plus forte.
    ratio: [f32; 3],
}

impl Tint {
    /// Au-delà, le texte clair ne se lirait plus : la couleur est assombrie.
    const BRIGHTEST: f32 = 0.2;

    fn of(color: [u8; 3]) -> Self {
        let color = color.map(|c| f32::from(c) / 255.0);
        let value = color.into_iter().fold(0.0, f32::max);
        Self {
            value: value.min(Self::BRIGHTEST),
            ratio: color.map(|c| if value > 0.0 { c / value } else { 1.0 }),
        }
    }

    fn at(&self, value: f32, saturation: f32) -> Color32 {
        let [r, g, b] = self.ratio.map(|part| {
            let part = 1.0 - (1.0 - part) * saturation;
            (part * value * 255.0).round().clamp(0.0, 255.0) as u8
        });
        Color32::from_rgb(r, g, b)
    }

    fn lighter(&self, amount: f32, saturation: f32) -> Color32 {
        self.at(self.value + amount, saturation)
    }
}

/// Réservée au tampon, aux clips et à l'action principale.
pub fn accent() -> Color32 {
    CHOSEN.get().accent
}

/// Fond opaque, pour ce qui se pose sur une couleur claire.
pub fn bg() -> Color32 {
    CHOSEN.get().bg
}

/// Creux : pistes, champs de saisie, zones de dessin.
pub fn sunken() -> Color32 {
    let p = CHOSEN.get();
    alpha(p.sunken, 1.0 - 0.4 * p.clear)
}

/// Cartes et tuiles.
pub fn surface() -> Color32 {
    let p = CHOSEN.get();
    alpha(p.surface, 1.0 - 0.5 * p.clear)
}

/// Boutons, menus et tout ce qui flotte : toujours opaque.
pub fn raised() -> Color32 {
    CHOSEN.get().raised
}

pub fn line() -> Color32 {
    CHOSEN.get().line
}

pub fn muted() -> Color32 {
    CHOSEN.get().muted
}

pub fn faint() -> Color32 {
    CHOSEN.get().faint
}

/// Fond de la fenêtre, allégé quand on voit au travers.
pub fn background() -> Color32 {
    let p = CHOSEN.get();
    alpha(p.bg, 1.0 - 0.7 * p.clear)
}

pub fn is_see_through() -> bool {
    CHOSEN.get().clear > 0.0
}

/// Intensité de la transparence, en fondu.
pub fn see_through(ctx: &egui::Context, amount: f32) {
    let id = egui::Id::unique("transparence");
    let mut palette = CHOSEN.get();
    palette.clear = ctx.animate_value_with_time(id, amount.clamp(0.0, 1.0), 0.14);
    CHOSEN.set(palette);
}

/// Teintes retenues, pour ce qui se dessine hors d'egui.
pub struct Look {
    pub accent: [u8; 3],
    pub surface: [u8; 3],
    pub muted: [u8; 3],
    pub background: [u8; 3],
}

/// Applique les couleurs de l'utilisateur.
pub fn personalize(ctx: &egui::Context, accent: [u8; 3], background: [u8; 3]) -> Look {
    let palette = Palette {
        clear: CHOSEN.get().clear,
        ..Palette::new(accent, background)
    };
    CHOSEN.set(palette);
    ctx.all_styles_mut(|style| paint(&mut style.visuals, &palette));
    let rgb = |c: Color32| [c.r(), c.g(), c.b()];
    Look {
        accent: rgb(palette.accent),
        surface: rgb(palette.surface),
        muted: rgb(palette.muted),
        background: rgb(palette.bg),
    }
}

/// Éclaircit une couleur trop sombre pour ressortir sur les cartes, ou pour qu'on lise ce qui est
/// écrit dessus.
fn legible(color: Color32, under: Color32) -> Color32 {
    const ENOUGH: f32 = 4.1;
    (0..=20)
        .map(|step| mix(color, Color32::WHITE, step as f32 / 20.0))
        .find(|c| contrast(*c, under) >= ENOUGH && contrast(*c, ON_ACCENT) >= 4.5)
        .unwrap_or(Color32::WHITE)
}

/// Rapport de contraste du WCAG, de 1 à 21.
fn contrast(a: Color32, b: Color32) -> f32 {
    let luminance = |c: Color32| {
        let [red, green, blue, _] = Rgba::from(c).to_array();
        0.2126 * red + 0.7152 * green + 0.0722 * blue
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

pub const RADIUS: CornerRadius = CornerRadius::same(12);
pub const RADIUS_SMALL: CornerRadius = CornerRadius::same(8);

pub fn channel_color(id: ChannelId) -> Color32 {
    const CUSTOM: [Color32; 6] = [
        Color32::from_rgb(0xE6, 0xD8, 0x5C),
        Color32::from_rgb(0x67, 0xD9, 0xDB),
        Color32::from_rgb(0xF2, 0x96, 0xE4),
        Color32::from_rgb(0xAC, 0xDB, 0x62),
        Color32::from_rgb(0xDD, 0xAC, 0x7C),
        Color32::from_rgb(0x9A, 0xA8, 0xFF),
    ];
    match id {
        ChannelId::MASTER => TEXT,
        ChannelId::GAME => Color32::from_rgb(0x58, 0xD6, 0xA2),
        ChannelId::CHAT => Color32::from_rgb(0x71, 0xB8, 0xFF),
        ChannelId::MEDIA => Color32::from_rgb(0xFF, 0x7E, 0xA8),
        ChannelId::AUX => Color32::from_rgb(0xC3, 0x9D, 0xFF),
        ChannelId::MIC => Color32::from_rgb(0xFF, 0x93, 0x62),
        ChannelId(n) => CUSTOM[n as usize % CUSTOM.len()],
    }
}

/// Icônes proposées pour les canaux ajoutés : nom enregistré, dessin, libellé.
pub const CHANNEL_ICONS: [(&str, &str, &str); 28] = [
    ("waveform", fill::WAVEFORM, "Onde"),
    ("music", fill::MUSIC_NOTES, "Musique"),
    ("headphones", fill::HEADPHONES, "Casque"),
    ("microphone", fill::MICROPHONE_STAGE, "Micro de scène"),
    ("broadcast", fill::BROADCAST, "Diffusion"),
    ("radio", fill::RADIO, "Radio"),
    ("guitar", fill::GUITAR, "Guitare"),
    ("piano", fill::PIANO_KEYS, "Piano"),
    ("video", fill::VIDEO_CAMERA, "Caméra"),
    ("film", fill::FILM_SLATE, "Film"),
    ("television", fill::TELEVISION, "Télévision"),
    ("monitor", fill::MONITOR, "Écran"),
    ("globe", fill::GLOBE, "Navigateur"),
    ("discord", fill::DISCORD_LOGO, "Discord"),
    ("twitch", fill::TWITCH_LOGO, "Twitch"),
    ("spotify", fill::SPOTIFY_LOGO, "Spotify"),
    ("youtube", fill::YOUTUBE_LOGO, "YouTube"),
    ("phone", fill::PHONE, "Téléphone"),
    ("friends", fill::USERS_THREE, "Amis"),
    ("game", fill::GAME_CONTROLLER, "Manette"),
    ("sword", fill::SWORD, "Épée"),
    ("trophy", fill::TROPHY, "Trophée"),
    ("rocket", fill::ROCKET_LAUNCH, "Fusée"),
    ("robot", fill::ROBOT, "Robot"),
    ("lightning", fill::LIGHTNING, "Éclair"),
    ("heart", fill::HEART, "Cœur"),
    ("bell", fill::BELL, "Cloche"),
    ("study", fill::GRADUATION_CAP, "Études"),
];

/// Dessin d'un canal. Un nom inconnu, venu d'une autre version, donne l'icône par défaut.
pub fn channel_icon(id: ChannelId, chosen: Option<&str>) -> &'static str {
    match id {
        ChannelId::MASTER => fill::SLIDERS,
        ChannelId::GAME => fill::GAME_CONTROLLER,
        ChannelId::CHAT => fill::CHAT_CIRCLE_DOTS,
        ChannelId::MEDIA => fill::MUSIC_NOTES,
        ChannelId::AUX => fill::PLUGS,
        ChannelId::MIC => fill::MICROPHONE,
        _ => CHANNEL_ICONS
            .iter()
            .find(|(name, ..)| Some(*name) == chosen)
            .map_or(fill::WAVEFORM, |(_, glyph, _)| glyph),
    }
}

/// Bahnschrift, le DIN de Windows : titres et libellés.
pub fn display(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("display".into()))
}

/// Bahnschrift étroit : chiffres et horodatages.
pub fn digits(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("digits".into()))
}

pub fn text(size: f32) -> FontId {
    FontId::proportional(size)
}

pub fn strong(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("strong".into()))
}

/// Réglages communs aux menus déroulants, que egui serre davantage par défaut.
pub fn menu(ui: &mut egui::Ui) {
    let style = ui.style_mut();
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    style.spacing.item_spacing.y = 4.0;
    style.visuals.selection.bg_fill = line();
}

pub fn icon(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("icon".into()))
}

pub fn icon_fill(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("icon-fill".into()))
}

pub fn alpha(color: Color32, opacity: f32) -> Color32 {
    color.gamma_multiply(opacity.clamp(0.0, 1.0))
}

pub fn mix(from: Color32, to: Color32, amount: f32) -> Color32 {
    from.lerp_to_gamma(to, amount.clamp(0.0, 1.0))
}

pub fn install(ctx: &egui::Context) {
    install_fonts(ctx);
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Heading, display(24.0)),
            (TextStyle::Body, text(14.0)),
            (TextStyle::Button, text(14.0)),
            (TextStyle::Small, text(12.0)),
            (TextStyle::Monospace, digits(14.0)),
        ]
        .into();
        style.animation_time = 0.14;
        style.interaction.selectable_labels = false;
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 7.0);
        style.spacing.interact_size = egui::vec2(36.0, 32.0);
        style.spacing.menu_margin = Margin::same(8);
        style.spacing.combo_height = 320.0;
        style.spacing.scroll.floating_allocated_width = 0.0;

        let visuals = &mut style.visuals;
        visuals.dark_mode = true;
        visuals.override_text_color = None;
        visuals.window_corner_radius = RADIUS;
        visuals.menu_corner_radius = RADIUS;
        visuals.error_fg_color = DANGER;
        let shadow = Shadow {
            offset: [0, 6],
            blur: 20,
            spread: 0,
            color: Color32::from_black_alpha(90),
        };
        visuals.popup_shadow = shadow;
        visuals.window_shadow = shadow;
        visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
    });
    personalize(ctx, DEFAULT_ACCENT, DEFAULT_BACKGROUND);
}

fn paint(visuals: &mut egui::Visuals, p: &Palette) {
    visuals.weak_text_color = Some(p.muted);
    visuals.panel_fill = p.bg;
    visuals.window_fill = p.raised;
    visuals.window_stroke = Stroke::new(1.0, p.line);
    visuals.extreme_bg_color = p.sunken;
    visuals.faint_bg_color = p.surface;
    visuals.hyperlink_color = p.accent;
    visuals.selection.bg_fill = alpha(p.accent, 0.35);
    visuals.selection.stroke = Stroke::new(1.0, p.accent);
    let widgets = &mut visuals.widgets;
    for (state, background) in [
        (&mut widgets.noninteractive, p.surface),
        (&mut widgets.inactive, p.surface),
        (&mut widgets.hovered, p.raised),
        (&mut widgets.active, p.line),
        (&mut widgets.open, p.raised),
    ] {
        state.bg_fill = background;
        state.weak_bg_fill = background;
        state.bg_stroke = Stroke::NONE;
        state.fg_stroke = Stroke::new(1.0, TEXT);
        state.corner_radius = RADIUS_SMALL;
        state.expansion = 0.0;
    }
    widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.line);
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let fallback = fonts.families[&FontFamily::Proportional].clone();
    let system = |file: &str| std::fs::read(format!(r"C:\Windows\Fonts\{file}")).ok();
    let varied = |bytes: Vec<u8>, coords: &[(&[u8; 4], f32)]| {
        Arc::new(FontData::from_owned(bytes).tweak(FontTweak {
            coords: VariationCoords::new(coords.iter().copied()),
            ..FontTweak::default()
        }))
    };

    // Polices livrées avec Windows 10 et 11 ; à défaut, celles d'egui prennent le relais.
    if let Some(bytes) = system("SegUIVar.ttf").or_else(|| system("segoeui.ttf")) {
        let regular = varied(bytes.clone(), &[(b"wght", 400.0), (b"opsz", 10.5)]);
        let strong = varied(bytes, &[(b"wght", 600.0), (b"opsz", 10.5)]);
        fonts.font_data.insert("text".into(), regular);
        fonts.font_data.insert("strong".into(), strong);
    }
    if let Some(bytes) = system("bahnschrift.ttf") {
        let display = varied(bytes.clone(), &[(b"wght", 600.0), (b"wdth", 100.0)]);
        let digits = varied(bytes, &[(b"wght", 500.0), (b"wdth", 80.0)]);
        fonts.font_data.insert("display".into(), display);
        fonts.font_data.insert("digits".into(), digits);
    }
    for (name, bytes) in [
        ("icon", egui_phosphor::Variant::Regular.font_bytes()),
        ("icon-fill", egui_phosphor::Variant::Fill.font_bytes()),
    ] {
        fonts
            .font_data
            .insert(name.into(), Arc::new(FontData::from_static(bytes)));
    }

    for name in ["text", "strong", "display", "digits", "icon", "icon-fill"] {
        let mut chain = Vec::new();
        if fonts.font_data.contains_key(name) {
            chain.push(name.to_owned());
        }
        if name != "text" && fonts.font_data.contains_key("text") {
            chain.push("text".to_owned());
        }
        chain.extend(fallback.iter().cloned());
        let family = if name == "text" {
            FontFamily::Proportional
        } else {
            FontFamily::Name(name.into())
        };
        fonts.families.insert(family, chain);
    }
    ctx.set_fonts(fonts);
}

pub mod icons {
    //! Icônes au trait utilisées dans l'interface.
    pub use super::regular::{
        ARROW_COUNTER_CLOCKWISE, ARROW_SQUARE_OUT, CAMERA, CARET_DOWN, CARET_LEFT, CARET_RIGHT,
        CHECK, COPY, CORNERS_IN, CORNERS_OUT, DOTS_THREE, DOTS_THREE_VERTICAL, DOWNLOAD_SIMPLE,
        FADERS, FILM_STRIP, FOLDER_OPEN, GEAR_SIX, GRID_FOUR, HEADPHONES, LINK, LINK_BREAK, LIST,
        MAGNIFYING_GLASS, MICROPHONE, MICROPHONE_SLASH, PENCIL_SIMPLE, PLUS, SKIP_BACK,
        SKIP_FORWARD, SLIDERS_HORIZONTAL, SPEAKER_HIGH, SPEAKER_SLASH, STAR, TRASH, WARNING, X,
    };
}

pub mod icons_fill {
    //! Icônes pleines, pour les états actifs.
    pub use super::fill::{
        CHECK, DOWNLOAD_SIMPLE, FADERS, FILM_STRIP, GEAR_SIX, PAUSE, PLAY, SCISSORS, STAR,
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXTREMES: [[u8; 3]; 6] = [
        [0, 0, 0],
        [0, 0, 255],
        [255, 0, 0],
        [0, 255, 0],
        [0x2E, 0x1F, 0x32],
        [255, 255, 255],
    ];

    #[test]
    fn any_pair_of_colors_stays_readable() {
        let accents = ACCENTS.iter().map(|(c, _)| *c).chain(EXTREMES);
        for accent in accents {
            for background in BACKGROUNDS.iter().map(|(c, _)| *c).chain(EXTREMES) {
                let p = Palette::new(accent, background);
                let check = |ink, under, least: f32, what: &str| {
                    let got = contrast(ink, under);
                    assert!(got >= least, "{what} {got} : {accent:?} sur {background:?}");
                };
                check(p.accent, p.surface, 4.0, "accent");
                check(p.accent, ON_ACCENT, 4.5, "texte sur l'accent");
                check(TEXT, p.raised, 6.0, "texte");
                check(p.muted, p.surface, 4.5, "texte secondaire");
                check(p.faint, p.surface, 3.5, "légende");
            }
        }
    }

    #[test]
    fn proposed_colors_are_kept_as_they_are() {
        for (accent, name) in ACCENTS {
            let [r, g, b] = accent;
            let kept = Palette::new(accent, DEFAULT_BACKGROUND).accent;
            assert_eq!(kept, Color32::from_rgb(r, g, b), "{name}");
        }
        for (background, name) in BACKGROUNDS {
            let [r, g, b] = background;
            let kept = Palette::new(DEFAULT_ACCENT, background).bg;
            assert_eq!(kept, Color32::from_rgb(r, g, b), "{name}");
        }
    }
}
