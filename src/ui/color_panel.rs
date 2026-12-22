//! Darkline left color & palette sidebar.

use super::theme::ThemeColors;
use super::widgets;
use crate::assets_embed::{IconAtlas, UiIcon};
use crate::palette::NEW_PALETTE_DROPDOWN_LABEL;
use crate::state::{AppState, ColorSlot};
use egui::load::SizedTexture;
use egui::{
    Color32, ColorImage, CornerRadius, PointerButton, Sense, Stroke, StrokeKind, TextureOptions, Vec2,
};

const FG_BG_BOX_W: f32 = 42.0;
const FG_BG_BOX_H: f32 = 38.0;
const SWATCH_SLOT: f32 = 21.0;
const SWATCH_PAD: f32 = 3.0;
const PALETTE_SWATCH: f32 = 18.0;
const PALETTE_GAP: f32 = 4.0;
const SLIDER_H: f32 = 20.0;
const SLIDER_RADIUS: u8 = 4;
const SV_HEIGHT: f32 = 144.0;
const SV_TEX: usize = 128;
const BAR_TEX_W: usize = 128;
const BAR_TEX_H: usize = 8;
const LABEL_W: f32 = 26.0;
const ROW_GAP: f32 = 6.0;
const DRAG_W: f32 = 38.0;
const CHECKER_LIGHT: Color32 = Color32::from_rgb(158, 158, 158);
const CHECKER_DARK: Color32 = Color32::from_rgb(97, 97, 97);
const CHECKER_TEX: usize = 32;
const DEFAULT_FG: [u8; 4] = [0, 0, 0, 255];
const DEFAULT_BG: [u8; 4] = [255, 255, 255, 255];
const DEFAULT_FG_HSV: (f64, f64, f64) = (0.0, 0.0, 0.0);
const DEFAULT_BG_HSV: (f64, f64, f64) = (0.0, 0.0, 1.0);
const BAR_TEX_NAMES: [&str; 4] = ["wooly_bar_0", "wooly_bar_1", "wooly_bar_2", "wooly_bar_3"];
const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";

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

pub struct ColorPanelState {
    pub mode: ColorMode,
    fg_hsv: (f64, f64, f64),
    bg_hsv: (f64, f64, f64),
    last_synced_fg: [u8; 4],
    last_synced_bg: [u8; 4],
    hex_buf: String,
    hex_shown: [u8; 4],
    hex_editing: bool,
    hex_edit_start: Option<[u8; 4]>,
    sv_texture: Option<egui::TextureHandle>,
    sv_hue: f64,
    bar_textures: [Option<(SliderGradient, egui::TextureHandle)>; 4],
    checker_texture: Option<egui::TextureHandle>,
    dragging_swatch: Option<usize>,
    drag_tile_rects: Vec<egui::Rect>,
    drag_row_rects: Vec<egui::Rect>,
    palette_name_cache: String,
    #[cfg(test)]
    last_fg_rect: egui::Rect,
    #[cfg(test)]
    last_bg_rect: egui::Rect,
    #[cfg(test)]
    last_sv_rect: egui::Rect,
    #[cfg(test)]
    last_hex_rect: egui::Rect,
    #[cfg(test)]
    last_palette_header_rect: egui::Rect,
    #[cfg(test)]
    last_used_rect: egui::Rect,
}

impl ColorPanelState {
    pub fn new() -> Self {
        let mut hex_buf = String::with_capacity(9);
        write_hex(&mut hex_buf, DEFAULT_FG);
        Self {
            mode: ColorMode::Hsv,
            fg_hsv: DEFAULT_FG_HSV,
            bg_hsv: DEFAULT_BG_HSV,
            last_synced_fg: DEFAULT_FG,
            last_synced_bg: DEFAULT_BG,
            hex_buf,
            hex_shown: DEFAULT_FG,
            hex_editing: false,
            hex_edit_start: None,
            sv_texture: None,
            sv_hue: f64::NAN,
            bar_textures: [None, None, None, None],
            checker_texture: None,
            dragging_swatch: None,
            drag_tile_rects: Vec::new(),
            drag_row_rects: Vec::new(),
            palette_name_cache: String::new(),
            #[cfg(test)]
            last_fg_rect: egui::Rect::NOTHING,
            #[cfg(test)]
            last_bg_rect: egui::Rect::NOTHING,
            #[cfg(test)]
            last_sv_rect: egui::Rect::NOTHING,
            #[cfg(test)]
            last_hex_rect: egui::Rect::NOTHING,
            #[cfg(test)]
            last_palette_header_rect: egui::Rect::NOTHING,
            #[cfg(test)]
            last_used_rect: egui::Rect::NOTHING,
        }
    }

    #[cfg(test)]
    pub fn last_fg_rect(&self) -> egui::Rect {
        self.last_fg_rect
    }

    #[cfg(test)]
    pub fn last_bg_rect(&self) -> egui::Rect {
        self.last_bg_rect
    }

    #[cfg(test)]
    pub fn last_sv_rect(&self) -> egui::Rect {
        self.last_sv_rect
    }

    #[cfg(test)]
    pub fn last_hex_rect(&self) -> egui::Rect {
        self.last_hex_rect
    }

    #[cfg(test)]
    pub fn last_palette_header_rect(&self) -> egui::Rect {
        self.last_palette_header_rect
    }

    #[cfg(test)]
    pub fn last_used_rect(&self) -> egui::Rect {
        self.last_used_rect
    }

    #[cfg(test)]
    pub fn fg_hsv(&self) -> (f64, f64, f64) {
        self.fg_hsv
    }

