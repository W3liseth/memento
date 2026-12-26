//! Fenêtre de Windows, pilotée par Win32 et DWM.

use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, GetMonitorInfoW, GetStockObject, HMONITOR, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromRect, MonitorFromWindow,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::WindowsAndMessaging::{
    GCLP_HBRBACKGROUND, GetWindowPlacement, GetWindowRect, IsZoomed, SW_MAXIMIZE, SWP_NOACTIVATE,
    SWP_NOZORDER, SetClassLongPtrW, SetWindowPos, ShowWindow, WINDOWPLACEMENT,
};

use super::frame;
use crate::config::WindowPlace;

pub type Handle = HWND;

/// Prend en main la fenêtre qu'eframe vient de créer, et la remet à sa place.
pub fn adopt(cc: &eframe::CreationContext<'_>, place: Option<&WindowPlace>) -> Option<Handle> {
    let handle = cc.window_handle().ok()?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return None;
    };
    let hwnd = HWND(handle.hwnd.get() as *mut _);
    blacken(hwnd);
    frame::install(hwnd);
    if let Some(place) = place {
        // Montrée à la bonne place d'emblée, sans qu'on la voie sauter ou s'agrandir.
        cloak(hwnd, true);
        restore(hwnd, place);
    }
    Some(hwnd)
}

/// La place se remet sur la fenêtre créée : voir [`adopt`].
pub fn prepare(
    viewport: egui::ViewportBuilder,
    _place: Option<&WindowPlace>,
) -> egui::ViewportBuilder {
    viewport
}

/// Rend la fenêtre transparente, ou non. Rend `false` si ce Windows ne le permet pas.
pub fn set_transparent(hwnd: HWND, on: bool) -> bool {
    let accepted = set_acrylic(hwnd, on);
    frame::set_always_active(on && accepted);
    accepted
}

/// Rend une fenêtre invisible sans la fermer. Sert au démarrage : eframe montre toujours la
/// fenêtre à la première image.
pub fn cloak(hwnd: HWND, hidden: bool) {
    let value = i32::from(hidden);
    set_attribute(hwnd, DWMWA_CLOAK, &value);
}

/// Accorde le liseré de la fenêtre au fond de l'application (Windows 11).
pub fn tint_border(hwnd: HWND, [red, green, blue]: [u8; 3]) {
    let color = u32::from_le_bytes([red, green, blue, 0]);
    set_attribute(hwnd, DWMWA_BORDER_COLOR, &color);
    // Sans quoi Windows peint sa barre de titre entre le flou et l'application.
    set_attribute(hwnd, DWMWA_CAPTION_COLOR, &DWMWA_COLOR_NONE);
}

/// Place derrière la fenêtre le flou « acrylique » de Windows 11, ou l'enlève. Rend `false` si
/// ce Windows ne le propose pas.
fn set_acrylic(hwnd: HWND, on: bool) -> bool {
    let dark = 1i32;
    set_attribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark);
    let material = if on {
        DWMSBT_TRANSIENTWINDOW
    } else {
        DWMSBT_NONE
    };
    let accepted = set_attribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &material.0);
    let edge = if on && accepted { -1 } else { 0 };
    let margins = MARGINS {
        cxLeftWidth: edge,
        cxRightWidth: edge,
        cyTopHeight: edge,
        cyBottomHeight: edge,
    };
    // SAFETY: structure locale valide, sur une fenêtre de ce processus.
    let _ = unsafe { DwmExtendFrameIntoClientArea(hwnd, &margins) };
    accepted
}

/// À faire avant de montrer la fenêtre. Sous l'image d'egui, Windows garde une surface blanche
/// qui cacherait la matière du fond. Le noir de GDI a une opacité nulle : il la laisse passer.
fn blacken(hwnd: HWND) {
    // SAFETY: pinceau système, jamais libéré ; la classe et la fenêtre sont à ce processus.
    unsafe {
        let black = GetStockObject(BLACK_BRUSH);
        SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND, black.0 as isize);
    }
}

fn set_attribute<T>(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: &T) -> bool {
    let size = size_of::<T>() as u32;
    // SAFETY: DWM lit `size` octets à cette adresse et refuse un attribut inconnu ou une taille
    // qui ne convient pas.
    unsafe { DwmSetWindowAttribute(hwnd, attribute, (&raw const *value).cast(), size) }.is_ok()
}

/// Place actuelle. Une fenêtre agrandie garde aussi sa taille d'avant, sur l'écran où elle est.
pub fn place(
    hwnd: Option<HWND>,
    _input: &egui::InputState,
    _last: Option<&WindowPlace>,
) -> Option<WindowPlace> {
    let hwnd = hwnd?;
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    let mut frame = RECT::default();
    // SAFETY: structures locales valides, la première portant sa taille.
    let maximized = unsafe {
        GetWindowRect(hwnd, &mut frame).ok()?;
        GetWindowPlacement(hwnd, &mut placement).ok()?;
        IsZoomed(hwnd).as_bool()
    };
    let rect = if maximized {
        // SAFETY: appel sans pointeur.
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        clamp(placement.rcNormalPosition, work_area(monitor)?)
    } else {
        frame
    };
    Some(WindowPlace {
        left: rect.left,
        top: rect.top,
        width: rect.right - rect.left,
        height: rect.bottom - rect.top,
        maximized,
    })
}

/// Remet la fenêtre à sa place, ramenée sur un écran présent si le sien a disparu.
fn restore(hwnd: HWND, place: &WindowPlace) {
    let mut rect = RECT {
        left: place.left,
        top: place.top,
        right: place.left + place.width,
        bottom: place.top + place.height,
    };
    // Tant que la barre de titre s'attrape, un débordement est un choix de l'utilisateur.
    let handle = RECT {
        left: rect.left + 40,
        right: rect.right - 40,
        top: rect.top + 8,
        bottom: rect.top + 24,
    };
    // SAFETY: rectangles locaux valides, puis fenêtre de ce processus.
    unsafe {
        if MonitorFromRect(&handle, MONITOR_DEFAULTTONULL).is_invalid() {
            let nearest = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
            let Some(area) = work_area(nearest) else {
                return;
            };
            rect = clamp(rect, area);
        }
        // Deux fois : en changeant d'écran, un autre facteur d'échelle modifie la taille.
        for _ in 0..2 {
            let _ = SetWindowPos(
                hwnd,
                None,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        if place.maximized {
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
        }
    }
}

fn work_area(monitor: HMONITOR) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: structure locale valide portant sa taille.
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info.rcWork)
}

/// Déplace `rect` dans `area`, en le réduisant seulement s'il n'y tient pas.
fn clamp(rect: RECT, area: RECT) -> RECT {
    let width = (rect.right - rect.left).min(area.right - area.left);
    let height = (rect.bottom - rect.top).min(area.bottom - area.top);
    let left = rect.left.clamp(area.left, area.right - width);
    let top = rect.top.clamp(area.top, area.bottom - height);
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn a_window_from_a_missing_screen_is_brought_back_whole() {
        let area = rect(0, 0, 1920, 1040);
        let lost = rect(2600, -300, 3840, 500);
        assert_eq!(clamp(lost, area), rect(680, 0, 1920, 800));
        assert_eq!(
            clamp(rect(100, 50, 900, 700), area),
            rect(100, 50, 900, 700)
        );
        assert_eq!(clamp(rect(-2560, 0, 0, 1440), area), area);
    }
}
