//! Darkline left color & palette sidebar.

use super::theme::ThemeColors;
use super::widgets;
use crate::assets_embed::{IconAtlas, UiIcon};
use crate::palette::NEW_PALETTE_DROPDOWN_LABEL;
use crate::state::{AppState, ColorSlot};
use egui::{Color32, CornerRadius, Mesh, PointerButton, Sense, Stroke, StrokeKind, Vec2};

const FG_BG_BOX: f32 = 42.0;
const SWATCH_SLOT: f32 = 24.0;
const PALETTE_SWATCH: f32 = 18.0;
const PALETTE_GAP: f32 = 4.0;
const SLIDER_H: f32 = 20.0;
const SLIDER_RADIUS: u8 = 4;
const SV_HEIGHT: f32 = 140.0;
const DRAG_W: f32 = 38.0;
const RECENT_CAP: usize = 8;
const CHECKER_LIGHT: Color32 = Color32::from_rgb(158, 158, 158);
const CHECKER_DARK: Color32 = Color32::from_rgb(97, 97, 97);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ColorMode {
    #[default]
    Hsv,
    Rgb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorPanelAction {
    None,
    OpenNewPaletteDialog,
    OpenManagePalettesDialog,
    PersistSettings,
}

#[derive(Clone, Debug)]
pub struct ColorPanelState {
    pub mode: ColorMode,
    fg_hsv: (f64, f64, f64),
    bg_hsv: (f64, f64, f64),
    last_synced_fg: [u8; 4],
    last_synced_bg: [u8; 4],
    hex_buf: String,
    hex_editing: bool,
}

impl Default for ColorPanelState {
    fn default() -> Self {
        Self::new()
    }
}

impl ColorPanelState {
    pub fn new() -> Self {
        let fg = [0, 0, 0, 255];
        let bg = [255, 255, 255, 255];
        Self {
            mode: ColorMode::Hsv,
            fg_hsv: (0.0, 0.0, 0.0),
            bg_hsv: (0.0, 0.0, 1.0),
            last_synced_fg: fg,
            last_synced_bg: bg,
            hex_buf: format_hex(fg),
            hex_editing: false,
        }
    }

    pub fn fg_hsv(&self) -> (f64, f64, f64) {
        self.fg_hsv
    }

    pub fn bg_hsv(&self) -> (f64, f64, f64) {
        self.bg_hsv
    }

    /// Re-derive HSV only when `state.fg` / `state.bg` changed outside this panel.
    pub fn sync_from_state(&mut self, state: &AppState) {
        if state.fg != self.last_synced_fg {
            self.fg_hsv = hsv_from_external_rgb(state.fg, self.fg_hsv);
            self.last_synced_fg = state.fg;
        }
        if state.bg != self.last_synced_bg {
            self.bg_hsv = hsv_from_external_rgb(state.bg, self.bg_hsv);
            self.last_synced_bg = state.bg;
        }
        if !self.hex_editing {
            self.hex_buf = format_hex(active_rgba(state));
        }
    }

    pub fn swap_fg_bg(&mut self, state: &mut AppState) {
        std::mem::swap(&mut state.fg, &mut state.bg);
        std::mem::swap(&mut self.fg_hsv, &mut self.bg_hsv);
        std::mem::swap(&mut self.last_synced_fg, &mut self.last_synced_bg);
        self.hex_editing = false;
        self.hex_buf = format_hex(active_rgba(state));
        sync_picker_hue(state, self.active_hsv(state).0);
    }

    pub fn reset_default_colors(&mut self, state: &mut AppState) {
        state.fg = [0, 0, 0, 255];
        state.bg = [255, 255, 255, 255];
        self.fg_hsv = (0.0, 0.0, 0.0);
        self.bg_hsv = (0.0, 0.0, 1.0);
        self.last_synced_fg = state.fg;
        self.last_synced_bg = state.bg;
        self.hex_editing = false;
        self.hex_buf = format_hex(active_rgba(state));
        sync_picker_hue(state, self.active_hsv(state).0);
    }

    pub fn push_recent_color(state: &mut AppState, color: [u8; 4]) {
        state.recent_colors.retain(|c| *c != color);
        state.recent_colors.insert(0, color);
        state.recent_colors.truncate(RECENT_CAP);
    }

    fn active_hsv(&self, state: &AppState) -> (f64, f64, f64) {
        match state.picker_target {
            ColorSlot::Left => self.fg_hsv,
            ColorSlot::Right => self.bg_hsv,
        }
    }

    fn set_slot_rgba(
        &mut self,
        state: &mut AppState,
        slot: ColorSlot,
        rgba: [u8; 4],
        hsv: (f64, f64, f64),
    ) {
        match slot {
            ColorSlot::Left => {
                state.fg = rgba;
                self.fg_hsv = hsv;
                self.last_synced_fg = rgba;
            }
            ColorSlot::Right => {
                state.bg = rgba;
                self.bg_hsv = hsv;
                self.last_synced_bg = rgba;
            }
        }
        if slot == state.picker_target && !self.hex_editing {
            self.hex_buf = format_hex(rgba);
        }
        if slot == state.picker_target {
            sync_picker_hue(state, hsv.0);
        }
    }

    fn apply_hsv_to_slot(&mut self, state: &mut AppState, slot: ColorSlot, hsv: (f64, f64, f64)) {
        let hsv = clamp_hsv(hsv);
        let rgb = hsv_to_rgb(hsv.0, hsv.1, hsv.2);
        let alpha = match slot {
            ColorSlot::Left => state.fg[3],
            ColorSlot::Right => state.bg[3],
        };
        self.set_slot_rgba(state, slot, [rgb[0], rgb[1], rgb[2], alpha], hsv);
    }

    fn apply_rgba_to_slot(&mut self, state: &mut AppState, slot: ColorSlot, rgba: [u8; 4]) {
        let prev = match slot {
            ColorSlot::Left => self.fg_hsv,
            ColorSlot::Right => self.bg_hsv,
        };
        let hsv = hsv_from_external_rgb(rgba, prev);
        self.set_slot_rgba(state, slot, rgba, hsv);
    }

    fn apply_alpha_to_slot(&mut self, state: &mut AppState, slot: ColorSlot, alpha: u8) {
        let mut rgba = match slot {
            ColorSlot::Left => state.fg,
            ColorSlot::Right => state.bg,
        };
        rgba[3] = alpha;
        let hsv = match slot {
            ColorSlot::Left => self.fg_hsv,
            ColorSlot::Right => self.bg_hsv,
        };
        self.set_slot_rgba(state, slot, rgba, hsv);
    }

    /// Apply a parsed hex color to the active picker slot, preserving alpha when omitted.
    pub fn apply_hex_input(&mut self, state: &mut AppState, text: &str) -> bool {
        let current = active_rgba(state);
        let Some(parsed) = parse_hex_color(text, current[3]) else {
            return false;
        };
        self.apply_rgba_to_slot(state, state.picker_target, parsed);
        true
    }

    pub fn show_color_panel(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        atlas: &mut IconAtlas,
        theme: &ThemeColors,
    ) -> ColorPanelAction {
        self.sync_from_state(state);
        let mut action = ColorPanelAction::None;

        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

        action = merge_action(action, self.fg_bg_and_palette_row(ui, state, atlas, theme));
        ui.add_space(2.0);
        action = merge_action(action, self.palette_swatch_grid(ui, state, theme));
        ui.add_space(4.0);

        let mut mode_idx = match self.mode {
            ColorMode::Hsv => 0,
            ColorMode::Rgb => 1,
        };
        widgets::segmented_control(ui, theme, &["HSV", "RGB"], &mut mode_idx);
        self.mode = if mode_idx == 0 {
            ColorMode::Hsv
        } else {
            ColorMode::Rgb
        };

        ui.add_space(2.0);
        self.channel_sliders(ui, state, theme);
        ui.add_space(2.0);
        self.hex_row(ui, state, theme);
        ui.add_space(4.0);
        self.sv_square(ui, state, theme);
        ui.add_space(6.0);
        self.last_used_row(ui, state, theme);

        action
    }

    fn fg_bg_and_palette_row(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        atlas: &mut IconAtlas,
        theme: &ThemeColors,
    ) -> ColorPanelAction {
        let mut action = ColorPanelAction::None;
        ui.horizontal(|ui| {
            let (box_rect, box_resp) =
                ui.allocate_exact_size(Vec2::splat(FG_BG_BOX), Sense::hover());
            let fg_rect = egui::Rect::from_min_size(box_rect.min, Vec2::splat(SWATCH_SLOT));
            let bg_rect = egui::Rect::from_min_size(
                egui::pos2(
                    box_rect.right() - SWATCH_SLOT,
                    box_rect.bottom() - SWATCH_SLOT,
                ),
                Vec2::splat(SWATCH_SLOT),
            );

            paint_checkerboard(ui.painter(), fg_rect, 4.0);
            paint_checkerboard(ui.painter(), bg_rect, 4.0);
            ui.painter()
                .rect_filled(bg_rect, CornerRadius::same(4), rgba_color(state.bg));
            ui.painter()
                .rect_filled(fg_rect, CornerRadius::same(4), rgba_color(state.fg));
            ui.painter().rect_stroke(
                bg_rect,
                CornerRadius::same(4),
                Stroke::new(1.0, theme.border_strong),
                StrokeKind::Inside,
            );
            ui.painter().rect_stroke(
                fg_rect,
                CornerRadius::same(4),
                Stroke::new(1.0, theme.border_strong),
                StrokeKind::Inside,
            );
            let highlight = Stroke::new(1.5, theme.accent);
            match state.picker_target {
                ColorSlot::Left => {
                    ui.painter().rect_stroke(
                        fg_rect,
                        CornerRadius::same(4),
                        highlight,
                        StrokeKind::Outside,
                    );
                }
                ColorSlot::Right => {
                    ui.painter().rect_stroke(
                        bg_rect,
                        CornerRadius::same(4),
                        highlight,
                        StrokeKind::Outside,
                    );
                }
            }

            let fg_id = box_resp.id.with("fg_slot");
            let bg_id = box_resp.id.with("bg_slot");
            let fg_click = ui.interact(fg_rect, fg_id, Sense::click());
            let bg_click = ui.interact(bg_rect, bg_id, Sense::click());
            if fg_click.clicked() {
                state.picker_target = ColorSlot::Left;
                self.hex_editing = false;
                self.hex_buf = format_hex(state.fg);
                sync_picker_hue(state, self.fg_hsv.0);
            }
            if bg_click.clicked() {
                state.picker_target = ColorSlot::Right;
                self.hex_editing = false;
                self.hex_buf = format_hex(state.bg);
                sync_picker_hue(state, self.bg_hsv.0);
            }
            fg_click.on_hover_text(format!("Foreground  {}", format_hex(state.fg)));
            bg_click.on_hover_text(format!("Background  {}", format_hex(state.bg)));

            if widgets::icon_button(ui, atlas, theme, UiIcon::Swap, false, "Swap FG/BG (X)")
                .clicked()
            {
                self.swap_fg_bg(state);
            }

            state.palette_book.clamp_active();
            let active_name = state.palette_book.active_palette().name.clone();
            let combo_w = (ui.available_width() - 32.0).max(64.0);
            let mut selected = state.palette_book.active;
            let combo = egui::ComboBox::from_id_salt("palette_dropdown")
                .selected_text(active_name)
                .width(combo_w)
                .truncate()
                .show_ui(ui, |ui| {
                    for (i, entry) in state.palette_book.entries.iter().enumerate() {
                        ui.selectable_value(&mut selected, i, &entry.name);
                    }
                    ui.separator();
                    if ui
                        .selectable_label(false, NEW_PALETTE_DROPDOWN_LABEL)
                        .clicked()
                    {
                        action = ColorPanelAction::OpenNewPaletteDialog;
                    }
                });
            if selected != state.palette_book.active {
                state.palette_book.active = selected;
                action = ColorPanelAction::PersistSettings;
            }
            let _ = combo;

            if widgets::icon_button(
                ui,
                atlas,
                theme,
                UiIcon::ManagePalettes,
                false,
                "Manage palettes",
            )
            .clicked()
            {
                action = ColorPanelAction::OpenManagePalettesDialog;
            }
        });
        action
    }

    fn palette_swatch_grid(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        theme: &ThemeColors,
    ) -> ColorPanelAction {
        let mut action = ColorPanelAction::None;
        state.palette_book.clamp_active();
        let colors = state.palette_book.active_colors().to_vec();
        let avail = ui.available_width().max(PALETTE_SWATCH);
        let stride = PALETTE_SWATCH + PALETTE_GAP;
        let cols = ((avail + PALETTE_GAP) / stride).floor().max(1.0) as usize;

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::splat(PALETTE_GAP);
            for (i, color) in colors.iter().copied().enumerate() {
                let resp = paint_swatch(ui, color, PALETTE_SWATCH, 3.0, theme);
                if resp.clicked() {
                    state.picker_target = ColorSlot::Left;
                    self.apply_rgba_to_slot(state, ColorSlot::Left, color);
                    Self::push_recent_color(state, color);
                } else if resp.secondary_clicked() {
                    state.picker_target = ColorSlot::Right;
                    self.apply_rgba_to_slot(state, ColorSlot::Right, color);
                }
                resp.on_hover_text(format_hex(color));
                let _ = i;
            }

            let plus = paint_plus_tile(ui, theme);
            if plus.clicked() {
                let color = active_rgba(state);
                if state.palette_book.append_color_to_active(color) {
                    action = ColorPanelAction::PersistSettings;
                }
            }
            plus.on_hover_text("Add current color to palette");
            let _ = cols;
        });
        action
    }

    fn channel_sliders(&mut self, ui: &mut egui::Ui, state: &mut AppState, theme: &ThemeColors) {
        let hsv = self.active_hsv(state);
        let rgba = active_rgba(state);

        match self.mode {
            ColorMode::Hsv => {
                let mut h = hsv.0;
                if let Some(slot) = self.slider_row(
                    ui,
                    theme,
                    "H",
                    &mut h,
                    0.0,
                    360.0,
                    SliderKind::Hue,
                    hsv,
                    rgba,
                    state.picker_target,
                ) {
                    let mut next = hsv;
                    next.0 = h.clamp(0.0, 360.0);
                    state.picker_target = slot;
                    self.apply_hsv_to_slot(state, slot, next);
                }
                let mut s = self.active_hsv(state).1 * 100.0;
                if let Some(slot) = self.slider_row(
                    ui,
                    theme,
                    "S",
                    &mut s,
                    0.0,
                    100.0,
                    SliderKind::Sat,
                    self.active_hsv(state),
                    active_rgba(state),
                    state.picker_target,
                ) {
                    let mut next = match slot {
                        ColorSlot::Left => self.fg_hsv,
                        ColorSlot::Right => self.bg_hsv,
                    };
                    next.1 = (s / 100.0).clamp(0.0, 1.0);
                    state.picker_target = slot;
                    self.apply_hsv_to_slot(state, slot, next);
                }
                let mut v = self.active_hsv(state).2 * 100.0;
                if let Some(slot) = self.slider_row(
                    ui,
                    theme,
                    "V",
                    &mut v,
                    0.0,
                    100.0,
                    SliderKind::Val,
                    self.active_hsv(state),
                    active_rgba(state),
                    state.picker_target,
                ) {
                    let mut next = match slot {
                        ColorSlot::Left => self.fg_hsv,
                        ColorSlot::Right => self.bg_hsv,
                    };
                    next.2 = (v / 100.0).clamp(0.0, 1.0);
                    state.picker_target = slot;
                    self.apply_hsv_to_slot(state, slot, next);
                }
            }
            ColorMode::Rgb => {
                let mut r = rgba[0] as f64;
                if let Some(slot) = self.slider_row(
                    ui,
                    theme,
                    "R",
                    &mut r,
                    0.0,
                    255.0,
                    SliderKind::Red,
                    hsv,
                    rgba,
                    state.picker_target,
                ) {
                    let mut next = slot_rgba(state, slot);
                    next[0] = r.round().clamp(0.0, 255.0) as u8;
                    state.picker_target = slot;
                    self.apply_rgba_to_slot(state, slot, next);
                }
                let mut g = slot_rgba(state, state.picker_target)[1] as f64;
                if let Some(slot) = self.slider_row(
                    ui,
                    theme,
                    "G",
                    &mut g,
                    0.0,
                    255.0,
                    SliderKind::Green,
                    self.active_hsv(state),
                    active_rgba(state),
                    state.picker_target,
                ) {
                    let mut next = slot_rgba(state, slot);
                    next[1] = g.round().clamp(0.0, 255.0) as u8;
                    state.picker_target = slot;
                    self.apply_rgba_to_slot(state, slot, next);
                }
                let mut b = slot_rgba(state, state.picker_target)[2] as f64;
                if let Some(slot) = self.slider_row(
                    ui,
                    theme,
                    "B",
                    &mut b,
                    0.0,
                    255.0,
                    SliderKind::Blue,
                    self.active_hsv(state),
                    active_rgba(state),
                    state.picker_target,
                ) {
                    let mut next = slot_rgba(state, slot);
                    next[2] = b.round().clamp(0.0, 255.0) as u8;
                    state.picker_target = slot;
                    self.apply_rgba_to_slot(state, slot, next);
                }
            }
        }

        let mut a = active_rgba(state)[3] as f64;
        if let Some(slot) = self.slider_row(
            ui,
            theme,
            "A",
            &mut a,
            0.0,
            255.0,
            SliderKind::Alpha,
            self.active_hsv(state),
            active_rgba(state),
            state.picker_target,
        ) {
            let alpha = a.round().clamp(0.0, 255.0) as u8;
            state.picker_target = slot;
            self.apply_alpha_to_slot(state, slot, alpha);
        }
    }

    fn slider_row(
        &mut self,
        ui: &mut egui::Ui,
        theme: &ThemeColors,
        label: &str,
        value: &mut f64,
        min: f64,
        max: f64,
        kind: SliderKind,
        hsv: (f64, f64, f64),
        rgba: [u8; 4],
        numeric_slot: ColorSlot,
    ) -> Option<ColorSlot> {
        let mut edited = None;
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(label)
                    .size(11.0)
                    .color(theme.text_muted)
                    .monospace(),
            );
            let bar_w = (ui.available_width() - DRAG_W - 8.0).max(48.0);
            let (rect, resp) =
                ui.allocate_exact_size(Vec2::new(bar_w, SLIDER_H), Sense::click_and_drag());
            paint_slider_track(ui, rect, kind, hsv, rgba, theme);

            let t = ((*value - min) / (max - min)).clamp(0.0, 1.0) as f32;
            paint_slider_thumb(ui, rect, t, theme);

            let pointer_slot = if resp.dragged_by(PointerButton::Secondary)
                || resp.clicked_by(PointerButton::Secondary)
            {
                Some(ColorSlot::Right)
            } else if resp.dragged_by(PointerButton::Primary)
                || resp.clicked_by(PointerButton::Primary)
            {
                Some(ColorSlot::Left)
            } else {
                None
            };
            if let Some(slot) = pointer_slot {
                if let Some(pos) = resp.interact_pointer_pos() {
                    let nt = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64;
                    *value = min + nt * (max - min);
                    edited = Some(slot);
                }
            }

            let mut shown = value.round();
            let drag = ui.add_sized(
                Vec2::new(DRAG_W, SLIDER_H),
                egui::DragValue::new(&mut shown)
                    .range(min..=max)
                    .speed(1.0)
                    .max_decimals(0),
            );
            if drag.changed() {
                *value = shown.clamp(min, max);
                edited = Some(numeric_slot);
            }
        });
        edited
    }

    fn hex_row(&mut self, ui: &mut egui::Ui, state: &mut AppState, theme: &ThemeColors) {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Hex")
                    .size(11.0)
                    .color(theme.text_muted),
            );
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.hex_buf)
                    .desired_width(ui.available_width())
                    .font(egui::FontId::monospace(12.0))
                    .background_color(theme.bg_elevated)
                    .text_color(theme.text_primary),
            );
            ui.painter().rect_stroke(
                edit.rect,
                CornerRadius::same(6),
                Stroke::new(1.0, theme.border_subtle),
                StrokeKind::Inside,
            );

            if edit.has_focus() {
                self.hex_editing = true;
                if edit.changed() {
                    let current_alpha = active_rgba(state)[3];
                    if let Some(parsed) = parse_hex_color(&self.hex_buf, current_alpha) {
                        self.apply_rgba_to_slot(state, state.picker_target, parsed);
                    }
                }
            }

            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
            if edit.lost_focus() || (edit.has_focus() && enter) {
                let text = self.hex_buf.clone();
                if self.apply_hex_input(state, &text) {
                    Self::push_recent_color(state, active_rgba(state));
                }
                self.hex_buf = format_hex(active_rgba(state));
                self.hex_editing = false;
            }
        });
    }

    fn sv_square(&mut self, ui: &mut egui::Ui, state: &mut AppState, theme: &ThemeColors) {
        let width = ui.available_width().max(32.0);
        let (rect, resp) =
            ui.allocate_exact_size(Vec2::new(width, SV_HEIGHT), Sense::click_and_drag());
        let hsv = self.active_hsv(state);
        paint_sv_mesh(ui, rect, hsv.0);
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0, theme.border_strong),
            StrokeKind::Inside,
        );

        let cx = rect.left() + hsv.1 as f32 * rect.width();
        let cy = rect.top() + (1.0 - hsv.2 as f32) * rect.height();
        let center = egui::pos2(cx, cy);
        ui.painter()
            .circle_stroke(center, 6.0, Stroke::new(1.5, Color32::WHITE));
        ui.painter()
            .circle_stroke(center, 4.5, Stroke::new(1.0, Color32::BLACK));

        if resp.dragged_by(PointerButton::Primary)
            || resp.dragged_by(PointerButton::Secondary)
            || resp.clicked_by(PointerButton::Primary)
            || resp.clicked_by(PointerButton::Secondary)
        {
            if let Some(pos) = resp.interact_pointer_pos() {
                let s = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64;
                let v = 1.0 - ((pos.y - rect.top()) / rect.height()).clamp(0.0, 1.0) as f64;
                let slot = if resp.dragged_by(PointerButton::Secondary)
                    || resp.clicked_by(PointerButton::Secondary)
                {
                    ColorSlot::Right
                } else {
                    ColorSlot::Left
                };
                state.picker_target = slot;
                let mut next = match slot {
                    ColorSlot::Left => self.fg_hsv,
                    ColorSlot::Right => self.bg_hsv,
                };
                next.1 = s;
                next.2 = v;
                self.apply_hsv_to_slot(state, slot, next);
            }
        }
    }

    fn last_used_row(&mut self, ui: &mut egui::Ui, state: &mut AppState, theme: &ThemeColors) {
        widgets::section_label(ui, theme, "LAST USED");
        ui.add_space(4.0);
        let recents = state.recent_colors.clone();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::splat(PALETTE_GAP);
            for color in recents {
                let resp = paint_swatch(ui, color, PALETTE_SWATCH, 3.0, theme);
                if resp.clicked() {
                    state.picker_target = ColorSlot::Left;
                    self.apply_rgba_to_slot(state, ColorSlot::Left, color);
                    Self::push_recent_color(state, color);
                } else if resp.secondary_clicked() {
                    state.picker_target = ColorSlot::Right;
                    self.apply_rgba_to_slot(state, ColorSlot::Right, color);
                }
                resp.on_hover_text(format_hex(color));
            }
        });
    }
}

