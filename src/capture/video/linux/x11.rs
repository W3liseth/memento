//! Images d'un écran ou d'une fenêtre X11, lues dans une mémoire partagée avec le serveur.
//!
//! Une fenêtre se lit dans sa propre image : ce qui passe devant, annonces de Memento comprises,
//! n'y est pas.

use anyhow::{Context, Result, bail, ensure};
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::composite::{self, Redirect};
use x11rb::protocol::xproto::{ConnectionExt, Drawable, ImageFormat, ImageOrder, MapState, Window};
use x11rb::protocol::{ErrorKind, shm, xfixes};
use x11rb::x11_utils::X11Error;

use super::picture::Shot;
use crate::capture::sources::{self, Target};
use crate::system::x11::{Desk, is_wayland};

/// Partie d'un dessin à lire, et sa place sur le bureau.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Frame {
    drawable: Drawable,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    /// Coin de cette partie sur le bureau.
    corner: (i32, i32),
}

pub(super) enum Look<'a> {
    Shot(Shot<'a>),
    /// Fenêtre réduite : rien à voir pour l'instant.
    Hidden,
    Closed,
}

pub(super) struct Camera {
    desk: Desk,
    target: Target,
    cursor: bool,
    memory: Option<Memory>,
    /// Copie, quand le serveur ne partage pas sa mémoire.
    copy: Vec<u8>,
    /// Image nommée d'une fenêtre qui dépasse du bureau, et la taille pour laquelle elle vaut.
    pixmap: Option<(Drawable, u16, u16)>,
}

impl Camera {
    pub fn open(target: Target, cursor: bool) -> Result<Self> {
        let desk = Desk::open()?;
        let setup = desk.conn.setup();
        let screen = &setup.roots[desk.screen];
        let formats = &setup.pixmap_formats;
        let packed = |depth: u8| {
            let format = formats.iter().find(|f| f.depth == depth);
            format.is_some_and(|f| f.bits_per_pixel == 32)
        };
        ensure!(
            setup.image_byte_order == ImageOrder::LSB_FIRST
                && matches!(screen.root_depth, 24 | 32)
                && packed(screen.root_depth),
            "écran en {} bits par pixel, au lieu de 24",
            screen.root_depth
        );
        if let Target::Window(handle) = target {
            composite::query_version(&desk.conn, 0, 4)?.reply()?;
            // Sous Wayland, chaque fenêtre a déjà son image, et la lui redonner la ralentirait.
            if !is_wayland() {
                let window = handle as Window;
                let ask =
                    composite::redirect_window(&desk.conn, window, Redirect::AUTOMATIC)?.check();
                ask.context("cette fenêtre ne se laisse pas filmer")?;
            }
        }
        let cursor = cursor && xfixes::query_version(&desk.conn, 5, 0)?.reply().is_ok();
        Ok(Self {
            desk,
            target,
            cursor,
            memory: None,
            copy: Vec::new(),
            pixmap: None,
        })
    }

    /// Ce qu'il faut lire en ce moment. `None` si la fenêtre est réduite.
    fn frame(&mut self) -> Result<Option<Frame>, ReplyError> {
        let handle = match self.target {
            Target::Monitor(handle) => {
                // Un écran débranché n'a plus de place.
                let Some((x, y, width, height)) = sources::monitor_place(handle) else {
                    return Err(gone());
                };
                return Ok(Some(Frame {
                    drawable: self.desk.root,
                    x: x as i16,
                    y: y as i16,
                    width: width as u16,
                    height: height as u16,
                    corner: (x, y),
                }));
            }
            Target::Window(handle) => handle as Window,
        };
        let conn = &self.desk.conn;
        let shown = conn.get_window_attributes(handle)?;
        let size = conn.get_geometry(handle)?;
        let corner = conn.translate_coordinates(handle, self.desk.root, 0, 0)?;
        let edges = self
            .desk
            .numbers(handle, self.desk.atoms._GTK_FRAME_EXTENTS);
        let (shown, size, corner) = (shown.reply()?, size.reply()?, corner.reply()?);
        if shown.map_state != MapState::VIEWABLE {
            return Ok(None);
        }
        // Une fenêtre qui dessine sa propre ombre la compte dans sa taille.
        let [left, right, top, bottom] = <[u32; 4]>::try_from(edges).unwrap_or([0; 4]);
        let inside = |length: u16, before: u32, after: u32| {
            let rest = u32::from(length).checked_sub(before + after);
            rest.filter(|rest| *rest > 1).map(|rest| rest as u16)
        };
        let (width, height, left, top) = match (
            inside(size.width, left, right),
            inside(size.height, top, bottom),
        ) {
            (Some(width), Some(height)) => (width, height, left as i16, top as i16),
            _ => (size.width, size.height, 0, 0),
        };
        let mut frame = Frame {
            drawable: handle,
            x: left,
            y: top,
            width,
            height,
            corner: (
                i32::from(corner.dst_x) + i32::from(left),
                i32::from(corner.dst_y) + i32::from(top),
            ),
        };
        let screen = &conn.setup().roots[self.desk.screen];
        let inside = |at: i32, length: u16, limit: u16| {
            at >= 0 && at + i32::from(length) <= i32::from(limit)
        };
        if inside(frame.corner.0, width, screen.width_in_pixels)
            && inside(frame.corner.1, height, screen.height_in_pixels)
        {
            self.forget_pixmap()?;
        } else {
            // Le serveur refuse de lire une fenêtre qui dépasse du bureau, mais pas son image.
            let known = self
                .pixmap
                .filter(|(_, w, h)| (*w, *h) == (size.width, size.height));
            let pixmap = match known {
                Some((pixmap, ..)) => pixmap,
                None => {
                    self.forget_pixmap()?;
                    let conn = &self.desk.conn;
                    let pixmap = conn.generate_id().map_err(|_| gone())?;
                    composite::name_window_pixmap(conn, handle, pixmap)?.check()?;
                    self.pixmap = Some((pixmap, size.width, size.height));
                    pixmap
                }
            };
            frame.drawable = pixmap;
            frame.x += size.border_width as i16;
            frame.y += size.border_width as i16;
        }
        Ok(Some(frame))
    }

