//! Reusable Darkline widgets.

use super::theme::ThemeColors;
use crate::assets_embed::{IconAtlas, UiIcon};
use egui::emath::GuiRounding as _;
use egui::{Color32, CornerRadius, Frame, Response, Sense, Stroke, Ui, Vec2};

const ICON_BTN: f32 = 28.0;
const ICON_PX: f32 = 16.0;
const ICON_BTN_COMPACT: f32 = 24.0;
const ICON_PX_COMPACT: f32 = 14.0;
pub const WINDOW_CONTROL_W: f32 = 34.0;
pub const WINDOW_CONTROL_H: f32 = 26.0;
pub const WINDOW_CONTROL_SPACING: f32 = 2.0;

pub fn icon_button(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    icon: UiIcon,
    active: bool,
    tooltip: &str,
) -> Response {
    icon_button_sized(ui, atlas, theme, icon, active, tooltip, ICON_BTN, ICON_PX)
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
    icon_button_sized(
        ui,
        atlas,
        theme,
        icon,
        active,
        tooltip,
        ICON_BTN_COMPACT,
        ICON_PX_COMPACT,
    )
}

pub fn icon_button_compact_lazy(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    icon: UiIcon,
    active: bool,
    tooltip: impl FnOnce() -> String,
) -> Response {
    let response = icon_button_paint(
        ui,
        atlas,
        theme,
        icon,
        active,
        ICON_BTN_COMPACT,
        ICON_PX_COMPACT,
    );
    hover_tooltip_lazy(response, tooltip)
}

fn icon_button_sized(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    icon: UiIcon,
    active: bool,
    tooltip: &str,
    btn: f32,
    icon_px: f32,
) -> Response {
    let response = icon_button_paint(ui, atlas, theme, icon, active, btn, icon_px);
    hover_tooltip(response, tooltip)
}

fn icon_button_paint(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    icon: UiIcon,
    active: bool,
    btn: f32,
    icon_px: f32,
) -> Response {
    let enabled = ui.is_enabled();
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(btn), Sense::click());
    let fill = if !enabled {
        Color32::TRANSPARENT
    } else if active {
        if theme.dark {
            Color32::from_rgb(0x2a, 0x2a, 0x2a)
        } else {
            Color32::from_rgb(0xd4, 0xd4, 0xd8)
        }
    } else if response.hovered() {
        theme.bg_hover
    } else {
        Color32::TRANSPARENT
    };
    if fill != Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), fill);
    }
    if active && enabled {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0, theme.border_strong),
            egui::StrokeKind::Inside,
        );
    }
    let tint = if !enabled {
        Color32::from_rgba_unmultiplied(
            theme.text_muted.r(),
            theme.text_muted.g(),
            theme.text_muted.b(),
            155,
        )
    } else if active {
        if theme.dark {
            Color32::WHITE
        } else {
            Color32::from_rgb(0x09, 0x09, 0x0b)
        }
    } else if response.hovered() {
        theme.text_primary
    } else {
        theme.text_secondary
    };
    let handle = atlas.texture(ui.ctx(), icon);
    let icon_rect = egui::Rect::from_center_size(rect.center(), Vec2::splat(icon_px))
        .round_to_pixels(ui.pixels_per_point());
    ui.painter().image(
        handle.id(),
        icon_rect,
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        tint,
    );
    response
}

fn describe_for_accessibility(ctx: &egui::Context, id: egui::Id, text: &str) {
    if ctx.has_accesskit_node(id) {
        ctx.accesskit_node_builder(id, |node| {
            if node.description().is_none() {
                node.set_description(text);
            }
            if node.role() != egui::accesskit::Role::Label
                && node.labelled_by().is_empty()
                && node.label().is_none_or(str::is_empty)
            {
                node.set_label(text);
            }
        });
    }
}

/// Hover tooltip that mirrors egui's `on_hover_text` accessibility metadata without
/// converting the `&str` into an owned `WidgetText` on every frame.
pub fn hover_tooltip(response: Response, text: &str) -> Response {
    describe_for_accessibility(&response.ctx, response.id, text);
    response.on_hover_ui(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.add(egui::Label::new(text));
    })
}

/// Hover tooltip whose text is only formatted when hovered (or when an accessibility
/// node needs a description).
pub fn hover_tooltip_lazy(response: Response, text: impl FnOnce() -> String) -> Response {
    if response.ctx.has_accesskit_node(response.id) {
        let text = text();
        describe_for_accessibility(&response.ctx, response.id, &text);
        return response.on_hover_ui(move |ui| {
            ui.set_max_width(ui.spacing().tooltip_width);
            ui.add(egui::Label::new(text));
        });
    }
    response.on_hover_ui(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.add(egui::Label::new(text()));
    })
}