#[derive(Clone, Copy)]
enum SliderKind {
    Hue,
    Sat,
    Val,
    Red,
    Green,
    Blue,
    Alpha,
}

fn merge_action(current: ColorPanelAction, next: ColorPanelAction) -> ColorPanelAction {
    if next != ColorPanelAction::None {
        next
    } else {
        current
    }
}

fn active_rgba(state: &AppState) -> [u8; 4] {
    slot_rgba(state, state.picker_target)
}

fn slot_rgba(state: &AppState, slot: ColorSlot) -> [u8; 4] {
    match slot {
        ColorSlot::Left => state.fg,
        ColorSlot::Right => state.bg,
    }
}

fn sync_picker_hue(state: &mut AppState, hue_deg: f64) {
    let h = if (hue_deg - 360.0).abs() < 1e-9 {
        1.0
    } else {
        (hue_deg / 360.0).clamp(0.0, 1.0)
    };
    state.picker_hue = h;
}

fn clamp_hsv(hsv: (f64, f64, f64)) -> (f64, f64, f64) {
    (
        hsv.0.clamp(0.0, 360.0),
        hsv.1.clamp(0.0, 1.0),
        hsv.2.clamp(0.0, 1.0),
    )
}

fn rgba_color(c: [u8; 4]) -> Color32 {
    Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3])
}

