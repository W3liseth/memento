//! Fenêtre de l'annonce, par le serveur X ou par XWayland.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{self, SK, SO};
use x11rb::protocol::xproto::*;
use x11rb::wrapper::ConnectionExt as _;

use super::drawing::Picture;
use super::{Life, MARGIN, MEMENTO_IN_FRONT, Notice, State};
use crate::system::x11::Desk;

/// Prises en cours qui filment un écran entier, donc aussi les annonces.
static SCREENS_FILMED: AtomicUsize = AtomicUsize::new(0);
/// Annonces à l'écran.
static VISIBLE: AtomicUsize = AtomicUsize::new(0);

/// Tant qu'il existe, un écran entier est filmé : aucune annonce ne se montre.
pub(crate) struct Screening(());

impl Screening {
    /// Rend la main quand plus aucune annonce n'est visible.
    pub fn start() -> Self {
        SCREENS_FILMED.fetch_add(1, Ordering::SeqCst);
        for _ in 0..100 {
            if VISIBLE.load(Ordering::SeqCst) == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Self(())
    }
}

impl Drop for Screening {
    fn drop(&mut self) {
        SCREENS_FILMED.fetch_sub(1, Ordering::SeqCst);
    }
}

fn is_filmed() -> bool {
    SCREENS_FILMED.load(Ordering::SeqCst) > 0
}

/// Montre l'annonce sur l'écran de la fenêtre active. Si c'est Memento, seules celles qui le
/// demandent s'affichent.
pub(crate) fn show(notice: Notice) {
    let life = Life::new(notice.kind);
    if is_filmed() || MEMENTO_IN_FRONT.load(Ordering::Relaxed) && !notice.over_memento {
        return;
    }
    // Une annonce manquée est sans gravité : le clip, lui, est enregistré.
    let _ = std::thread::Builder::new()
        .name("annonce".into())
        .spawn(move || {
            VISIBLE.fetch_add(1, Ordering::SeqCst);
            let _ = present(&notice, &life);
            VISIBLE.fetch_sub(1, Ordering::SeqCst);
        });
}

fn present(notice: &Notice, life: &Life) -> Result<()> {
    let desk = Desk::open()?;
    let scale = scale(&desk);
    let picture = Picture::draw(notice, scale)?;
    let screen = area(&desk)?;
    let margin = (MARGIN * scale) as i32;
    let corner = (
        i32::from(screen.x) + i32::from(screen.width) - margin - picture.width as i32,
        i32::from(screen.y) + margin,
    );
    let window = Banner::create(&desk, &picture)?;
    let mut shown = None;
    while let Some(state) = life.state(scale) {
        // Relu après l'ouverture de la fenêtre : une prise a pu commencer entre-temps.
        if is_filmed() {
            break;
        }
        let state = window.settle(state);
        if shown != Some(state) {
            window.paint(&picture, corner, state)?;
            shown = Some(state);
        }
        life.rest();
    }
    window.close()
}

/// Échelle de l'affichage, que le bureau écrit dans ses ressources.
fn scale(desk: &Desk) -> f32 {
    let kind = AtomEnum::STRING;
    let ask = desk.conn.get_property(
        false,
        desk.root,
        AtomEnum::RESOURCE_MANAGER,
        kind,
        0,
        1 << 16,
    );
    let reply = ask.ok().and_then(|cookie| cookie.reply().ok());
    let text = reply.map(|r| String::from_utf8_lossy(&r.value).into_owned());
    let dpi = text.iter().flat_map(|text| text.lines()).find_map(|line| {
        let value = line.strip_prefix("Xft.dpi:")?;
        value.trim().parse::<f32>().ok()
    });
    dpi.map_or(1.0, |dpi| (dpi / 96.0).clamp(1.0, 4.0))
}

/// Écran de la fenêtre active, ou l'écran principal.
fn area(desk: &Desk) -> Result<Rectangle> {
    let monitors = desk.conn.randr_get_monitors(desk.root, true)?.reply();
    let monitors = monitors.map(|m| m.monitors).unwrap_or_default();
    let active = desk
        .numbers(desk.root, desk.atoms._NET_ACTIVE_WINDOW)
        .into_iter()
        .find(|window| *window != 0);
    let middle = active.and_then(|window| {
        let size = desk.conn.get_geometry(window).ok()?.reply().ok()?;
        let (x, y) = (size.width as i16 / 2, size.height as i16 / 2);
        let place = desk.conn.translate_coordinates(window, desk.root, x, y);
        let place = place.ok()?.reply().ok()?;
        Some((i32::from(place.dst_x), i32::from(place.dst_y)))
    });
    let holds = |m: &&x11rb::protocol::randr::MonitorInfo| {
        let within = |at: i32, from: i16, length: u16| {
            (i32::from(from)..i32::from(from) + i32::from(length)).contains(&at)
        };
        middle.is_some_and(|(x, y)| within(x, m.x, m.width) && within(y, m.y, m.height))
    };
    let chosen = monitors
        .iter()
        .find(holds)
        .or_else(|| monitors.iter().find(|m| m.primary))
        .or_else(|| monitors.first());
    if let Some(m) = chosen {
        return Ok(Rectangle {
            x: m.x,
            y: m.y,
            width: m.width,
            height: m.height,
        });
    }
    let whole = desk.conn.get_geometry(desk.root)?.reply()?;
    Ok(Rectangle {
        x: 0,
        y: 0,
        width: whole.width,
        height: whole.height,
    })
}

struct Banner<'a> {
    desk: &'a Desk,
    window: Window,
    brush: Gcontext,
    /// Un gestionnaire de composition mêle la fenêtre à ce qu'elle couvre.
    blended: bool,
}

