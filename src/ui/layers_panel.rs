//! Darkline right collapsible Layers drawer.

use super::theme::ThemeColors;
use super::widgets;
use crate::assets_embed::{IconAtlas, UiIcon};
use crate::document::pixels::{LayerPixels, SIDE, TILE_BYTES};
use crate::document::{BlendMode, Layer, LayerMetaSnapshot};
use crate::state::{AppState, VisualChange};
use crate::tools::DirtyRect;
use egui::{
    Color32, ColorImage, CornerRadius, Galley, Sense, Stroke, StrokeKind, TextureHandle,
    TextureOptions, Vec2,
};
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;

const THUMB_PX: usize = 26;
const THUMB_CELLS: usize = THUMB_PX * THUMB_PX;
const PARALLEL_THUMB_PIXELS: usize = 512 * 512;
const CLEAR_TILE_HASH: u64 = 0x434c_4541_5254_494c;
const CHECKER_LIGHT: Color32 = Color32::from_rgb(158, 158, 158);
const CHECKER_DARK: Color32 = Color32::from_rgb(97, 97, 97);
const PROP_LABEL_W: f32 = 46.0;

#[cfg(test)]
pub(crate) mod bench_support {
    pub(crate) fn measure<T>(f: impl FnOnce() -> T) -> (T, usize, usize) {
        crate::ui::canvas::alloc_counter::start();
        let out = f();
        let (allocs, bytes) = crate::ui::canvas::alloc_counter::stop();
        (out, allocs, bytes)
    }
}

pub enum LayersAction {
    None,
    RequestDeleteLayer {
        tab_id: u64,
        layer_idx: usize,
        layer_name: String,
    },
    CommitFloatingFirst(Box<LayersAction>),
    AddLayer,
    DuplicateActive,
    MoveLayerUp,
    MoveLayerDown,
    MergeDownActive,
    DuplicateAt(usize),
    MergeDownAt(usize),
    MoveLayer {
        from: usize,
        to: usize,
    },
    ClearLayer(usize),
    MergeVisible,
    FlattenImage,
    FlipLayerX(usize),
    FlipLayerY(usize),
    RotateLayerCw(usize),
    RotateLayerCcw(usize),
    RotateLayer180(usize),
}

struct CachedLayerThumb {
    thumb: TextureHandle,
    thumb_image: ColorImage,
    pixel_size: (u32, u32),
    tiles: Vec<u64>,
    fingerprint: u64,
}

struct ThumbCache {
    layers: Vec<CachedLayerThumb>,
    revision: u64,
}

impl Default for ThumbCache {
    fn default() -> Self {
        Self {
            layers: Vec::new(),
            revision: u64::MAX,
        }
    }
}

struct OpacityLabelCache {
    pct: i32,
    color: Color32,
    pixels_per_point: u32,
    atlas_epoch: u64,
    galley: std::sync::Arc<Galley>,
}

#[derive(Default)]
struct RowMenuState {
    start_rename: bool,
    duplicate_row: bool,
    toggle_alpha_lock: bool,
    toggle_locked: bool,
    merge_down_row: bool,
    delete_row: bool,
}

pub struct LayersPanelState {
    panel_tab_id: u64,
    renaming_layer: Option<usize>,
    rename_buf: String,
    rename_just_started: bool,
    opacity_drag_before: Option<(u64, usize, LayerMetaSnapshot)>,
    blend_preview_orig: Option<(u64, usize, BlendMode)>,
    solo_restore: Option<(u64, usize, Vec<bool>)>,
    dragging_layer: Option<usize>,
    row_rects: Vec<(usize, egui::Rect)>,
    thumb_caches: HashMap<u64, ThumbCache>,
    opacity_label: Option<OpacityLabelCache>,
    checker_texture: Option<TextureHandle>,
}

impl Default for LayersPanelState {
    fn default() -> Self {
        Self {
            panel_tab_id: u64::MAX,
            renaming_layer: None,
            rename_buf: String::new(),
            rename_just_started: false,
            opacity_drag_before: None,
            blend_preview_orig: None,
            solo_restore: None,
            dragging_layer: None,
            row_rects: Vec::new(),
            thumb_caches: HashMap::new(),
            opacity_label: None,
            checker_texture: None,
        }
    }
}

impl LayersPanelState {
    pub fn new() -> Self {
        Self::default()
    }

    fn ensure_checker_texture(&mut self, ctx: &egui::Context) {
        if self.checker_texture.is_none() {
            self.checker_texture = Some(ctx.load_texture(
                "layer_thumb_checkerboard",
                checker_image(),
                TextureOptions::NEAREST,
            ));
        }
    }

    fn reset_transient(&mut self) {
        self.renaming_layer = None;
        self.rename_buf.clear();
        self.rename_just_started = false;
        self.opacity_drag_before = None;
        self.dragging_layer = None;
    }

    /// Commit or discard transient edits before the active tab changes.
    pub fn flush_pending_edits(&mut self, state: &mut AppState) {
        if let Some((tab_id, idx, orig)) = self.blend_preview_orig.take() {
            if tab_id == state.active_tab_id {
                if let Some(layer) = state.doc.layers.get_mut(idx) {
                    if layer.blend != orig {
                        layer.blend = orig;
                        state.bump_layer_properties(idx);
                    }
                }
            }
        }
        if let Some((tab_id, idx, before)) = self.opacity_drag_before.take() {
            if tab_id == state.active_tab_id {
                state.commit_layer_meta_undoable(idx, before);
            }
        }
        self.reset_transient();
    }

    #[cfg(test)]
    pub fn begin_rename_for_test(&mut self, index: usize, current_name: &str) {
        self.renaming_layer = Some(index);
        self.rename_buf = current_name.to_string();
        self.rename_just_started = true;
    }

    pub fn is_renaming(&self) -> bool {
        self.renaming_layer.is_some()
    }