pub fn format_hex(c: [u8; 4]) -> String {
    if c[3] == 255 {
        format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
    } else {
        format!("#{:02X}{:02X}{:02X}{:02X}", c[0], c[1], c[2], c[3])
    }
}

/// Parse `#RGB` / `#RGBA` / `#RRGGBB` / `#RRGGBBAA` (hash optional). Extra tokens ignored.
/// When alpha digits are omitted, `preserve_alpha` is kept.
pub fn parse_hex_color(text: &str, preserve_alpha: u8) -> Option<[u8; 4]> {
    let line = text.trim();
    if line.is_empty() {
        return None;
    }
    let token = line
        .split(|c: char| c == ',' || c.is_whitespace())
        .find(|t| !t.is_empty())?;
    let mut digits = token;
    if let Some(rest) = digits.strip_prefix('#') {
        digits = rest;
    }
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match digits.len() {
        3 => {
            let r = hex_nibble(digits.as_bytes()[0])?;
            let g = hex_nibble(digits.as_bytes()[1])?;
            let b = hex_nibble(digits.as_bytes()[2])?;
            Some([r << 4 | r, g << 4 | g, b << 4 | b, preserve_alpha])
        }
        4 => {
            let r = hex_nibble(digits.as_bytes()[0])?;
            let g = hex_nibble(digits.as_bytes()[1])?;
            let b = hex_nibble(digits.as_bytes()[2])?;
            let a = hex_nibble(digits.as_bytes()[3])?;
            Some([r << 4 | r, g << 4 | g, b << 4 | b, a << 4 | a])
        }
        6 => {
            let b = digits.as_bytes();
            Some([
                hex_pair(b[0], b[1])?,
                hex_pair(b[2], b[3])?,
                hex_pair(b[4], b[5])?,
                preserve_alpha,
            ])
        }
        8 => {
            let b = digits.as_bytes();
            Some([
                hex_pair(b[0], b[1])?,
                hex_pair(b[2], b[3])?,
                hex_pair(b[4], b[5])?,
                hex_pair(b[6], b[7])?,
            ])
        }
        _ => None,
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(10 + (b - b'a')),
        b'A'..=b'F' => Some(10 + (b - b'A')),
        _ => None,
    }
}