fn paint_segmented_pills<'a>(
    ui: &mut Ui,
    theme: &ThemeColors,
    response: &mut Response,
    pills: impl Iterator<Item = (egui::Rect, &'a std::sync::Arc<egui::Galley>)>,
    selected: &mut usize,
    selected_border: bool,
) {
    for (i, (pill, galley)) in pills.enumerate() {
        let id = response.id.with(i);
        let pill_resp = ui.interact(pill, id, Sense::click());
        pill_resp.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::Role::Tab,
                ui.is_enabled(),
                *selected == i,
                galley.text(),
            )
        });
        if pill_resp.clicked() {
            *selected = i;
            response.mark_changed();
        }
        if *selected == i {
            ui.painter()
                .rect_filled(pill, CornerRadius::same(5), theme.bg_active);
            if selected_border {
                ui.painter().rect_stroke(
                    pill,
                    CornerRadius::same(5),
                    Stroke::new(1.0, theme.border_strong),
                    egui::StrokeKind::Inside,
                );
            }
        } else if pill_resp.hovered() {
            ui.painter()
                .rect_filled(pill, CornerRadius::same(5), theme.bg_hover);
        }
        let color = if *selected == i {
            theme.text_primary
        } else {
            theme.text_secondary
        };
        ui.painter().galley_with_override_text_color(
            pill.center() - galley.size() * 0.5,
            galley.clone(),
            color,
        );
    }
}

pub fn segmented_control(
    ui: &mut Ui,
    theme: &ThemeColors,
    labels: &[&str],
    selected: &mut usize,
) -> Response {
    let height = 26.0;
    let mut total_w = 4.0;
    let font_id = egui::FontId::proportional(12.0);
    let mut galleys = Vec::with_capacity(labels.len());
    let mut widths = Vec::with_capacity(labels.len());
    for label in labels {
        let g = ui.painter().layout_no_wrap(
            (*label).to_owned(),
            font_id.clone(),
            theme.text_primary,
        );
        let w = (g.size().x + 16.0).max(36.0);
        galleys.push(g);
        widths.push(w);
        total_w += w;
    }
    let (rect, mut response) = ui.allocate_exact_size(Vec2::new(total_w, height), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(6), theme.bg_elevated);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(1.0, theme.border_subtle),
        egui::StrokeKind::Inside,
    );
    let mut x = rect.left() + 2.0;
    let pills = widths.iter().zip(galleys.iter()).map(|(width, galley)| {
        let pill = egui::Rect::from_min_size(
            egui::pos2(x, rect.top() + 2.0),
            Vec2::new(*width, height - 4.0),
        );
        x += *width;
        (pill, galley)
    });
    paint_segmented_pills(ui, theme, &mut response, pills, selected, false);
    response
}

pub fn segmented_control_full_width(
    ui: &mut Ui,
    theme: &ThemeColors,
    labels: &[&str],
    selected: &mut usize,
) -> Response {
    let count = labels.len().max(1);
    let width = ui.available_width().floor().max(count as f32 * 36.0);
    let height = 28.0;
    let (rect, mut response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(6), theme.bg_elevated);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(1.0, theme.border_subtle),
        egui::StrokeKind::Inside,
    );
    let font_id = egui::FontId::proportional(12.0);
    let galleys: Vec<std::sync::Arc<egui::Galley>> = labels
        .iter()
        .map(|label| {
            ui.painter().layout_no_wrap(
                (*label).to_owned(),
                font_id.clone(),
                theme.text_primary,
            )
        })
        .collect();
    let inner_w = (rect.width() - 4.0).max(0.0);
    let seg_w = inner_w / count as f32;
    let pills = (0..count).map(|i| {
        let x0 = rect.left() + 2.0 + seg_w * i as f32;
        let x1 = if i + 1 == count {
            rect.right() - 2.0
        } else {
            x0 + seg_w
        };
        let pill = egui::Rect::from_min_max(
            egui::pos2(x0, rect.top() + 2.0),
            egui::pos2(x1, rect.bottom() - 2.0),
        );
        (pill, &galleys[i])
    });
    paint_segmented_pills(ui, theme, &mut response, pills, selected, true);
    response
}