    pub fn show_layers_panel(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        atlas: &mut IconAtlas,
        theme: &ThemeColors,
    ) -> LayersAction {
        let mut action = LayersAction::None;

        if self.panel_tab_id != u64::MAX && self.panel_tab_id != state.active_tab_id {
            self.reset_transient();
        }
        self.panel_tab_id = state.active_tab_id;

        ui.set_max_width(ui.available_width());
        self.sync_thumbnails(ui.ctx(), state);

        ui.horizontal(|ui| {
            widgets::section_label(ui, theme, "LAYERS");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if widgets::icon_button(ui, atlas, theme, UiIcon::Plus, false, "Add layer")
                    .clicked()
                {
                    action = Self::add_layer(state);
                }
            });
        });
        ui.add_space(6.0);

        self.active_properties(ui, state, atlas, theme);
        ui.add_space(6.0);

        let action_bar_h = 40.0;
        let list_h = (ui.available_height() - action_bar_h).max(48.0);
        self.row_rects.clear();
        egui::ScrollArea::vertical()
            .max_height(list_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let list_start_y = ui.cursor().top();
                let len = state.doc.layers.len();
                for i in (0..len).rev() {
                    let (rect, next) = self.layer_row(ui, state, atlas, theme, i);
                    self.row_rects.push((i, rect));
                    if let Some(next) = next {
                        action = next;
                    }
                    ui.add_space(4.0);
                }

                if self.dragging_layer.is_none() && self.renaming_layer.is_none() {
                    let used_h = (ui.cursor().top() - list_start_y).max(0.0);
                    let rem_h = (list_h - used_h - 4.0).max(0.0);
                    if rem_h > 12.0 {
                        let (_, empty_resp) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), rem_h),
                            Sense::click(),
                        );
                        if empty_resp.double_clicked() {
                            action = Self::add_layer(state);
                        }
                    }
                }

                if let Some(from) = self.dragging_layer {
                    let len = state.doc.layers.len();
                    if from >= len {
                        self.dragging_layer = None;
                    } else if let Some(ptr) = ui.ctx().pointer_interact_pos() {
                        let primary_down = ui.input(|i| i.pointer.primary_down());
                        if let Some((insert_idx, indicator_y)) =
                            layer_drop_target(&self.row_rects, ptr.y)
                        {
                            let x_range = self
                                .row_rects
                                .first()
                                .map(|(_, r)| r.x_range())
                                .unwrap_or(ui.max_rect().x_range());
                            ui.painter().hline(
                                x_range,
                                indicator_y,
                                Stroke::new(2.0, theme.accent),
                            );
                            if !primary_down {
                                self.dragging_layer = None;
                                let to = drop_index_after_remove(from, insert_idx, len);
                                if to != from {
                                    if state.floating.is_some() {
                                        action = LayersAction::CommitFloatingFirst(Box::new(
                                            LayersAction::MoveLayer { from, to },
                                        ));
                                    } else {
                                        state.move_layer_undoable(from, to);
                                    }
                                }
                            }
                        } else if !primary_down {
                            self.dragging_layer = None;
                        }
                    } else if !ui.input(|i| i.pointer.primary_down()) {
                        self.dragging_layer = None;
                    }
                }
            });

        ui.add_space(4.0);
        let (sep_rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
        ui.painter().hline(
            sep_rect.x_range(),
            sep_rect.center().y,
            Stroke::new(1.0, theme.border_subtle),
        );
        ui.add_space(4.0);
        if let Some(next) = Self::action_bar(ui, state, atlas, theme) {
            action = next;
        }
        action
    }

    fn sync_thumbnails(&mut self, ctx: &egui::Context, state: &AppState) {
        let active_id = state.active_tab_id;
        if self.thumb_caches.len() > 1 || self.thumb_caches.keys().any(|id| *id != active_id) {
            self.thumb_caches
                .retain(|id, _| *id == active_id || state.tabs.iter().any(|slot| slot.id == *id));
        }
        let len = state.doc.layers.len();
        let revision = state.document_visual_revision;
        let cache = self.thumb_caches.entry(active_id).or_default();
        if cache.layers.len() == len {
            if cache.revision == revision {
                return;
            }
            match state.change_since(cache.revision) {
                VisualChange::LayerProperties => {
                    // The preview represents raw pixels, before visibility, blend and opacity.
                    cache.revision = revision;
                    return;
                }
                VisualChange::Pixels { layer, bounds } if layer < len => {
                    if update_cached_layer(
                        &mut cache.layers[layer],
                        &state.doc.layers[layer],
                        bounds,
                    ) {
                        cache.revision = revision;
                        return;
                    }
                }
                VisualChange::Pixels { .. } | VisualChange::Full => {}
            }
        }
        sync_thumb_cache(cache, ctx, &state.doc.layers, revision);
    }

    fn active_properties(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        atlas: &mut IconAtlas,
        theme: &ThemeColors,
    ) {
        let active = state.doc.active_layer;
        if active >= state.doc.layers.len() {
            self.opacity_drag_before = None;
            return;
        }
        match self.opacity_drag_before.take() {
            Some((tab_id, idx, before)) if tab_id == state.active_tab_id && idx != active => {
                state.commit_layer_meta_undoable(idx, before);
            }
            Some((tab_id, idx, before)) if tab_id == state.active_tab_id => {
                self.opacity_drag_before = Some((tab_id, idx, before));
            }
            _ => {}
        }
        let current_blend = state.doc.layers[active].blend;
        let base_blend = match self.blend_preview_orig {
            Some((tab_id, idx, orig)) if tab_id == state.active_tab_id && idx == active => orig,
            Some((tab_id, idx, orig)) => {
                if tab_id == state.active_tab_id {
                    if let Some(layer) = state.doc.layers.get_mut(idx) {
                        if layer.blend != orig {
                            layer.blend = orig;
                            state.bump_layer_properties(idx);
                        }
                    }
                }
                self.blend_preview_orig = None;
                current_blend
            }
            None => current_blend,
        };
        let mut selected_blend = base_blend;
        let mut hovered_blend: Option<BlendMode> = None;
        let mut blend_popup_open = false;
        let mut opacity_pct = (state.doc.layers[active].opacity * 100.0).round() as i32;
        let alpha_lock = state.doc.layers[active].alpha_lock;
        let locked = state.doc.layers[active].locked;
        let mut opacity_changed = false;
        let mut opacity_commit = false;
        let mut toggle_alpha_lock = false;
        let mut toggle_locked = false;

        widgets::hairline_frame(theme).show(ui, |ui| {
            ui.horizontal(|ui| {
                property_label(ui, theme, PROP_LABEL_W, 22.0, "Blend");
                let combo_w = (ui.available_width() - 2.0).max(48.0);
                let combo = egui::ComboBox::from_id_salt("layer_blend")
                    .selected_text(state.doc.layers[active].blend.as_str())
                    .width(combo_w)
                    .show_ui(ui, |ui| {
                        for mode in BlendMode::ALL {
                            let item = ui.selectable_value(&mut selected_blend, mode, mode.as_str());
                            if item.hovered() {
                                hovered_blend = Some(mode);
                            }
                        }
                    });
                blend_popup_open = combo.inner.is_some();
            });
            ui.horizontal(|ui| {
                property_label(ui, theme, PROP_LABEL_W, 18.0, "Opacity");
                let pct_w = 34.0;
                let slider_w = (ui.available_width() - pct_w - 6.0).max(40.0);
                let slider =
                    widgets::darkline_slider(ui, theme, &mut opacity_pct, 0, 100, slider_w);
                let color = theme.text_secondary;
                let ppp = ui.ctx().pixels_per_point().to_bits();
                let atlas_epoch = super::theme::font_atlas_epoch(ui.ctx());
                let galley = match &self.opacity_label {
                    Some(cache)
                        if cache.pct == opacity_pct
                            && cache.color == color
                            && cache.pixels_per_point == ppp
                            && cache.atlas_epoch == atlas_epoch =>
                    {
                        cache.galley.clone()
                    }
                    _ => {
                        let galley = ui.painter().layout_no_wrap(
                            format!("{opacity_pct}%"),
                            egui::FontId::monospace(11.0),
                            color,
                        );
                        self.opacity_label = Some(OpacityLabelCache {
                            pct: opacity_pct,
                            color,
                            pixels_per_point: ppp,
                            atlas_epoch,
                            galley: galley.clone(),
                        });
                        galley
                    }
                };
                ui.add(egui::Label::new(galley));
                if slider.drag_started()
                    || (slider.changed() && self.opacity_drag_before.is_none())
                {
                    self.opacity_drag_before = Some((
                        state.active_tab_id,
                        active,
                        LayerMetaSnapshot::from_layer(&state.doc.layers[active]),
                    ));
                }
                if slider.changed() {
                    opacity_changed = true;
                }
                if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
                    opacity_commit = true;
                }
            });
            ui.horizontal(|ui| {
                property_label(ui, theme, PROP_LABEL_W, 22.0, "Locks");
                if widgets::icon_button(
                    ui,
                    atlas,
                    theme,
                    UiIcon::AlphaLock,
                    alpha_lock,
                    if alpha_lock {
                        "Alpha lock: On (preserve transparency)"
                    } else {
                        "Alpha lock: Off"
                    },
                )
                .clicked()
                {
                    toggle_alpha_lock = true;
                }
                if widgets::icon_button(
                    ui,
                    atlas,
                    theme,
                    if locked { UiIcon::Lock } else { UiIcon::Unlock },
                    locked,
                    if locked {
                        "Layer lock: On (edits blocked)"
                    } else {
                        "Layer lock: Off"
                    },
                )
                .clicked()
                {
                    toggle_locked = true;
                }
            });
        });

        if selected_blend != base_blend {
            // Restore the true original blend before committing undoable change.
            state.doc.layers[active].blend = base_blend;
            self.blend_preview_orig = None;
            state.set_layer_blend_undoable(active, selected_blend);
        } else if blend_popup_open {
            if self.blend_preview_orig.is_none() {
                self.blend_preview_orig = Some((state.active_tab_id, active, base_blend));
            }
            let preview_target = hovered_blend.unwrap_or(base_blend);
            if state.doc.layers[active].blend != preview_target {
                state.doc.layers[active].blend = preview_target;
                state.bump_layer_properties(active);
            }
        } else if let Some((tab_id, idx, orig)) = self.blend_preview_orig.take() {
            if tab_id == state.active_tab_id {
                if let Some(layer) = state.doc.layers.get_mut(idx) {
                    if layer.blend != orig {
                        layer.blend = orig;
                        state.bump_layer_properties(idx);
                    }
                }
            }
        }
        if opacity_changed {
            state.doc.layers[active].opacity = (opacity_pct as f32 / 100.0).clamp(0.0, 1.0);
            state.bump_layer_properties(active);
            state.modified = true;
        }
        if opacity_commit {
            if let Some((tab_id, idx, before)) = self.opacity_drag_before.take() {
                if tab_id == state.active_tab_id {
                    state.commit_layer_meta_undoable(idx, before);
                }
            }
        }
        if toggle_alpha_lock && Self::commit_floating_if_needed(state) {
            state.set_layer_alpha_lock_undoable(active, !alpha_lock);
        }
        if toggle_locked && Self::commit_floating_if_needed(state) {
            state.set_layer_locked_undoable(active, !locked);
        }
    }

    fn layer_row(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        atlas: &mut IconAtlas,
        theme: &ThemeColors,
        index: usize,
    ) -> (egui::Rect, Option<LayersAction>) {
        let len = state.doc.layers.len();
        let active = index == state.doc.active_layer;
        let visible = state.doc.layers[index].visible;
        let name = display_name(&state.doc.layers[index].name, index);
        let opacity = state.doc.layers[index].opacity;
        let blend = state.doc.layers[index].blend;
        let alpha_lock = state.doc.layers[index].alpha_lock;
        let locked = state.doc.layers[index].locked;
        let renaming = self.renaming_layer == Some(index);
        self.ensure_checker_texture(ui.ctx());

        let mut frame = widgets::hairline_frame(theme);
        if self.dragging_layer == Some(index) {
            frame = frame
                .fill(theme.bg_elevated)
                .stroke(Stroke::new(1.0, theme.accent));
        } else if active {
            frame = frame
                .fill(theme.bg_active)
                .stroke(Stroke::new(1.0, theme.border_strong));
        }

        let mut action = None;
        let mut menu = RowMenuState::default();
        let mut select = false;
        let mut toggle_vis = false;
        let mut solo_vis = false;
        let mut commit_rename = false;
        let mut cancel_rename = false;
        let mut eye_rect = egui::Rect::NOTHING;

        let inner = frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let eye = if visible { UiIcon::Eye } else { UiIcon::EyeOff };
                let eye_resp = widgets::icon_button(
                    ui,
                    atlas,
                    theme,
                    eye,
                    false,
                    "Visibility (Alt+Click to solo)",
                );
                eye_rect = eye_resp.rect;
                if eye_resp.clicked() {
                    if ui.input(|i| i.modifiers.alt) && len > 1 {
                        solo_vis = true;
                    } else {
                        toggle_vis = true;
                    }
                }

                let (thumb_rect, thumb_resp) =
                    ui.allocate_exact_size(Vec2::splat(THUMB_PX as f32), Sense::click_and_drag());
                if let Some(tex) = self.checker_texture.as_ref() {
                    egui::Image::from_texture(tex)
                        .fit_to_exact_size(thumb_rect.size())
                        .corner_radius(4.0)
                        .paint_at(ui, thumb_rect);
                }
                if let Some(tex) = self
                    .thumb_caches
                    .get(&state.active_tab_id)
                    .and_then(|cache| cache.layers.get(index))
                    .map(|cached| &cached.thumb)
                {
                    egui::Image::from_texture(tex)
                        .fit_to_exact_size(thumb_rect.size())
                        .corner_radius(4.0)
                        .paint_at(ui, thumb_rect);
                }
                ui.painter().rect_stroke(
                    thumb_rect,
                    CornerRadius::same(4),
                    Stroke::new(1.0, theme.border_subtle),
                    StrokeKind::Inside,
                );
                let drag_distance_ok =
                    ui.input(|i| match (i.pointer.press_origin(), i.pointer.interact_pos()) {
                        (Some(origin), Some(cur)) => origin.distance(cur) >= 4.0,
                        _ => false,
                    });
                if thumb_resp.clicked() {
                    select = true;
                }
                if thumb_resp.dragged_by(egui::PointerButton::Primary)
                    && drag_distance_ok
                    && len > 1
                    && self.dragging_layer.is_none()
                {
                    self.dragging_layer = Some(index);
                }
                thumb_resp.context_menu(|ui| {
                    Self::row_context_menu(
                        ui,
                        state,
                        index,
                        alpha_lock,
                        locked,
                        &mut menu,
                        &mut action,
                    );
                });

                let lock_icons_w = (if alpha_lock { 14.0 } else { 0.0 })
                    + (if locked { 14.0 } else { 0.0 });
                let badge = layer_badge(opacity, blend);
                let has_badge = !badge.is_empty();
                let badge_galley = has_badge.then(|| {
                    ui.painter().layout_no_wrap(
                        badge,
                        egui::FontId::monospace(11.0),
                        theme.text_muted,
                    )
                });
                let badge_w = badge_galley
                    .as_ref()
                    .map_or(0.0, |galley| galley.size().x + 6.0);
                let name_w = (ui.available_width() - badge_w - lock_icons_w).max(20.0);

                if renaming {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.rename_buf)
                            .desired_width(name_w)
                            .font(egui::FontId::proportional(13.0)),
                    );
                    if edit.lost_focus() {
                        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                            cancel_rename = true;
                        } else {
                            commit_rename = true;
                        }
                    }
                    if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        commit_rename = true;
                    }
                    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        cancel_rename = true;
                    }
                    if self.rename_just_started {
                        edit.request_focus();
                        self.rename_just_started = false;
                    }
                } else {
                    let label = egui::Label::new(
                        egui::RichText::new(name.as_ref())
                            .color(if active {
                                theme.text_primary
                            } else {
                                theme.text_secondary
                            })
                            .size(13.0),
                    )
                    .truncate()
                    .halign(egui::Align::LEFT)
                    .sense(Sense::click_and_drag());
                    let resp = ui
                        .allocate_ui_with_layout(
                            Vec2::new(name_w, 22.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| ui.add(label),
                        )
                        .inner;
                    if resp.double_clicked() {
                        menu.start_rename = true;
                    } else if resp.clicked() {
                        select = true;
                    }
                    if resp.dragged_by(egui::PointerButton::Primary)
                        && drag_distance_ok
                        && len > 1
                        && self.dragging_layer.is_none()
                    {
                        self.dragging_layer = Some(index);
                    }
                    resp.context_menu(|ui| {
                        Self::row_context_menu(
                            ui,
                            state,
                            index,
                            alpha_lock,
                            locked,
                            &mut menu,
                            &mut action,
                        );
                    });
                    resp.on_hover_ui(|ui| {
                        ui.label(name.as_ref());
                    });
                }

                if has_badge || alpha_lock || locked {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        if locked {
                            ui.add(atlas.image(ui.ctx(), UiIcon::Lock, 12.0, theme.danger))
                                .on_hover_ui(|ui| {
                                    ui.label("Layer locked");
                                });
                        }
                        if alpha_lock {
                            ui.add(atlas.image(
                                ui.ctx(),
                                UiIcon::AlphaLock,
                                12.0,
                                theme.text_secondary,
                            ))
                            .on_hover_ui(|ui| {
                                ui.label("Alpha locked");
                            });
                        }
                        if let Some(galley) = badge_galley {
                            let badge_resp =
                                ui.add(egui::Label::new(galley).sense(Sense::click_and_drag()));
                            if badge_resp.double_clicked() && !renaming {
                                menu.start_rename = true;
                            } else if badge_resp.clicked() {
                                select = true;
                            }
                            if badge_resp.dragged_by(egui::PointerButton::Primary)
                                && drag_distance_ok
                                && len > 1
                                && self.dragging_layer.is_none()
                            {
                                self.dragging_layer = Some(index);
                            }
                            badge_resp.context_menu(|ui| {
                                Self::row_context_menu(
                                    ui,
                                    state,
                                    index,
                                    alpha_lock,
                                    locked,
                                    &mut menu,
                                    &mut action,
                                );
                            });
                        }
                    });
                }
            });
        });

        let row_rect = inner.response.rect;
        if !renaming {
            let right_trim = (if alpha_lock { 14.0 } else { 0.0 })
                + (if locked { 14.0 } else { 0.0 })
                + if alpha_lock || locked { 8.0 } else { 0.0 };
            let body_left = (eye_rect.right() + 2.0).min(row_rect.right());
            let body_right = (row_rect.right() - right_trim).max(body_left);
            let body_rect = egui::Rect::from_min_max(
                egui::pos2(body_left, row_rect.top()),
                egui::pos2(body_right, row_rect.bottom()),
            );
            let row_bg = ui.interact(
                body_rect,
                ui.scope_id().with(("layer_row_bg", index)),
                Sense::click_and_drag(),
            );
            if row_bg.double_clicked() {
                menu.start_rename = true;
            } else if row_bg.clicked() {
                select = true;
            }
            if row_bg.dragged_by(egui::PointerButton::Primary)
                && len > 1
                && self.dragging_layer.is_none()
                && ui.input(|i| match (i.pointer.press_origin(), i.pointer.interact_pos()) {
                    (Some(origin), Some(cur)) => origin.distance(cur) >= 4.0,
                    _ => false,
                })
            {
                self.dragging_layer = Some(index);
            }
            row_bg.context_menu(|ui| {
                Self::row_context_menu(
                    ui,
                    state,
                    index,
                    alpha_lock,
                    locked,
                    &mut menu,
                    &mut action,
                );
            });
            row_bg.on_hover_ui(|ui| {
                ui.label(name.as_ref());
            });
            // Subtle drag-grip dots on the left edge when hovering a reorderable row.
            if len > 1
                && ui
                    .ctx()
                    .pointer_hover_pos()
                    .is_some_and(|p| row_rect.contains(p))
            {
                let gx = row_rect.left() + 3.0;
                let cy = row_rect.center().y;
                for dy in [-4.0_f32, 0.0, 4.0] {
                    ui.painter()
                        .circle_filled(egui::pos2(gx, cy + dy), 1.0, theme.text_muted);
                }
            }
        }

        let delete_name = menu.delete_row.then(|| name.into_owned());
        if select {
            if state.floating.is_some()
                && !crate::ui::canvas::CanvasViewState::commit_floating(state)
            {
                // Keep the current layer active when the float cannot be committed.
            } else {
                state.doc.active_layer = index;
            }
        }
        if solo_vis {
            let already_solo = state
                .doc
                .layers
                .iter()
                .enumerate()
                .all(|(i, l)| l.visible == (i == index));
            let restore = match self.solo_restore.take() {
                Some((tab_id, solo_idx, prev))
                    if already_solo
                        && tab_id == state.active_tab_id
                        && solo_idx == index
                        && prev.len() == len =>
                {
                    Some(prev)
                }
                _ => None,
            };
            if let Some(prev) = restore {
                state.push_document_snapshot_and_apply(false, |doc| {
                    let mut changed = false;
                    for (l, vis) in doc.layers.iter_mut().zip(prev) {
                        if l.visible != vis {
                            l.visible = vis;
                            changed = true;
                        }
                    }
                    changed
                });
            } else if already_solo {
                // Already the only visible layer without a saved restore mask: reveal all layers.
                state.push_document_snapshot_and_apply(false, |doc| {
                    let mut changed = false;
                    for l in doc.layers.iter_mut() {
                        if !l.visible {
                            l.visible = true;
                            changed = true;
                        }
                    }
                    changed
                });
            } else {
                let prev: Vec<bool> = state.doc.layers.iter().map(|l| l.visible).collect();
                let applied = state.push_document_snapshot_and_apply(false, |doc| {
                    let mut changed = false;
                    for (i, l) in doc.layers.iter_mut().enumerate() {
                        let target = i == index;
                        if l.visible != target {
                            l.visible = target;
                            changed = true;
                        }
                    }
                    changed
                });
                if applied {
                    self.solo_restore = Some((state.active_tab_id, index, prev));
                }
            }
        } else if toggle_vis {
            self.solo_restore = None;
            state.set_layer_visible_undoable(index, !visible);
        }
        if menu.toggle_alpha_lock && Self::commit_floating_if_needed(state) {
            state.set_layer_alpha_lock_undoable(index, !alpha_lock);
        }
        if menu.toggle_locked && Self::commit_floating_if_needed(state) {
            state.set_layer_locked_undoable(index, !locked);
        }
        if menu.start_rename {
            self.renaming_layer = Some(index);
            self.rename_buf = state.doc.layers[index].name.clone();
            self.rename_just_started = true;
        }
        if cancel_rename {
            self.renaming_layer = None;
            self.rename_buf.clear();
            self.rename_just_started = false;
        } else if commit_rename {
            let trimmed = self.rename_buf.trim().to_string();
            if !trimmed.is_empty() {
                state.rename_layer_undoable(index, trimmed);
            }
            self.renaming_layer = None;
            self.rename_buf.clear();
            self.rename_just_started = false;
        }
        if menu.duplicate_row {
            action = Some(Self::wrap_floating_commit(
                state,
                LayersAction::DuplicateAt(index),
            ));
        }
        if menu.merge_down_row {
            action = Some(Self::wrap_floating_commit(
                state,
                LayersAction::MergeDownAt(index),
            ));
        }
        if let Some(layer_name) = delete_name {
            let next = LayersAction::RequestDeleteLayer {
                tab_id: state.active_tab_id,
                layer_idx: index,
                layer_name,
            };
            action = Some(Self::wrap_floating_commit(state, next));
        }
        (inner.response.rect, action)
    }

    fn row_context_menu(
        ui: &mut egui::Ui,
        state: &AppState,
        index: usize,
        alpha_lock: bool,
        locked: bool,
        menu: &mut RowMenuState,
        action: &mut Option<LayersAction>,
    ) {
        let flags = Self::layer_context_flags(state, index);
        Self::layer_context_menu(ui, index, alpha_lock, locked, flags, menu, action);
    }

    fn layer_context_menu(
        ui: &mut egui::Ui,
        index: usize,
        alpha_lock: bool,
        locked: bool,
        flags: (bool, bool, bool, bool),
        menu: &mut RowMenuState,
        action: &mut Option<LayersAction>,
    ) {
        if ui.button("Rename").clicked() {
            menu.start_rename = true;
            ui.close();
        }
        if ui.button("Duplicate").clicked() {
            menu.duplicate_row = true;
            ui.close();
        }
        if ui.add_enabled(!locked, egui::Button::new("Clear Layer")).clicked() {
            *action = Some(LayersAction::ClearLayer(index));
            ui.close();
        }
        ui.separator();
        let alpha_label = if alpha_lock {
            "✓  Alpha Lock"
        } else {
            "    Alpha Lock"
        };
        if ui.button(alpha_label).clicked() {
            menu.toggle_alpha_lock = true;
            ui.close();
        }
        let lock_label = if locked {
            "✓  Lock Layer"
        } else {
            "    Lock Layer"
        };
        if ui.button(lock_label).clicked() {
            menu.toggle_locked = true;
            ui.close();
        }
        ui.separator();
        let (can_merge_down, can_merge_visible, can_flatten, can_delete) = flags;
        if ui
            .add_enabled(can_merge_down, egui::Button::new("Merge Down"))
            .clicked()
        {
            menu.merge_down_row = true;
            ui.close();
        }
        if ui
            .add_enabled(can_merge_visible, egui::Button::new("Merge Visible"))
            .clicked()
        {
            *action = Some(LayersAction::MergeVisible);
            ui.close();
        }
        if ui
            .add_enabled(can_flatten, egui::Button::new("Flatten Image"))
            .clicked()
        {
            *action = Some(LayersAction::FlattenImage);
            ui.close();
        }
        ui.separator();
        if ui
            .add_enabled(!locked, egui::Button::new("Flip Horizontal"))
            .clicked()
        {
            *action = Some(LayersAction::FlipLayerX(index));
            ui.close();
        }
        if ui
            .add_enabled(!locked, egui::Button::new("Flip Vertical"))
            .clicked()
        {
            *action = Some(LayersAction::FlipLayerY(index));
            ui.close();
        }
        if ui
            .add_enabled(!locked, egui::Button::new("Rotate 90° CW"))
            .clicked()
        {
            *action = Some(LayersAction::RotateLayerCw(index));
            ui.close();
        }
        if ui
            .add_enabled(!locked, egui::Button::new("Rotate 90° CCW"))
            .clicked()
        {
            *action = Some(LayersAction::RotateLayerCcw(index));
            ui.close();
        }
        if ui
            .add_enabled(!locked, egui::Button::new("Rotate 180°"))
            .clicked()
        {
            *action = Some(LayersAction::RotateLayer180(index));
            ui.close();
        }
        ui.separator();
        if ui
            .add_enabled(can_delete, egui::Button::new("Delete Layer"))
            .clicked()
        {
            menu.delete_row = true;
            ui.close();
        }
    }

    fn action_bar(
        ui: &mut egui::Ui,
        state: &mut AppState,
        atlas: &mut IconAtlas,
        theme: &ThemeColors,
    ) -> Option<LayersAction> {
        let mut action = None;
        let active = state.doc.active_layer;
        let len = state.doc.layers.len();
        let active_locked = state.doc.layers.get(active).is_some_and(|l| l.locked);
        let below_locked = active > 0
            && state
                .doc
                .layers
                .get(active - 1)
                .is_some_and(|l| l.locked);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if widgets::icon_button(ui, atlas, theme, UiIcon::Copy, false, "Duplicate layer")
                .clicked()
            {
                action = Some(Self::duplicate_layer(state));
            }
            let can_up = active + 1 < len;
            ui.add_enabled_ui(can_up, |ui| {
                if widgets::icon_button(ui, atlas, theme, UiIcon::ArrowUp, false, "Move layer up")
                    .clicked()
                {
                    action = Some(Self::move_layer_up(state));
                }
            });
            let can_down = active > 0;
            ui.add_enabled_ui(can_down, |ui| {
                if widgets::icon_button(
                    ui,
                    atlas,
                    theme,
                    UiIcon::ArrowDown,
                    false,
                    "Move layer down",
                )
                .clicked()
                {
                    action = Some(Self::move_layer_down(state));
                }
            });
            ui.add_enabled_ui(active > 0 && !active_locked && !below_locked, |ui| {
                if widgets::icon_button(ui, atlas, theme, UiIcon::Merge, false, "Merge down")
                    .clicked()
                {
                    action = Some(Self::merge_down(state));
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_enabled_ui(len > 1 && !active_locked, |ui| {
                    if widgets::icon_button(ui, atlas, theme, UiIcon::Trash, false, "Delete layer")
                        .clicked()
                    {
                        action = Some(Self::request_delete(state));
                    }
                });
            });
        });
        action
    }

    fn layer_context_flags(state: &AppState, index: usize) -> (bool, bool, bool, bool) {
        let layers = &state.doc.layers;
        let len = layers.len();
        let locked = layers.get(index).is_some_and(|l| l.locked);
        let below_locked = index > 0 && layers.get(index - 1).is_some_and(|l| l.locked);
        let mut visible_count = 0usize;
        let mut visible_locked = false;
        let mut any_locked = false;
        for layer in layers {
            if layer.visible {
                visible_count += 1;
                if layer.locked {
                    visible_locked = true;
                }
            }
            if layer.locked {
                any_locked = true;
            }
        }
        (
            index > 0 && !locked && !below_locked,
            visible_count >= 2 && !visible_locked,
            len > 1 && !any_locked,
            len > 1 && !locked,
        )
    }

    fn commit_floating_if_needed(state: &mut AppState) -> bool {
        state.floating.is_none()
            || crate::ui::canvas::CanvasViewState::commit_floating(state)
    }

    fn wrap_floating_commit(state: &AppState, action: LayersAction) -> LayersAction {
        if state.floating.is_some() {
            LayersAction::CommitFloatingFirst(Box::new(action))
        } else {
            action
        }
    }

    fn add_layer(state: &mut AppState) -> LayersAction {
        if state.floating.is_some() {
            return Self::wrap_floating_commit(state, LayersAction::AddLayer);
        }
        state.add_layer_above_active_undoable();
        LayersAction::None
    }

    fn duplicate_layer(state: &mut AppState) -> LayersAction {
        if state.floating.is_some() {
            return Self::wrap_floating_commit(state, LayersAction::DuplicateActive);
        }
        state.duplicate_active_layer_undoable();
        LayersAction::None
    }

    fn move_layer_up(state: &mut AppState) -> LayersAction {
        if state.floating.is_some() {
            return Self::wrap_floating_commit(state, LayersAction::MoveLayerUp);
        }
        move_active_layer_up(state);
        LayersAction::None
    }

    fn move_layer_down(state: &mut AppState) -> LayersAction {
        if state.floating.is_some() {
            return Self::wrap_floating_commit(state, LayersAction::MoveLayerDown);
        }
        move_active_layer_down(state);
        LayersAction::None
    }

    fn merge_down(state: &mut AppState) -> LayersAction {
        if state.floating.is_some() {
            return Self::wrap_floating_commit(state, LayersAction::MergeDownActive);
        }
        merge_active_down(state);
        LayersAction::None
    }

    fn request_delete(state: &AppState) -> LayersAction {
        if state.doc.layers.len() <= 1 {
            return LayersAction::None;
        }
        let idx = state.doc.active_layer;
        let name = display_name(&state.doc.layers[idx].name, idx);
        let next = LayersAction::RequestDeleteLayer {
            tab_id: state.active_tab_id,
            layer_idx: idx,
            layer_name: name.into_owned(),
        };
        Self::wrap_floating_commit(state, next)
    }
}