fn hex_pair(hi: u8, lo: u8) -> Option<u8> {
    Some(hex_nibble(hi)? << 4 | hex_nibble(lo)?)
}

pub fn rgb_to_hsv(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let r = r as f64 / 255.0;
    let g = g as f64 / 255.0;
    let b = b as f64 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let v = max;
    let s = if max <= 1e-12 { 0.0 } else { d / max };
    let h = if d <= 1e-12 {
        0.0
    } else if (max - r).abs() <= 1e-12 {
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if (max - g).abs() <= 1e-12 {
        60.0 * (((b - r) / d) + 2.0)
    } else {
        60.0 * (((r - g) / d) + 4.0)
    };
    (h, s, v)
}

pub fn hsv_to_rgb(h: f64, s: f64, v: f64) -> [u8; 3] {
    let h = h.rem_euclid(360.0);
    let s = s.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (rp, gp, bp) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    [
        ((rp + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((gp + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((bp + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

fn hsv_from_external_rgb(rgba: [u8; 4], previous: (f64, f64, f64)) -> (f64, f64, f64) {
    let (mut h, mut s, v) = rgb_to_hsv(rgba[0], rgba[1], rgba[2]);
    if s <= 1e-6 {
        h = previous.0;
    }
    if v <= 1e-6 {
        s = previous.1;
        h = previous.0;
    }
    (h, s, v)
}

fn paint_checkerboard(painter: &egui::Painter, rect: egui::Rect, cell: f32) {
    painter.rect_filled(rect, CornerRadius::same(3), CHECKER_LIGHT);
    let mut y = rect.top();
    let mut row = 0i32;
    while y < rect.bottom() {
        let mut x = rect.left();
        let mut col = 0i32;
        let y2 = (y + cell).min(rect.bottom());
        while x < rect.right() {
            if (row + col) % 2 == 1 {
                let x2 = (x + cell).min(rect.right());
                painter.rect_filled(
                    egui::Rect::from_min_max(egui::pos2(x, y), egui::pos2(x2, y2)),
                    0.0,
                    CHECKER_DARK,
                );
            }
            x += cell;
            col += 1;
        }
        y += cell;
        row += 1;
    }
}

fn paint_swatch(
    ui: &mut egui::Ui,
    color: [u8; 4],
    size: f32,
    radius: f32,
    theme: &ThemeColors,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    paint_checkerboard(ui.painter(), rect, 4.0);
    ui.painter()
        .rect_filled(rect, CornerRadius::same(radius as u8), rgba_color(color));
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(radius as u8),
        Stroke::new(1.0, theme.border_subtle),
        StrokeKind::Inside,
    );
    resp
}

fn paint_plus_tile(ui: &mut egui::Ui, theme: &ThemeColors) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(PALETTE_SWATCH), Sense::click());
    let fill = if resp.hovered() {
        theme.bg_hover
    } else {
        theme.bg_elevated
    };
    ui.painter().rect_filled(rect, CornerRadius::same(3), fill);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0, theme.border_subtle),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "+",
        egui::FontId::proportional(13.0),
        theme.text_secondary,
    );
    resp
}

fn paint_slider_track(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    kind: SliderKind,
    hsv: (f64, f64, f64),
    rgba: [u8; 4],
    theme: &ThemeColors,
) {
    if matches!(kind, SliderKind::Alpha) {
        paint_checkerboard(ui.painter(), rect, 5.0);
    }
    let mut mesh = Mesh::default();
    let stops: Vec<(f32, Color32)> = match kind {
        SliderKind::Hue => (0..=6)
            .map(|i| {
                let t = i as f32 / 6.0;
                let rgb = hsv_to_rgb(i as f64 * 60.0, 1.0, 1.0);
                (t, Color32::from_rgb(rgb[0], rgb[1], rgb[2]))
            })
            .collect(),
        SliderKind::Sat => {
            let v = if hsv.2 <= 1e-6 { 1.0 } else { hsv.2 };
            let a = hsv_to_rgb(hsv.0, 0.0, v);
            let b = hsv_to_rgb(hsv.0, 1.0, v);
            vec![
                (0.0, Color32::from_rgb(a[0], a[1], a[2])),
                (1.0, Color32::from_rgb(b[0], b[1], b[2])),
            ]
        }
        SliderKind::Val => {
            let s = hsv.1;
            let top = hsv_to_rgb(hsv.0, s, 1.0);
            vec![
                (0.0, Color32::from_rgb(0, 0, 0)),
                (1.0, Color32::from_rgb(top[0], top[1], top[2])),
            ]
        }
        SliderKind::Red => vec![
            (0.0, Color32::from_rgb(0, rgba[1], rgba[2])),
            (1.0, Color32::from_rgb(255, rgba[1], rgba[2])),
        ],
        SliderKind::Green => vec![
            (0.0, Color32::from_rgb(rgba[0], 0, rgba[2])),
            (1.0, Color32::from_rgb(rgba[0], 255, rgba[2])),
        ],
        SliderKind::Blue => vec![
            (0.0, Color32::from_rgb(rgba[0], rgba[1], 0)),
            (1.0, Color32::from_rgb(rgba[0], rgba[1], 255)),
        ],
        SliderKind::Alpha => vec![
            (
                0.0,
                Color32::from_rgba_unmultiplied(rgba[0], rgba[1], rgba[2], 0),
            ),
            (
                1.0,
                Color32::from_rgba_unmultiplied(rgba[0], rgba[1], rgba[2], 255),
            ),
        ],
    };
    paint_gradient_strip(&mut mesh, rect, &stops);
    ui.painter().add(egui::Shape::mesh(mesh));
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(SLIDER_RADIUS),
        Stroke::new(1.0, theme.border_subtle),
        StrokeKind::Inside,
    );
}

fn paint_gradient_strip(mesh: &mut Mesh, rect: egui::Rect, stops: &[(f32, Color32)]) {
    if stops.len() < 2 {
        return;
    }
    for window in stops.windows(2) {
        let (t0, c0) = window[0];
        let (t1, c1) = window[1];
        let x0 = rect.left() + t0 * rect.width();
        let x1 = rect.left() + t1 * rect.width();
        let i = mesh.vertices.len() as u32;
        mesh.colored_vertex(egui::pos2(x0, rect.top()), c0);
        mesh.colored_vertex(egui::pos2(x1, rect.top()), c1);
        mesh.colored_vertex(egui::pos2(x1, rect.bottom()), c1);
        mesh.colored_vertex(egui::pos2(x0, rect.bottom()), c0);
        mesh.add_triangle(i, i + 1, i + 2);
        mesh.add_triangle(i, i + 2, i + 3);
    }
}

fn paint_slider_thumb(ui: &mut egui::Ui, rect: egui::Rect, t: f32, theme: &ThemeColors) {
    let x = rect.left() + t.clamp(0.0, 1.0) * rect.width();
    let thumb = egui::Rect::from_center_size(
        egui::pos2(x, rect.center().y),
        Vec2::new(4.0, rect.height() + 2.0),
    );
    ui.painter()
        .rect_filled(thumb, CornerRadius::same(2), Color32::WHITE);
    ui.painter().rect_stroke(
        thumb,
        CornerRadius::same(2),
        Stroke::new(
            1.0,
            if theme.dark {
                Color32::BLACK
            } else {
                theme.border_strong
            },
        ),
        StrokeKind::Outside,
    );
}

fn paint_sv_mesh(ui: &mut egui::Ui, rect: egui::Rect, hue: f64) {
    let hue_rgb = hsv_to_rgb(hue, 1.0, 1.0);
    let hue_c = Color32::from_rgb(hue_rgb[0], hue_rgb[1], hue_rgb[2]);
    let mut mesh = Mesh::default();
    let i = 0u32;
    mesh.colored_vertex(rect.left_top(), Color32::WHITE);
    mesh.colored_vertex(rect.right_top(), hue_c);
    mesh.colored_vertex(rect.right_bottom(), Color32::BLACK);
    mesh.colored_vertex(rect.left_bottom(), Color32::BLACK);
    mesh.add_triangle(i, i + 1, i + 2);
    mesh.add_triangle(i, i + 2, i + 3);
    ui.painter().add(egui::Shape::mesh(mesh));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsv_round_trip_stable_on_black_and_gray() {
        let mut state = AppState::new();
        let mut panel = ColorPanelState::new();
        panel.sync_from_state(&state);
        assert_eq!(state.fg, [0, 0, 0, 255]);

        panel.apply_hsv_to_slot(&mut state, ColorSlot::Left, (210.0, 0.85, 0.0));
        assert_eq!(state.fg, [0, 0, 0, 255]);
        panel.sync_from_state(&state);
        let (h, s, v) = panel.fg_hsv();
        assert!((h - 210.0).abs() < 1e-9, "hue snapped: {h}");
        assert!((s - 0.85).abs() < 1e-9, "sat snapped: {s}");
        assert!(v.abs() < 1e-9);

        panel.apply_hsv_to_slot(&mut state, ColorSlot::Left, (210.0, 0.85, 1.0));
        let rgb = hsv_to_rgb(210.0, 0.85, 1.0);
        assert_eq!(&state.fg[0..3], &rgb);

        // External grayscale pick preserves hue.
        state.fg = [128, 128, 128, 255];
        panel.sync_from_state(&state);
        let (h, s, v) = panel.fg_hsv();
        assert!((h - 210.0).abs() < 1e-9, "gray pick lost hue: {h}");
        assert!(s.abs() < 1e-6);
        assert!((v - 128.0 / 255.0).abs() < 1e-6);

        // H = 360 stays distinct from 0 while stored.
        panel.apply_hsv_to_slot(&mut state, ColorSlot::Left, (360.0, 1.0, 1.0));
        panel.sync_from_state(&state);
        assert!((panel.fg_hsv().0 - 360.0).abs() < 1e-9);
        assert_eq!(&state.fg[0..3], &[255, 0, 0]);
    }

    #[test]
    fn hex_parsing_rgb_rgba_and_invalid() {
        assert_eq!(parse_hex_color("#f00", 255), Some([255, 0, 0, 255]));
        assert_eq!(parse_hex_color("#f008", 255), Some([255, 0, 0, 136]));
        assert_eq!(parse_hex_color("#FF0000", 128), Some([255, 0, 0, 128]));
        assert_eq!(parse_hex_color("#ff000080", 255), Some([255, 0, 0, 128]));
        assert_eq!(parse_hex_color("00ff00", 255), Some([0, 255, 0, 255]));
        assert_eq!(parse_hex_color("#ff0000 extra", 64), Some([255, 0, 0, 64]));
        assert_eq!(parse_hex_color("#gg0000", 255), None);
        assert_eq!(parse_hex_color("not-a-color", 255), None);
        assert_eq!(parse_hex_color("", 255), None);
        assert_eq!(parse_hex_color("#ff00z", 255), None);
        assert_eq!(parse_hex_color("#12345", 255), None);

        let mut state = AppState::new();
        state.fg = [10, 20, 30, 77];
        let mut panel = ColorPanelState::new();
        panel.sync_from_state(&state);
        assert!(panel.apply_hex_input(&mut state, "#112233"));
        assert_eq!(state.fg, [0x11, 0x22, 0x33, 77]);
        assert!(!panel.apply_hex_input(&mut state, "nope"));
        assert_eq!(state.fg, [0x11, 0x22, 0x33, 77]);
        assert!(panel.apply_hex_input(&mut state, "#aabbccdd"));
        assert_eq!(state.fg, [0xaa, 0xbb, 0xcc, 0xdd]);
    }

    #[test]
    fn swap_and_reset_default_colors() {
        let mut state = AppState::new();
        state.fg = [1, 2, 3, 255];
        state.bg = [4, 5, 6, 128];
        let mut panel = ColorPanelState::new();
        panel.sync_from_state(&state);
        panel.swap_fg_bg(&mut state);
        assert_eq!(state.fg, [4, 5, 6, 128]);
        assert_eq!(state.bg, [1, 2, 3, 255]);

        panel.reset_default_colors(&mut state);
        assert_eq!(state.fg, [0, 0, 0, 255]);
        assert_eq!(state.bg, [255, 255, 255, 255]);
        assert_eq!(panel.fg_hsv(), (0.0, 0.0, 0.0));
        assert_eq!(panel.bg_hsv().2, 1.0);
    }

    #[test]
    fn recent_colors_newest_first_deduped_capped() {
        let mut state = AppState::new();
        for i in 0..10u8 {
            ColorPanelState::push_recent_color(&mut state, [i, 0, 0, 255]);
        }
        assert_eq!(state.recent_colors.len(), 8);
        assert_eq!(state.recent_colors[0], [9, 0, 0, 255]);
        ColorPanelState::push_recent_color(&mut state, [5, 0, 0, 255]);
        assert_eq!(state.recent_colors[0], [5, 0, 0, 255]);
        assert_eq!(state.recent_colors.len(), 8);
    }
}