    fn forget_pixmap(&mut self) -> Result<(), ReplyError> {
        if let Some((pixmap, ..)) = self.pixmap.take() {
            self.desk.conn.free_pixmap(pixmap)?;
        }
        Ok(())
    }

    /// Taille de la source, sans lire son image.
    pub fn size(&mut self) -> Result<Option<(u32, u32)>> {
        let frame = self.frame().context("cette fenêtre a disparu")?;
        Ok(frame.map(|f| (f.width.into(), f.height.into())))
    }

    pub fn look(&mut self) -> Result<Look<'_>> {
        let frame = match self.frame() {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(Look::Hidden),
            Err(e) => return refused(e),
        };
        if let Err(e) = self.read(&frame) {
            return refused(e.downcast::<ReplyError>()?);
        }
        let (width, height) = (u32::from(frame.width), u32::from(frame.height));
        let stride = frame.width as usize * 4;
        let length = stride * height as usize;
        let cursor = if self.cursor {
            let ask = xfixes::get_cursor_image(&self.desk.conn)?;
            ask.reply().ok()
        } else {
            None
        };
        let data = match &mut self.memory {
            Some(memory) => &mut memory.bytes_mut()[..length],
            None => &mut self.copy[..length],
        };
        if let Some(cursor) = cursor {
            let left = i32::from(cursor.x) - i32::from(cursor.xhot) - frame.corner.0;
            let top = i32::from(cursor.y) - i32::from(cursor.yhot) - frame.corner.1;
            let size = (cursor.width.into(), cursor.height.into());
            lay(
                data,
                (width, height),
                &cursor.cursor_image,
                size,
                (left, top),
            );
        }
        Ok(Look::Shot(Shot {
            width,
            height,
            swapped: false,
            stride,
            data,
        }))
    }

    /// Range l'image dans la mémoire partagée, ou dans `copy`.
    fn read(&mut self, frame: &Frame) -> Result<()> {
        let conn = &self.desk.conn;
        let length = frame.width as usize * frame.height as usize * 4;
        if self.memory.as_ref().is_none_or(|m| m.length < length) {
            if let Some(memory) = self.memory.take() {
                shm::detach(conn, memory.segment)?;
            }
            // Serveur sur une autre machine : l'image passera par la connexion.
            self.memory = Memory::share(&self.desk, length).ok();
        }
        if let Some(memory) = &self.memory {
            let ask = shm::get_image(
                conn,
                frame.drawable,
                frame.x,
                frame.y,
                frame.width,
                frame.height,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                memory.segment,
                0,
            )?;
            let reply = ask.reply()?;
            ensure!(
                reply.size as usize == length,
                "image de {} octets au lieu de {length}",
                reply.size
            );
            return Ok(());
        }
        let reply = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                frame.drawable,
                frame.x,
                frame.y,
                frame.width,
                frame.height,
                !0,
            )?
            .reply()?;
        ensure!(reply.data.len() >= length, "image incomplète");
        self.copy = reply.data;
        Ok(())
    }
}