/// Delete `layer_idx` only when the request still belongs to the active tab.
pub fn execute_delete_layer(state: &mut AppState, owner_tab_id: u64, layer_idx: usize) -> bool {
    if state.active_tab_id != owner_tab_id {
        return false;
    }
    if state.floating.is_some()
        && !crate::ui::canvas::CanvasViewState::commit_floating(state)
    {
        return false;
    }
    if state.doc.layers.get(layer_idx).is_some_and(|l| l.locked) {
        return false;
    }
    state.remove_layer_undoable(layer_idx)
}

pub fn move_active_layer_up(state: &mut AppState) -> bool {
    let i = state.doc.active_layer;
    state.move_layer_undoable(i, i + 1)
}

pub fn move_active_layer_down(state: &mut AppState) -> bool {
    let i = state.doc.active_layer;
    if i == 0 {
        return false;
    }
    state.move_layer_undoable(i, i - 1)
}

pub fn merge_active_down(state: &mut AppState) -> bool {
    let i = state.doc.active_layer;
    if i == 0 {
        return false;
    }
    state.merge_down_undoable(i)
}

/// Given layer rows rendered top-to-bottom `(layer_idx, rect)`, return `(insert_index, indicator_y)`
/// in `Document::layers` order (`0` = bottom, `len` = top).
fn layer_drop_target(row_rects: &[(usize, egui::Rect)], pointer_y: f32) -> Option<(usize, f32)> {
    if row_rects.is_empty() {
        return None;
    }
    for (idx, rect) in row_rects {
        if pointer_y < rect.center().y {
            return Some((*idx + 1, rect.top() - 2.0));
        }
    }
    let last = row_rects.last()?;
    Some((0, last.1.bottom() + 2.0))
}

