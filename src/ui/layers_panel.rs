//! Darkline right collapsible Layers drawer.

use super::theme::ThemeColors;
use super::widgets;
use crate::assets_embed::{IconAtlas, UiIcon};
use crate::document::pixels::LayerPixels;
use crate::document::{BlendMode, Layer, LayerMetaSnapshot};
use crate::state::{AppState, VisualChange};
use crate::tools::DirtyRect;
use egui::{Color32, ColorImage, CornerRadius, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2};

const THUMB_PX: usize = 26;
const CHECKER_LIGHT: Color32 = Color32::from_rgb(158, 158, 158);
const CHECKER_DARK: Color32 = Color32::from_rgb(97, 97, 97);

#[derive(Clone, Debug, PartialEq, Eq)]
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

#[derive(Clone)]
pub struct LayersPanelState {
    panel_tab_id: u64,
    renaming_layer: Option<usize>,
    rename_buf: String,
    rename_just_started: bool,
    opacity_drag_before: Option<(u64, usize, LayerMetaSnapshot)>,
    dragging_layer: Option<usize>,
    thumbs: Vec<Option<TextureHandle>>,
    thumb_pixels: Vec<LayerPixels>,
    thumb_tab_id: u64,
    thumb_revision: u64,
}

impl Default for LayersPanelState {
    fn default() -> Self {
        Self {
            panel_tab_id: u64::MAX,
            renaming_layer: None,
            rename_buf: String::new(),
            rename_just_started: false,
            opacity_drag_before: None,
            dragging_layer: None,
            thumbs: Vec::new(),
            thumb_pixels: Vec::new(),
            thumb_tab_id: u64::MAX,
            thumb_revision: u64::MAX,
        }
    }
}

impl LayersPanelState {
    pub fn new() -> Self {
        Self::default()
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
        if let Some((tab_id, idx, before)) = self.opacity_drag_before.take() {
            if tab_id == state.active_tab_id {
                state.commit_layer_meta_undoable(idx, before);
            }
        }
        self.renaming_layer = None;
        self.rename_buf.clear();
        self.rename_just_started = false;
        self.dragging_layer = None;
    }

    #[cfg(test)]
    pub fn begin_rename_for_test(&mut self, index: usize, current_name: &str) {
        self.renaming_layer = Some(index);
        self.rename_buf = current_name.to_string();
        self.rename_just_started = true;
    }

