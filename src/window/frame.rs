//! Fenêtre sans barre de titre de Windows : l'application peint la sienne.
//!
//! Le cadre natif reste en place, sous le contenu. Déplacement, redimensionnement, ancrages et
//! animations viennent donc toujours de Windows ; on lui dit seulement où ils se trouvent.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{InvalidateRect, ScreenToClient};
use windows::Win32::UI::Controls::{
    SetWindowThemeAttribute, WM_MOUSELEAVE, WTA_NONCLIENT, WTA_OPTIONS, WTNCA_NODRAWCAPTION,
    WTNCA_NODRAWICON, WTNCA_NOSYSMENU,
};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Hauteur de la barre et largeur de chacun de ses trois boutons, en points.
pub const BAR_HEIGHT: f32 = 38.0;
pub const BUTTON_WIDTH: f32 = 46.0;

/// Facteur d'échelle de l'interface, en millièmes : celui d'egui, zoom compris.
static SCALE: AtomicI32 = AtomicI32::new(1000);
/// Souris sur le bouton Agrandir. Windows le gère, pour y accrocher son menu d'ancrage.
static OVER_MAXIMIZE: AtomicBool = AtomicBool::new(false);
static PRESSED: AtomicBool = AtomicBool::new(false);
/// Garde la transparence quand une autre fenêtre est active.
static ALWAYS_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn install(hwnd: HWND) {
    let hidden = WTNCA_NODRAWCAPTION | WTNCA_NODRAWICON | WTNCA_NOSYSMENU;
    let options = WTA_OPTIONS {
        dwFlags: hidden,
        dwMask: hidden,
    };
    // SAFETY: fenêtre de ce thread ; la procédure est une fonction, donc toujours vivante.
    unsafe {
        let size = size_of::<WTA_OPTIONS>() as u32;
        let _ = SetWindowThemeAttribute(hwnd, WTA_NONCLIENT, (&raw const options).cast(), size);
        let _ = SetWindowSubclass(hwnd, Some(procedure), 1, 0);
        // Le bouton système ferait dessiner les trois boutons natifs sous les nôtres.
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        SetWindowLongPtrW(hwnd, GWL_STYLE, style & !(WS_SYSMENU.0 as isize));
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

pub fn set_scale(pixels_per_point: f32) {
    SCALE.store((pixels_per_point * 1000.0) as i32, Ordering::Relaxed);
}

pub fn set_always_active(on: bool) {
    ALWAYS_ACTIVE.store(on, Ordering::Relaxed);
}

pub fn is_over_maximize() -> bool {
    OVER_MAXIMIZE.load(Ordering::Relaxed)
}

pub fn minimize(hwnd: HWND) {
    // SAFETY: fenêtre de ce processus.
    let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
}

pub fn toggle_maximized(hwnd: HWND) {
    // SAFETY: fenêtre de ce processus.
    unsafe {
        let command = if IsZoomed(hwnd).as_bool() {
            SW_RESTORE
        } else {
            SW_MAXIMIZE
        };
        let _ = ShowWindow(hwnd, command);
    }
}

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    // SAFETY: appelée par Windows sur le thread de la fenêtre, avec les paramètres documentés de
    // chaque message ; tout le reste est transmis tel quel.
    unsafe {
        let pass = || DefSubclassProc(hwnd, message, wparam, lparam);
        // En plein écran, il n'y a ni cadre ni barre.
        let framed = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_CAPTION.0 == WS_CAPTION.0;
        match message {
            WM_NCCALCSIZE if wparam.0 != 0 && framed => {
                let rect = &mut (*(lparam.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0];
                let top = rect.top;
                let result = pass();
                let rect: &mut RECT = &mut (*(lparam.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0];
                // Agrandie, la fenêtre déborde de l'écran de l'épaisseur de son cadre.
                rect.top = if IsZoomed(hwnd).as_bool() {
                    top + border(hwnd)
                } else {
                    top
                };
                result
            }
            WM_STYLECHANGING if wparam.0 as i32 == GWL_STYLE.0 => {
                (*(lparam.0 as *mut STYLESTRUCT)).styleNew &= !WS_SYSMENU.0;
                pass()
            }
            WM_NCHITTEST if framed => {
                let result = pass();
                if result.0 == HTCLIENT as isize {
                    LRESULT(hit(hwnd, lparam) as isize)
                } else {
                    result
                }
            }
            WM_NCACTIVATE => {
                let result = pass();
                if wparam.0 == 0 && ALWAYS_ACTIVE.load(Ordering::Relaxed) {
                    // Windows éteint le flou d'une fenêtre inactive : on lui dit qu'elle ne
                    // l'est pas. Il n'y a pas de barre de titre native pour s'en apercevoir.
                    DefWindowProcW(hwnd, WM_NCACTIVATE, WPARAM(1), LPARAM(-1));
                }
                result
            }
            WM_NCMOUSEMOVE => {
                let over = wparam.0 as u32 == HTMAXBUTTON;
                hover(hwnd, over);
                if over {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE | TME_NONCLIENT,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut track);
                }
                pass()
            }
            WM_NCMOUSELEAVE | WM_MOUSEMOVE | WM_MOUSELEAVE => {
                hover(hwnd, false);
                pass()
            }
            WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if wparam.0 as u32 == HTMAXBUTTON => {
                PRESSED.store(true, Ordering::Relaxed);
                LRESULT(0)
            }
            WM_NCLBUTTONUP if wparam.0 as u32 == HTMAXBUTTON => {
                if PRESSED.swap(false, Ordering::Relaxed) {
                    toggle_maximized(hwnd);
                }
                LRESULT(0)
            }
            _ => pass(),
        }
    }
}

fn hover(hwnd: HWND, over: bool) {
    if OVER_MAXIMIZE.swap(over, Ordering::Relaxed) != over {
        if !over {
            PRESSED.store(false, Ordering::Relaxed);
        }
        // SAFETY: fenêtre de ce processus ; redemande une image.
        let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
    }
}

/// Épaisseur invisible du cadre, où la fenêtre se redimensionne.
fn border(hwnd: HWND) -> i32 {
    // SAFETY: appels sans pointeur.
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    }
}

/// Ce que Windows trouve sous la souris, dans la partie que l'application peint.
fn hit(hwnd: HWND, lparam: LPARAM) -> u32 {
    let mut point = POINT {
        x: i32::from(lparam.0 as i16),
        y: i32::from((lparam.0 >> 16) as i16),
    };
    let mut client = RECT::default();
    // SAFETY: structures locales valides.
    let maximized = unsafe {
        let _ = ScreenToClient(hwnd, &mut point);
        let _ = GetClientRect(hwnd, &mut client);
        IsZoomed(hwnd).as_bool()
    };
    let scale = SCALE.load(Ordering::Relaxed) as f32 / 1000.0;
    let edge = (!maximized).then(|| border(hwnd) / 2 + 2);
    zone(point, client.right, scale, edge)
}

fn zone(point: POINT, width: i32, scale: f32, edge: Option<i32>) -> u32 {
    let from_right = (width - point.x) as f32 / scale;
    if edge.is_some_and(|edge| point.y < edge) {
        return HTTOP;
    }
    if point.y as f32 >= BAR_HEIGHT * scale {
        HTCLIENT
    } else if from_right > 3.0 * BUTTON_WIDTH {
        HTCAPTION
    } else if (BUTTON_WIDTH..2.0 * BUTTON_WIDTH).contains(&from_right) {
        HTMAXBUTTON
    } else {
        HTCLIENT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_moves_the_window_and_its_buttons_do_not() {
        let at = |x, y| zone(POINT { x, y }, 1500, 1.5, Some(6));
        assert_eq!(at(400, 30), HTCAPTION);
        assert_eq!(at(400, 2), HTTOP);
        assert_eq!(at(400, 57), HTCLIENT);
        // Fermer, Agrandir, Réduire : 69 pixels chacun depuis la droite.
        assert_eq!(at(1480, 30), HTCLIENT);
        assert_eq!(at(1400, 30), HTMAXBUTTON);
        assert_eq!(at(1300, 30), HTCLIENT);
        assert_eq!(at(1290, 30), HTCAPTION);
        // Agrandie, le bord haut de l'écran ferme encore la fenêtre.
        assert_eq!(zone(POINT { x: 1480, y: 0 }, 1500, 1.5, None), HTCLIENT);
    }
}