fn drop_index_after_remove(from: usize, insert_idx: usize, len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let adjusted = if from < insert_idx {
        insert_idx.saturating_sub(1)
    } else {
        insert_idx
    };
    adjusted.min(len - 1)
}

fn display_name(name: &str, index: usize) -> Cow<'_, str> {
    if name.is_empty() {
        Cow::Owned(format!("Layer {}", index + 1))
    } else {
        Cow::Borrowed(name)
    }
}

fn layer_badge(opacity: f32, blend: BlendMode) -> String {
    let mut badge = String::new();
    let pct = (opacity * 100.0).round() as i32;
    if pct < 100 {
        let _ = write!(&mut badge, "{pct}%");
    }
    let blend_label = match blend {
        BlendMode::Normal => "",
        BlendMode::Multiply => "Mul",
        BlendMode::Screen => "Scr",
        BlendMode::Overlay => "Ovl",
        BlendMode::Darken => "Drk",
        BlendMode::Lighten => "Lgt",
        BlendMode::SoftLight => "Sft",
        BlendMode::Difference => "Dif",
        BlendMode::Add => "Add",
    };
    if !blend_label.is_empty() {
        if !badge.is_empty() {
            badge.push_str(" · ");
        }
        badge.push_str(blend_label);
    }
    badge
}

