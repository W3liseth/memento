//! Fenêtre de l'annonce, dessinée avec GDI.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use super::{COLORS, Kind, Notice};

const HEIGHT: f32 = 66.0;
const LINE: f32 = 19.0;
/// Au-delà, la dernière ligne du détail est coupée.
const MAX_LINES: usize = 4;
const MARGIN: f32 = 24.0;
const TEXT_LEFT: f32 = 66.0;
const MAX_TEXT: f32 = 340.0;
const ENTER: f32 = 0.22;
const LEAVE: f32 = 0.35;

// Mêmes teintes que l'interface.
const TEXT: [u8; 3] = [0xF4, 0xEA, 0xDC];
const DANGER: [u8; 3] = [0xFF, 0x7A, 0x6B];

/// Numéro de l'annonce la plus récente : les précédentes se retirent aussitôt.
static LATEST: AtomicU64 = AtomicU64::new(0);

/// Montre l'annonce sur l'écran de la fenêtre active. Si c'est Memento, seules celles qui le
/// demandent s'affichent.
pub(crate) fn show(notice: Notice) {
    let number = LATEST.fetch_add(1, Ordering::Relaxed) + 1;
    // SAFETY: lectures sans condition sur la fenêtre active, qui peut être nulle.
    let monitor = unsafe {
        let window = GetForegroundWindow();
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        if pid == std::process::id() && !notice.over_memento {
            return;
        }
        MonitorFromWindow(window, MONITOR_DEFAULTTOPRIMARY).0 as isize
    };
    // Une annonce manquée est sans gravité : le clip, lui, est enregistré.
    let _ = std::thread::Builder::new()
        .name("annonce".into())
        .spawn(move || {
            let _ = present(&notice, HMONITOR(monitor as *mut _), number, true);
        });
}

fn present(notice: &Notice, monitor: HMONITOR, number: u64, hidden: bool) -> Result<()> {
    let (screen, scale) = monitor_area(monitor)?;
    let picture = Picture::draw(notice, scale)?;
    let window = Window::create()?;
    if hidden {
        window.hide_from_captures()?;
    }
    let margin = (MARGIN * scale) as i32;
    let corner = POINT {
        x: screen.right - margin - picture.width,
        y: screen.top + margin,
    };
    let lifetime = match notice.kind {
        Kind::Working => 120.0,
        Kind::Done => 3.6,
        Kind::Failed => 6.0,
    };
    let born = Instant::now();
    let mut shown = None;
    loop {
        window.pump();
        let age = born.elapsed().as_secs_f32();
        if age >= lifetime || LATEST.load(Ordering::Relaxed) != number {
            return Ok(());
        }
        let entering = 1.0 - (1.0 - (age / ENTER).min(1.0)).powi(3);
        let opacity = entering * ((lifetime - age) / LEAVE).min(1.0);
        let state = (
            (opacity * 255.0) as u8,
            ((1.0 - entering) * 18.0 * scale) as i32,
        );
        if shown != Some(state) {
            let at = POINT {
                x: corner.x + state.1,
                ..corner
            };
            window.paint(&picture, at, state.0)?;
            shown = Some(state);
        }
        // Immobile, l'annonce ne coûte plus rien au jeu.
        let moving = age < ENTER || age > lifetime - LEAVE;
        std::thread::sleep(Duration::from_millis(if moving { 12 } else { 50 }));
    }
}

fn monitor_area(monitor: HMONITOR) -> Result<(RECT, f32)> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let (mut dpi, mut dpi_y) = (96, 96);
    // SAFETY: pointeurs locaux valides ; un écran débranché entre-temps rend une erreur.
    unsafe {
        GetMonitorInfoW(monitor, &mut info)
            .ok()
            .context("écran introuvable")?;
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
    }
    Ok((info.rcMonitor, dpi as f32 / 96.0))
}