impl<'a> Banner<'a> {
    fn create(desk: &'a Desk, picture: &Picture) -> Result<Self> {
        let conn = &desk.conn;
        let screen = &conn.setup().roots[desk.screen];
        let deep = screen.allowed_depths.iter().find(|d| d.depth == 32);
        let visual = deep.and_then(|depth| {
            let mut visuals = depth.visuals.iter();
            visuals.find(|v| v.class == VisualClass::TRUE_COLOR && v.red_mask == 0xFF_0000)
        });
        let visual = visual.context("serveur X sans transparence")?.visual_id;
        let manager = format!("_NET_WM_CM_S{}", desk.screen);
        let manager = conn.intern_atom(false, manager.as_bytes())?.reply()?.atom;
        let blended = conn.get_selection_owner(manager)?.reply()?.owner != 0;

        let colors = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, colors, desk.root, visual)?;
        let window = conn.generate_id()?;
        let look = CreateWindowAux::new()
            .background_pixel(0)
            .border_pixel(0)
            .colormap(colors)
            // Ni cadre, ni barre des tâches, ni prise du clavier.
            .override_redirect(1);
        conn.create_window(
            32,
            window,
            desk.root,
            0,
            0,
            picture.width as u16,
            picture.height as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &look,
        )?
        .check()?;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            desk.atoms._NET_WM_NAME,
            desk.atoms.UTF8_STRING,
            b"Memento",
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            desk.atoms._NET_WM_WINDOW_TYPE,
            AtomEnum::ATOM,
            &[desk.atoms._NET_WM_WINDOW_TYPE_NOTIFICATION],
        )?;
        // Les clics vont au jeu, en dessous.
        shape::rectangles(
            conn,
            SO::SET,
            SK::INPUT,
            ClipOrdering::UNSORTED,
            window,
            0,
            0,
            &[],
        )?;
        if !blended {
            // Sans transparence, on découpe au moins les coins.
            let rows = solid_rows(picture);
            let order = ClipOrdering::YX_BANDED;
            shape::rectangles(conn, SO::SET, SK::BOUNDING, order, window, 0, 0, &rows)?;
        }
        let brush = conn.generate_id()?;
        conn.create_gc(brush, window, &CreateGCAux::new())?
            .check()?;
        Ok(Self {
            desk,
            window,
            brush,
            blended,
        })
    }

    /// Sans transparence, l'annonce est là ou n'y est pas.
    fn settle(&self, state: State) -> State {
        if self.blended {
            return state;
        }
        State {
            opacity: 255,
            shift: 0,
        }
    }

    fn paint(&self, picture: &Picture, corner: (i32, i32), state: State) -> Result<()> {
        let conn = &self.desk.conn;
        let opacity = u32::from(state.opacity);
        let little = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
        let mut bytes = Vec::with_capacity(picture.pixels.len() * 4);
        for pixel in &picture.pixels {
            let [r, g, b, a] = pixel.map(|value| u32::from(value) * opacity / 255);
            let value = a << 24 | r << 16 | g << 8 | b;
            bytes.extend(if little {
                value.to_le_bytes()
            } else {
                value.to_be_bytes()
            });
        }
        let place = ConfigureWindowAux::new()
            .x(corner.0 + state.shift)
            .y(corner.1)
            .stack_mode(StackMode::ABOVE);
        conn.configure_window(self.window, &place)?;
        conn.map_window(self.window)?;
        // Une requête a une taille limitée : l'image part par bandes.
        let row = picture.width as usize * 4;
        let rows = ((conn.maximum_request_bytes() - 64) / row).clamp(1, 256);
        for (index, band) in bytes.chunks(rows * row).enumerate() {
            conn.put_image(
                ImageFormat::Z_PIXMAP,
                self.window,
                self.brush,
                picture.width as u16,
                (band.len() / row) as u16,
                0,
                (index * rows) as i16,
                0,
                32,
                band,
            )?;
        }
        conn.sync()?;
        Ok(())
    }

    /// Rend la main une fois la fenêtre vraiment retirée.
    fn close(self) -> Result<()> {
        self.desk.conn.destroy_window(self.window)?;
        self.desk.conn.sync()?;
        Ok(())
    }
}