fn gone() -> ReplyError {
    ReplyError::X11Error(X11Error {
        error_kind: ErrorKind::Window,
        error_code: 0,
        sequence: 0,
        bad_value: 0,
        minor_opcode: 0,
        major_opcode: 0,
        extension_name: None,
        request_name: None,
    })
}

/// Une fenêtre peut se fermer ou se réduire entre deux questions.
fn refused(error: ReplyError) -> Result<Look<'static>> {
    match error {
        ReplyError::X11Error(e) => match e.error_kind {
            ErrorKind::Window | ErrorKind::Drawable | ErrorKind::Pixmap => Ok(Look::Closed),
            ErrorKind::Match => Ok(Look::Hidden),
            kind => bail!("le serveur X refuse de donner l'image ({kind:?})"),
        },
        e @ ReplyError::ConnectionError(_) => Err(e).context("le serveur X ne répond plus"),
    }
}

/// Pose le curseur, dont les couleurs sont déjà multipliées par l'opacité.
fn lay(
    image: &mut [u8],
    (width, height): (u32, u32),
    cursor: &[u32],
    (cursor_width, cursor_height): (u32, u32),
    (left, top): (i32, i32),
) {
    let rows = cursor.chunks_exact(cursor_width.max(1) as usize);
    for (row, y) in rows.take(cursor_height as usize).zip(top..) {
        if y < 0 || y >= height as i32 {
            continue;
        }
        for (color, x) in row.iter().zip(left..) {
            if x < 0 || x >= width as i32 {
                continue;
            }
            let start = (y as usize * width as usize + x as usize) * 4;
            let [blue, green, red, alpha] = color.to_le_bytes();
            let under = 255 - u32::from(alpha);
            for (pixel, over) in image[start..start + 3].iter_mut().zip([blue, green, red]) {
                *pixel = over.saturating_add((u32::from(*pixel) * under / 255) as u8);
            }
        }
    }
}

/// Mémoire que le serveur X remplit lui-même.
struct Memory {
    segment: shm::Seg,
    address: *mut u8,
    length: usize,
}

// SAFETY: la mémoire n'est lue et écrite que par celui qui possède cette structure.
unsafe impl Send for Memory {}

impl Memory {
    fn share(desk: &Desk, length: usize) -> Result<Self> {
        shm::query_version(&desk.conn)?.reply()?;
        // SAFETY: segment neuf, attaché ici puis par le serveur. Marqué pour suppression aussitôt :
        // le système le libère quand plus personne n'y est attaché, même après un plantage.
        unsafe {
            let id = libc::shmget(libc::IPC_PRIVATE, length, libc::IPC_CREAT | 0o600);
            ensure!(id >= 0, "mémoire partagée refusée");
            let address = libc::shmat(id, std::ptr::null(), 0);
            let attached = if address as isize == -1 {
                Err(anyhow::anyhow!("mémoire partagée refusée"))
            } else {
                attach(desk, id as u32)
            };
            libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut());
            match attached {
                Ok(segment) => Ok(Self {
                    segment,
                    address: address.cast(),
                    length,
                }),
                Err(e) => {
                    if address as isize != -1 {
                        libc::shmdt(address);
                    }
                    Err(e)
                }
            }
        }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `length` octets attachés jusqu'à Drop. Le serveur n'y écrit que pendant
        // `Camera::read`, qui attend sa réponse et demande `&mut Camera`.
        unsafe { std::slice::from_raw_parts_mut(self.address, self.length) }
    }
}

fn attach(desk: &Desk, id: u32) -> Result<shm::Seg> {
    let segment = desk.conn.generate_id()?;
    shm::attach(&desk.conn, segment, id, false)?.check()?;
    Ok(segment)
}

impl Drop for Memory {
    fn drop(&mut self) {
        // SAFETY: adresse rendue par shmat, détachée une seule fois.
        unsafe { libc::shmdt(self.address.cast()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cursor_is_laid_over_the_picture_and_cut_at_its_edges() {
        let mut image = [100u8, 100, 100, 0].repeat(4);
        // Un pixel opaque, un à demi transparent, noirs tous les deux.
        let cursor = [0xFF00_0000, 0x8000_0000, 0, 0xFF00_0000];
        lay(&mut image, (2, 2), &cursor, (2, 2), (0, 1));
        assert_eq!(&image[..8], &[100, 100, 100, 0, 100, 100, 100, 0]);
        assert_eq!(&image[8..], &[0, 0, 0, 0, 49, 49, 49, 0]);
        lay(&mut image, (2, 2), &cursor, (2, 2), (-1, -1));
        assert_eq!(&image[..4], &[0, 0, 0, 0]);
        lay(&mut image, (2, 2), &cursor, (2, 2), (5, -9));
    }
}