pub fn darkline_slider(
    ui: &mut Ui,
    theme: &ThemeColors,
    value: &mut i32,
    min: i32,
    max: i32,
    width: f32,
) -> Response {
    let w = width.max(32.0);
    let (rect, mut response) = ui.allocate_exact_size(Vec2::new(w, 18.0), Sense::click_and_drag());
    let pad = 5.5;
    let usable_left = rect.left() + pad;
    let usable_right = (rect.right() - pad).max(usable_left + 1.0);
    let usable_w = usable_right - usable_left;

    if (response.clicked() || response.dragged()) && max > min {
        if let Some(pos) = response.interact_pointer_pos() {
            let t = ((pos.x - usable_left) / usable_w).clamp(0.0, 1.0);
            let next = (min as f32 + t * (max - min) as f32).round() as i32;
            let next = next.clamp(min, max);
            if next != *value {
                *value = next;
                response.mark_changed();
            }
        }
    }

    let t = if max > min {
        ((*value - min) as f32 / (max - min) as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let cy = rect.center().y;
    let track = egui::Rect::from_min_max(
        egui::pos2(rect.left(), cy - 2.0),
        egui::pos2(rect.right(), cy + 2.0),
    );
    ui.painter()
        .rect_filled(track, CornerRadius::same(2), theme.bg_elevated);
    ui.painter().rect_stroke(
        track,
        CornerRadius::same(2),
        Stroke::new(1.0, theme.border_subtle),
        egui::StrokeKind::Inside,
    );

    let thumb_x = usable_left + t * usable_w;
    let filled = egui::Rect::from_min_max(
        egui::pos2(rect.left(), cy - 2.0),
        egui::pos2(thumb_x.max(rect.left() + 2.0), cy + 2.0),
    );
    ui.painter()
        .rect_filled(filled, CornerRadius::same(2), theme.text_secondary);

    let thumb_r = if response.hovered() || response.dragged() {
        5.5
    } else {
        5.0
    };
    let center = egui::pos2(thumb_x, cy);
    ui.painter()
        .circle_filled(center, thumb_r + 1.5, theme.bg_surface);
    ui.painter()
        .circle_filled(center, thumb_r, theme.text_primary);
    response
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowControlKind {
    Minimize,
    Maximize,
    Close,
}

pub fn window_control_button(
    ui: &mut Ui,
    theme: &ThemeColors,
    kind: WindowControlKind,
    is_maximized: bool,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(WINDOW_CONTROL_W, WINDOW_CONTROL_H),
        Sense::click(),
    );
    let hovered = response.hovered();
    if hovered {
        let fill = if kind == WindowControlKind::Close {
            theme.danger
        } else {
            theme.bg_hover
        };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(5), fill);
    }
    let fg = if hovered && kind == WindowControlKind::Close {
        Color32::WHITE
    } else if hovered {
        theme.text_primary
    } else {
        theme.text_secondary
    };
    let stroke = Stroke::new(1.2, fg);
    let c = rect.center();
    match kind {
        WindowControlKind::Minimize => {
            ui.painter()
                .line_segment([egui::pos2(c.x - 5.0, c.y + 1.0), egui::pos2(c.x + 5.0, c.y + 1.0)], stroke);
        }
        WindowControlKind::Maximize => {
            if is_maximized {
                let back = egui::Rect::from_center_size(egui::pos2(c.x + 1.5, c.y - 1.5), Vec2::splat(7.0));
                let front = egui::Rect::from_center_size(egui::pos2(c.x - 1.0, c.y + 1.0), Vec2::splat(7.0));
                ui.painter().line_segment([egui::pos2(back.left(), back.top()), egui::pos2(back.right(), back.top())], stroke);
                ui.painter().line_segment([egui::pos2(back.right(), back.top()), egui::pos2(back.right(), back.bottom())], stroke);
                ui.painter().rect_stroke(front, CornerRadius::ZERO, stroke, egui::StrokeKind::Middle);
            } else {
                let box_rect = egui::Rect::from_center_size(c, Vec2::splat(9.0));
                ui.painter().rect_stroke(box_rect, CornerRadius::ZERO, stroke, egui::StrokeKind::Middle);
            }
        }
        WindowControlKind::Close => {
            ui.painter().line_segment([egui::pos2(c.x - 4.5, c.y - 4.5), egui::pos2(c.x + 4.5, c.y + 4.5)], stroke);
            ui.painter().line_segment([egui::pos2(c.x + 4.5, c.y - 4.5), egui::pos2(c.x - 4.5, c.y + 4.5)], stroke);
        }
    }
    let tooltip = match kind {
        WindowControlKind::Minimize => "Minimize",
        WindowControlKind::Maximize => {
            if is_maximized {
                "Restore"
            } else {
                "Maximize"
            }
        }
        WindowControlKind::Close => "Close",
    };
    hover_tooltip(response, tooltip)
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
    tab_pill_with_tooltip(ui, atlas, theme, title, || tooltip.to_owned(), active, modified)
}

pub fn tab_pill_with_tooltip(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    title: impl Into<String>,
    tooltip: impl FnOnce() -> String,
    active: bool,
    modified: bool,
) -> (Response, bool) {
    let text_color = if active {
        theme.text_primary
    } else {
        theme.text_secondary
    };
    let galley = ui.painter().layout_no_wrap(
        title.into(),
        egui::FontId::proportional(12.0),
        text_color,
    );
    let icon_px = 13.0;
    let close_px = 12.0;
    let dot_w = if modified { 8.0 } else { 0.0 };
    let width = 8.0 + icon_px + 6.0 + galley.size().x + dot_w + 6.0 + close_px + 6.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 26.0), Sense::click_and_drag());
    let fill = if active {
        theme.bg_active
    } else if response.hovered() {
        theme.bg_hover
    } else {
        Color32::TRANSPARENT
    };
    if fill != Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), fill);
    }
    let icon_uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
    let ppp = ui.pixels_per_point();
    let icon_tint = if active || response.hovered() {
        theme.text_secondary
    } else {
        theme.text_muted
    };
    let handle = atlas.texture(ui.ctx(), UiIcon::File);
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 8.0 + icon_px * 0.5, rect.center().y),
        Vec2::splat(icon_px),
    )
    .round_to_pixels(ppp);
    ui.painter().image(handle.id(), icon_rect, icon_uv, icon_tint);
    let text_x = icon_rect.right() + 6.0;
    ui.painter().galley(
        egui::pos2(text_x, rect.center().y - galley.size().y * 0.5),
        galley.clone(),
        text_color,
    );
    if modified {
        ui.painter().text(
            egui::pos2(text_x + galley.size().x + 3.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            "•",
            egui::FontId::proportional(11.0),
            theme.text_muted,
        );
    }
    let close_rect = egui::Rect::from_center_size(
        egui::pos2(rect.right() - 10.0, rect.center().y),
        Vec2::splat(close_px + 4.0),
    );
    let close_id = response.id.with("close");
    let close_resp = ui.interact(close_rect, close_id, Sense::click());
    let show_close = active || response.hovered() || close_resp.hovered();
    if show_close {
        if close_resp.hovered() {
            ui.painter()
                .rect_filled(close_rect, CornerRadius::same(4), theme.bg_hover);
        }
        let close_tint = if close_resp.hovered() {
            theme.text_primary
        } else {
            theme.text_muted
        };
        let close = atlas.texture(ui.ctx(), UiIcon::Close);
        let paint_rect =
            egui::Rect::from_center_size(close_rect.center(), Vec2::splat(10.0)).round_to_pixels(ppp);
        ui.painter().image(close.id(), paint_rect, icon_uv, close_tint);
    }
    let close_clicked = close_resp.clicked();
    (hover_tooltip_lazy(response, tooltip), close_clicked)
}

pub fn workspace_card_frame(theme: &ThemeColors) -> Frame {
    Frame::new()
        .fill(theme.bg_surface)
        .stroke(Stroke::new(1.0, theme.border_strong))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::ZERO)
}

pub fn panel_frame(theme: &ThemeColors, inner_margin: egui::Margin) -> Frame {
    Frame::new()
        .fill(theme.bg_base)
        .inner_margin(inner_margin)
}

pub fn subtle_divider(ui: &mut Ui, theme: &ThemeColors) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(1.0, 18.0), Sense::hover());
    ui.painter().vline(
        rect.center().x,
        rect.y_range(),
        Stroke::new(1.0, theme.border_subtle),
    );
}

pub fn hairline_frame(theme: &ThemeColors) -> Frame {
    Frame::new()
        .fill(theme.bg_surface)
        .stroke(Stroke::new(1.0, theme.border_subtle))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::same(6))
}

pub fn section_label(ui: &mut Ui, theme: &ThemeColors, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .size(11.0)
            .color(theme.text_muted)
            .strong(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::Shape;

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