/// Montre une annonce sur un écran précis, exclue ou non des captures.
#[cfg(test)]
pub(crate) fn preview(notice: Notice, monitor: isize, hidden: bool) {
    let number = LATEST.fetch_add(1, Ordering::Relaxed) + 1;
    std::thread::spawn(move || {
        present(&notice, HMONITOR(monitor as *mut _), number, hidden).expect("annonce");
    });
}

struct Window(HWND);

extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: arguments transmis tels quels par Windows.
    unsafe { DefWindowProcW(window, message, w, l) }
}

impl Window {
    fn create() -> Result<Self> {
        const CLASS: PCWSTR = w!("MementoAnnonce");
        // SAFETY: la procédure est celle de Windows ; réenregistrer la classe échoue sans effet.
        unsafe {
            let instance = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                lpszClassName: CLASS,
                ..Default::default()
            };
            RegisterClassW(&class);
            let window = CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW,
                CLASS,
                w!("Memento"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )
            .context("création de l'annonce")?;
            Ok(Self(window))
        }
    }

    /// Demande Windows 10 2004 ou plus récent.
    fn hide_from_captures(&self) -> Result<()> {
        let mut affinity = 0;
        // SAFETY: fenêtre de ce thread, pointeur local valide.
        unsafe {
            SetWindowDisplayAffinity(self.0, WDA_EXCLUDEFROMCAPTURE)
                .context("exclusion des captures")?;
            GetWindowDisplayAffinity(self.0, &mut affinity)?;
        }
        ensure!(
            affinity == WDA_EXCLUDEFROMCAPTURE.0,
            "Windows n'exclut pas l'annonce des captures"
        );
        Ok(())
    }

    fn paint(&self, picture: &Picture, at: POINT, opacity: u8) -> Result<()> {
        let size = SIZE {
            cx: picture.width,
            cy: picture.height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            SourceConstantAlpha: opacity,
            AlphaFormat: AC_SRC_ALPHA as u8,
            ..Default::default()
        };
        // SAFETY: le contexte de `picture` contient un bitmap de la taille annoncée.
        unsafe {
            UpdateLayeredWindow(
                self.0,
                None,
                Some(&at),
                Some(&size),
                Some(picture.canvas.context),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .context("dessin de l'annonce")?;
            let _ = ShowWindow(self.0, SW_SHOWNOACTIVATE);
        }
        Ok(())
    }

    fn pump(&self) {
        let mut message = MSG::default();
        // SAFETY: messages de la fenêtre de ce thread.
        unsafe {
            while PeekMessageW(&mut message, Some(self.0), 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: fenêtre créée par ce thread, détruite une seule fois.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

/// Bitmap 32 bits dans lequel GDI sait écrire.
struct Canvas {
    context: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    pixels: *mut u32,
    length: usize,
}

impl Canvas {
    fn new(width: i32, height: i32) -> Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // de haut en bas
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = std::ptr::null_mut();
        // SAFETY: description valide ; contexte et bitmap sont libérés par Drop.
        unsafe {
            let context = CreateCompatibleDC(None);
            let bitmap = match CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut pixels, None, 0) {
                Ok(bitmap) => bitmap,
                Err(e) => {
                    let _ = DeleteDC(context);
                    return Err(e).context("bitmap de l'annonce");
                }
            };
            Ok(Self {
                context,
                bitmap,
                previous: SelectObject(context, bitmap.into()),
                pixels: pixels.cast(),
                length: (width * height) as usize,
            })
        }
    }

    fn pixels(&mut self) -> &mut [u32] {
        // SAFETY: attend la fin des écritures GDI ; la section vit aussi longtemps que `self`.
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.pixels, self.length)
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: objets créés par `new` et libérés une seule fois.
        unsafe {
            SelectObject(self.context, self.previous);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.context);
        }
    }
}

struct Font(HFONT);

impl Font {
    fn new(face: PCWSTR, size: f32, weight: FONT_WEIGHT) -> Self {
        // SAFETY: une police absente est remplacée par Windows.
        Self(unsafe {
            CreateFontW(
                -(size.round() as i32),
                0,
                0,
                0,
                weight.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                0,
                face,
            )
        })
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        // SAFETY: police créée par `new`.
        let _ = unsafe { DeleteObject(self.0.into()) };
    }
}