/// Partie opaque de chaque ligne.
fn solid_rows(picture: &Picture) -> Vec<Rectangle> {
    let rows = picture.pixels.chunks(picture.width as usize).enumerate();
    rows.filter_map(|(y, row)| {
        let solid = |pixel: &[u8; 4]| pixel[3] >= 128;
        let first = row.iter().position(solid)?;
        let last = row.iter().rposition(solid)?;
        Some(Rectangle {
            x: first as i16,
            y: y as i16,
            width: (last + 1 - first) as u16,
            height: 1,
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::Kind;

    /// Pixels de l'écran, bleu, vert, rouge et rien.
    fn screenshot(desk: &Desk) -> (GetGeometryReply, Vec<u8>) {
        let size = desk.conn.get_geometry(desk.root).expect("écran");
        let size = size.reply().expect("écran");
        let (kind, planes) = (ImageFormat::Z_PIXMAP, u32::MAX);
        let picture = desk
            .conn
            .get_image(kind, desk.root, 0, 0, size.width, size.height, planes);
        let picture = picture.expect("écran").reply().expect("écran").data;
        (size, picture)
    }

    #[test]
    #[ignore = "demande un serveur X à part"]
    fn a_notice_leaves_when_a_screen_is_filmed() {
        let desk = Desk::open().expect("serveur X");
        let black = ChangeWindowAttributesAux::new().background_pixel(0);
        let conn = &desk.conn;
        conn.change_window_attributes(desk.root, &black)
            .expect("fond");
        conn.clear_area(false, desk.root, 0, 0, 0, 0).expect("fond");
        conn.sync().expect("fond");
        let lit = || {
            let (_, picture) = screenshot(&desk);
            picture.chunks(4).filter(|p| p[..3] != [0, 0, 0]).count()
        };
        let wait = || std::thread::sleep(Duration::from_millis(600));
        let announce = |title: &str| {
            show(Notice {
                kind: Kind::Done,
                title: title.to_owned(),
                detail: "Hunt Showdown 1896 · 1 min 30".to_owned(),
                over_memento: false,
            });
            wait();
        };
        let keep = |name: &str| {
            let (size, picture) = screenshot(&desk);
            let folder = std::env::var_os("MEMENTO_DATA_DIR").expect("MEMENTO_DATA_DIR");
            let file = std::path::Path::new(&folder).join(name);
            let file = std::fs::File::create(file).expect("image");
            let mut image = png::Encoder::new(file, size.width.into(), size.height.into());
            image.set_color(png::ColorType::Rgb);
            let colors = picture.chunks(4).flat_map(|p| [p[2], p[1], p[0]]);
            let mut writer = image.write_header().expect("image");
            let colors: Vec<u8> = colors.collect();
            writer.write_image_data(&colors).expect("image");
        };

        assert_eq!(lit(), 0);
        announce("Clip enregistré");
        assert!(lit() > 10_000, "l'annonce se voit : {}", lit());
        keep("annonce.png");
        let filming = Screening::start();
        assert_eq!(lit(), 0, "retirée dès qu'un écran est filmé");
        announce("Clip enregistré");
        assert_eq!(lit(), 0, "aucune annonce pendant ce temps");
        drop(filming);
        assert_eq!(lit(), 0);

        // Un gestionnaire de composition prend sa place : l'annonce devient transparente.
        let owner = conn.generate_id().expect("numéro");
        let look = CreateWindowAux::new();
        let (copy, class) = (x11rb::COPY_FROM_PARENT, WindowClass::INPUT_ONLY);
        conn.create_window(0, owner, desk.root, 0, 0, 1, 1, 0, class, copy, &look)
            .expect("fenêtre");
        let manager = conn.intern_atom(false, b"_NET_WM_CM_S0").expect("nom");
        let manager = manager.reply().expect("nom").atom;
        conn.set_selection_owner(owner, manager, x11rb::CURRENT_TIME)
            .expect("rôle");
        conn.sync().expect("rôle");
        announce("Tampon actif");
        assert!(lit() > 10_000);
        keep("annonce-transparente.png");
        super::super::set_memento_in_front(true);
        announce("Clip enregistré");
        assert_eq!(lit(), 0, "Memento est devant : sa page le dit déjà");
    }
}