    #[cfg(test)]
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
                    action = self.add_layer(state);
                }
            });
        });
        ui.add_space(6.0);

        if let Some(next) = self.active_properties(ui, state, atlas, theme) {
            action = next;
        }
        ui.add_space(6.0);

        let action_bar_h = 40.0;
        let list_h = (ui.available_height() - action_bar_h).max(48.0);
        let mut row_rects: Vec<(usize, egui::Rect)> = Vec::new();
        egui::ScrollArea::vertical()
            .max_height(list_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let len = state.doc.layers.len();
                for i in (0..len).rev() {
                    let (rect, next) = self.layer_row(ui, state, atlas, theme, i);
                    row_rects.push((i, rect));
                    if let Some(next) = next {
                        action = next;
                    }
                    ui.add_space(4.0);
                }

                if let Some(from) = self.dragging_layer {
                    let len = state.doc.layers.len();
                    if from >= len {
                        self.dragging_layer = None;
                    } else if let Some(ptr) = ui.ctx().pointer_interact_pos() {
                        if let Some((insert_idx, indicator_y)) =
                            layer_drop_target(&row_rects, ptr.y, len)
                        {
                            let x_range = row_rects
                                .first()
                                .map(|(_, r)| r.x_range())
                                .unwrap_or(ui.max_rect().x_range());
                            ui.painter().hline(
                                x_range,
                                indicator_y,
                                Stroke::new(2.0, theme.accent),
                            );
                            if !ui.input(|i| i.pointer.primary_down()) {
                                self.dragging_layer = None;
                                let to = drop_index_after_remove(from, insert_idx, len);
                                if to != from {
                                    if Self::needs_floating_commit(state) {
                                        action = LayersAction::CommitFloatingFirst(Box::new(
                                            LayersAction::MoveLayer { from, to },
                                        ));
                                    } else {
                                        state.move_layer_undoable(from, to);
                                    }
                                }
                            }
                        } else if !ui.input(|i| i.pointer.primary_down()) {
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
        if let Some(next) = self.action_bar(ui, state, atlas, theme) {
            action = next;
        }
        action
    }

    fn sync_thumbnails(&mut self, ctx: &egui::Context, state: &AppState) {
        let len = state.doc.layers.len();
        if self.thumb_tab_id == state.active_tab_id
            && self.thumbs.len() == len
            && self.thumb_pixels.len() == len
        {
            if self.thumb_revision == state.document_visual_revision {
                return;
            }
            match state.change_since(self.thumb_revision) {
                VisualChange::LayerProperties => {
                    // The preview represents raw pixels, before visibility, blend and opacity.
                    self.thumb_revision = state.document_visual_revision;
                    return;
                }
                VisualChange::Pixels { layer, bounds } => {
                    if let Some(handle) = self.thumbs[layer].as_mut() {
                        let (pos, patch) = build_layer_thumbnail(&state.doc.layers[layer], Some(bounds));
                        handle.set_partial(pos, patch, TextureOptions::LINEAR);
                        self.thumb_pixels[layer] = state.doc.layers[layer].pixels.clone();
                        self.thumb_revision = state.document_visual_revision;
                        return;
                    }
                }
                VisualChange::Full => {}
            }
        }
        let old_thumbs = std::mem::take(&mut self.thumbs);
        let old_pixels = std::mem::take(&mut self.thumb_pixels);
        let mut reused = vec![false; old_thumbs.len()];
        let mut thumbs = Vec::with_capacity(len);
        let mut pixels = Vec::with_capacity(len);
        for (i, layer) in state.doc.layers.iter().enumerate() {
            let mut handle = None;
            for (j, old) in old_pixels.iter().enumerate() {
                if !reused[j] && *old == layer.pixels {
                    reused[j] = true;
                    handle = old_thumbs.get(j).cloned().flatten();
                    break;
                }
            }
            let handle = match handle {
                Some(handle) => handle,
                None => {
                    let (_, img) = build_layer_thumbnail(layer, None);
                    ctx.load_texture(format!("layer_thumb_{i}"), img, TextureOptions::LINEAR)
                }
            };
            thumbs.push(Some(handle));
            pixels.push(layer.pixels.clone());
        }
        self.thumbs = thumbs;
        self.thumb_pixels = pixels;
        self.thumb_tab_id = state.active_tab_id;
        self.thumb_revision = state.document_visual_revision;
    }

    fn active_properties(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        atlas: &mut IconAtlas,
        theme: &ThemeColors,
    ) -> Option<LayersAction> {
        let active = state.doc.active_layer;
        if active >= state.doc.layers.len() {
            self.opacity_drag_before = None;
            return None;
        }
        if let Some((tab_id, idx, _)) = self.opacity_drag_before.as_ref() {
            if *tab_id != state.active_tab_id {
                self.opacity_drag_before = None;
            } else if *idx != active {
                if let Some((_, idx, before)) = self.opacity_drag_before.take() {
                    state.commit_layer_meta_undoable(idx, before);
                }
            }
        }
        let mut blend = state.doc.layers[active].blend;
        let mut opacity_pct = (state.doc.layers[active].opacity * 100.0).round() as i32;
        let alpha_lock = state.doc.layers[active].alpha_lock;
        let locked = state.doc.layers[active].locked;
        let mut opacity_changed = false;
        let mut opacity_commit = false;
        let mut toggle_alpha_lock = false;
        let mut toggle_locked = false;

        widgets::hairline_frame(theme).show(ui, |ui| {
            let prop_label_w = 46.0;
            ui.horizontal(|ui| {
                let (label_rect, _) =
                    ui.allocate_exact_size(Vec2::new(prop_label_w, 22.0), Sense::hover());
                ui.painter().text(
                    egui::pos2(label_rect.left(), label_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    "Blend",
                    egui::FontId::proportional(11.0),
                    theme.text_muted,
                );
                let combo_w = (ui.available_width() - 2.0).max(48.0);
                egui::ComboBox::from_id_salt("layer_blend")
                    .selected_text(blend.as_str())
                    .width(combo_w)
                    .show_ui(ui, |ui| {
                        for mode in BlendMode::ALL {
                            ui.selectable_value(&mut blend, mode, mode.as_str());
                        }
                    });
            });
            ui.horizontal(|ui| {
                let (label_rect, _) =
                    ui.allocate_exact_size(Vec2::new(prop_label_w, 18.0), Sense::hover());
                ui.painter().text(
                    egui::pos2(label_rect.left(), label_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    "Opacity",
                    egui::FontId::proportional(11.0),
                    theme.text_muted,
                );
                let pct_w = 34.0;
                let slider_w = (ui.available_width() - pct_w - 6.0).max(40.0);
                let slider =
                    widgets::darkline_slider(ui, theme, &mut opacity_pct, 0, 100, slider_w);
                ui.label(
                    egui::RichText::new(format!("{opacity_pct}%"))
                        .size(11.0)
                        .color(theme.text_secondary)
                        .monospace(),
                );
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
                let (label_rect, _) =
                    ui.allocate_exact_size(Vec2::new(prop_label_w, 22.0), Sense::hover());
                ui.painter().text(
                    egui::pos2(label_rect.left(), label_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    "Locks",
                    egui::FontId::proportional(11.0),
                    theme.text_muted,
                );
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

        if blend != state.doc.layers[active].blend {
            state.set_layer_blend_undoable(active, blend);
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
        None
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
        let (can_merge_down, can_merge_visible, can_flatten, can_delete) =
            Self::layer_context_flags(state, index);
        let renaming = self.renaming_layer == Some(index);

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
        let mut select = false;
        let mut toggle_vis = false;
        let mut toggle_alpha_lock = false;
        let mut toggle_locked = false;
        let mut start_rename = false;
        let mut commit_rename = false;
        let mut cancel_rename = false;
        let mut duplicate_row = false;
        let mut merge_down_row = false;
        let mut delete_row = false;

        let inner = frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let eye = if visible { UiIcon::Eye } else { UiIcon::EyeOff };
                if widgets::icon_button(ui, atlas, theme, eye, false, "Visibility").clicked() {
                    toggle_vis = true;
                }

                let (thumb_rect, thumb_resp) =
                    ui.allocate_exact_size(Vec2::splat(THUMB_PX as f32), Sense::click_and_drag());
                paint_thumb_checkerboard(ui.painter(), thumb_rect, 4.0);
                if let Some(Some(tex)) = self.thumbs.get(index) {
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
                if thumb_resp.clicked() {
                    select = true;
                }
                if thumb_resp.drag_started_by(egui::PointerButton::Primary) && len > 1 {
                    self.dragging_layer = Some(index);
                }
                thumb_resp.context_menu(|ui| {
                    self.layer_context_menu(
                        ui,
                        index,
                        alpha_lock,
                        locked,
                        (can_merge_down, can_merge_visible, can_flatten, can_delete),
                        &mut start_rename,
                        &mut duplicate_row,
                        &mut toggle_alpha_lock,
                        &mut toggle_locked,
                        &mut merge_down_row,
                        &mut delete_row,
                        &mut action,
                    );
                });

                let lock_icons_w = (if alpha_lock { 14.0 } else { 0.0 })
                    + (if locked { 14.0 } else { 0.0 });
                let badge = layer_badge(opacity, blend);
                let badge_w = if badge.is_empty() {
                    0.0
                } else {
                    ui.painter()
                        .layout_no_wrap(
                            badge.clone(),
                            egui::FontId::monospace(11.0),
                            theme.text_muted,
                        )
                        .size()
                        .x
                        + 6.0
                };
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
                        egui::RichText::new(&name)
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
                        start_rename = true;
                    } else if resp.clicked() {
                        select = true;
                    }
                    if resp.drag_started_by(egui::PointerButton::Primary) && len > 1 {
                        self.dragging_layer = Some(index);
                    }
                    resp.context_menu(|ui| {
                        self.layer_context_menu(
                            ui,
                            index,
                            alpha_lock,
                            locked,
                            (can_merge_down, can_merge_visible, can_flatten, can_delete),
                            &mut start_rename,
                            &mut duplicate_row,
                            &mut toggle_alpha_lock,
                            &mut toggle_locked,
                            &mut merge_down_row,
                            &mut delete_row,
                            &mut action,
                        );
                    });
                    resp.on_hover_text(&name);
                }

                if !badge.is_empty() || alpha_lock || locked {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        if locked {
                            ui.add(atlas.image(ui.ctx(), UiIcon::Lock, 12.0, theme.danger))
                                .on_hover_text("Layer locked");
                        }
                        if alpha_lock {
                            ui.add(atlas.image(
                                ui.ctx(),
                                UiIcon::AlphaLock,
                                12.0,
                                theme.text_secondary,
                            ))
                            .on_hover_text("Alpha locked");
                        }
                        if !badge.is_empty() {
                            ui.label(
                                egui::RichText::new(badge)
                                    .size(11.0)
                                    .color(theme.text_muted)
                                    .monospace(),
                            );
                        }
                    });
                }
            });
        });

        if select {
            if state.floating.is_some()
                && !crate::ui::canvas::CanvasViewState::commit_floating(state)
            {
                // Keep the current layer active when the float cannot be committed.
            } else {
                state.doc.active_layer = index;
            }
        }
        if toggle_vis {
            state.set_layer_visible_undoable(index, !visible);
        }
        if toggle_alpha_lock && Self::commit_floating_if_needed(state) {
            state.set_layer_alpha_lock_undoable(index, !alpha_lock);
        }
        if toggle_locked && Self::commit_floating_if_needed(state) {
            state.set_layer_locked_undoable(index, !locked);
        }
        if start_rename {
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
        if duplicate_row {
            let next = LayersAction::DuplicateAt(index);
            action = Some(if Self::needs_floating_commit(state) {
                LayersAction::CommitFloatingFirst(Box::new(next))
            } else {
                next
            });
        }
        if merge_down_row {
            let next = LayersAction::MergeDownAt(index);
            action = Some(if Self::needs_floating_commit(state) {
                LayersAction::CommitFloatingFirst(Box::new(next))
            } else {
                next
            });
        }
        if delete_row {
            let idx = index;
            let name = display_name(&state.doc.layers[idx].name, idx);
            let next = LayersAction::RequestDeleteLayer {
                tab_id: state.active_tab_id,
                layer_idx: idx,
                layer_name: name,
            };
            action = Some(if Self::needs_floating_commit(state) {
                LayersAction::CommitFloatingFirst(Box::new(next))
            } else {
                next
            });
        }
        (inner.response.rect, action)
    }

    #[allow(clippy::too_many_arguments)]
    fn layer_context_menu(
        &self,
        ui: &mut egui::Ui,
        index: usize,
        alpha_lock: bool,
        locked: bool,
        flags: (bool, bool, bool, bool),
        start_rename: &mut bool,
        duplicate_row: &mut bool,
        toggle_alpha_lock: &mut bool,
        toggle_locked: &mut bool,
        merge_down_row: &mut bool,
        delete_row: &mut bool,
        action: &mut Option<LayersAction>,
    ) {
        if ui.button("Rename").clicked() {
            *start_rename = true;
            ui.close();
        }
        if ui.button("Duplicate").clicked() {
            *duplicate_row = true;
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
            *toggle_alpha_lock = true;
            ui.close();
        }
        let lock_label = if locked {
            "✓  Lock Layer"
        } else {
            "    Lock Layer"
        };
        if ui.button(lock_label).clicked() {
            *toggle_locked = true;
            ui.close();
        }
        ui.separator();
        let (can_merge_down, can_merge_visible, can_flatten, can_delete) = flags;
        if ui
            .add_enabled(can_merge_down, egui::Button::new("Merge Down"))
            .clicked()
        {
            *merge_down_row = true;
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
            *delete_row = true;
            ui.close();
        }
    }

    fn action_bar(
        &mut self,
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
                action = Some(self.duplicate_layer(state));
            }
            let can_up = active + 1 < len;
            ui.add_enabled_ui(can_up, |ui| {
                if widgets::icon_button(ui, atlas, theme, UiIcon::ArrowUp, false, "Move layer up")
                    .clicked()
                {
                    action = Some(self.move_layer_up(state));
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
                    action = Some(self.move_layer_down(state));
                }
            });
            ui.add_enabled_ui(active > 0 && !active_locked && !below_locked, |ui| {
                if widgets::icon_button(ui, atlas, theme, UiIcon::Merge, false, "Merge down")
                    .clicked()
                {
                    action = Some(self.merge_down(state));
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_enabled_ui(len > 1 && !active_locked, |ui| {
                    if widgets::icon_button(ui, atlas, theme, UiIcon::Trash, false, "Delete layer")
                        .clicked()
                    {
                        action = Some(self.request_delete(state));
                    }
                });
            });
        });
        action
    }

    fn layer_context_flags(state: &AppState, index: usize) -> (bool, bool, bool, bool) {
        let len = state.doc.layers.len();
        let locked = state.doc.layers.get(index).is_some_and(|l| l.locked);
        let below_locked = index > 0
            && state
                .doc
                .layers
                .get(index - 1)
                .is_some_and(|l| l.locked);
        let visible_count = state.doc.layers.iter().filter(|l| l.visible).count();
        let visible_locked = state.doc.layers.iter().any(|l| l.visible && l.locked);
        let any_locked = state.doc.layers.iter().any(|l| l.locked);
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

    fn needs_floating_commit(state: &AppState) -> bool {
        state.floating.is_some()
    }

    fn add_layer(&mut self, state: &mut AppState) -> LayersAction {
        if Self::needs_floating_commit(state) {
            return LayersAction::CommitFloatingFirst(Box::new(LayersAction::AddLayer));
        }
        add_layer_above_active(state);
        LayersAction::None
    }

    fn duplicate_layer(&mut self, state: &mut AppState) -> LayersAction {
        if Self::needs_floating_commit(state) {
            return LayersAction::CommitFloatingFirst(Box::new(LayersAction::DuplicateActive));
        }
        duplicate_active_layer(state);
        LayersAction::None
    }

    fn move_layer_up(&mut self, state: &mut AppState) -> LayersAction {
        if Self::needs_floating_commit(state) {
            return LayersAction::CommitFloatingFirst(Box::new(LayersAction::MoveLayerUp));
        }
        move_active_layer_up(state);
        LayersAction::None
    }

    fn move_layer_down(&mut self, state: &mut AppState) -> LayersAction {
        if Self::needs_floating_commit(state) {
            return LayersAction::CommitFloatingFirst(Box::new(LayersAction::MoveLayerDown));
        }
        move_active_layer_down(state);
        LayersAction::None
    }

    fn merge_down(&mut self, state: &mut AppState) -> LayersAction {
        if Self::needs_floating_commit(state) {
            return LayersAction::CommitFloatingFirst(Box::new(LayersAction::MergeDownActive));
        }
        merge_active_down(state);
        LayersAction::None
    }

    fn request_delete(&mut self, state: &AppState) -> LayersAction {
        if state.doc.layers.len() <= 1 {
            return LayersAction::None;
        }
        let idx = state.doc.active_layer;
        let name = display_name(&state.doc.layers[idx].name, idx);
        let next = LayersAction::RequestDeleteLayer {
            tab_id: state.active_tab_id,
            layer_idx: idx,
            layer_name: name,
        };
        if Self::needs_floating_commit(state) {
            LayersAction::CommitFloatingFirst(Box::new(next))
        } else {
            next
        }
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

pub fn add_layer_above_active(state: &mut AppState) {
    state.add_layer_above_active_undoable();
}

pub fn duplicate_active_layer(state: &mut AppState) {
    state.duplicate_active_layer_undoable();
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
fn layer_drop_target(row_rects: &[(usize, egui::Rect)], pointer_y: f32, len: usize) -> Option<(usize, f32)> {
    if row_rects.is_empty() || len == 0 {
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

fn display_name(name: &str, index: usize) -> String {
    if name.is_empty() {
        format!("Layer {}", index + 1)
    } else {
        name.to_string()
    }
}

fn layer_badge(opacity: f32, blend: BlendMode) -> String {
    let mut parts = Vec::new();
    let pct = (opacity * 100.0).round() as i32;
    if pct < 100 {
        parts.push(format!("{pct}%"));
    }
    match blend {
        BlendMode::Normal => {}
        BlendMode::Multiply => parts.push("Mul".to_string()),
        BlendMode::Screen => parts.push("Scr".to_string()),
        BlendMode::Overlay => parts.push("Ovl".to_string()),
        BlendMode::Darken => parts.push("Drk".to_string()),
        BlendMode::Lighten => parts.push("Lgt".to_string()),
        BlendMode::SoftLight => parts.push("Sft".to_string()),
        BlendMode::Difference => parts.push("Dif".to_string()),
        BlendMode::Add => parts.push("Add".to_string()),
    }
    parts.join(" · ")
}

fn paint_thumb_checkerboard(painter: &egui::Painter, rect: egui::Rect, cell: f32) {
    painter.rect_filled(rect, CornerRadius::same(4), CHECKER_LIGHT);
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

/// Box-filter only the thumbnail cells intersecting the changed source rectangle.
/// Recompute whole cells so partial updates match a full rebuild exactly.
fn build_layer_thumbnail(layer: &Layer, dirty: Option<DirtyRect>) -> ([usize; 2], ColorImage) {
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
            let count = ((sy1 - sy0) * (sx1 - sx0)) as u32;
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
            if count > 0 {
                out[(ox + dx - x0, oy + dy - y0)] = Color32::from_rgba_premultiplied(
                    (sum_r / count) as u8,
                    (sum_g / count) as u8,
                    (sum_b / count) as u8,
                    (sum_a / count) as u8,
                );
            }
        }
    }
    ([x0, y0], out)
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

    #[test]
    fn thumbnail_patches_match_full_box_filter_at_edges_and_odd_sizes() {
        for (w, h) in [(387, 179), (91, 201), (8, 3), (1, 31)] {
            let mut layer = Layer::new(w, h, "test");
            let (_, mut previous) = build_layer_thumbnail(&layer, None);
            for (x, y) in [(0, 0), (w / 2, h / 2), (w - 1, h - 1)] {
                let i = layer.idx(x, y);
                layer.pixels[i..i + 4].copy_from_slice(&[60, 80, 100, 255]);
                let ([ox, oy], patch) =
                    build_layer_thumbnail(&layer, Some((x as i32, y as i32, 1, 1)));
                for py in 0..patch.height() {
                    for px in 0..patch.width() {
                        previous[(ox + px, oy + py)] = patch[(px, py)];
                    }
                }
                assert!(previous == build_layer_thumbnail(&layer, None).1);
            }
        }
    }

    #[test]
    fn thumbnails_patch_only_edited_layer_and_skip_metadata() {
        let mut state = AppState::new();
        state.doc = Document::new(320, 200);
        state.doc.add_layer();
        let ctx = egui::Context::default();
        let mut panel = LayersPanelState::new();
        panel.sync_thumbnails(&ctx, &state);
        let id = panel.thumbs[1].as_ref().unwrap().id();
        let id0 = panel.thumbs[0].as_ref().unwrap().id();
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

        state.doc.layers[1].visible = false;
        state.bump_layer_properties(1);
        panel.sync_thumbnails(&ctx, &state);
        assert!(ctx.tex_manager().write().take_delta().is_empty());

        // A collapsed panel can miss several revisions, including a pixel edit.
        // The unchanged layer keeps its cached texture; only the edited layer rebuilds.
        assert!(state.undo());
        state.bump_layer_properties(1);
        panel.sync_thumbnails(&ctx, &state);
        let mut delta = ctx.tex_manager().write().take_delta();
        assert_eq!(delta.set.len(), 1);
        assert_eq!(panel.thumbs[0].as_ref().unwrap().id(), id0);
        assert_ne!(panel.thumbs[1].as_ref().unwrap().id(), id);
        delta.clear();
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
        duplicate_active_layer(&mut state);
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
        add_layer_above_active(&mut state);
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

        add_layer_above_active(&mut state);
        assert_eq!(state.doc.layers.len(), 4);
        assert!(state.set_layer_visible_undoable(2, false));
        assert!(state.set_layer_blend_undoable(2, BlendMode::Screen));
        assert!(state.set_layer_alpha_lock_undoable(2, true));
        assert!(state.set_layer_locked_undoable(2, true));
        assert!(state.rename_layer_undoable(2, "Effects".into()));
        duplicate_active_layer(&mut state);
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
        assert_eq!(layer_drop_target(&rows, 5.0, 3), Some((3, -2.0)));
        assert_eq!(drop_index_after_remove(0, 3, 3), 2);
        assert_eq!(layer_drop_target(&rows, 40.0, 3), Some((2, 32.0)));
        assert_eq!(drop_index_after_remove(2, 2, 3), 2);
        assert_eq!(drop_index_after_remove(0, 2, 3), 1);
        assert_eq!(layer_drop_target(&rows, 110.0, 3), Some((0, 100.0)));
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
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            vec![255u8; 16],
            0.0,
            0.0,
        ));
        let mut panel = LayersPanelState::new();
        match panel.add_layer(&mut state) {
            LayersAction::CommitFloatingFirst(next) => {
                assert!(matches!(*next, LayersAction::AddLayer));
            }
            _ => panic!("expected CommitFloatingFirst(AddLayer)"),
        }
        match panel.duplicate_layer(&mut state) {
            LayersAction::CommitFloatingFirst(next) => {
                assert!(matches!(*next, LayersAction::DuplicateActive));
            }
            _ => panic!("expected CommitFloatingFirst(DuplicateActive)"),
        }
        match panel.merge_down(&mut state) {
            LayersAction::CommitFloatingFirst(next) => {
                assert!(matches!(*next, LayersAction::MergeDownActive));
            }
            _ => panic!("expected CommitFloatingFirst(MergeDownActive)"),
        }
        match panel.request_delete(&state) {
            LayersAction::CommitFloatingFirst(next) => {
                assert!(matches!(*next, LayersAction::RequestDeleteLayer { .. }));
            }
            _ => panic!("expected CommitFloatingFirst(RequestDeleteLayer)"),
        }
    }

    #[test]
    fn execute_delete_layer_commits_floating_and_rejects_locked() {
        let mut state = stacked_state();
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            vec![255u8; 16],
            0.0,
            0.0,
        ));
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
        let ctx = egui::Context::default();
        let mut panel = LayersPanelState::new();
        panel.sync_thumbnails(&ctx, &state);
        let ids: Vec<_> = panel
            .thumbs
            .iter()
            .map(|t| t.as_ref().unwrap().id())
            .collect();
        ctx.tex_manager().write().take_delta().clear();

        assert!(state.move_layer_undoable(0, 2));
        panel.sync_thumbnails(&ctx, &state);
        assert!(ctx.tex_manager().write().take_delta().is_empty());
        let new_ids: Vec<_> = panel
            .thumbs
            .iter()
            .map(|t| t.as_ref().unwrap().id())
            .collect();
        assert_eq!(new_ids, vec![ids[1], ids[2], ids[0]]);

        state.bump_floating_revision();
        panel.sync_thumbnails(&ctx, &state);
        assert!(ctx.tex_manager().write().take_delta().is_empty());
    }
}