    #[cfg(test)]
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
            let active = active_rgba(state);
            if active != self.hex_shown {
                write_hex(&mut self.hex_buf, active);
                self.hex_shown = active;
            }
        }
    }

    pub fn swap_fg_bg(&mut self, state: &mut AppState) {
        std::mem::swap(&mut state.fg, &mut state.bg);
        std::mem::swap(&mut self.fg_hsv, &mut self.bg_hsv);
        std::mem::swap(&mut self.last_synced_fg, &mut self.last_synced_bg);
        self.hex_editing = false;
        self.hex_edit_start = None;
        let active = active_rgba(state);
        write_hex(&mut self.hex_buf, active);
        self.hex_shown = active;
    }

    pub fn reset_default_colors(&mut self, state: &mut AppState) {
        state.fg = DEFAULT_FG;
        state.bg = DEFAULT_BG;
        self.fg_hsv = DEFAULT_FG_HSV;
        self.bg_hsv = DEFAULT_BG_HSV;
        self.last_synced_fg = state.fg;
        self.last_synced_bg = state.bg;
        self.hex_editing = false;
        self.hex_edit_start = None;
        let active = active_rgba(state);
        write_hex(&mut self.hex_buf, active);
        self.hex_shown = active;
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
        if slot == state.picker_target && !self.hex_editing && self.hex_shown != rgba {
            write_hex(&mut self.hex_buf, rgba);
            self.hex_shown = rgba;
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

    pub fn show_color_panel(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        atlas: &mut IconAtlas,
        theme: &ThemeColors,
    ) -> ColorPanelAction {
        self.sync_from_state(state);
        self.ensure_checker_texture(ui.ctx());

        let content_w = ui.available_width().floor().max(120.0);
        ui.set_max_width(content_w);
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

        // 1. FG/BG swatches + Swap + Hex compact row at the top.
        ui.add_space(2.0);
        self.fg_bg_and_hex_row(ui, state, atlas, theme, content_w);

        // 2. 2D SV Square (6px item spacing + 4px = 10px > 6.75px crosshair radius at V = 100).
        ui.add_space(4.0);
        self.sv_square(ui, state, theme, content_w);

        // 3. Full-width HSV | RGB segmented pill.
        ui.add_space(2.0);
        let mut mode_idx = match self.mode {
            ColorMode::Hsv => 0,
            ColorMode::Rgb => 1,
        };
        widgets::segmented_control_full_width(ui, theme, &["HSV", "RGB"], &mut mode_idx);
        self.mode = if mode_idx == 0 {
            ColorMode::Hsv
        } else {
            ColorMode::Rgb
        };

        // 4. Channel sliders (H/S/V/A or R/G/B/A).
        ui.add_space(2.0);
        self.channel_sliders(ui, state, theme, content_w);

        // 5. 1px horizontal hairline divider.
        ui.add_space(4.0);
        let (sep_rect, _) =
            ui.allocate_exact_size(Vec2::new(content_w, 1.0), Sense::hover());
        ui.painter().hline(
            sep_rect.x_range(),
            sep_rect.center().y,
            Stroke::new(1.0, theme.border_subtle),
        );
        ui.add_space(4.0);

        // 6. Palette header row (dropdown + manage button).
        let mut action = self.palette_header_row(ui, state, atlas, theme, content_w);

        // 7. Scrollable palette swatch grid filling all remaining vertical height.
        let (cols, swatch) = palette_grid_metrics(content_w);
        let recent_reserve = if state.recent_colors.is_empty() {
            0.0
        } else {
            let recent_rows = state.recent_colors.len().div_ceil(cols);
            let recent_grid_h = recent_rows as f32 * swatch
                + recent_rows.saturating_sub(1) as f32 * PALETTE_GAP;
            38.0 + recent_grid_h
        };
        let scroll_h = (ui.available_height() - recent_reserve).max(48.0);
        egui::ScrollArea::vertical()
            .id_salt("palette_swatch_scroll")
            .max_height(scroll_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let grid_w = ui.available_width().floor().max(120.0);
                ui.set_max_width(grid_w);
                let pal_action = self.palette_swatch_grid(ui, state, theme, grid_w);
                action = merge_action(action, pal_action);
            });

        // 8. Pinned LAST USED footer (only shown when populated).
        if !state.recent_colors.is_empty() {
            let (sep_rect, _) =
                ui.allocate_exact_size(Vec2::new(content_w, 1.0), Sense::hover());
            ui.painter().hline(
                sep_rect.x_range(),
                sep_rect.center().y,
                Stroke::new(1.0, theme.border_subtle),
            );
            self.last_used_row(ui, state, theme, content_w, swatch);
        } else {
            #[cfg(test)]
            {
                self.last_used_rect = egui::Rect::NOTHING;
            }
        }

        action
    }

    fn fg_bg_and_hex_row(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        atlas: &mut IconAtlas,
        theme: &ThemeColors,
        content_w: f32,
    ) {
        let checker = self
            .checker_texture
            .as_ref()
            .map(|t| SizedTexture::new(t.id(), Vec2::splat(CHECKER_TEX as f32)));
        ui.allocate_ui_with_layout(
            Vec2::new(content_w, 40.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = ROW_GAP;
                let (box_rect, box_resp) =
                    ui.allocate_exact_size(Vec2::new(FG_BG_BOX_W, FG_BG_BOX_H), Sense::hover());
                let inner = box_rect.shrink(SWATCH_PAD);
                let fg_rect = egui::Rect::from_min_size(inner.min, Vec2::splat(SWATCH_SLOT));
                let bg_rect = egui::Rect::from_min_size(
                    egui::pos2(
                        inner.right() - SWATCH_SLOT,
                        inner.bottom() - SWATCH_SLOT,
                    ),
                    Vec2::splat(SWATCH_SLOT),
                );
                #[cfg(test)]
                {
                    self.last_fg_rect = fg_rect;
                    self.last_bg_rect = bg_rect;
                }

                // Register BG first and FG second so the front FG swatch wins the overlap.
                let bg_id = box_resp.id.with("bg_slot");
                let fg_id = box_resp.id.with("fg_slot");
                let bg_click = ui.interact(bg_rect, bg_id, Sense::click());
                let fg_click = ui.interact(fg_rect, fg_id, Sense::click());
                let fg_hovered = fg_click.hovered();
                let bg_hovered = bg_click.hovered() && !fg_hovered;

                // 1. BG swatch (back layer), including its active ring so it tucks behind FG.
                paint_slot_swatch(
                    ui,
                    bg_rect,
                    state.bg,
                    state.picker_target == ColorSlot::Right,
                    bg_hovered,
                    checker,
                    theme,
                );

                // 2. Knockout halo behind FG so FG cleanly separates from BG and BG's ring.
                let (halo_expand, halo_radius) = if state.picker_target == ColorSlot::Left {
                    (3.0, 7)
                } else {
                    (2.0, 6)
                };
                ui.painter().rect_filled(
                    fg_rect.expand(halo_expand),
                    CornerRadius::same(halo_radius),
                    theme.bg_base,
                );

                // 3. FG swatch (front layer).
                paint_slot_swatch(
                    ui,
                    fg_rect,
                    state.fg,
                    state.picker_target == ColorSlot::Left,
                    fg_hovered,
                    checker,
                    theme,
                );

                if fg_click.clicked() {
                    state.picker_target = ColorSlot::Left;
                    self.hex_editing = false;
                    write_hex(&mut self.hex_buf, state.fg);
                    self.hex_shown = state.fg;
                } else if bg_click.clicked() {
                    state.picker_target = ColorSlot::Right;
                    self.hex_editing = false;
                    write_hex(&mut self.hex_buf, state.bg);
                    self.hex_shown = state.bg;
                }
                fg_click.on_hover_ui(|ui| {
                    ui.set_max_width(ui.spacing().tooltip_width);
                    ui.label(format!("Foreground  {}", format_hex(state.fg)));
                });
                bg_click.on_hover_ui(|ui| {
                    ui.set_max_width(ui.spacing().tooltip_width);
                    ui.label(format!("Background  {}", format_hex(state.bg)));
                });

                if widgets::icon_button(ui, atlas, theme, UiIcon::Swap, false, "Swap FG/BG (X)")
                    .clicked()
                {
                    self.swap_fg_bg(state);
                }

                let (label_rect, _) =
                    ui.allocate_exact_size(Vec2::new(24.0, 24.0), Sense::hover());
                ui.painter().text(
                    egui::pos2(label_rect.left(), label_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    "Hex",
                    egui::FontId::proportional(11.0),
                    theme.text_muted,
                );
                let edit_w = ui.available_width().floor().max(64.0);
                let edit = ui.add_sized(
                    Vec2::new(edit_w, 24.0),
                    egui::TextEdit::singleline(&mut self.hex_buf)
                        .font(egui::FontId::monospace(12.0))
                        .background_color(theme.bg_elevated)
                        .text_color(theme.text_primary),
                );
                #[cfg(test)]
                {
                    self.last_hex_rect = edit.rect;
                }
                ui.painter().rect_stroke(
                    edit.rect,
                    CornerRadius::same(6),
                    Stroke::new(1.0, theme.border_subtle),
                    StrokeKind::Inside,
                );

                if edit.gained_focus() {
                    self.hex_edit_start = Some(active_rgba(state));
                }
                if edit.has_focus() {
                    if self.hex_edit_start.is_none() {
                        self.hex_edit_start = Some(active_rgba(state));
                    }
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
                    self.commit_hex_input(state);
                }
                edit.on_hover_ui(|ui| {
                    ui.set_max_width(ui.spacing().tooltip_width);
                    ui.label("Hex color (#RRGGBB or #RRGGBBAA)");
                });
            },
        );
    }

    fn palette_header_row(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        atlas: &mut IconAtlas,
        theme: &ThemeColors,
        content_w: f32,
    ) -> ColorPanelAction {
        let mut action = ColorPanelAction::None;
        let row_resp = ui.allocate_ui_with_layout(
            Vec2::new(content_w, 28.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = ROW_GAP;
                state.palette_book.clamp_active();
                let active_name = state.palette_book.active_palette().name.as_str();
                if self.palette_name_cache.as_str() != active_name {
                    self.palette_name_cache.clear();
                    self.palette_name_cache.push_str(active_name);
                }
                let combo_w = (ui.available_width() - 28.0 - ROW_GAP).max(48.0);
                let mut selected = state.palette_book.active;
                egui::ComboBox::from_id_salt("palette_dropdown")
                    .selected_text(self.palette_name_cache.as_str())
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
            },
        );
        #[cfg(test)]
        {
            self.last_palette_header_rect = row_resp.response.rect;
        }
        let _ = row_resp;
        action
    }

    fn palette_swatch_grid(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        theme: &ThemeColors,
        content_w: f32,
    ) -> ColorPanelAction {
        let active_pal = state.palette_book.active;
        let colors = state.palette_book.active_colors();
        let mut picked = None;
        let mut remove_idx = None;
        let mut append = false;
        let mut persist = false;
        let (cols, swatch) = palette_grid_metrics(content_w);
        let total_items = colors.len() + 1;
        let rows = total_items.div_ceil(cols);
        let checker = self
            .checker_texture
            .as_ref()
            .map(|t| SizedTexture::new(t.id(), Vec2::splat(CHECKER_TEX as f32)));
        let mut row_rects = std::mem::take(&mut self.drag_row_rects);
        row_rects.clear();
        let mut tile_rects = std::mem::take(&mut self.drag_tile_rects);
        tile_rects.clear();

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = PALETTE_GAP;
            for r in 0..rows {
                let (row_rect, _) =
                    ui.allocate_exact_size(Vec2::new(content_w, swatch), Sense::hover());
                row_rects.push(row_rect);
                for c in 0..cols {
                    let idx = r * cols + c;
                    if idx >= total_items {
                        break;
                    }
                    let x0 = row_rect.left() + c as f32 * (swatch + PALETTE_GAP);
                    let x1 = if c + 1 == cols {
                        row_rect.right()
                    } else {
                        x0 + swatch
                    };
                    let tile_rect =
                        egui::Rect::from_min_max(egui::pos2(x0, row_rect.top()), egui::pos2(x1, row_rect.bottom()));
                    if idx < colors.len() {
                        let color = colors[idx];
                        let id = ui.scope_id().with(("pal_swatch", idx));
                        let (slot, middle_clicked, start_drag) = paint_palette_swatch_in_rect(
                            ui,
                            id,
                            tile_rect,
                            color,
                            3.0,
                            checker,
                            theme,
                        );
                        if let Some(slot) = slot {
                            picked = Some((slot, color));
                        }
                        if middle_clicked {
                            remove_idx = Some(idx);
                        }
                        if start_drag && colors.len() > 1 {
                            self.dragging_swatch = Some(idx);
                        }
                    } else {
                        let id = ui.scope_id().with("pal_plus_tile");
                        let plus = paint_plus_tile_in_rect(ui, id, tile_rect, theme);
                        append = plus.clicked();
                        plus.on_hover_ui(|ui| {
                            ui.set_max_width(ui.spacing().tooltip_width);
                            ui.label("Add current color to palette");
                        });
                    }
                }
            }
        });

        if self.dragging_swatch.is_some() {
            for (r, row_rect) in row_rects.iter().enumerate() {
                for c in 0..cols {
                    let idx = r * cols + c;
                    if idx >= colors.len() {
                        break;
                    }
                    let x0 = row_rect.left() + c as f32 * (swatch + PALETTE_GAP);
                    let x1 = if c + 1 == cols {
                        row_rect.right()
                    } else {
                        x0 + swatch
                    };
                    tile_rects.push(egui::Rect::from_min_max(
                        egui::pos2(x0, row_rect.top()),
                        egui::pos2(x1, row_rect.bottom()),
                    ));
                }
            }
        }

        if let Some(from) = self.dragging_swatch {
            if from >= tile_rects.len() {
                self.dragging_swatch = None;
            } else {
                let ptr = ui.ctx().pointer_interact_pos();
                let target = ptr.and_then(|p| tile_rects.iter().position(|r| r.contains(p)));
                if let Some(t) = target {
                    ui.painter().rect_stroke(
                        tile_rects[t].expand(1.0),
                        CornerRadius::same(4),
                        Stroke::new(2.0, theme.accent),
                        StrokeKind::Outside,
                    );
                }
                if let Some(p) = ptr {
                    ui.painter().circle_filled(p, 6.0, rgba_color(colors[from]));
                    ui.painter()
                        .circle_stroke(p, 6.0, Stroke::new(1.0, theme.text_primary));
                }
                if !ui.input(|i| i.pointer.primary_down()) {
                    self.dragging_swatch = None;
                    if let Some(to) = target {
                        if state.palette_book.move_color(active_pal, from, to) {
                            persist = true;
                        }
                    }
                }
            }
        }
        if self.dragging_swatch.is_none() {
            tile_rects.clear();
        }
        self.drag_tile_rects = tile_rects;
        self.drag_row_rects = row_rects;

        if let Some(idx) = remove_idx {
            self.dragging_swatch = None;
            if state.palette_book.remove_color_at(active_pal, idx) {
                persist = true;
            }
        } else if let Some((slot, color)) = picked {
            if self.dragging_swatch.is_none() {
                self.pick_swatch(state, slot, color);
            }
        }
        if append
            && state
                .palette_book
                .append_color_to_active(active_rgba(state))
        {
            persist = true;
        }
        if persist {
            ColorPanelAction::PersistSettings
        } else {
            ColorPanelAction::None
        }
    }

    fn pick_swatch(&mut self, state: &mut AppState, slot: ColorSlot, color: [u8; 4]) {
        state.picker_target = slot;
        self.apply_rgba_to_slot(state, slot, color);
        if slot == ColorSlot::Left {
            crate::palette::push_recent_color(&mut state.recent_colors, color);
        }
    }

    fn commit_hex_input(&mut self, state: &mut AppState) {
        let target = state.picker_target;
        let start = self.hex_edit_start.take();
        let current_alpha = active_rgba(state)[3];
        if let Some(parsed) = parse_hex_color(&self.hex_buf, current_alpha) {
            self.apply_rgba_to_slot(state, target, parsed);
            if target == ColorSlot::Left && start.is_some_and(|before| state.fg != before) {
                crate::palette::push_recent_color(&mut state.recent_colors, state.fg);
            }
        }
        let active = active_rgba(state);
        write_hex(&mut self.hex_buf, active);
        self.hex_shown = active;
        self.hex_editing = false;
    }

    fn channel_sliders(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        theme: &ThemeColors,
        content_w: f32,
    ) {
        let hsv = self.active_hsv(state);
        let rgba = active_rgba(state);

        match self.mode {
            ColorMode::Hsv => {
                let mut h = hsv.0;
                if let Some(slot) = self.slider_row(
                    ui,
                    theme,
                    content_w,
                    "H",
                    &mut h,
                    0.0,
                    360.0,
                    SliderKind::Hue,
                    hsv,
                    rgba,
                    state.picker_target,
                ) {
                    let mut next = match slot {
                        ColorSlot::Left => self.fg_hsv,
                        ColorSlot::Right => self.bg_hsv,
                    };
                    next.0 = h.clamp(0.0, 360.0);
                    state.picker_target = slot;
                    self.apply_hsv_to_slot(state, slot, next);
                }
                let mut s = self.active_hsv(state).1 * 100.0;
                if let Some(slot) = self.slider_row(
                    ui,
                    theme,
                    content_w,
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
                    content_w,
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
                    content_w,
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
                    content_w,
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
                    content_w,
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
            content_w,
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
        content_w: f32,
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
        let bar_w = (content_w - LABEL_W - ROW_GAP - DRAG_W - ROW_GAP).max(40.0);
        ui.allocate_ui_with_layout(
            Vec2::new(content_w, SLIDER_H),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = ROW_GAP;
                let (label_rect, _) =
                    ui.allocate_exact_size(Vec2::new(LABEL_W, SLIDER_H), Sense::hover());
                ui.painter().text(
                    egui::pos2(label_rect.left(), label_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    label,
                    egui::FontId::monospace(11.0),
                    theme.text_muted,
                );
                let (rect, resp) =
                    ui.allocate_exact_size(Vec2::new(bar_w, SLIDER_H), Sense::click_and_drag());
                self.paint_slider_track(ui, rect, kind, hsv, rgba, theme);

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
            },
        );
        edited
    }

    fn sv_square(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        theme: &ThemeColors,
        content_w: f32,
    ) {
        let hsv = self.active_hsv(state);
        self.ensure_sv_texture(ui.ctx(), hsv.0);

        let (rect, resp) =
            ui.allocate_exact_size(Vec2::new(content_w, SV_HEIGHT), Sense::click_and_drag());
        #[cfg(test)]
        {
            self.last_sv_rect = rect;
        }
        if let Some(tex) = self.sv_texture.as_ref() {
            egui::Image::from_texture(SizedTexture::new(tex.id(), Vec2::splat(SV_TEX as f32)))
                .fit_to_exact_size(rect.size())
                .corner_radius(6.0)
                .paint_at(ui, rect);
        }
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0, theme.border_strong),
            StrokeKind::Inside,
        );

        let cx = rect.left() + hsv.1 as f32 * rect.width();
        let cy = rect.top() + (1.0 - hsv.2 as f32) * rect.height();
        let center = egui::pos2(cx, cy);
        let ring_painter = ui.painter().with_clip_rect(rect.expand(8.0));
        ring_painter.circle_stroke(center, 6.0, Stroke::new(1.5, Color32::WHITE));
        ring_painter.circle_stroke(center, 4.5, Stroke::new(1.0, Color32::BLACK));

        self.handle_sv_pointer(state, rect, resp);
    }

    fn handle_sv_pointer(
        &mut self,
        state: &mut AppState,
        rect: egui::Rect,
        resp: egui::Response,
    ) {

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

    fn ensure_checker_texture(&mut self, ctx: &egui::Context) {
        if self.checker_texture.is_some() {
            return;
        }
        const CELL: usize = 4;
        let mut pixels = Vec::with_capacity(CHECKER_TEX * CHECKER_TEX);
        for y in 0..CHECKER_TEX {
            for x in 0..CHECKER_TEX {
                let c = if ((x / CELL) + (y / CELL)) & 1 == 0 {
                    CHECKER_LIGHT
                } else {
                    CHECKER_DARK
                };
                pixels.push(c);
            }
        }
        let image = ColorImage::new([CHECKER_TEX, CHECKER_TEX], pixels);
        self.checker_texture =
            Some(ctx.load_texture("wooly_swatch_checker", image, TextureOptions::NEAREST));
    }

    fn ensure_sv_texture(&mut self, ctx: &egui::Context, hue: f64) {
        if self.sv_texture.is_some() && (self.sv_hue - hue).abs() < 1e-6 {
            return;
        }
        let image = sv_square_image(hue);
        if let Some(tex) = &mut self.sv_texture {
            tex.set(image, TextureOptions::LINEAR);
        } else {
            self.sv_texture =
                Some(ctx.load_texture("wooly_sv_square", image, TextureOptions::LINEAR));
        }
        self.sv_hue = hue;
    }

    fn slider_texture(
        &mut self,
        ctx: &egui::Context,
        kind: SliderKind,
        hsv: (f64, f64, f64),
        rgba: [u8; 4],
    ) -> &egui::TextureHandle {
        let gradient = SliderGradient::new(kind, hsv, rgba);
        let slot_idx = slider_texture_slot(kind);
        let slot = &mut self.bar_textures[slot_idx];
        let (cached, texture) = slot.get_or_insert_with(|| {
            let image = slider_bar_image(gradient);
            let texture =
                ctx.load_texture(BAR_TEX_NAMES[slot_idx], image, TextureOptions::LINEAR);
            (gradient, texture)
        });
        if *cached != gradient {
            texture.set(slider_bar_image(gradient), TextureOptions::LINEAR);
            *cached = gradient;
        }
        texture
    }

    fn paint_slider_track(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        kind: SliderKind,
        hsv: (f64, f64, f64),
        rgba: [u8; 4],
        theme: &ThemeColors,
    ) {
        let tex = self.slider_texture(ui.ctx(), kind, hsv, rgba);
        egui::Image::from_texture(SizedTexture::new(
            tex.id(),
            Vec2::new(BAR_TEX_W as f32, BAR_TEX_H as f32),
        ))
        .fit_to_exact_size(rect.size())
        .corner_radius(SLIDER_RADIUS)
        .paint_at(ui, rect);
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(SLIDER_RADIUS),
            Stroke::new(1.0, theme.border_subtle),
            StrokeKind::Inside,
        );
    }

    fn last_used_row(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        theme: &ThemeColors,
        content_w: f32,
        swatch: f32,
    ) {
        #[cfg(test)]
        let top_y = ui.next_widget_position().y;
        widgets::section_label(ui, theme, "LAST USED");
        let recents = &state.recent_colors;
        let checker = self
            .checker_texture
            .as_ref()
            .map(|t| SizedTexture::new(t.id(), Vec2::splat(CHECKER_TEX as f32)));
        let mut picked = None;
        let cols = ((content_w + PALETTE_GAP) / (swatch + PALETTE_GAP))
            .floor()
            .max(1.0) as usize;
        let rows = recents.len().div_ceil(cols);
        let grid_resp = ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = PALETTE_GAP;
            for r in 0..rows {
                let (row_rect, _) =
                    ui.allocate_exact_size(Vec2::new(content_w, swatch), Sense::hover());
                for c in 0..cols {
                    let idx = r * cols + c;
                    if idx >= recents.len() {
                        break;
                    }
                    let color = recents[idx];
                    let x0 = row_rect.left() + c as f32 * (swatch + PALETTE_GAP);
                    let x1 = if c + 1 == cols {
                        row_rect.right()
                    } else {
                        x0 + swatch
                    };
                    let tile_rect = egui::Rect::from_min_max(
                        egui::pos2(x0, row_rect.top()),
                        egui::pos2(x1, row_rect.bottom()),
                    );
                    let id = ui.scope_id().with(("recent_swatch", idx));
                    if let Some(slot) = paint_swatch_in_rect(
                        ui,
                        id,
                        tile_rect,
                        color,
                        3.0,
                        checker,
                        theme,
                    ) {
                        picked = Some((slot, color));
                    }
                }
            }
        });
        if let Some((slot, color)) = picked {
            self.pick_swatch(state, slot, color);
        }
        #[cfg(test)]
        {
            let r = grid_resp.response.rect;
            self.last_used_rect =
                egui::Rect::from_min_max(egui::pos2(r.left(), top_y), r.max);
        }
        let _ = grid_resp;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SliderKind {
    Hue,
    Sat,
    Val,
    Red,
    Green,
    Blue,
    Alpha,
}

