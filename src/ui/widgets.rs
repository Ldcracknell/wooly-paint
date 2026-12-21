//! Reusable Darkline widgets.

use super::theme::ThemeColors;
use crate::assets_embed::{IconAtlas, UiIcon};
use egui::{Color32, CornerRadius, Frame, Response, Sense, Stroke, Ui, Vec2};

const ICON_BTN: f32 = 28.0;
const ICON_PX: f32 = 16.0;
const ICON_BTN_COMPACT: f32 = 24.0;
const ICON_PX_COMPACT: f32 = 14.0;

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
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(btn), Sense::click());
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
    if active {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0, theme.border_strong),
            egui::StrokeKind::Inside,
        );
    }
    let tint = if active {
        theme.text_primary
    } else if response.hovered() {
        theme.text_primary
    } else {
        theme.text_secondary
    };
    let image = atlas.image(ui.ctx(), icon, icon_px, tint);
    let icon_rect = egui::Rect::from_center_size(rect.center(), Vec2::splat(icon_px));
    image.paint_at(ui, icon_rect);
    response.on_hover_text(tooltip)
}

#[allow(dead_code)]
pub fn labeled_icon_button(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    icon: UiIcon,
    label: &str,
    active: bool,
) -> Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        egui::FontId::proportional(13.0),
        theme.text_primary,
    );
    let width = 8.0 + ICON_PX + 6.0 + galley.size().x + 8.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, ICON_BTN), Sense::click());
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
    let tint = if active || response.hovered() {
        theme.text_primary
    } else {
        theme.text_secondary
    };
    let image = atlas.image(ui.ctx(), icon, ICON_PX, tint);
    let icon_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 8.0, rect.center().y - ICON_PX * 0.5),
        Vec2::splat(ICON_PX),
    );
    image.paint_at(ui, icon_rect);
    ui.painter().galley(
        egui::pos2(icon_rect.right() + 6.0, rect.center().y - galley.size().y * 0.5),
        galley,
        tint,
    );
    response
}

pub fn segmented_control(
    ui: &mut Ui,
    theme: &ThemeColors,
    labels: &[&str],
    selected: &mut usize,
) -> Response {
    let height = 26.0;
    let mut total_w = 4.0;
    let mut widths = Vec::with_capacity(labels.len());
    for label in labels {
        let g = ui.painter().layout_no_wrap(
            (*label).to_owned(),
            egui::FontId::proportional(12.0),
            theme.text_primary,
        );
        let w = (g.size().x + 16.0).max(36.0);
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
    for (i, label) in labels.iter().enumerate() {
        let pill = egui::Rect::from_min_size(
            egui::pos2(x, rect.top() + 2.0),
            Vec2::new(widths[i], height - 4.0),
        );
        let id = response.id.with(i);
        let pill_resp = ui.interact(pill, id, Sense::click());
        if pill_resp.clicked() {
            *selected = i;
            response.mark_changed();
        }
        if *selected == i {
            ui.painter()
                .rect_filled(pill, CornerRadius::same(5), theme.bg_active);
        } else if pill_resp.hovered() {
            ui.painter()
                .rect_filled(pill, CornerRadius::same(5), theme.bg_hover);
        }
        let color = if *selected == i {
            theme.text_primary
        } else {
            theme.text_secondary
        };
        ui.painter().text(
            pill.center(),
            egui::Align2::CENTER_CENTER,
            *label,
            egui::FontId::proportional(12.0),
            color,
        );
        x += widths[i];
    }
    response
}

pub fn tab_pill(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    title: &str,
    tooltip: &str,
    active: bool,
    modified: bool,
) -> (Response, bool) {
    let galley = ui.painter().layout_no_wrap(
        title.to_owned(),
        egui::FontId::proportional(12.0),
        theme.text_primary,
    );
    let icon_px = 13.0;
    let close_px = 12.0;
    let dot_w = if modified { 8.0 } else { 0.0 };
    let width = 8.0 + icon_px + 6.0 + galley.size().x + dot_w + 6.0 + close_px + 6.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 26.0), Sense::click());
    let fill = if active {
        theme.bg_active
    } else if response.hovered() {
        theme.bg_hover
    } else {
        Color32::TRANSPARENT
    };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(6), fill);
    let text_color = if active {
        theme.text_primary
    } else {
        theme.text_secondary
    };
    let icon_tint = if active || response.hovered() {
        theme.text_secondary
    } else {
        theme.text_muted
    };
    let icon = atlas.image(ui.ctx(), UiIcon::File, icon_px, icon_tint);
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 8.0 + icon_px * 0.5, rect.center().y),
        Vec2::splat(icon_px),
    );
    icon.paint_at(ui, icon_rect);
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
        let close = atlas.image(ui.ctx(), UiIcon::Close, 10.0, close_tint);
        let paint_rect = egui::Rect::from_center_size(close_rect.center(), Vec2::splat(10.0));
        close.paint_at(ui, paint_rect);
    }
    let close_clicked = close_resp.clicked();
    (response.on_hover_text(tooltip), close_clicked)
}

pub fn workspace_card_frame(theme: &ThemeColors) -> Frame {
    Frame::new()
        .fill(theme.bg_surface)
        .stroke(Stroke::new(1.0, theme.border_strong))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::ZERO)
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

#[allow(dead_code)]
pub fn stepper_f64(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    value: &mut f64,
    step: f64,
    min: f64,
    max: f64,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        if icon_button(ui, atlas, theme, UiIcon::Minus, false, "Decrease").clicked() {
            *value = (*value - step).clamp(min, max);
            changed = true;
        }
        let decimals = if step < 1.0 { 2 } else { 0 };
        let drag = ui.add(
            egui::DragValue::new(value)
                .range(min..=max)
                .speed(step.max(0.1))
                .max_decimals(decimals)
                .min_decimals(0),
        );
        if drag.changed() {
            *value = value.clamp(min, max);
            changed = true;
        }
        if icon_button(ui, atlas, theme, UiIcon::Plus, false, "Increase").clicked() {
            *value = (*value + step).clamp(min, max);
            changed = true;
        }
    });
    changed
}

#[allow(dead_code)]
pub fn stepper_i32(
    ui: &mut Ui,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    value: &mut i32,
    step: i32,
    min: i32,
    max: i32,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        if icon_button(ui, atlas, theme, UiIcon::Minus, false, "Decrease").clicked() {
            *value = (*value - step).clamp(min, max);
            changed = true;
        }
        let drag = ui.add(
            egui::DragValue::new(value)
                .range(min..=max)
                .speed(step.max(1) as f64)
                .max_decimals(0),
        );
        if drag.changed() {
            *value = (*value).clamp(min, max);
            changed = true;
        }
        if icon_button(ui, atlas, theme, UiIcon::Plus, false, "Increase").clicked() {
            *value = (*value + step).clamp(min, max);
            changed = true;
        }
    });
    changed
}

pub fn section_label(ui: &mut Ui, theme: &ThemeColors, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .size(11.0)
            .color(theme.text_muted)
            .strong(),
    );
}