struct Picture {
    canvas: Canvas,
    width: i32,
    height: i32,
}

impl Picture {
    fn draw(notice: &Notice, scale: f32) -> Result<Self> {
        let colors = *COLORS.lock();
        let title_top = if notice.detail.is_empty() { 22.0 } else { 13.0 };
        let title_font = Font::new(w!("Bahnschrift"), 19.0 * scale, FW_SEMIBOLD);
        let detail_font = Font::new(w!("Segoe UI"), 14.0 * scale, FW_NORMAL);
        let probe = Canvas::new(1, 1)?;
        let details = wrap(&notice.detail, |text| {
            measure(&probe, &detail_font, text) <= (MAX_TEXT * scale) as i32
        });
        let mut lines = vec![(&title_font, &notice.title, title_top, TEXT)];
        for (index, line) in details.iter().enumerate() {
            let top = 36.0 + LINE * index as f32;
            lines.push((&detail_font, line, top, colors.muted));
        }
        let mut text_width = 0;
        for (font, text, _, _) in &lines {
            text_width = text_width.max(measure(&probe, font, text));
        }
        let text_width = text_width.min((MAX_TEXT * scale) as i32);
        let width = ((TEXT_LEFT + 22.0) * scale) as i32 + text_width;
        let extra = LINE * details.len().saturating_sub(1) as f32;
        let height = ((HEIGHT + extra) * scale) as i32;
        let mut canvas = Canvas::new(width, height)?;

        // GDI ignore la transparence : le texte est tracé en blanc sur noir, puis sert de masque.
        let mut inks = Vec::with_capacity(lines.len());
        for (font, text, top, color) in &lines {
            // Un texte vide n'a pas d'adresse valide, et DrawTextW la lirait quand même.
            if text.is_empty() {
                continue;
            }
            canvas.pixels().fill(0);
            let mut area = RECT {
                left: (TEXT_LEFT * scale) as i32,
                top: (top * scale) as i32,
                right: (TEXT_LEFT * scale) as i32 + text_width,
                bottom: height,
            };
            let mut units = HSTRING::from(text.as_str()).to_vec();
            // SAFETY: la police et le contexte vivent jusqu'à la fin de l'appel.
            unsafe {
                let previous = SelectObject(canvas.context, font.0.into());
                SetBkMode(canvas.context, TRANSPARENT);
                SetTextColor(canvas.context, COLORREF(0x00FF_FFFF));
                DrawTextW(
                    canvas.context,
                    &mut units,
                    &mut area,
                    DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                );
                SelectObject(canvas.context, previous);
            }
            let mask: Vec<u8> = canvas.pixels().iter().map(|p| (p >> 8) as u8).collect();
            inks.push((mask, *color));
        }

        let size = (width as f32, height as f32);
        let mark = if notice.kind == Kind::Failed {
            DANGER
        } else {
            colors.accent
        };
        for (index, pixel) in canvas.pixels().iter_mut().enumerate() {
            let x = (index % width as usize) as f32 + 0.5;
            let y = (index / width as usize) as f32 + 0.5;
            let mut color = colors.surface.map(f32::from);
            // Le logo : trois barres de son coupées par un trait.
            let center = size.1 / (2.0 * scale);
            for (left, half, bar, ink) in [
                (22.0, 7.0, 4.0, TEXT),
                (29.0, 13.0, 4.0, TEXT),
                (36.0, 5.0, 4.0, TEXT),
                (45.0, 17.0, 3.5, mark),
            ] {
                let bar = (left, center - half, left + bar, center + half);
                let cover = rounded(x / scale, y / scale, bar, 1.5, scale);
                blend(&mut color, ink, cover);
            }
            for (mask, ink) in &inks {
                blend(&mut color, *ink, f32::from(mask[index]) / 255.0);
            }
            let cover = rounded(x, y, (0.0, 0.0, size.0, size.1), 14.0 * scale, 1.0) * 0.96;
            let [r, g, b] = color.map(|c| (c * cover).round() as u32);
            *pixel = ((cover * 255.0).round() as u32) << 24 | r << 16 | g << 8 | b;
        }
        Ok(Self {
            canvas,
            width,
            height,
        })
    }
}