/// The cache key is also the complete input to gradient generation. The slider's
/// own value only moves the thumb, and HSV and RGB tracks share texture slots.
#[derive(Clone, Copy, PartialEq)]
enum SliderGradient {
    Hue,
    Sat { hue: f64, value: f64 },
    Val { hue: f64, saturation: f64 },
    Red(u8, u8),
    Green(u8, u8),
    Blue(u8, u8),
    Alpha([u8; 3]),
}

impl SliderGradient {
    fn new(kind: SliderKind, (h, s, v): (f64, f64, f64), [r, g, b, _]: [u8; 4]) -> Self {
        let hue = if h == 360.0 { 0.0 } else { h };
        match kind {
            SliderKind::Hue => Self::Hue,
            SliderKind::Sat => Self::Sat {
                hue,
                value: if v <= 1e-6 { 1.0 } else { v },
            },
            SliderKind::Val => Self::Val {
                hue: if s == 0.0 { 0.0 } else { hue },
                saturation: s,
            },
            SliderKind::Red => Self::Red(g, b),
            SliderKind::Green => Self::Green(r, b),
            SliderKind::Blue => Self::Blue(r, g),
            SliderKind::Alpha => Self::Alpha([r, g, b]),
        }
    }
}

fn palette_grid_metrics(width: f32) -> (usize, f32) {
    let cols = ((width + PALETTE_GAP) / (PALETTE_SWATCH + PALETTE_GAP))
        .floor()
        .max(1.0) as usize;
    let total_gaps = PALETTE_GAP * cols.saturating_sub(1) as f32;
    let swatch = ((width - total_gaps) / cols as f32).max(14.0);
    (cols, swatch)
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

fn write_hex(buf: &mut String, c: [u8; 4]) {
    buf.clear();
    buf.push('#');
    let bytes = if c[3] == 255 { &c[..3] } else { &c[..] };
    for &b in bytes {
        buf.push(HEX_DIGITS[(b >> 4) as usize] as char);
        buf.push(HEX_DIGITS[(b & 0x0f) as usize] as char);
    }
}

fn format_hex(c: [u8; 4]) -> String {
    let mut s = String::with_capacity(9);
    write_hex(&mut s, c);
    s
}

/// Parse `#RGB` / `#RGBA` / `#RRGGBB` / `#RRGGBBAA` (hash optional). Extra tokens ignored.
/// When alpha digits are omitted, `preserve_alpha` is kept.
fn parse_hex_color(text: &str, preserve_alpha: u8) -> Option<[u8; 4]> {
    let line = text.trim();
    if line.is_empty() {
        return None;
    }
    let token = line
        .split(|c: char| c == ',' || c.is_whitespace())
        .find(|t| !t.is_empty())?;
    let digits = token.strip_prefix('#').unwrap_or(token);
    crate::palette::parse_hex_color_digits(digits.as_bytes(), preserve_alpha)
}

fn rgb_to_hsv(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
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

fn hsv_to_rgb(h: f64, s: f64, v: f64) -> [u8; 3] {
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

fn paint_rounded_checkerboard(
    ui: &egui::Ui,
    rect: egui::Rect,
    radius: u8,
    checker: Option<SizedTexture>,
) {
    let Some(tex) = checker else {
        return;
    };
    let uv = egui::Rect::from_min_max(
        egui::pos2(0.0, 0.0),
        egui::pos2(
            (rect.width() / CHECKER_TEX as f32).min(1.0),
            (rect.height() / CHECKER_TEX as f32).min(1.0),
        ),
    );
    egui::Image::from_texture(tex)
        .uv(uv)
        .corner_radius(CornerRadius::same(radius))
        .paint_at(ui, rect);
}

fn paint_swatch_base(
    ui: &egui::Ui,
    rect: egui::Rect,
    color: [u8; 4],
    radius: u8,
    checker: Option<SizedTexture>,
    border: Color32,
) {
    if color[3] < 255 {
        paint_rounded_checkerboard(ui, rect, radius, checker);
    }
    ui.painter()
        .rect_filled(rect, CornerRadius::same(radius), rgba_color(color));
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(radius),
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
}

fn clicked_slot(resp: &egui::Response) -> Option<ColorSlot> {
    if resp.clicked() {
        Some(ColorSlot::Left)
    } else if resp.secondary_clicked() {
        Some(ColorSlot::Right)
    } else {
        None
    }
}

fn paint_slot_swatch(
    ui: &egui::Ui,
    rect: egui::Rect,
    color: [u8; 4],
    active: bool,
    hovered: bool,
    checker: Option<SizedTexture>,
    theme: &ThemeColors,
) {
    let border = if hovered {
        theme.text_secondary
    } else {
        theme.border_strong
    };
    paint_swatch_base(ui, rect, color, 4, checker, border);
    if active {
        ui.painter().rect_stroke(
            rect.expand(1.0),
            CornerRadius::same(5),
            Stroke::new(1.5, theme.accent),
            StrokeKind::Outside,
        );
    }
}

fn paint_palette_swatch_in_rect(
    ui: &mut egui::Ui,
    id: egui::Id,
    rect: egui::Rect,
    color: [u8; 4],
    radius: f32,
    checker: Option<SizedTexture>,
    theme: &ThemeColors,
) -> (Option<ColorSlot>, bool, bool) {
    let resp = ui.interact(rect, id, Sense::click_and_drag());
    paint_swatch_base(ui, rect, color, radius as u8, checker, theme.border_subtle);
    let slot = clicked_slot(&resp);
    let middle_clicked = resp.middle_clicked();
    let start_drag = resp.dragged_by(PointerButton::Primary)
        && ui.input(|i| match (i.pointer.press_origin(), i.pointer.interact_pos()) {
            (Some(origin), Some(cur)) => origin.distance(cur) >= 4.0,
            _ => false,
        });
    resp.on_hover_ui(|ui| {
        ui.label(format!(
            "{}  ·  LMB: FG · RMB: BG · Drag: reorder · MMB: remove",
            format_hex(color)
        ));
    });
    (slot, middle_clicked, start_drag)
}

fn paint_swatch_in_rect(
    ui: &mut egui::Ui,
    id: egui::Id,
    rect: egui::Rect,
    color: [u8; 4],
    radius: f32,
    checker: Option<SizedTexture>,
    theme: &ThemeColors,
) -> Option<ColorSlot> {
    let resp = ui.interact(rect, id, Sense::click());
    paint_swatch_base(ui, rect, color, radius as u8, checker, theme.border_subtle);
    let slot = clicked_slot(&resp);
    resp.on_hover_ui(|ui| {
        ui.label(format_hex(color));
    });
    slot
}

fn paint_plus_tile_in_rect(
    ui: &mut egui::Ui,
    id: egui::Id,
    rect: egui::Rect,
    theme: &ThemeColors,
) -> egui::Response {
    let resp = ui.interact(rect, id, Sense::click());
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

/// `x.round().clamp(0.0, 255.0) as u8` for non-negative `x` without a libm call.
#[inline]
fn round_u8(x: f64) -> u8 {
    let y = x + 0.5;
    let mut r = y as u32;
    if x < r as f64 - 0.5 {
        r -= 1;
    }
    r.min(255) as u8
}

fn sv_square_image(hue: f64) -> ColorImage {
    let pure = pure_hue_rgb(hue);
    let mut pixels = Vec::with_capacity(SV_TEX * SV_TEX);
    let denom = (SV_TEX - 1) as f64;
    for y in 0..SV_TEX {
        let v = 1.0 - y as f64 / denom;
        for x in 0..SV_TEX {
            let s = x as f64 / denom;
            let c = v * s;
            let m = v - c;
            pixels.push(Color32::from_rgb(
                round_u8((c * pure[0] + m) * 255.0),
                round_u8((c * pure[1] + m) * 255.0),
                round_u8((c * pure[2] + m) * 255.0),
            ));
        }
    }
    ColorImage::new([SV_TEX, SV_TEX], pixels)
}

fn pure_hue_rgb(h: f64) -> [f64; 3] {
    let h = h.rem_euclid(360.0);
    let x = 1.0 - ((h / 60.0) % 2.0 - 1.0).abs();
    if h < 60.0 {
        [1.0, x, 0.0]
    } else if h < 120.0 {
        [x, 1.0, 0.0]
    } else if h < 180.0 {
        [0.0, 1.0, x]
    } else if h < 240.0 {
        [0.0, x, 1.0]
    } else if h < 300.0 {
        [x, 0.0, 1.0]
    } else {
        [1.0, 0.0, x]
    }
}

fn slider_texture_slot(kind: SliderKind) -> usize {
    match kind {
        SliderKind::Hue | SliderKind::Red => 0,
        SliderKind::Sat | SliderKind::Green => 1,
        SliderKind::Val | SliderKind::Blue => 2,
        SliderKind::Alpha => 3,
    }
}

fn slider_bar_image(gradient: SliderGradient) -> ColorImage {
    let denom = (BAR_TEX_W - 1) as f64;
    let mut pixels = Vec::with_capacity(BAR_TEX_W * BAR_TEX_H);
    let mut row0 = [Color32::TRANSPARENT; BAR_TEX_W];
    for (x, slot) in row0.iter_mut().enumerate() {
        let t = x as f64 / denom;
        *slot = slider_bar_pixel(gradient, t, x, 0);
    }
    if matches!(gradient, SliderGradient::Alpha(_)) {
        let mut row1 = [Color32::TRANSPARENT; BAR_TEX_W];
        for (x, slot) in row1.iter_mut().enumerate() {
            let t = x as f64 / denom;
            *slot = slider_bar_pixel(gradient, t, x, 4);
        }
        for _ in 0..4 {
            pixels.extend_from_slice(&row0);
        }
        for _ in 0..4 {
            pixels.extend_from_slice(&row1);
        }
    } else {
        for _ in 0..BAR_TEX_H {
            pixels.extend_from_slice(&row0);
        }
    }
    ColorImage::new([BAR_TEX_W, BAR_TEX_H], pixels)
}

fn slider_bar_pixel(gradient: SliderGradient, t: f64, x: usize, y: usize) -> Color32 {
    match gradient {
        SliderGradient::Hue => {
            let rgb = hsv_to_rgb(t * 360.0, 1.0, 1.0);
            Color32::from_rgb(rgb[0], rgb[1], rgb[2])
        }
        SliderGradient::Sat { hue, value } => {
            let rgb = hsv_to_rgb(hue, t, value);
            Color32::from_rgb(rgb[0], rgb[1], rgb[2])
        }
        SliderGradient::Val { hue, saturation } => {
            let rgb = hsv_to_rgb(hue, saturation, t);
            Color32::from_rgb(rgb[0], rgb[1], rgb[2])
        }
        SliderGradient::Red(g, b) => Color32::from_rgb((t * 255.0).round() as u8, g, b),
        SliderGradient::Green(r, b) => Color32::from_rgb(r, (t * 255.0).round() as u8, b),
        SliderGradient::Blue(r, g) => Color32::from_rgb(r, g, (t * 255.0).round() as u8),
        SliderGradient::Alpha([r, g, b]) => {
            let checker = if ((x / 4) + (y / 4)) & 1 == 0 {
                CHECKER_LIGHT
            } else {
                CHECKER_DARK
            };
            let alpha = t;
            let inv = 1.0 - alpha;
            Color32::from_rgb(
                (r as f64 * alpha + checker.r() as f64 * inv).round() as u8,
                (g as f64 * alpha + checker.g() as f64 * inv).round() as u8,
                (b as f64 * alpha + checker.b() as f64 * inv).round() as u8,
            )
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_sv_square(hue: f64) -> Vec<Color32> {
        let denom = (SV_TEX - 1) as f64;
        let mut pixels = Vec::with_capacity(SV_TEX * SV_TEX);
        for y in 0..SV_TEX {
            let v = 1.0 - y as f64 / denom;
            for x in 0..SV_TEX {
                let s = x as f64 / denom;
                let rgb = hsv_to_rgb(hue, s, v);
                pixels.push(Color32::from_rgb(rgb[0], rgb[1], rgb[2]));
            }
        }
        pixels
    }

    fn reference_slider_bar_image(gradient: SliderGradient) -> Vec<Color32> {
        let mut pixels = Vec::with_capacity(BAR_TEX_W * BAR_TEX_H);
        let denom = (BAR_TEX_W - 1) as f64;
        for y in 0..BAR_TEX_H {
            for x in 0..BAR_TEX_W {
                let t = x as f64 / denom;
                pixels.push(slider_bar_pixel(gradient, t, x, y));
            }
        }
        pixels
    }

    #[test]
    fn slider_uploads_follow_gradient_inputs_and_mode_switches() {
        use SliderKind::*;
        let ctx = egui::Context::default();
        let mut panel = ColorPanelState::new();
        let mut uploads = |kinds: [SliderKind; 4], hsv, rgba| {
            let ids = kinds.map(|kind| panel.slider_texture(&ctx, kind, hsv, rgba).id());
            let mut delta = ctx.tex_manager().write().take_delta();
            let changed: Vec<_> = kinds
                .into_iter()
                .zip(ids)
                .filter_map(|(kind, id)| delta.set.contains_key(&id).then_some(kind))
                .collect();
            delta.clear();
            changed
        };
        let hsva = [Hue, Sat, Val, Alpha];
        let rgba = [Red, Green, Blue, Alpha];
        let color = [12, 34, 56, 78];
        let hsv = (0.0, 0.5, 1.0);
        assert_eq!(uploads(hsva, hsv, color), hsva);
        assert!(uploads(hsva, hsv, color).is_empty());
        // The saturation track displays full brightness for black.
        assert!(uploads(hsva, (360.0, 0.5, 0.0), color).is_empty());
        assert_eq!(uploads(hsva, (0.0, 0.5, 0.7), color), [Sat]);
        assert_eq!(uploads(hsva, (0.0, 0.2, 0.7), color), [Val]);
        assert_eq!(uploads(hsva, (90.0, 0.2, 0.7), color), [Sat, Val]);

        assert_eq!(uploads(rgba, hsv, color), [Red, Green, Blue]);
        assert!(uploads(rgba, hsv, [12, 34, 56, 0]).is_empty());
        assert_eq!(uploads(rgba, hsv, [13, 34, 56, 0]), [Green, Blue, Alpha]);
        assert_eq!(uploads(rgba, hsv, [13, 35, 56, 0]), [Red, Blue, Alpha]);
        assert_eq!(uploads(rgba, hsv, [13, 35, 57, 0]), [Red, Green, Alpha]);
        assert_eq!(uploads(hsva, hsv, [13, 35, 57, 0]), [Hue, Sat, Val]);
    }

    #[test]
    fn picking_swatches_only_promotes_foreground_to_recents() {
        let mut state = AppState::new();
        let mut panel = ColorPanelState::new();
        let first = [11, 22, 33, 44];
        let second = [99, 88, 77, 66];
        state.recent_colors = vec![first, second];
        panel.pick_swatch(&mut state, ColorSlot::Right, second);
        assert_eq!(state.bg, second);
        assert_eq!(state.picker_target, ColorSlot::Right);
        assert_eq!(state.recent_colors, [first, second]);
        panel.pick_swatch(&mut state, ColorSlot::Left, second);
        assert_eq!(state.fg, second);
        assert_eq!(state.picker_target, ColorSlot::Left);
        assert_eq!(state.recent_colors, [second, first]);
    }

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
        assert_eq!(parse_hex_color("f00", 255), Some([255, 0, 0, 255]));
        assert_eq!(
            parse_hex_color("facade", 255),
            Some([0xfa, 0xca, 0xde, 255])
        );
        assert_eq!(parse_hex_color("#gg0000", 255), None);
        assert_eq!(parse_hex_color("not-a-color", 255), None);
        assert_eq!(parse_hex_color("", 255), None);
        assert_eq!(parse_hex_color("#ff00z", 255), None);
        assert_eq!(parse_hex_color("#12345", 255), None);

        let mut state = AppState::new();
        state.fg = [10, 20, 30, 77];
        let mut panel = ColorPanelState::new();
        panel.sync_from_state(&state);
        let parsed = parse_hex_color("#112233", state.fg[3]).unwrap();
        let target = state.picker_target;
        panel.apply_rgba_to_slot(&mut state, target, parsed);
        assert_eq!(state.fg, [0x11, 0x22, 0x33, 77]);
        assert_eq!(parse_hex_color("nope", state.fg[3]), None);
        assert_eq!(state.fg, [0x11, 0x22, 0x33, 77]);
        let parsed = parse_hex_color("#aabbccdd", state.fg[3]).unwrap();
        let target = state.picker_target;
        panel.apply_rgba_to_slot(&mut state, target, parsed);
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

    fn run_ui_step(
        ctx: &egui::Context,
        time: &mut f64,
        screen: egui::Vec2,
        events: Vec<egui::Event>,
        mut add: impl FnMut(&mut egui::Ui),
    ) {
        *time += 1.0 / 60.0;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            time: Some(*time),
            predicted_dt: 1.0 / 60.0,
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            add(ui);
        });
        out.textures_delta.clear();
    }

    fn press_events(pos: egui::Pos2, button: egui::PointerButton) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    fn release_events(pos: egui::Pos2, button: egui::PointerButton) -> Vec<egui::Event> {
        vec![egui::Event::PointerButton {
            pos,
            button,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]
    }

    #[test]
    fn secondary_button_slider_edits_preserve_target_slot() {
        let ctx = egui::Context::default();
        let theme = ThemeColors::dark();
        let mut panel = ColorPanelState::new();
        let mut state = AppState::new();
        state.fg = [255, 0, 0, 255];
        state.bg = [0, 0, 51, 255];
        state.picker_target = ColorSlot::Left;
        panel.sync_from_state(&state);

        let content_w = 200.0;
        let bar_w = content_w - LABEL_W - ROW_GAP - DRAG_W - ROW_GAP;
        let bar_x = LABEL_W + ROW_GAP;
        let row_y = |row: usize| row as f32 * (SLIDER_H + ROW_GAP) + SLIDER_H * 0.5;
        let slider_pos = |row: usize, t: f32| egui::pos2(bar_x + bar_w * t, row_y(row));
        let mut time = 0.0;

        let mut click_slider = |panel: &mut ColorPanelState,
                                state: &mut AppState,
                                row: usize,
                                t: f32,
                                button: egui::PointerButton| {
            let pos = slider_pos(row, t);
            run_ui_step(
                &ctx,
                &mut time,
                egui::vec2(content_w, 200.0),
                vec![],
                |ui| {
                    panel.channel_sliders(ui, state, &theme, content_w);
                },
            );
            run_ui_step(
                &ctx,
                &mut time,
                egui::vec2(content_w, 200.0),
                press_events(pos, button),
                |ui| {
                    panel.channel_sliders(ui, state, &theme, content_w);
                },
            );
            run_ui_step(
                &ctx,
                &mut time,
                egui::vec2(content_w, 200.0),
                release_events(pos, button),
                |ui| {
                    panel.channel_sliders(ui, state, &theme, content_w);
                },
            );
        };

        // Secondary-click H at 120 degrees: BG keeps its S=1, V=0.2.
        click_slider(
            &mut panel,
            &mut state,
            0,
            1.0 / 3.0,
            egui::PointerButton::Secondary,
        );
        assert_eq!(state.fg, [255, 0, 0, 255]);
        assert_eq!(state.bg, [0, 51, 0, 255]);
        assert_eq!(state.picker_target, ColorSlot::Right);
        let (h, s, v) = panel.bg_hsv();
        assert!((h - 120.0).abs() < 1e-3, "hue: {h}");
        assert!((s - 1.0).abs() < 1e-9, "sat: {s}");
        assert!((v - 0.2).abs() < 1e-9, "val: {v}");

        // Secondary-click S at 50%: BG keeps H=120, V=0.2.
        click_slider(
            &mut panel,
            &mut state,
            1,
            0.5,
            egui::PointerButton::Secondary,
        );
        assert_eq!(state.bg, [26, 51, 26, 255]);
        assert_eq!(state.fg, [255, 0, 0, 255]);

        // Secondary-click V at 50%: BG keeps H=120, S=0.5.
        click_slider(
            &mut panel,
            &mut state,
            2,
            0.5,
            egui::PointerButton::Secondary,
        );
        assert_eq!(state.bg, [64, 128, 64, 255]);
        assert_eq!(state.fg, [255, 0, 0, 255]);

        // Primary-click H at 50%: FG changes, BG stays.
        click_slider(&mut panel, &mut state, 0, 0.5, egui::PointerButton::Primary);
        assert_eq!(state.fg, [0, 255, 255, 255]);
        assert_eq!(state.bg, [64, 128, 64, 255]);
        assert_eq!(state.picker_target, ColorSlot::Left);

        // RGB mode: secondary-button edits on R/G/B/A only touch BG.
        panel.mode = ColorMode::Rgb;
        state.fg = [10, 20, 30, 40];
        state.bg = [100, 110, 120, 130];
        state.picker_target = ColorSlot::Left;
        panel.sync_from_state(&state);

        click_slider(
            &mut panel,
            &mut state,
            0,
            0.5,
            egui::PointerButton::Secondary,
        );
        assert_eq!(state.bg, [128, 110, 120, 130]);
        click_slider(
            &mut panel,
            &mut state,
            1,
            0.0,
            egui::PointerButton::Secondary,
        );
        assert_eq!(state.bg, [128, 0, 120, 130]);
        click_slider(
            &mut panel,
            &mut state,
            2,
            1.0,
            egui::PointerButton::Secondary,
        );
        assert_eq!(state.bg, [128, 0, 255, 130]);
        click_slider(
            &mut panel,
            &mut state,
            3,
            0.5,
            egui::PointerButton::Secondary,
        );
        assert_eq!(state.bg, [128, 0, 255, 128]);
        assert_eq!(state.fg, [10, 20, 30, 40]);
    }

    #[test]
    fn secondary_button_sv_square_edits_background_only() {
        let ctx = egui::Context::default();
        let theme = ThemeColors::dark();
        let mut panel = ColorPanelState::new();
        let mut state = AppState::new();
        state.fg = [255, 0, 0, 255];
        state.bg = [0, 0, 51, 255];
        state.picker_target = ColorSlot::Left;
        panel.sync_from_state(&state);

        let content_w = 200.0;
        let pos = egui::pos2(content_w * 0.25, SV_HEIGHT * 0.75);
        let mut time = 0.0;
        run_ui_step(
            &ctx,
            &mut time,
            egui::vec2(content_w, SV_HEIGHT + 20.0),
            vec![],
            |ui| {
                panel.sv_square(ui, &mut state, &theme, content_w);
            },
        );
        run_ui_step(
            &ctx,
            &mut time,
            egui::vec2(content_w, SV_HEIGHT + 20.0),
            press_events(pos, egui::PointerButton::Secondary),
            |ui| {
                panel.sv_square(ui, &mut state, &theme, content_w);
            },
        );
        run_ui_step(
            &ctx,
            &mut time,
            egui::vec2(content_w, SV_HEIGHT + 20.0),
            release_events(pos, egui::PointerButton::Secondary),
            |ui| {
                panel.sv_square(ui, &mut state, &theme, content_w);
            },
        );

        assert_eq!(state.fg, [255, 0, 0, 255]);
        assert_eq!(state.bg, [48, 48, 64, 255]);
        assert_eq!(state.picker_target, ColorSlot::Right);
        let (h, s, v) = panel.bg_hsv();
        assert!((h - 240.0).abs() < 1e-9, "hue: {h}");
        assert!((s - 0.25).abs() < 1e-9, "sat: {s}");
        assert!((v - 0.25).abs() < 1e-9, "val: {v}");
    }

    #[test]
    fn hex_commit_only_records_changed_foreground() {
        let mut state = AppState::new();
        state.fg = [10, 20, 30, 255];
        state.bg = [40, 50, 60, 255];
        state.picker_target = ColorSlot::Left;
        let mut panel = ColorPanelState::new();
        panel.sync_from_state(&state);

        // Focus + blur without editing: no recent entry.
        panel.hex_edit_start = Some(state.fg);
        panel.hex_buf = "#0A141E".to_string();
        panel.commit_hex_input(&mut state);
        assert!(state.recent_colors.is_empty());
        assert_eq!(panel.hex_buf, "#0A141E");

        // Editing the foreground to a new color records it.
        panel.hex_edit_start = Some(state.fg);
        panel.hex_buf = "#112233".to_string();
        panel.commit_hex_input(&mut state);
        assert_eq!(state.fg, [0x11, 0x22, 0x33, 255]);
        assert_eq!(state.recent_colors, vec![[0x11, 0x22, 0x33, 255]]);
        assert_eq!(panel.hex_buf, "#112233");

        // Committing the unchanged value again does not record it.
        state.recent_colors.clear();
        panel.hex_edit_start = Some(state.fg);
        panel.hex_buf = "#112233".to_string();
        panel.commit_hex_input(&mut state);
        assert!(state.recent_colors.is_empty());

        // Background edits never enter LAST USED.
        state.picker_target = ColorSlot::Right;
        panel.hex_edit_start = Some(state.bg);
        panel.hex_buf = "#AABBCC".to_string();
        panel.commit_hex_input(&mut state);
        assert_eq!(state.bg, [0xaa, 0xbb, 0xcc, 255]);
        assert!(state.recent_colors.is_empty());
        assert_eq!(panel.hex_buf, "#AABBCC");

        // Invalid input is ignored and the field reverts to the active color.
        state.picker_target = ColorSlot::Left;
        panel.hex_edit_start = Some(state.fg);
        panel.hex_buf = "#nope".to_string();
        panel.commit_hex_input(&mut state);
        assert!(state.recent_colors.is_empty());
        assert_eq!(panel.hex_buf, "#112233");
    }

    #[test]
    fn pick_swatch_records_foreground_recent_history() {
        let mut state = AppState::new();
        let mut panel = ColorPanelState::new();
        for i in 0..10u8 {
            panel.pick_swatch(&mut state, ColorSlot::Left, [i, 0, 0, 255]);
        }
        assert_eq!(state.recent_colors.len(), 8);
        assert_eq!(state.recent_colors[0], [9, 0, 0, 255]);
        panel.pick_swatch(&mut state, ColorSlot::Left, [5, 0, 0, 255]);
        assert_eq!(state.recent_colors[0], [5, 0, 0, 255]);
        assert_eq!(state.recent_colors.len(), 8);
    }

    #[test]
    fn round_u8_matches_f64_round() {
        for i in 0..=2550u32 {
            let x = i as f64 * 0.1;
            assert_eq!(round_u8(x), x.round().clamp(0.0, 255.0) as u8, "x={x}");
        }
        for x in [
            0.0,
            0.49999999999999994,
            0.5,
            0.5000000000000001,
            127.5,
            254.5,
            254.99999999999997,
            255.0,
        ] {
            assert_eq!(round_u8(x), x.round().clamp(0.0, 255.0) as u8, "x={x}");
        }
    }

    #[test]
    fn sv_square_image_matches_hsv_to_rgb_reference() {
        let mut hues: Vec<f64> = (0..72).map(|i| i as f64 * 5.0).collect();
        hues.extend([
            1e-9, 59.999, 60.0, 90.0, 119.999, 179.999, 239.5, 240.0, 299.999, 359.9, 360.0,
            -30.0, 450.0, 123.456,
        ]);
        for hue in hues {
            let image = sv_square_image(hue);
            assert_eq!(image.resolution(), [SV_TEX, SV_TEX]);
            assert_eq!(
                image.pixels(),
                reference_sv_square(hue).as_slice(),
                "sv square mismatch at hue {hue}"
            );
        }
    }

    #[test]
    fn slider_bar_image_matches_reference_pixel_grid() {
        let gradients = [
            SliderGradient::Hue,
            SliderGradient::Sat {
                hue: 123.0,
                value: 0.7,
            },
            SliderGradient::Val {
                hue: 240.0,
                saturation: 0.4,
            },
            SliderGradient::Red(10, 20),
            SliderGradient::Green(30, 40),
            SliderGradient::Blue(50, 60),
            SliderGradient::Alpha([12, 34, 56]),
            SliderGradient::Alpha([255, 255, 255]),
            SliderGradient::Alpha([0, 0, 0]),
        ];
        for gradient in gradients {
            let image = slider_bar_image(gradient);
            assert_eq!(image.resolution(), [BAR_TEX_W, BAR_TEX_H]);
            let expected = reference_slider_bar_image(gradient);
            if let Some(i) = image
                .pixels()
                .iter()
                .zip(expected.iter())
                .position(|(a, b)| a != b)
            {
                panic!(
                    "gradient mismatch at pixel {i} (x={}, y={}): got {:?}, expected {:?}",
                    i % BAR_TEX_W,
                    i / BAR_TEX_W,
                    image.pixels()[i],
                    expected[i]
                );
            }
        }
    }

    #[test]
    fn write_hex_matches_format_hex_and_reuses_capacity() {
        let colors = [
            [0, 0, 0, 255],
            [255, 255, 255, 255],
            [10, 20, 30, 255],
            [10, 20, 30, 40],
            [0xab, 0xcd, 0xef, 0],
        ];
        let mut buf = String::with_capacity(9);
        for c in colors {
            write_hex(&mut buf, c);
            assert_eq!(buf, format_hex(c));
            assert_eq!(
                buf,
                if c[3] == 255 {
                    format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
                } else {
                    format!("#{:02X}{:02X}{:02X}{:02X}", c[0], c[1], c[2], c[3])
                }
            );
        }
        let cap_after = buf.capacity();
        assert!(cap_after <= 9);
        for i in 0..1000u32 {
            let c = [
                (i & 0xff) as u8,
                ((i >> 8) & 0xff) as u8,
                ((i * 7) & 0xff) as u8,
                if i % 2 == 0 { 255 } else { (i & 0xff) as u8 },
            ];
            write_hex(&mut buf, c);
            let expected = if c[3] == 255 {
                format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
            } else {
                format!("#{:02X}{:02X}{:02X}{:02X}", c[0], c[1], c[2], c[3])
            };
            assert_eq!(buf, expected);
            assert_eq!(buf.capacity(), cap_after);
        }
    }

    #[test]
    fn sync_updates_hex_only_when_active_rgba_changes() {
        let mut state = AppState::new();
        state.fg = [10, 20, 30, 255];
        state.bg = [40, 50, 60, 128];
        state.picker_target = ColorSlot::Left;
        let mut panel = ColorPanelState::new();
        panel.sync_from_state(&state);
        assert_eq!(panel.hex_buf, "#0A141E");

        // Repeated sync with unchanged state keeps the cached string.
        panel.sync_from_state(&state);
        assert_eq!(panel.hex_buf, "#0A141E");

        state.fg = [1, 2, 3, 4];
        panel.sync_from_state(&state);
        assert_eq!(panel.hex_buf, "#01020304");

        // External change while editing must not clobber user text.
        panel.hex_editing = true;
        panel.hex_buf = "#ABCDEF".to_string();
        state.fg = [9, 9, 9, 255];
        panel.sync_from_state(&state);
        assert_eq!(panel.hex_buf, "#ABCDEF");
        panel.hex_editing = false;
        panel.sync_from_state(&state);
        assert_eq!(panel.hex_buf, "#090909");

        // set_slot_rgba updates the active hex buffer in place.
        panel.set_slot_rgba(&mut state, ColorSlot::Left, [7, 8, 9, 255], (0.0, 0.0, 0.0));
        assert_eq!(panel.hex_buf, "#070809");
        panel.set_slot_rgba(&mut state, ColorSlot::Right, [1, 2, 3, 255], (0.0, 0.0, 0.0));
        assert_eq!(panel.hex_buf, "#070809");
    }

    #[test]
    fn palette_swatch_grid_reuses_drag_rects_and_clears_when_idle() {
        let ctx = egui::Context::default();
        let theme = ThemeColors::dark();
        let mut panel = ColorPanelState::new();
        let mut state = AppState::new();
        let red = [255, 0, 0, 255];
        let green = [0, 255, 0, 255];
        let blue = [0, 0, 255, 255];
        state.palette_book.entries[0].colors = vec![red, green, blue];
        state.palette_book.active = 0;

        let content_w = 200.0;
        let (_cols, swatch) = palette_grid_metrics(content_w);
        let tile_center = |idx: usize| -> egui::Pos2 {
            egui::pos2(idx as f32 * (swatch + PALETTE_GAP) + swatch * 0.5, swatch * 0.5)
        };
        let mut time = 0.0;
        let mut run = |panel: &mut ColorPanelState,
                       state: &mut AppState,
                       events: Vec<egui::Event>| {
            run_ui_step(
                &ctx,
                &mut time,
                egui::vec2(content_w, 80.0),
                events,
                |ui| {
                    let _ = panel.palette_swatch_grid(ui, state, &theme, content_w);
                },
            );
        };

        run(&mut panel, &mut state, vec![]);
        assert!(panel.drag_tile_rects.is_empty());
        assert_eq!(panel.drag_row_rects.len(), 1);
        let row_cap = panel.drag_row_rects.capacity();

        let p0 = tile_center(0);
        run(
            &mut panel,
            &mut state,
            press_events(p0, egui::PointerButton::Primary),
        );
        let p1 = egui::pos2(p0.x, p0.y + 8.0);
        run(&mut panel, &mut state, vec![egui::Event::PointerMoved(p1)]);
        assert_eq!(panel.dragging_swatch, Some(0));
        assert_eq!(panel.drag_tile_rects.len(), 3);
        assert_eq!(panel.drag_row_rects.len(), 1);
        let tile_cap = panel.drag_tile_rects.capacity();
        assert!(tile_cap >= 3);

        let p2 = tile_center(2);
        run(&mut panel, &mut state, vec![egui::Event::PointerMoved(p2)]);
        assert_eq!(panel.drag_tile_rects.len(), 3);
        run(
            &mut panel,
            &mut state,
            release_events(p2, egui::PointerButton::Primary),
        );
        assert_eq!(state.palette_book.active_colors(), &[green, blue, red]);
        assert!(panel.drag_tile_rects.is_empty());
        // Reused buffers keep their allocation across frames.
        assert!(panel.drag_row_rects.capacity() >= row_cap);
        assert!(panel.drag_tile_rects.capacity() >= tile_cap);
    }

    #[test]
    fn palette_header_caches_active_palette_name() {
        let ctx = egui::Context::default();
        let theme = ThemeColors::dark();
        let mut panel = ColorPanelState::new();
        let mut state = AppState::new();
        let mut atlas = IconAtlas::new();
        let content_w = 200.0;
        let mut time = 0.0;
        let mut run = |panel: &mut ColorPanelState,
                       state: &mut AppState,
                       atlas: &mut IconAtlas| {
            run_ui_step(
                &ctx,
                &mut time,
                egui::vec2(content_w, 80.0),
                vec![],
                |ui| {
                    let _ = panel.palette_header_row(ui, state, atlas, &theme, content_w);
                },
            );
        };
        run(&mut panel, &mut state, &mut atlas);
        assert_eq!(panel.palette_name_cache, "Default");

        state.palette_book.active = 1;
        run(&mut panel, &mut state, &mut atlas);
        assert_eq!(panel.palette_name_cache, "Pico-8");

        assert!(state.palette_book.rename(1, "Retro"));
        run(&mut panel, &mut state, &mut atlas);
        assert_eq!(panel.palette_name_cache, "Retro");
    }

    #[test]
    #[ignore]
    fn bench_sv_and_slider_generation() {
        let hues = 100;
        let mut sink = 0u64;
        let start = std::time::Instant::now();
        for i in 0..hues {
            let image = sv_square_image(i as f64 * 3.6);
            sink += image.as_raw()[0] as u64;
        }
        let new_sv = start.elapsed() / hues;
        let start = std::time::Instant::now();
        for i in 0..hues {
            let pixels = reference_sv_square(i as f64 * 3.6);
            sink += pixels[0].r() as u64;
        }
        let old_sv = start.elapsed() / hues;
        println!(
            "sv_square_image: old {} ns/image, new {} ns/image ({sink})",
            old_sv.as_nanos(),
            new_sv.as_nanos()
        );

        let gradients = [
            ("Hue", SliderGradient::Hue),
            (
                "Sat",
                SliderGradient::Sat {
                    hue: 120.0,
                    value: 1.0,
                },
            ),
            (
                "Val",
                SliderGradient::Val {
                    hue: 120.0,
                    saturation: 0.5,
                },
            ),
            ("Alpha", SliderGradient::Alpha([12, 34, 56])),
        ];
        for (name, gradient) in gradients {
            let iters = 1000;
            let start = std::time::Instant::now();
            for _ in 0..iters {
                let image = slider_bar_image(gradient);
                sink += image.as_raw()[0] as u64;
            }
            let new_avg = start.elapsed() / iters;
            let start = std::time::Instant::now();
            for _ in 0..iters {
                let pixels = reference_slider_bar_image(gradient);
                sink += pixels[0].r() as u64;
            }
            let old_avg = start.elapsed() / iters;
            println!(
                "slider_bar_image[{name}]: old {} ns/image, new {} ns/image",
                old_avg.as_nanos(),
                new_avg.as_nanos()
            );
        }

        let hex_iters = 100_000u32;
        let start = std::time::Instant::now();
        for i in 0..hex_iters {
            let c = [
                (i & 0xff) as u8,
                ((i >> 8) & 0xff) as u8,
                ((i * 3) & 0xff) as u8,
                if i % 2 == 0 { 255 } else { (i & 0xff) as u8 },
            ];
            let s = if c[3] == 255 {
                format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
            } else {
                format!("#{:02X}{:02X}{:02X}{:02X}", c[0], c[1], c[2], c[3])
            };
            sink += s.len() as u64;
        }
        let old_hex = start.elapsed() / hex_iters;
        let mut buf = String::with_capacity(9);
        let start = std::time::Instant::now();
        for i in 0..hex_iters {
            let c = [
                (i & 0xff) as u8,
                ((i >> 8) & 0xff) as u8,
                ((i * 3) & 0xff) as u8,
                if i % 2 == 0 { 255 } else { (i & 0xff) as u8 },
            ];
            write_hex(&mut buf, c);
            sink += buf.len() as u64;
        }
        let new_hex = start.elapsed() / hex_iters;
        println!(
            "hex format: old {} ns/op, new {} ns/op",
            old_hex.as_nanos(),
            new_hex.as_nanos()
        );
        assert!(sink != u64::MAX);
    }

    #[test]
    fn palette_swatch_grid_supports_middle_click_remove_and_drag_reorder() {
        let ctx = egui::Context::default();
        let theme = ThemeColors::dark();
        let mut panel = ColorPanelState::new();
        let mut state = AppState::new();
        let red = [255, 0, 0, 255];
        let green = [0, 255, 0, 255];
        let blue = [0, 0, 255, 255];
        state.palette_book.entries[0].colors = vec![red, green, blue];
        state.palette_book.active = 0;

        let content_w = 200.0;
        let (_cols, swatch) = palette_grid_metrics(content_w);
        let tile_center = |idx: usize| -> egui::Pos2 {
            egui::pos2(idx as f32 * (swatch + PALETTE_GAP) + swatch * 0.5, swatch * 0.5)
        };
        let mut time = 0.0;
        let mut action = ColorPanelAction::None;
        let mut step = |panel: &mut ColorPanelState,
                        state: &mut AppState,
                        events: Vec<egui::Event>|
         -> ColorPanelAction {
            action = ColorPanelAction::None;
            run_ui_step(
                &ctx,
                &mut time,
                egui::vec2(content_w, 80.0),
                events,
                |ui| {
                    action = panel.palette_swatch_grid(ui, state, &theme, content_w);
                },
            );
            action
        };

        step(&mut panel, &mut state, vec![]);
        let p0 = tile_center(0);
        let p2 = tile_center(2);
        // Drag red from slot 0 to slot 2.
        step(
            &mut panel,
            &mut state,
            press_events(p0, egui::PointerButton::Primary),
        );
        step(
            &mut panel,
            &mut state,
            vec![egui::Event::PointerMoved(p2)],
        );
        let a = step(
            &mut panel,
            &mut state,
            release_events(p2, egui::PointerButton::Primary),
        );
        assert_eq!(a, ColorPanelAction::PersistSettings);
        assert_eq!(state.palette_book.active_colors(), &[green, blue, red]);

        // Middle-click middle swatch (blue) to remove it.
        let p1 = tile_center(1);
        step(
            &mut panel,
            &mut state,
            press_events(p1, egui::PointerButton::Middle),
        );
        let a = step(
            &mut panel,
            &mut state,
            release_events(p1, egui::PointerButton::Middle),
        );
        assert_eq!(a, ColorPanelAction::PersistSettings);
        assert_eq!(state.palette_book.active_colors(), &[green, red]);
    }
}
