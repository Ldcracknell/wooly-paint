//! Reusable Wooly UI widgets backed by `wooly_ui::widgets`.

use super::theme::ThemeColors;
use crate::assets_embed::{IconAtlas, UiIcon};
use egui::{Response, Ui};

#[allow(unused_imports)]
pub use wooly_ui::widgets::{
    action_button, action_button_response, hairline_frame, hover_tooltip, hover_tooltip_lazy,
    panel_frame, section_label, segmented_control, segmented_control_full_width, slider,
    subtle_divider, toolbar_action_button, toolbar_action_button_response, window_control_button,
    workspace_card_frame, ButtonKind, WindowControlKind, WINDOW_CONTROL_H, WINDOW_CONTROL_SPACING,
    WINDOW_CONTROL_W,
};

pub fn icon_button(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    icon: UiIcon,
    active: bool,
    tooltip: &str,
) -> Response {
    wooly_ui::widgets::icon_button(ui, atlas, theme, icon, active, tooltip)
}

/// Compact 24×24 toolbar icon used so Size/Hardness stay visible on narrow windows.
pub fn icon_button_compact(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    icon: UiIcon,
    active: bool,
    tooltip: &str,
) -> Response {
    wooly_ui::widgets::icon_button_compact(ui, atlas, theme, icon, active, tooltip)
}

pub fn icon_button_compact_lazy(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    icon: UiIcon,
    active: bool,
    tooltip: impl FnOnce() -> String,
) -> Response {
    wooly_ui::widgets::icon_button_compact_lazy(ui, atlas, theme, icon, active, tooltip)
}

#[cfg(test)]
pub fn tab_pill(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    title: impl Into<String>,
    tooltip: &str,
    active: bool,
    modified: bool,
) -> (Response, bool) {
    wooly_ui::widgets::tab_pill(
        ui,
        atlas,
        UiIcon::File,
        UiIcon::Close,
        theme,
        title,
        tooltip,
        active,
        modified,
    )
}

#[cfg(test)]
pub fn tab_pill_with_tooltip(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    title: impl Into<String>,
    tooltip: impl FnOnce() -> String,
    active: bool,
    modified: bool,
) -> (Response, bool) {
    wooly_ui::widgets::tab_pill_with_tooltip(
        ui,
        atlas,
        UiIcon::File,
        UiIcon::Close,
        theme,
        title,
        tooltip,
        active,
        modified,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::Shape;
    use egui::Color32;

    fn find_text_color(shapes: &[egui::epaint::ClippedShape], text: &str) -> Option<Color32> {
        fn visit(shape: &Shape, text: &str) -> Option<Color32> {
            match shape {
                Shape::Text(text_shape) if text_shape.galley.job.text == text => {
                    text_shape.galley.job.sections.first().map(|s| s.format.color)
                }
                Shape::Vec(shapes) => shapes.iter().find_map(|s| visit(s, text)),
                _ => None,
            }
        }
        shapes.iter().find_map(|clipped| visit(&clipped.shape, text))
    }

    #[test]
    fn segmented_control_full_width_click_updates_selection() {
        let ctx = egui::Context::default();
        let theme = ThemeColors::dark();
        let mut selected = 0usize;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 80.0));
        let mut control_rect = egui::Rect::NOTHING;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let resp = segmented_control_full_width(
                    ui,
                    &theme,
                    &["One", "Two", "Three"],
                    &mut selected,
                );
                control_rect = resp.rect;
            },
        );
        out.textures_delta.clear();
        assert_eq!(selected, 0);
        let click_pos = control_rect.center();
        let mut changed = false;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.0),
                events: vec![
                    egui::Event::PointerMoved(click_pos),
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                let resp = segmented_control_full_width(
                    ui,
                    &theme,
                    &["One", "Two", "Three"],
                    &mut selected,
                );
                changed = resp.changed();
            },
        );
        out.textures_delta.clear();
        assert_eq!(selected, 1);
        assert!(changed);
    }

    #[test]
    fn tab_pill_uses_secondary_color_for_inactive_title() {
        let ctx = egui::Context::default();
        let theme = ThemeColors::dark();
        let mut atlas = IconAtlas::new();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = tab_pill(ui, &mut atlas, &theme, "inactive-tab", "", false, false);
            let _ = tab_pill(ui, &mut atlas, &theme, "active-tab", "", true, false);
        });
        output.textures_delta.clear();
        assert_eq!(
            find_text_color(&output.shapes, "inactive-tab"),
            Some(theme.text_secondary)
        );
        assert_eq!(
            find_text_color(&output.shapes, "active-tab"),
            Some(theme.text_primary)
        );
    }
}