/// Répartit un texte en lignes qui passent `fits`.
fn wrap(text: &str, fits: impl Fn(&str) -> bool) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let full = lines.len() == MAX_LINES;
        match lines.last_mut() {
            Some(line) if full || fits(&format!("{line} {word}")) => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_owned()),
        }
    }
    lines
}

fn measure(canvas: &Canvas, font: &Font, text: &str) -> i32 {
    if text.is_empty() {
        return 0;
    }
    let units = HSTRING::from(text).to_vec();
    let mut size = SIZE::default();
    // SAFETY: la police reste vivante, et l'ancienne est remise en place.
    unsafe {
        let previous = SelectObject(canvas.context, font.0.into());
        let _ = GetTextExtentPoint32W(canvas.context, &units, &mut size);
        SelectObject(canvas.context, previous);
    }
    size.cx + 2
}

fn blend(under: &mut [f32; 3], ink: [u8; 3], cover: f32) {
    for (value, ink) in under.iter_mut().zip(ink) {
        *value += (f32::from(ink) - *value) * cover;
    }
}

/// Part d'un pixel couverte par un rectangle arrondi (gauche, haut, droite, bas).
fn rounded(x: f32, y: f32, area: (f32, f32, f32, f32), radius: f32, scale: f32) -> f32 {
    let (half_w, half_h) = ((area.2 - area.0) / 2.0, (area.3 - area.1) / 2.0);
    let dx = (x - area.0 - half_w).abs() - half_w + radius;
    let dy = (y - area.1 - half_h).abs() - half_h + radius;
    let distance = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
    (0.5 - distance * scale).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::{Colors, set_colors};

    /// L'annonce « Enregistrement du clip… » n'a pas de détail.
    #[test]
    fn a_notice_without_detail_is_drawn() {
        let mut notice = Notice {
            kind: Kind::Working,
            title: "Enregistrement du clip…".to_owned(),
            detail: String::new(),
            over_memento: false,
        };
        let width = Picture::draw(&notice, 1.0).expect("dessin").width;
        assert!(width > TEXT_LEFT as i32 + 100, "{width}");
        notice.title.clear();
        assert!(Picture::draw(&notice, 1.5).is_ok());
    }

    #[test]
    fn a_long_detail_takes_several_lines() {
        let short = |text: &str| text.chars().count() <= 9;
        assert!(wrap("", short).is_empty());
        assert_eq!(wrap("Game et Chat", short), ["Game et", "Chat"]);
        let long = wrap(&"canal ".repeat(20), short);
        assert_eq!(long.len(), MAX_LINES);
        assert!(
            long[MAX_LINES - 1].len() > 9,
            "la fin ne doit pas se perdre"
        );
    }

    #[test]
    fn a_notice_wears_the_chosen_accent() {
        let notice = Notice {
            kind: Kind::Working,
            title: "Clip".to_owned(),
            detail: String::new(),
            over_memento: false,
        };
        let mut before = Picture::draw(&notice, 1.0).expect("dessin").canvas;
        let usual = *COLORS.lock();
        set_colors(Colors {
            accent: [0x45, 0xD3, 0xD0],
            ..usual
        });
        let mut after = Picture::draw(&notice, 1.0).expect("dessin").canvas;
        set_colors(usual);
        // Du turquoise : beaucoup de vert, peu de rouge.
        let teal = |p: &u32| (p >> 16 & 0xFF) < 100 && (p >> 8 & 0xFF) > 150;
        let count = |canvas: &mut Canvas| canvas.pixels().iter().filter(|p| teal(p)).count();
        assert_eq!(count(&mut before), 0);
        assert!(count(&mut after) > 10);
    }
}
