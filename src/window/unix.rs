//! macOS et Linux : tout passe par eframe, il n'y a jamais de fenêtre native à piloter.

use eframe::egui;

use crate::config::WindowPlace;

#[derive(Clone, Copy)]
pub enum Handle {}

pub fn adopt(_cc: &eframe::CreationContext<'_>, _place: Option<&WindowPlace>) -> Option<Handle> {
    None
}

pub fn cloak(handle: Handle, _hidden: bool) {
    match handle {}
}

pub fn tint_border(handle: Handle, _color: [u8; 3]) {
    match handle {}
}

pub fn set_transparent(handle: Handle, _on: bool) -> bool {
    match handle {}
}

/// Taille à la fermeture, en points. Le bureau choisit la position : Wayland la cache, et une
/// fenêtre remise sur un écran débranché serait introuvable.
pub fn place(
    _handle: Option<Handle>,
    input: &egui::InputState,
    last: Option<&WindowPlace>,
) -> Option<WindowPlace> {
    let maximized = input.viewport().maximized.unwrap_or(false);
    remember(input.viewport_rect().size(), maximized, last)
}

fn remember(size: egui::Vec2, maximized: bool, last: Option<&WindowPlace>) -> Option<WindowPlace> {
    if maximized && let Some(last) = last {
        // La taille d'avant l'agrandissement reste celle à reprendre ensuite.
        return Some(WindowPlace {
            maximized,
            ..last.clone()
        });
    }
    if !size.is_finite() || size.min_elem() < 1.0 {
        return None;
    }
    Some(WindowPlace {
        left: 0,
        top: 0,
        width: size.x.round() as i32,
        height: size.y.round() as i32,
        maximized,
    })
}

/// Reprend la taille de la dernière session avant même de créer la fenêtre.
pub fn prepare(
    viewport: egui::ViewportBuilder,
    place: Option<&WindowPlace>,
) -> egui::ViewportBuilder {
    match place {
        Some(place) => viewport
            .with_inner_size([place.width as f32, place.height as f32])
            .with_maximized(place.maximized),
        None => viewport,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_maximized_window_remembers_its_former_size() {
        let normal = remember(egui::vec2(1100.0, 700.0), false, None).expect("taille");
        assert_eq!((normal.width, normal.height), (1100, 700));
        let maximized = remember(egui::vec2(2560.0, 1400.0), true, Some(&normal)).expect("taille");
        assert!(maximized.maximized);
        assert_eq!((maximized.width, maximized.height), (1100, 700));
        assert_eq!(remember(egui::Vec2::INFINITY, false, None), None);
    }
}