fn property_label(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    width: f32,
    height: f32,
    text: &str,
) {
    let (label_rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    ui.painter().text(
        egui::pos2(label_rect.left(), label_rect.center().y),
        egui::Align2::LEFT_CENTER,
        text,
        egui::FontId::proportional(11.0),
        theme.text_muted,
    );
}

fn checker_image() -> ColorImage {
    let mut image = ColorImage::filled([THUMB_PX, THUMB_PX], CHECKER_LIGHT);
    for y in 0..THUMB_PX {
        for x in 0..THUMB_PX {
            if ((x / 4) + (y / 4)) % 2 == 1 {
                image[(x, y)] = CHECKER_DARK;
            }
        }
    }
    image
}

#[derive(Clone, Copy)]
struct ThumbGeometry {
    lw: usize,
    lh: usize,
    dw: usize,
    dh: usize,
    ox: usize,
    oy: usize,
}

impl ThumbGeometry {
    fn for_layer(layer: &Layer) -> Option<Self> {
        let lw = layer.width as usize;
        let lh = layer.height as usize;
        if lw == 0 || lh == 0 || layer.pixels.len() < lw * lh * 4 {
            return None;
        }
        let scale = (THUMB_PX as f32 / lw as f32).min(THUMB_PX as f32 / lh as f32);
        let dw = (lw as f32 * scale).round().max(1.0) as usize;
        let dh = (lh as f32 * scale).round().max(1.0) as usize;
        let ox = (THUMB_PX.saturating_sub(dw)) / 2;
        let oy = (THUMB_PX.saturating_sub(dh)) / 2;
        Some(Self {
            lw,
            lh,
            dw,
            dh,
            ox,
            oy,
        })
    }

    fn cell_source_x(&self, dx: usize) -> (usize, usize) {
        let sx0 = (dx * self.lw) / self.dw;
        let sx1 = (((dx + 1) * self.lw) / self.dw)
            .max(sx0 + 1)
            .min(self.lw);
        (sx0, sx1)
    }

    fn cell_source_y(&self, dy: usize) -> (usize, usize) {
        let sy0 = (dy * self.lh) / self.dh;
        let sy1 = (((dy + 1) * self.lh) / self.dh)
            .max(sy0 + 1)
            .min(self.lh);
        (sy0, sy1)
    }
}

fn thumbnail_cell(
    pixels: &LayerPixels,
    geom: &ThumbGeometry,
    dx: usize,
    dy: usize,
) -> Color32 {
    let (sx0, sx1) = geom.cell_source_x(dx);
    let (sy0, sy1) = geom.cell_source_y(dy);
    let mut sum_r = 0u32;
    let mut sum_g = 0u32;
    let mut sum_b = 0u32;
    let mut sum_a = 0u32;
    let count = (((sy1 - sy0) * (sx1 - sx0)) as u32).max(1);
    for sy in sy0..sy1 {
        pixels.row(sy, sx0..sx1, true, |_, span| {
            for &[r, g, b, a] in span.as_chunks::<4>().0 {
                sum_r += r as u32;
                sum_g += g as u32;
                sum_b += b as u32;
                sum_a += a as u32;
            }
        });
    }
    Color32::from_rgba_premultiplied(
        (sum_r / count) as u8,
        (sum_g / count) as u8,
        (sum_b / count) as u8,
        (sum_a / count) as u8,
    )
}

fn compute_cells(
    pixels: &LayerPixels,
    geom: &ThumbGeometry,
    cells: &[(usize, usize)],
) -> Vec<Color32> {
    let parallel = geom.lw * geom.lh >= PARALLEL_THUMB_PIXELS && cells.len() >= 8;
    if parallel {
        cells
            .par_iter()
            .map(|&(dx, dy)| thumbnail_cell(pixels, geom, dx, dy))
            .collect()
    } else {
        cells
            .iter()
            .map(|&(dx, dy)| thumbnail_cell(pixels, geom, dx, dy))
            .collect()
    }
}

fn build_layer_thumbnail_image(layer: &Layer) -> ColorImage {
    let mut out = ColorImage::filled([THUMB_PX, THUMB_PX], Color32::TRANSPARENT);
    let Some(geom) = ThumbGeometry::for_layer(layer) else {
        return out;
    };
    let mut cells = Vec::with_capacity(geom.dw * geom.dh);
    for dy in 0..geom.dh {
        for dx in 0..geom.dw {
            cells.push((dx, dy));
        }
    }
    let colors = compute_cells(&layer.pixels, &geom, &cells);
    for ((dx, dy), color) in cells.into_iter().zip(colors) {
        out[(geom.ox + dx, geom.oy + dy)] = color;
    }
    out
}

fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn hash_tile_content(tile: &[u8; TILE_BYTES]) -> u64 {
    let mut a = 0x243f_6a88_85a3_08d3u64;
    let mut b = 0x1319_8a2e_0370_7344u64;
    let mut c = 0xa409_3822_299f_31d0u64;
    let mut d = 0x082e_fa98_ec4e_6c89u64;
    for chunk in tile.as_chunks::<32>().0 {
        a ^= u64::from_ne_bytes(chunk[0..8].try_into().expect("hash chunk"));
        b ^= u64::from_ne_bytes(chunk[8..16].try_into().expect("hash chunk"));
        c ^= u64::from_ne_bytes(chunk[16..24].try_into().expect("hash chunk"));
        d ^= u64::from_ne_bytes(chunk[24..32].try_into().expect("hash chunk"));
        a = a.rotate_left(31).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        b = b.rotate_left(29).wrapping_mul(0xc2b2_ae3d_27d4_eb4f);
        c = c.rotate_left(27).wrapping_mul(0x1656_67b1_9e37_79f9);
        d = d.rotate_left(23).wrapping_mul(0x85eb_ca77_c2b2_ae63);
    }
    mix64(a ^ mix64(b) ^ mix64(c) ^ mix64(d))
}

fn tile_content_hash(pixels: &LayerPixels, tile_index: usize) -> u64 {
    if pixels.is_clear(tile_index) {
        CLEAR_TILE_HASH
    } else {
        hash_tile_content(pixels.tile(tile_index))
    }
}

fn tile_hashes_for_indices(pixels: &LayerPixels, indices: &[usize]) -> Vec<u64> {
    if indices.len() <= 4 {
        return indices
            .iter()
            .map(|&i| tile_content_hash(pixels, i))
            .collect();
    }
    let mut pointer_ids: HashMap<usize, u32> = HashMap::new();
    let mut unique_indices: Vec<usize> = Vec::new();
    let mut mapping: Vec<u32> = Vec::with_capacity(indices.len());
    for &i in indices {
        if pixels.is_clear(i) {
            mapping.push(u32::MAX);
            continue;
        }
        let ptr = pixels.tile(i).as_ptr() as usize;
        let id = *pointer_ids.entry(ptr).or_insert_with(|| {
            let id = unique_indices.len() as u32;
            unique_indices.push(i);
            id
        });
        mapping.push(id);
    }
    let parallel = unique_indices.len() >= 8 && pixels.len() >= PARALLEL_THUMB_PIXELS * 4;
    let unique_hashes: Vec<u64> = if parallel {
        unique_indices
            .par_iter()
            .map(|&i| hash_tile_content(pixels.tile(i)))
            .collect()
    } else {
        unique_indices
            .iter()
            .map(|&i| hash_tile_content(pixels.tile(i)))
            .collect()
    };
    mapping
        .into_iter()
        .map(|id| {
            if id == u32::MAX {
                CLEAR_TILE_HASH
            } else {
                unique_hashes[id as usize]
            }
        })
        .collect()
}

fn layer_tile_hashes(layer: &Layer) -> Vec<u64> {
    let indices: Vec<usize> = (0..layer.pixels.tile_count()).collect();
    tile_hashes_for_indices(&layer.pixels, &indices)
}

fn layer_tile_hashes_all(layers: &[Layer]) -> Vec<Vec<u64>> {
    let total_tiles: usize = layers.iter().map(|layer| layer.pixels.tile_count()).sum();
    if total_tiles <= 64 {
        return layers.iter().map(layer_tile_hashes).collect();
    }
    let mut pointer_ids: HashMap<usize, u32> = HashMap::new();
    let mut unique_tasks: Vec<(usize, usize)> = Vec::new();
    let mut mappings: Vec<Vec<u32>> = Vec::with_capacity(layers.len());
    for (layer_idx, layer) in layers.iter().enumerate() {
        let count = layer.pixels.tile_count();
        let mut mapping = Vec::with_capacity(count);
        for tile_idx in 0..count {
            if layer.pixels.is_clear(tile_idx) {
                mapping.push(u32::MAX);
                continue;
            }
            let ptr = layer.pixels.tile(tile_idx).as_ptr() as usize;
            let id = *pointer_ids.entry(ptr).or_insert_with(|| {
                let id = unique_tasks.len() as u32;
                unique_tasks.push((layer_idx, tile_idx));
                id
            });
            mapping.push(id);
        }
        mappings.push(mapping);
    }
    let total_bytes: usize = layers.iter().map(|layer| layer.pixels.len()).sum();
    let parallel = unique_tasks.len() >= 8 && total_bytes >= PARALLEL_THUMB_PIXELS * 4;
    let unique_hashes: Vec<u64> = if parallel {
        unique_tasks
            .par_iter()
            .map(|&(layer_idx, tile_idx)| {
                hash_tile_content(layers[layer_idx].pixels.tile(tile_idx))
            })
            .collect()
    } else {
        unique_tasks
            .iter()
            .map(|&(layer_idx, tile_idx)| {
                hash_tile_content(layers[layer_idx].pixels.tile(tile_idx))
            })
            .collect()
    };
    mappings
        .into_iter()
        .map(|mapping| {
            mapping
                .into_iter()
                .map(|id| {
                    if id == u32::MAX {
                        CLEAR_TILE_HASH
                    } else {
                        unique_hashes[id as usize]
                    }
                })
                .collect()
        })
        .collect()
}

fn layer_fingerprint(width: u32, height: u32, tiles: &[u64]) -> u64 {
    let mut h = mix64(((width as u64) << 32) | height as u64);
    h = mix64(h ^ tiles.len() as u64);
    for &sig in tiles {
        h = mix64(h ^ sig);
    }
    h
}

fn tile_rect(geom: &ThumbGeometry, cols: usize, index: usize) -> (i32, i32, i32, i32) {
    let x = index % cols * SIDE;
    let y = index / cols * SIDE;
    (
        x as i32,
        y as i32,
        (geom.lw - x).min(SIDE) as i32,
        (geom.lh - y).min(SIDE) as i32,
    )
}

fn mark_changed_cells(
    geom: &ThumbGeometry,
    changed_tiles: &[(i32, i32, i32, i32)],
    changed_cells: &mut [bool; THUMB_CELLS],
) {
    for &(tx, ty, tw, th) in changed_tiles {
        if tw <= 0 || th <= 0 {
            continue;
        }
        let tx0 = tx.max(0) as usize;
        let ty0 = ty.max(0) as usize;
        let tx1 = tx0.saturating_add(tw as usize);
        let ty1 = ty0.saturating_add(th as usize);
        let dy_lo = (ty0 * geom.dh / geom.lh).saturating_sub(1);
        let dy_hi = ((ty1 * geom.dh).div_ceil(geom.lh) + 1).min(geom.dh);
        let dx_lo = (tx0 * geom.dw / geom.lw).saturating_sub(1);
        let dx_hi = ((tx1 * geom.dw).div_ceil(geom.lw) + 1).min(geom.dw);
        for dy in dy_lo..dy_hi {
            let (sy0, sy1) = geom.cell_source_y(dy);
            if sy1 <= ty0 || sy0 >= ty1 {
                continue;
            }
            for dx in dx_lo..dx_hi {
                let (sx0, sx1) = geom.cell_source_x(dx);
                if sx1 <= tx0 || sx0 >= tx1 {
                    continue;
                }
                changed_cells[dy * geom.dw + dx] = true;
            }
        }
    }
}

fn extract_patch(
    image: &ColorImage,
    min_x: usize,
    min_y: usize,
    max_x: usize,
    max_y: usize,
) -> ColorImage {
    let width = max_x - min_x + 1;
    let height = max_y - min_y + 1;
    let mut patch = ColorImage::filled([width, height], Color32::TRANSPARENT);
    for y in 0..height {
        for x in 0..width {
            patch[(x, y)] = image[(min_x + x, min_y + y)];
        }
    }
    patch
}

fn recompute_changed_cells(
    cached: &mut CachedLayerThumb,
    layer: &Layer,
    geom: &ThumbGeometry,
    changed_tiles: &[(i32, i32, i32, i32)],
) {
    let mut mask = [false; THUMB_CELLS];
    mark_changed_cells(geom, changed_tiles, &mut mask);
    let mut cells = Vec::new();
    for dy in 0..geom.dh {
        for dx in 0..geom.dw {
            if mask[dy * geom.dw + dx] {
                cells.push((dx, dy));
            }
        }
    }
    if cells.is_empty() {
        return;
    }
    let colors = compute_cells(&layer.pixels, geom, &cells);
    let mut min_x = THUMB_PX;
    let mut min_y = THUMB_PX;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for (&(dx, dy), color) in cells.iter().zip(colors) {
        let x = geom.ox + dx;
        let y = geom.oy + dy;
        cached.thumb_image[(x, y)] = color;
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    let patch = extract_patch(&cached.thumb_image, min_x, min_y, max_x, max_y);
    cached
        .thumb
        .set_partial([min_x, min_y], patch, TextureOptions::LINEAR);
}

fn update_cached_layer(cached: &mut CachedLayerThumb, layer: &Layer, bounds: DirtyRect) -> bool {
    let size = (layer.width, layer.height);
    if cached.pixel_size != size {
        return false;
    }
    let Some(geom) = ThumbGeometry::for_layer(layer) else {
        return false;
    };
    let tile_count = layer.pixels.tile_count();
    if cached.tiles.len() != tile_count {
        return false;
    }
    let cols = geom.lw.div_ceil(SIDE);
    let rows = tile_count / cols;
    let (bx, by, bw, bh) = bounds;
    let x0 = bx.max(0) as usize;
    let y0 = by.max(0) as usize;
    let x1 = (bx.saturating_add(bw).max(0) as usize).min(geom.lw);
    let y1 = (by.saturating_add(bh).max(0) as usize).min(geom.lh);
    let (tx0, ty0, tx1, ty1) = if x0 < x1 && y0 < y1 {
        let tx0 = x0 / SIDE;
        let ty0 = y0 / SIDE;
        let tx1 = x1.div_ceil(SIDE).min(cols);
        let ty1 = y1.div_ceil(SIDE).min(rows);
        if tx0 < tx1 && ty0 < ty1 {
            (tx0, ty0, tx1, ty1)
        } else {
            (0, 0, cols, rows)
        }
    } else {
        (0, 0, cols, rows)
    };
    let mut indices = Vec::with_capacity((tx1 - tx0) * (ty1 - ty0));
    for ty in ty0..ty1 {
        for tx in tx0..tx1 {
            let i = ty * cols + tx;
            if i < tile_count {
                indices.push(i);
            }
        }
    }
    let hashes = tile_hashes_for_indices(&layer.pixels, &indices);
    let mut changed_tiles = Vec::new();
    for (i, hash) in indices.into_iter().zip(hashes) {
        if cached.tiles[i] != hash {
            cached.tiles[i] = hash;
            changed_tiles.push(tile_rect(&geom, cols, i));
        }
    }
    if changed_tiles.is_empty() {
        return true;
    }
    recompute_changed_cells(cached, layer, &geom, &changed_tiles);
    cached.fingerprint = layer_fingerprint(layer.width, layer.height, &cached.tiles);
    true
}

fn sync_thumb_cache(cache: &mut ThumbCache, ctx: &egui::Context, layers: &[Layer], revision: u64) {
    let old = std::mem::take(&mut cache.layers);
    let len = layers.len();
    let mut new_tiles = layer_tile_hashes_all(layers);
    let mut fingerprints = Vec::with_capacity(len);
    for (layer, tiles) in layers.iter().zip(&new_tiles) {
        fingerprints.push(layer_fingerprint(layer.width, layer.height, tiles));
    }
    let mut old_slots: Vec<Option<CachedLayerThumb>> = old.into_iter().map(Some).collect();
    let mut by_fingerprint: HashMap<u64, Vec<usize>> = HashMap::new();
    for (j, slot) in old_slots.iter().enumerate() {
        if let Some(entry) = slot {
            by_fingerprint.entry(entry.fingerprint).or_default().push(j);
        }
    }
    let mut result: Vec<Option<CachedLayerThumb>> = (0..len).map(|_| None).collect();
    for i in 0..len {
        let Some(candidates) = by_fingerprint.get_mut(&fingerprints[i]) else {
            continue;
        };
        let Some(j) = candidates.pop() else {
            continue;
        };
        if let Some(entry) = old_slots[j].take() {
            result[i] = Some(CachedLayerThumb {
                thumb: entry.thumb,
                thumb_image: entry.thumb_image,
                pixel_size: (layers[i].width, layers[i].height),
                tiles: std::mem::take(&mut new_tiles[i]),
                fingerprint: fingerprints[i],
            });
        }
    }
    for i in 0..len {
        if result[i].is_some() {
            continue;
        }
        let layer = &layers[i];
        let size = (layer.width, layer.height);
        let Some(geom) = ThumbGeometry::for_layer(layer) else {
            continue;
        };
        let Some(slot) = old_slots.get_mut(i).and_then(|slot| slot.take()) else {
            continue;
        };
        if slot.pixel_size != size || slot.tiles.len() != new_tiles[i].len() {
            old_slots[i] = Some(slot);
            continue;
        }
        let mut entry = slot;
        let cols = geom.lw.div_ceil(SIDE);
        let mut changed_tiles = Vec::new();
        for (t, &sig) in new_tiles[i].iter().enumerate() {
            if entry.tiles[t] != sig {
                entry.tiles[t] = sig;
                changed_tiles.push(tile_rect(&geom, cols, t));
            }
        }
        if !changed_tiles.is_empty() {
            recompute_changed_cells(&mut entry, layer, &geom, &changed_tiles);
        }
        entry.fingerprint = fingerprints[i];
        entry.pixel_size = size;
        entry.tiles = std::mem::take(&mut new_tiles[i]);
        result[i] = Some(entry);
    }
    let mut spare_handles: Vec<TextureHandle> = old_slots
        .into_iter()
        .flatten()
        .map(|entry| entry.thumb)
        .collect();
    for i in 0..len {
        if result[i].is_some() {
            continue;
        }
        let layer = &layers[i];
        let img = build_layer_thumbnail_image(layer);
        let (mut thumb, reused) = match spare_handles.pop() {
            Some(handle) => (handle, true),
            None => (
                ctx.load_texture(
                    format!("layer_thumb_{i}"),
                    img.clone(),
                    TextureOptions::LINEAR,
                ),
                false,
            ),
        };
        if reused {
            thumb.set(img.clone(), TextureOptions::LINEAR);
        }
        result[i] = Some(CachedLayerThumb {
            thumb,
            thumb_image: img,
            pixel_size: (layer.width, layer.height),
            tiles: std::mem::take(&mut new_tiles[i]),
            fingerprint: fingerprints[i],
        });
    }
    cache.layers = result
        .into_iter()
        .map(|entry| entry.expect("thumbnail layer"))
        .collect();
    cache.revision = revision;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets_embed::IconAtlas;
    use crate::document::Document;
    use crate::state::FloatingSelection;
    use crate::ui::theme::ThemeColors;

    fn stacked_state() -> AppState {
        let mut state = AppState::new();
        state.doc = Document::new(4, 4);
        state.doc.layers[0].name = "Background".into();
        state.doc.add_layer();
        state.doc.layers[1].name = "Mid".into();
        state.doc.add_layer();
        state.doc.layers[2].name = "Top".into();
        state.doc.active_layer = 1;
        state
    }

    fn patterned_layer(w: u32, h: u32) -> Layer {
        let mut layer = Layer::new(w, h, "test");
        let len = layer.pixels.len();
        layer.pixels.edit(0..len, |at, span| {
            for (i, byte) in span.iter_mut().enumerate() {
                let p = at + i;
                *byte = ((p * 37 + (p / 4) * 11) % 256) as u8;
            }
        });
        layer
    }

    fn reference_build_layer_thumbnail(layer: &Layer, dirty: Option<DirtyRect>) -> ([usize; 2], ColorImage) {
        let size = THUMB_PX;
        let lw = layer.width as usize;
        let lh = layer.height as usize;
        if lw == 0 || lh == 0 || layer.pixels.len() < lw * lh * 4 {
            return ([0, 0], ColorImage::filled([size, size], Color32::TRANSPARENT));
        }
        let scale = (size as f32 / lw as f32).min(size as f32 / lh as f32);
        let dw = (lw as f32 * scale).round().max(1.0) as usize;
        let dh = (lh as f32 * scale).round().max(1.0) as usize;
        let ox = (size.saturating_sub(dw)) / 2;
        let oy = (size.saturating_sub(dh)) / 2;
        let (x0, y0, x1, y1) = if let Some((x, y, w, h)) = dirty {
            (
                ox + x as usize * dw / lw,
                oy + y as usize * dh / lh,
                ox + ((x + w) as usize * dw).div_ceil(lw),
                oy + ((y + h) as usize * dh).div_ceil(lh),
            )
        } else {
            (0, 0, size, size)
        };
        let mut out = ColorImage::filled([x1 - x0, y1 - y0], Color32::TRANSPARENT);
        for dy in y0.saturating_sub(oy)..(y1 - oy).min(dh) {
            let sy0 = (dy * lh) / dh;
            let sy1 = (((dy + 1) * lh) / dh).max(sy0 + 1).min(lh);
            for dx in x0.saturating_sub(ox)..(x1 - ox).min(dw) {
                let sx0 = (dx * lw) / dw;
                let sx1 = (((dx + 1) * lw) / dw).max(sx0 + 1).min(lw);
                let mut sum_r = 0u32;
                let mut sum_g = 0u32;
                let mut sum_b = 0u32;
                let mut sum_a = 0u32;
                let count = (((sy1 - sy0) * (sx1 - sx0)) as u32).max(1);
                for sy in sy0..sy1 {
                    layer.pixels.row(sy, sx0..sx1, true, |_, span| {
                        for &[r, g, b, a] in span.as_chunks::<4>().0 {
                            sum_r += r as u32;
                            sum_g += g as u32;
                            sum_b += b as u32;
                            sum_a += a as u32;
                        }
                    });
                }
                out[(ox + dx - x0, oy + dy - y0)] = Color32::from_rgba_premultiplied(
                    (sum_r / count) as u8,
                    (sum_g / count) as u8,
                    (sum_b / count) as u8,
                    (sum_a / count) as u8,
                );
            }
        }
        ([x0, y0], out)
    }

    fn thumb_id(panel: &LayersPanelState, state: &AppState, index: usize) -> egui::TextureId {
        panel
            .thumb_caches
            .get(&state.active_tab_id)
            .expect("active tab cache")
            .layers[index]
            .thumb
            .id()
    }

    fn thumb_cache<'a>(panel: &'a LayersPanelState, state: &AppState) -> &'a ThumbCache {
        panel
            .thumb_caches
            .get(&state.active_tab_id)
            .expect("active tab cache")
    }

    fn synced_panel(state: &AppState) -> (egui::Context, LayersPanelState) {
        let ctx = egui::Context::default();
        let mut panel = LayersPanelState::new();
        panel.sync_thumbnails(&ctx, state);
        (ctx, panel)
    }

    fn pasted_float() -> FloatingSelection {
        FloatingSelection::new_pasted(2, 2, vec![255u8; 16], 0.0, 0.0)
    }

    fn expect_commit_floating(action: LayersAction) -> LayersAction {
        match action {
            LayersAction::CommitFloatingFirst(next) => *next,
            _ => panic!("expected CommitFloatingFirst"),
        }
    }

    #[test]
    fn thumbnail_patches_match_full_box_filter_at_edges_and_odd_sizes() {
        let ctx = egui::Context::default();
        for (w, h) in [(387, 179), (91, 201), (8, 3), (1, 31)] {
            let mut layer = patterned_layer(w, h);
            let full = build_layer_thumbnail_image(&layer);
            assert!(full == reference_build_layer_thumbnail(&layer, None).1);
            let tiles = layer_tile_hashes(&layer);
            let fingerprint = layer_fingerprint(w, h, &tiles);
            let mut cached = CachedLayerThumb {
                thumb: ctx.load_texture("test_thumb", full.clone(), TextureOptions::LINEAR),
                thumb_image: full,
                pixel_size: (w, h),
                tiles,
                fingerprint,
            };
            for (x, y) in [(0, 0), (w / 2, h / 2), (w - 1, h - 1)] {
                let i = layer.idx(x, y);
                layer.pixels[i..i + 4].copy_from_slice(&[60, 80, 100, 255]);
                assert!(update_cached_layer(
                    &mut cached,
                    &layer,
                    (x as i32, y as i32, 1, 1)
                ));
                let expected = reference_build_layer_thumbnail(&layer, None).1;
                assert!(
                    cached.thumb_image == expected,
                    "incremental mismatch at {w}x{h} ({x},{y})"
                );
                assert!(cached.thumb_image == build_layer_thumbnail_image(&layer));
                let fresh_tiles = layer_tile_hashes(&layer);
                assert_eq!(
                    cached.fingerprint,
                    layer_fingerprint(w, h, &fresh_tiles)
                );
            }
        }
    }

    #[test]
    fn parallel_full_thumbnail_matches_reference_serial() {
        for (w, h) in [(1024, 768), (601, 503)] {
            let layer = patterned_layer(w, h);
            let new = build_layer_thumbnail_image(&layer);
            let reference = reference_build_layer_thumbnail(&layer, None).1;
            assert!(new == reference, "parallel mismatch at {w}x{h}");
        }
    }

    #[test]
    fn thumbnails_patch_only_edited_layer_and_skip_metadata() {
        let mut state = AppState::new();
        state.doc = Document::new(320, 200);
        state.doc.add_layer();
        let (ctx, mut panel) = synced_panel(&state);
        let id = thumb_id(&panel, &state, 1);
        let id0 = thumb_id(&panel, &state, 0);
        ctx.tex_manager().write().take_delta().clear();

        state.begin_stroke_undo();
        state.doc.layers[1].pixels[0..4].fill(255);
        assert!(state.commit_stroke_undo());
        panel.sync_thumbnails(&ctx, &state);
        let mut delta = ctx.tex_manager().write().take_delta();
        assert_eq!(delta.set.len(), 1);
        let patch = &delta.set[&id][0];
        assert!(patch.pos.is_some());
        assert!(patch.image.width() < THUMB_PX);
        delta.clear();
        assert!(thumb_cache(&panel, &state).layers[1].thumb_image
            == build_layer_thumbnail_image(&state.doc.layers[1]));

        state.doc.layers[1].visible = false;
        state.bump_layer_properties(1);
        panel.sync_thumbnails(&ctx, &state);
        assert!(ctx.tex_manager().write().take_delta().is_empty());

        // A collapsed panel can miss several revisions, including a pixel edit.
        // The unchanged layer keeps its cached texture; the edited layer patches in place.
        assert!(state.undo());
        state.bump_layer_properties(1);
        panel.sync_thumbnails(&ctx, &state);
        let mut delta = ctx.tex_manager().write().take_delta();
        assert_eq!(delta.set.len(), 1);
        assert_eq!(thumb_id(&panel, &state, 0), id0);
        assert_eq!(thumb_id(&panel, &state, 1), id);
        assert!(thumb_cache(&panel, &state).layers[1].thumb_image
            == build_layer_thumbnail_image(&state.doc.layers[1]));
        delta.clear();
    }

    #[test]
    fn dirty_and_full_changes_patch_only_changed_cells_with_parity() {
        let mut state = AppState::new();
        state.doc = Document::new(300, 220);
        state.doc.add_layer();
        for layer in &mut state.doc.layers {
            let len = layer.pixels.len();
            layer.pixels.edit(0..len, |at, span| {
                for (i, byte) in span.iter_mut().enumerate() {
                    let p = at + i;
                    *byte = ((p * 29 + (p / 4) * 7) % 256) as u8;
                }
            });
        }
        let ctx = egui::Context::default();
        let mut panel = LayersPanelState::new();
        panel.sync_thumbnails(&ctx, &state);
        let id0 = thumb_id(&panel, &state, 0);
        let id1 = thumb_id(&panel, &state, 1);
        ctx.tex_manager().write().take_delta().clear();

        state.doc.active_layer = 1;
        state.begin_stroke_undo();
        let ia = state.doc.layers[1].idx(10, 10);
        let ib = state.doc.layers[1].idx(280, 200);
        state.doc.layers[1].pixels[ia..ia + 4].copy_from_slice(&[9, 8, 7, 255]);
        state.doc.layers[1].pixels[ib..ib + 4].copy_from_slice(&[1, 2, 3, 255]);
        assert!(state.commit_stroke_undo());
        panel.sync_thumbnails(&ctx, &state);
        let mut delta = ctx.tex_manager().write().take_delta();
        assert_eq!(delta.set.len(), 1);
        assert!(delta.set[&id1][0].pos.is_some());
        delta.clear();
        assert_eq!(thumb_id(&panel, &state, 0), id0);
        assert_eq!(thumb_id(&panel, &state, 1), id1);
        assert!(thumb_cache(&panel, &state).layers[1].thumb_image
            == build_layer_thumbnail_image(&state.doc.layers[1]));

        // A Full change with the same layer count still patches only changed tiles.
        state.begin_stroke_undo();
        let ic = state.doc.layers[1].idx(150, 100);
        state.doc.layers[1].pixels[ic..ic + 4].copy_from_slice(&[44, 55, 66, 255]);
        assert!(state.commit_stroke_undo());
        state.bump_layer_pixels(1);
        panel.sync_thumbnails(&ctx, &state);
        assert_eq!(thumb_id(&panel, &state, 0), id0);
        assert_eq!(thumb_id(&panel, &state, 1), id1);
        assert!(thumb_cache(&panel, &state).layers[1].thumb_image
            == build_layer_thumbnail_image(&state.doc.layers[1]));
        let mut delta = ctx.tex_manager().write().take_delta();
        assert_eq!(delta.set.len(), 1);
        assert!(delta.set[&id1][0].pos.is_some());
        delta.clear();
    }

    #[test]
    fn per_tab_thumbnail_cache_switches_without_rescan_or_texture_churn() {
        let mut state = AppState::new();
        state.doc = Document::new(320, 200);
        state.doc.add_layer();
        state.doc.layers[0].pixels.fill_color([11, 22, 33, 255]);
        state.doc.layers[1].pixels.fill_color([44, 55, 66, 255]);
        let tab_a = state.active_tab_id;
        let ctx = egui::Context::default();
        let mut panel = LayersPanelState::new();
        panel.sync_thumbnails(&ctx, &state);
        let a_ids = [thumb_id(&panel, &state, 0), thumb_id(&panel, &state, 1)];
        ctx.tex_manager().write().take_delta().clear();

        let tab_b = state.add_tab(Document::new(123, 45), true, false, true);
        state.doc.add_layer();
        state.doc.layers[0].pixels.fill_color([5, 6, 7, 255]);
        state.doc.layers[1].pixels.fill_color([8, 9, 10, 255]);
        panel.sync_thumbnails(&ctx, &state);
        let b_ids = [thumb_id(&panel, &state, 0), thumb_id(&panel, &state, 1)];
        let mut delta = ctx.tex_manager().write().take_delta();
        assert_eq!(delta.set.len(), 2);
        delta.clear();
        assert_eq!(panel.thumb_caches.len(), 2);

        assert!(state.switch_to_tab(tab_a));
        panel.sync_thumbnails(&ctx, &state);
        assert!(ctx.tex_manager().write().take_delta().is_empty());
        assert_eq!(
            [thumb_id(&panel, &state, 0), thumb_id(&panel, &state, 1)],
            a_ids
        );

        assert!(state.switch_to_tab(tab_b));
        panel.sync_thumbnails(&ctx, &state);
        assert!(ctx.tex_manager().write().take_delta().is_empty());
        assert_eq!(
            [thumb_id(&panel, &state, 0), thumb_id(&panel, &state, 1)],
            b_ids
        );

        assert!(state.switch_to_tab(tab_a));
        assert_eq!(state.close_tab(tab_b, Some(tab_a)), Some(tab_a));
        panel.sync_thumbnails(&ctx, &state);
        assert!(!panel.thumb_caches.contains_key(&tab_b));
        assert!(panel.thumb_caches.contains_key(&tab_a));
    }

    #[test]
    fn mark_changed_cells_matches_full_scan_for_odd_geometries() {
        for (w, h) in [(1, 1), (8, 3), (31, 17), (387, 179), (1024, 768)] {
            let layer = Layer::new(w, h, "test");
            let geom = ThumbGeometry::for_layer(&layer).expect("geometry");
            let cols = geom.lw.div_ceil(SIDE);
            let rows = geom.lh.div_ceil(SIDE);
            let mut tiles = Vec::new();
            for ty in 0..rows {
                for tx in 0..cols {
                    if (tx + ty) % 3 == 0
                        || (tx == 0 && ty == 0)
                        || (tx + 1 == cols && ty + 1 == rows)
                    {
                        tiles.push(tile_rect(&geom, cols, ty * cols + tx));
                    }
                }
            }
            let mut fast = [false; THUMB_CELLS];
            mark_changed_cells(&geom, &tiles, &mut fast);
            let mut naive = [false; THUMB_CELLS];
            for &(tx, ty, tw, th) in &tiles {
                if tw <= 0 || th <= 0 {
                    continue;
                }
                let tx0 = tx.max(0) as usize;
                let ty0 = ty.max(0) as usize;
                let tx1 = tx0 + tw as usize;
                let ty1 = ty0 + th as usize;
                for dy in 0..geom.dh {
                    let (sy0, sy1) = geom.cell_source_y(dy);
                    if sy1 <= ty0 || sy0 >= ty1 {
                        continue;
                    }
                    for dx in 0..geom.dw {
                        let (sx0, sx1) = geom.cell_source_x(dx);
                        if sx1 <= tx0 || sx0 >= tx1 {
                            continue;
                        }
                        naive[dy * geom.dw + dx] = true;
                    }
                }
            }
            assert_eq!(fast, naive, "mask mismatch at {w}x{h}");
        }
    }

    #[test]
    fn multi_layer_tile_hashes_match_per_layer_hashes() {
        let mut pattern = patterned_layer(130, 90);
        let duplicate = pattern.clone();
        let idx = pattern.idx(40, 38);
        pattern.pixels[idx..idx + 4].copy_from_slice(&[9, 8, 7, 255]);
        let mut white = Layer::new(130, 90, "white");
        white.pixels.fill(255);
        let clear = Layer::new(130, 90, "clear");
        let layers = vec![pattern, duplicate, white, clear];
        let all = layer_tile_hashes_all(&layers);
        assert_eq!(all.len(), layers.len());
        for (i, layer) in layers.iter().enumerate() {
            assert_eq!(all[i], layer_tile_hashes(layer), "layer {i}");
        }
        assert_eq!(all[0], layer_tile_hashes(&layers[0]));
        assert_ne!(all[0], all[2]);

        let small = [Layer::new(4, 4, "a"), patterned_layer(8, 8)];
        let small_all = layer_tile_hashes_all(&small);
        for (i, layer) in small.iter().enumerate() {
            assert_eq!(small_all[i], layer_tile_hashes(layer), "small layer {i}");
        }
    }

    #[test]
    fn layer_fingerprints_track_content_and_ignore_identical_clones() {
        let layer = patterned_layer(200, 150);
        let tiles = layer_tile_hashes(&layer);
        let fp = layer_fingerprint(layer.width, layer.height, &tiles);
        let clone = layer.clone();
        let clone_tiles = layer_tile_hashes(&clone);
        assert_eq!(fp, layer_fingerprint(clone.width, clone.height, &clone_tiles));
        let mut edited = layer.clone();
        let i = edited.idx(120, 90);
        edited.pixels[i..i + 4].copy_from_slice(&[1, 2, 3, 255]);
        let edited_tiles = layer_tile_hashes(&edited);
        assert_ne!(fp, layer_fingerprint(edited.width, edited.height, &edited_tiles));
        let mut resized = Layer::new(201, 150, "test");
        resized.pixels.fill_color([1, 2, 3, 255]);
        let resized_tiles = layer_tile_hashes(&resized);
        assert_ne!(
            layer_fingerprint(200, 150, &resized_tiles),
            layer_fingerprint(201, 150, &resized_tiles)
        );
    }

    #[test]
    fn context_flags_match_old_multi_pass_definition() {
        let mut state = stacked_state();
        state.doc.add_layer();
        state.doc.layers[0].visible = false;
        state.doc.layers[2].locked = true;
        state.doc.layers[3].visible = false;
        for index in 0..state.doc.layers.len() {
            let len = state.doc.layers.len();
            let locked = state.doc.layers[index].locked;
            let below_locked = index > 0 && state.doc.layers[index - 1].locked;
            let visible_count = state.doc.layers.iter().filter(|l| l.visible).count();
            let visible_locked = state.doc.layers.iter().any(|l| l.visible && l.locked);
            let any_locked = state.doc.layers.iter().any(|l| l.locked);
            let expected = (
                index > 0 && !locked && !below_locked,
                visible_count >= 2 && !visible_locked,
                len > 1 && !any_locked,
                len > 1 && !locked,
            );
            assert_eq!(
                LayersPanelState::layer_context_flags(&state, index),
                expected
            );
        }
    }

    #[test]
    fn display_name_borrows_named_layers_and_formats_empty_names() {
        assert!(matches!(display_name("Hero", 0), Cow::Borrowed("Hero")));
        assert_eq!(display_name("", 1).as_ref(), "Layer 2");
    }

    #[test]
    fn checkerboard_image_matches_reference_dark_cells() {
        let image = checker_image();
        assert_eq!(image.resolution(), [THUMB_PX, THUMB_PX]);
        for y in 0..THUMB_PX {
            for x in 0..THUMB_PX {
                let dark = ((x / 4) + (y / 4)) % 2 == 1;
                assert_eq!(
                    image[(x, y)],
                    if dark { CHECKER_DARK } else { CHECKER_LIGHT },
                    "cell mismatch at ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn checker_texture_is_created_once_and_reused() {
        let ctx = egui::Context::default();
        ctx.tex_manager().write().take_delta().clear();
        let mut panel = LayersPanelState::new();
        panel.ensure_checker_texture(&ctx);
        let id = panel.checker_texture.as_ref().expect("texture").id();
        let mut delta = ctx.tex_manager().write().take_delta();
        assert_eq!(delta.set.len(), 1);
        delta.clear();
        panel.ensure_checker_texture(&ctx);
        assert_eq!(panel.checker_texture.as_ref().expect("texture").id(), id);
        assert!(ctx.tex_manager().write().take_delta().is_empty());
    }

    #[test]
    fn z_order_move_up_and_down() {
        let mut state = stacked_state();
        assert_eq!(state.doc.active_layer, 1);
        assert!(move_active_layer_up(&mut state));
        assert_eq!(state.doc.layers[2].name, "Mid");
        assert_eq!(state.doc.active_layer, 2);
        assert_eq!(state.doc.layers[1].name, "Top");

        assert!(move_active_layer_down(&mut state));
        assert_eq!(state.doc.layers[1].name, "Mid");
        assert_eq!(state.doc.active_layer, 1);

        state.doc.active_layer = 0;
        assert!(!move_active_layer_down(&mut state));
        state.doc.active_layer = 2;
        assert!(!move_active_layer_up(&mut state));
    }

    #[test]
    fn merge_down_into_layer_below() {
        let mut state = stacked_state();
        state.doc.layers[0].pixels.fill(0);
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[255, 255, 255, 255]);
        state.doc.layers[1].pixels[0..4].copy_from_slice(&[255, 0, 0, 255]);
        state.doc.active_layer = 1;
        assert!(merge_active_down(&mut state));
        assert_eq!(state.doc.layers.len(), 2);
        assert_eq!(state.doc.active_layer, 0);
        assert_eq!(&state.doc.layers[0].pixels[0..4], &[255, 0, 0, 255]);
        assert_eq!(state.doc.layers[1].name, "Top");

        state.doc.active_layer = 0;
        assert!(!merge_active_down(&mut state));
    }

    #[test]
    fn duplicate_inserts_above_active() {
        let mut state = stacked_state();
        state.doc.layers[1].pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        state.duplicate_active_layer_undoable();
        assert_eq!(state.doc.layers.len(), 4);
        assert_eq!(state.doc.active_layer, 2);
        assert_eq!(state.doc.layers[2].name, "Mid copy");
        assert_eq!(&state.doc.layers[2].pixels[0..4], &[1, 2, 3, 255]);
        assert_eq!(state.doc.layers[3].name, "Top");
    }

    #[test]
    fn delete_guard_rejects_wrong_owner_tab() {
        let mut state = stacked_state();
        let owner = state.active_tab_id;
        let other = state.add_tab(Document::new(4, 4), false, false, true);
        assert_ne!(other, owner);
        assert!(!execute_delete_layer(&mut state, owner, 0));
        assert_eq!(state.doc.layers.len(), 1);

        assert!(state.switch_to_tab(owner));
        assert_eq!(state.doc.layers.len(), 3);
        assert!(!execute_delete_layer(&mut state, other, 1));
        assert_eq!(state.doc.layers.len(), 3);
        assert!(execute_delete_layer(&mut state, owner, 1));
        assert_eq!(state.doc.layers.len(), 2);
        assert_eq!(state.doc.layers[1].name, "Top");
    }

    #[test]
    fn add_layer_goes_above_active() {
        let mut state = stacked_state();
        state.add_layer_above_active_undoable();
        assert_eq!(state.doc.layers.len(), 4);
        assert_eq!(state.doc.active_layer, 2);
        assert_eq!(state.doc.layers[3].name, "Top");
    }

    #[test]
    fn layer_badge_formats_opacity_and_blend() {
        assert_eq!(layer_badge(1.0, BlendMode::Normal), "");
        assert_eq!(layer_badge(0.8, BlendMode::Normal), "80%");
        assert_eq!(layer_badge(0.8, BlendMode::Multiply), "80% · Mul");
        assert_eq!(layer_badge(1.0, BlendMode::Add), "Add");
    }

    #[test]
    fn layer_ops_preserve_history_and_undo_redo_cleanly() {
        let mut state = stacked_state();
        let owner = state.active_tab_id;
        state.begin_stroke_undo();
        state.doc.layers[1].pixels[0..4].copy_from_slice(&[7, 8, 9, 255]);
        assert!(state.commit_stroke_undo());

        state.add_layer_above_active_undoable();
        assert_eq!(state.doc.layers.len(), 4);
        assert!(state.set_layer_visible_undoable(2, false));
        assert!(state.set_layer_blend_undoable(2, BlendMode::Screen));
        assert!(state.set_layer_alpha_lock_undoable(2, true));
        assert!(state.set_layer_locked_undoable(2, true));
        assert!(state.rename_layer_undoable(2, "Effects".into()));
        state.duplicate_active_layer_undoable();
        assert_eq!(state.doc.layers.len(), 5);
        assert!(!execute_delete_layer(&mut state, owner, 3));
        assert!(state.set_layer_locked_undoable(3, false));
        assert!(execute_delete_layer(&mut state, owner, 3));
        assert_eq!(state.doc.layers.len(), 4);
        assert_eq!(state.doc.active_layer, 3);
        assert!(move_active_layer_down(&mut state));
        assert_eq!(state.doc.active_layer, 2);
        assert!(merge_active_down(&mut state));
        assert_eq!(state.doc.layers.len(), 3);

        // Undo every single operation all the way back to the original pixel edit.
        while state.undo() {}
        assert_eq!(state.doc.layers.len(), 3);
        assert_eq!(state.doc.layers[1].name, "Mid");
        assert_eq!(state.doc.layers[1].pixel_premul(0, 0), [0, 0, 0, 0]);
        assert!(state.doc.layers[1].visible);
        assert_eq!(state.doc.layers[1].blend, BlendMode::Normal);
        assert!(!state.doc.layers[1].alpha_lock);
        assert!(!state.doc.layers[1].locked);

        // Redo all the way forward.
        while state.redo() {}
        assert_eq!(state.doc.layers.len(), 3);
        assert_eq!(state.doc.layers[1].pixel_premul(0, 0), [7, 8, 9, 255]);
    }

    #[test]
    fn layer_drop_target_maps_pointer_y_to_document_indices() {
        let rows = vec![
            (2, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(100.0, 30.0))),
            (1, egui::Rect::from_min_max(egui::pos2(0.0, 34.0), egui::pos2(100.0, 64.0))),
            (0, egui::Rect::from_min_max(egui::pos2(0.0, 68.0), egui::pos2(100.0, 98.0))),
        ];
        assert_eq!(layer_drop_target(&rows, 5.0), Some((3, -2.0)));
        assert_eq!(drop_index_after_remove(0, 3, 3), 2);
        assert_eq!(layer_drop_target(&rows, 40.0), Some((2, 32.0)));
        assert_eq!(drop_index_after_remove(2, 2, 3), 2);
        assert_eq!(drop_index_after_remove(0, 2, 3), 1);
        assert_eq!(layer_drop_target(&rows, 110.0), Some((0, 100.0)));
        assert_eq!(drop_index_after_remove(2, 0, 3), 0);
    }

    #[test]
    fn panel_transient_state_resets_on_tab_switch_and_flushes_matching_tab_only() {
        let mut state = stacked_state();
        let tab_a = state.active_tab_id;
        let mut panel = LayersPanelState::new();
        panel.panel_tab_id = tab_a;
        panel.renaming_layer = Some(1);
        panel.rename_buf = "Hero".into();
        panel.dragging_layer = Some(1);
        let before = LayerMetaSnapshot::from_layer(&state.doc.layers[1]);
        panel.opacity_drag_before = Some((tab_a, 1, before));
        let tab_b = state.add_tab(Document::new(4, 4), false, false, true);
        assert_eq!(state.active_tab_id, tab_b);

        let ctx = egui::Context::default();
        let mut atlas = IconAtlas::new();
        let theme = ThemeColors::dark();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            panel.show_layers_panel(ui, &mut state, &mut atlas, &theme);
        });
        out.textures_delta.clear();
        assert!(panel.renaming_layer.is_none());
        assert!(panel.rename_buf.is_empty());
        assert!(panel.dragging_layer.is_none());
        assert!(panel.opacity_drag_before.is_none());
        assert_eq!(panel.panel_tab_id, tab_b);

        let mut state = stacked_state();
        let tab_a = state.active_tab_id;
        let before = LayerMetaSnapshot::from_layer(&state.doc.layers[1]);
        let mut panel = LayersPanelState::new();
        panel.opacity_drag_before = Some((tab_a, 1, before));
        state.doc.layers[1].opacity = 0.5;
        panel.flush_pending_edits(&mut state);
        assert!(state.history.can_undo());
        assert!(panel.opacity_drag_before.is_none());

        state.doc.layers[1].opacity = 0.25;
        let stale_before = LayerMetaSnapshot::from_layer(&state.doc.layers[1]);
        panel.opacity_drag_before = Some((tab_a + 999, 1, stale_before));
        panel.renaming_layer = Some(1);
        panel.rename_buf = "Stale".into();
        panel.flush_pending_edits(&mut state);
        assert!(panel.renaming_layer.is_none());
        assert!(panel.rename_buf.is_empty());
        assert!(state.undo());
        assert!((state.doc.layers[1].opacity - 1.0).abs() < 1e-9);
        assert!(!state.history.can_undo());
    }

    #[test]
    fn commit_floating_first_carries_requested_action() {
        let mut state = stacked_state();
        state.floating = Some(pasted_float());
        assert!(matches!(
            expect_commit_floating(LayersPanelState::add_layer(&mut state)),
            LayersAction::AddLayer
        ));
        assert!(matches!(
            expect_commit_floating(LayersPanelState::duplicate_layer(&mut state)),
            LayersAction::DuplicateActive
        ));
        assert!(matches!(
            expect_commit_floating(LayersPanelState::merge_down(&mut state)),
            LayersAction::MergeDownActive
        ));
        assert!(matches!(
            expect_commit_floating(LayersPanelState::request_delete(&state)),
            LayersAction::RequestDeleteLayer { .. }
        ));
    }

    #[test]
    fn execute_delete_layer_commits_floating_and_rejects_locked() {
        let mut state = stacked_state();
        state.floating = Some(pasted_float());
        let owner = state.active_tab_id;
        assert!(execute_delete_layer(&mut state, owner, 1));
        assert!(state.floating.is_none());
        assert_eq!(state.doc.layers.len(), 2);

        let mut state = stacked_state();
        state.doc.layers[1].locked = true;
        let owner = state.active_tab_id;
        assert!(!execute_delete_layer(&mut state, owner, 1));
        assert_eq!(state.doc.layers.len(), 3);
    }

    #[test]
    fn layer_context_flags_disable_locked_and_single_layer_operations() {
        let mut state = stacked_state();
        assert_eq!(
            LayersPanelState::layer_context_flags(&state, 1),
            (true, true, true, true)
        );
        state.doc.layers[1].locked = true;
        assert_eq!(
            LayersPanelState::layer_context_flags(&state, 1),
            (false, false, false, false)
        );
        state.doc.layers[1].locked = false;
        state.doc.layers[0].locked = true;
        assert_eq!(
            LayersPanelState::layer_context_flags(&state, 1),
            (false, false, false, true)
        );
        let mut single = AppState::new();
        single.doc = Document::new(4, 4);
        assert_eq!(
            LayersPanelState::layer_context_flags(&single, 0),
            (false, false, false, false)
        );
    }

    #[test]
    fn thumbnail_reorder_reuses_unchanged_layer_textures() {
        let mut state = AppState::new();
        state.doc = Document::new(64, 64);
        state.doc.add_layer();
        state.doc.add_layer();
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[1, 0, 0, 255]);
        state.doc.layers[1].pixels[0..4].copy_from_slice(&[2, 0, 0, 255]);
        state.doc.layers[2].pixels[0..4].copy_from_slice(&[3, 0, 0, 255]);
        let (ctx, mut panel) = synced_panel(&state);
        let ids: Vec<_> = (0..3).map(|i| thumb_id(&panel, &state, i)).collect();
        ctx.tex_manager().write().take_delta().clear();

        assert!(state.move_layer_undoable(0, 2));
        panel.sync_thumbnails(&ctx, &state);
        assert!(ctx.tex_manager().write().take_delta().is_empty());
        let new_ids: Vec<_> = (0..3).map(|i| thumb_id(&panel, &state, i)).collect();
        assert_eq!(new_ids, vec![ids[1], ids[2], ids[0]]);

        state.bump_floating_revision();
        panel.sync_thumbnails(&ctx, &state);
        assert!(ctx.tex_manager().write().take_delta().is_empty());
    }

    fn bench_thread_state(width: u32, height: u32) -> AppState {
        let mut state = AppState::new();
        state.doc = Document::new(width, height);
        state.doc.layers[0].pixels.fill_color([11, 29, 47, 255]);
        for i in 1..5u8 {
            state.doc.add_layer();
            state.doc.layers[i as usize].pixels.fill_color([40 * i + 7, 60 + i * 13, 120, 255]);
        }
        state
    }

    #[test]
    #[ignore]
    fn bench_sync_thumbnails_4096() {
        let ctx = egui::Context::default();
        let mut state = bench_thread_state(4096, 4096);
        let mut panel = LayersPanelState::new();
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH sync cold_full_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );

        for i in 0..5u8 {
            state.doc.layers[i as usize]
                .pixels
                .fill_color([i * 47 + 3, 30 + i * 17, 180, 255]);
        }
        state.bump_stack_revision();
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH sync full_all_layers_changed_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );

        state.doc.active_layer = 2;
        let idx = state.doc.layers[2].idx(2048, 2048);
        state.begin_stroke_undo();
        state.doc.layers[2].pixels[idx..idx + 4].copy_from_slice(&[1, 2, 3, 255]);
        assert!(state.commit_stroke_undo());
        state.bump_layer_pixels(2);
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH sync full_single_layer_edit_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );

        state.doc.active_layer = 3;
        let idx = state.doc.layers[3].idx(100, 100);
        state.begin_stroke_undo();
        state.doc.layers[3].pixels[idx..idx + 4].copy_from_slice(&[9, 8, 7, 255]);
        assert!(state.commit_stroke_undo());
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH sync dirty_single_tile_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );

        state.doc.active_layer = 4;
        let idx_a = state.doc.layers[4].idx(10, 10);
        let idx_b = state.doc.layers[4].idx(4080, 4080);
        state.begin_stroke_undo();
        state.doc.layers[4].pixels[idx_a..idx_a + 4].copy_from_slice(&[21, 22, 23, 255]);
        state.doc.layers[4].pixels[idx_b..idx_b + 4].copy_from_slice(&[31, 32, 33, 255]);
        assert!(state.commit_stroke_undo());
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH sync dirty_scattered_bbox_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );

        let tab_a = state.active_tab_id;
        let tab_b = state.add_tab(Document::new(4096, 4096), true, false, true);
        state.doc.layers[0].pixels.fill_color([12, 34, 56, 255]);
        for i in 1..5u8 {
            state.doc.add_layer();
            state.doc.layers[i as usize]
                .pixels
                .fill_color([200 - i * 20, 10 + i * 11, 90, 255]);
        }
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH sync cold_tab_switch_b_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        assert!(state.switch_to_tab(tab_a));
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH sync warm_tab_switch_back_a_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        let _ = tab_b;
    }

    fn bench_patterned_state(width: u32, height: u32) -> AppState {
        let mut state = AppState::new();
        state.doc = Document::new(width, height);
        for i in 0..5 {
            if i > 0 {
                state.doc.add_layer();
            }
            state.doc.layers[i].pixels = patterned_layer(width, height).pixels;
        }
        state
    }

    #[test]
    #[ignore]
    fn bench_sync_patterned_4096() {
        let ctx = egui::Context::default();
        let mut state = bench_patterned_state(4096, 4096);
        let mut panel = LayersPanelState::new();

        let t0 = std::time::Instant::now();
        for layer in &state.doc.layers {
            std::hint::black_box(reference_build_layer_thumbnail(layer, None));
        }
        println!(
            "BENCH patterned reference_cold_full_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH patterned cold_full_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );

        for (i, layer) in state.doc.layers.iter_mut().enumerate() {
            let idx = layer.idx(2048, 2048);
            layer.pixels[idx..idx + 4].copy_from_slice(&[i as u8, 2, 3, 255]);
        }
        state.bump_stack_revision();
        let t0 = std::time::Instant::now();
        for layer in &state.doc.layers {
            std::hint::black_box(reference_build_layer_thumbnail(layer, None));
        }
        println!(
            "BENCH patterned reference_full_all_layers_changed_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH patterned full_all_layers_changed_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );

        let idx = state.doc.layers[2].idx(1024, 1024);
        state.doc.layers[2].pixels[idx..idx + 4].copy_from_slice(&[7, 8, 9, 255]);
        state.bump_layer_pixels(2);
        let t0 = std::time::Instant::now();
        std::hint::black_box(reference_build_layer_thumbnail(&state.doc.layers[2], None));
        println!(
            "BENCH patterned reference_full_single_layer_edit_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH patterned full_single_layer_edit_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );

        state.doc.active_layer = 3;
        let idx = state.doc.layers[3].idx(100, 100);
        state.begin_stroke_undo();
        state.doc.layers[3].pixels[idx..idx + 4].copy_from_slice(&[9, 8, 7, 255]);
        assert!(state.commit_stroke_undo());
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH patterned dirty_single_tile_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );

        state.doc.active_layer = 4;
        let idx_a = state.doc.layers[4].idx(10, 10);
        let idx_b = state.doc.layers[4].idx(4080, 4080);
        state.begin_stroke_undo();
        state.doc.layers[4].pixels[idx_a..idx_a + 4].copy_from_slice(&[21, 22, 23, 255]);
        state.doc.layers[4].pixels[idx_b..idx_b + 4].copy_from_slice(&[31, 32, 33, 255]);
        assert!(state.commit_stroke_undo());
        let t0 = std::time::Instant::now();
        std::hint::black_box(reference_build_layer_thumbnail(
            &state.doc.layers[4],
            Some((0, 0, 4096, 4096)),
        ));
        println!(
            "BENCH patterned reference_dirty_scattered_bbox_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH patterned dirty_scattered_bbox_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );

        let tab_a = state.active_tab_id;
        let tab_b = state.add_tab(Document::new(4096, 4096), true, false, true);
        for i in 0..5 {
            if i > 0 {
                state.doc.add_layer();
            }
            state.doc.layers[i].pixels = patterned_layer(4096, 4096).pixels;
        }
        let t0 = std::time::Instant::now();
        for layer in &state.doc.layers {
            std::hint::black_box(reference_build_layer_thumbnail(layer, None));
        }
        println!(
            "BENCH patterned reference_cold_tab_switch_b_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH patterned cold_tab_switch_b_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        assert!(state.switch_to_tab(tab_a));
        let t0 = std::time::Instant::now();
        panel.sync_thumbnails(&ctx, &state);
        println!(
            "BENCH patterned warm_tab_switch_back_a_ms={:.2}",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        let _ = tab_b;
    }

    fn bench_egui_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        }
    }

    #[test]
    #[ignore]
    fn bench_per_frame_allocations() {
        use crate::document::ScaleFilter;
        use crate::ui::dialogs::{
            show_modal_dialog, DialogOutcome, ExportFormat, ModalDialog, PendingOverwrite,
            UpdateDialogState,
        };

        const FRAMES: usize = 50;
        const WARM: usize = 4;

        let theme = ThemeColors::dark();
        let mut state = AppState::new();
        state.doc = Document::new(64, 64);
        for i in 1..10usize {
            state.doc.add_layer();
            state.doc.layers[i].name = format!("Layer {i}");
            if i % 3 == 0 {
                state.doc.layers[i].opacity = 0.8;
                state.doc.layers[i].blend = BlendMode::Multiply;
            }
        }
        let ctx = egui::Context::default();
        let mut atlas = IconAtlas::new();
        let mut panel = LayersPanelState::new();
        panel.sync_thumbnails(&ctx, &state);
        let mut allocs = 0usize;
        let mut bytes = 0usize;
        for frame in 0..(WARM + FRAMES) {
            let mut a = 0;
            let mut b = 0;
            let out = ctx.run_ui(bench_egui_input(), |ui| {
                let (_, aa, bb) = bench_support::measure(|| {
                    std::hint::black_box(panel.show_layers_panel(
                        ui,
                        &mut state,
                        &mut atlas,
                        &theme,
                    ));
                });
                a = aa;
                b = bb;
            });
            drop(out);
            if frame >= WARM {
                allocs += a;
                bytes += b;
            }
        }
        println!(
            "BENCH alloc layers_panel: allocs_per_frame={:.1} bytes_per_frame={:.1}",
            allocs as f64 / FRAMES as f64,
            bytes as f64 / FRAMES as f64
        );

        let measure_modal = |label: &str, modal: &mut ModalDialog, state: &mut AppState| {
            let ctx = egui::Context::default();
            let mut atlas = IconAtlas::new();
            let mut total_allocs = 0usize;
            let mut total_bytes = 0usize;
            for frame in 0..(WARM + FRAMES) {
                let mut a = 0;
                let mut b = 0;
                let out = ctx.run_ui(bench_egui_input(), |ui| {
                    let (_, aa, bb) = bench_support::measure(|| {
                        let outcome: DialogOutcome = show_modal_dialog(
                            ui.ctx(),
                            modal,
                            state,
                            &mut atlas,
                            &theme,
                        );
                        std::hint::black_box(outcome);
                    });
                    a = aa;
                    b = bb;
                });
                drop(out);
                if frame >= WARM {
                    total_allocs += a;
                    total_bytes += b;
                }
            }
            println!(
                "BENCH alloc modal {label}: allocs_per_frame={:.1} bytes_per_frame={:.1}",
                total_allocs as f64 / FRAMES as f64,
                total_bytes as f64 / FRAMES as f64
            );
        };

        let mut keybinds_modal = ModalDialog::Keybinds {
            draft: AppState::default_tool_keybinds(),
            capturing: None,
            error: None,
        };
        measure_modal("keybinds", &mut keybinds_modal, &mut state);

        state.palette_book.push_palette(
            "SixtyFour",
            (0..64u8).map(|i| [i * 4, 255 - i * 4, i * 2, 255]).collect(),
        );
        let palm_idx = state.palette_book.entries.len() - 1;
        let mut palettes_modal = ModalDialog::ManagePalettes {
            selected: palm_idx,
            rename_buf: "SixtyFour".into(),
            new_name_buf: String::new(),
            error: None,
        };
        measure_modal("manage_palettes_64", &mut palettes_modal, &mut state);

        let mut brightness_modal = ModalDialog::BrightnessContrast {
            brightness: 0.0,
            contrast: 0.0,
            last_applied: (0.0, 0.0),
        };
        measure_modal("brightness_contrast", &mut brightness_modal, &mut state);

        let mut scale_modal = ModalDialog::ScaleImage {
            width: 320,
            height: 240,
            lock_aspect: true,
            aspect: 320.0 / 240.0,
            filter: ScaleFilter::Bicubic,
        };
        measure_modal("scale_image", &mut scale_modal, &mut state);

        let mut export_modal = ModalDialog::ExportImage {
            format: ExportFormat::Jpeg,
            jpeg_quality: 82,
        };
        measure_modal("export_image", &mut export_modal, &mut state);

        let mut update_modal = ModalDialog::Update(UpdateDialogState::Downloading {
            version: "2.1.0".into(),
        });
        measure_modal("update_downloading", &mut update_modal, &mut state);

        let mut overwrite_modal = ModalDialog::OverwriteConfirm {
            path: std::path::PathBuf::from("/tmp/existing.png"),
            pending: PendingOverwrite::Save {
                tab_id: 1,
                close_after: false,
                quit_after: false,
            },
        };
        measure_modal("overwrite_confirm", &mut overwrite_modal, &mut state);

        state.doc = Document::new(4, 4);
        let t1 = state.active_tab_id;
        let t2 = state.add_tab(Document::new(4, 4), true, false, false);
        let t3 = state.add_tab(Document::new(4, 4), true, false, false);
        let mut unsaved_modal = ModalDialog::UnsavedChanges {
            tab_queue: vec![t1, t2, t3],
            quit_after: false,
        };
        measure_modal("unsaved_changes", &mut unsaved_modal, &mut state);
    }
}
