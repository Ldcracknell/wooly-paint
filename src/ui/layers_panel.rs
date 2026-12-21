//! Darkline right collapsible Layers drawer.

use super::theme::ThemeColors;
use super::widgets;
use crate::assets_embed::{IconAtlas, UiIcon};
use crate::document::BlendMode;
use crate::state::AppState;
use egui::{Sense, Stroke, Vec2};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayersAction {
    None,
    RequestDeleteLayer {
        tab_id: u64,
        layer_idx: usize,
        layer_name: String,
    },
    CommitFloatingFirst,
}

#[derive(Clone, Debug, Default)]
pub struct LayersPanelState {
    renaming_layer: Option<usize>,
    rename_buf: String,
    rename_just_started: bool,
}

impl LayersPanelState {
    pub fn new() -> Self {
        Self::default()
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

        ui.set_max_width(ui.available_width());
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

        if let Some(next) = self.active_properties(ui, state, theme) {
            action = next;
        }
        ui.add_space(6.0);

        let action_bar_h = 36.0;
        let list_h = (ui.available_height() - action_bar_h).max(48.0);
        egui::ScrollArea::vertical()
            .max_height(list_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let len = state.doc.layers.len();
                for i in (0..len).rev() {
                    if let Some(next) = self.layer_row(ui, state, atlas, theme, i) {
                        action = next;
                    }
                    ui.add_space(4.0);
                }
            });

        ui.add_space(4.0);
        if let Some(next) = self.action_bar(ui, state, atlas, theme) {
            action = next;
        }
        action
    }

    fn active_properties(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        theme: &ThemeColors,
    ) -> Option<LayersAction> {
        let active = state.doc.active_layer;
        if active >= state.doc.layers.len() {
            return None;
        }
        let mut blend = state.doc.layers[active].blend;
        let mut opacity_pct = (state.doc.layers[active].opacity * 100.0).round() as i32;
        let mut changed = false;

        widgets::hairline_frame(theme).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Blend")
                        .size(11.0)
                        .color(theme.text_muted),
                );
                let combo_w = (ui.available_width() - 2.0).max(48.0);
                egui::ComboBox::from_id_salt("layer_blend")
                    .selected_text(blend.as_str())
                    .width(combo_w)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut blend, BlendMode::Normal, "Normal");
                        ui.selectable_value(&mut blend, BlendMode::Multiply, "Multiply");
                        ui.selectable_value(&mut blend, BlendMode::Add, "Add");
                    });
            });
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Opacity")
                        .size(11.0)
                        .color(theme.text_muted),
                );
                let pct_w = 36.0;
                let slider_w = (ui.available_width() - pct_w - 8.0).max(40.0);
                ui.spacing_mut().slider_width = slider_w;
                let slider = ui.add(
                    egui::Slider::new(&mut opacity_pct, 0..=100)
                        .show_value(false)
                        .trailing_fill(true),
                );
                ui.label(
                    egui::RichText::new(format!("{opacity_pct}%"))
                        .size(11.0)
                        .color(theme.text_secondary)
                        .monospace(),
                );
                if slider.changed() {
                    changed = true;
                }
            });
        });

        if blend != state.doc.layers[active].blend {
            state.doc.layers[active].blend = blend;
            changed = true;
        }
        if changed {
            state.doc.layers[active].opacity = (opacity_pct as f32 / 100.0).clamp(0.0, 1.0);
            state.bump_stack_revision();
            state.modified = true;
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
    ) -> Option<LayersAction> {
        let active = index == state.doc.active_layer;
        let visible = state.doc.layers[index].visible;
        let name = display_name(&state.doc.layers[index].name, index);
        let opacity = state.doc.layers[index].opacity;
        let blend = state.doc.layers[index].blend;
        let renaming = self.renaming_layer == Some(index);

        let mut frame = widgets::hairline_frame(theme);
        if active {
            frame = frame
                .fill(theme.bg_active)
                .stroke(Stroke::new(1.0, theme.border_strong));
        }

        let mut select = false;
        let mut toggle_vis = false;
        let mut start_rename = false;
        let mut commit_rename = false;
        let mut cancel_rename = false;

        frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let eye = if visible { UiIcon::Eye } else { UiIcon::EyeOff };
                if widgets::icon_button(ui, atlas, theme, eye, false, "Visibility").clicked() {
                    toggle_vis = true;
                }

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
                        + 4.0
                };
                let name_w = (ui.available_width() - badge_w).max(24.0);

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
                    .sense(Sense::click());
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
                    resp.on_hover_text(&name);
                }

                if !badge.is_empty() {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(badge)
                                .size(11.0)
                                .color(theme.text_muted)
                                .monospace(),
                        );
                    });
                }
            });
        });

        if toggle_vis {
            state.doc.layers[index].visible = !visible;
            state.bump_stack_revision();
            state.modified = true;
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
            let trimmed = self.rename_buf.trim();
            if !trimmed.is_empty() {
                state.doc.layers[index].name = trimmed.to_string();
                state.modified = true;
            }
            self.renaming_layer = None;
            self.rename_buf.clear();
            self.rename_just_started = false;
        }
        if select && state.doc.active_layer != index {
            state.doc.active_layer = index;
            state.bump_stack_revision();
        }
        None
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
        ui.horizontal(|ui| {
            if widgets::icon_button(ui, atlas, theme, UiIcon::Plus, false, "Add layer").clicked() {
                action = Some(self.add_layer(state));
            }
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
            ui.add_enabled_ui(active > 0, |ui| {
                if widgets::icon_button(ui, atlas, theme, UiIcon::Merge, false, "Merge down")
                    .clicked()
                {
                    action = Some(self.merge_down(state));
                }
            });
            ui.add_enabled_ui(len > 1, |ui| {
                if widgets::icon_button(ui, atlas, theme, UiIcon::Trash, false, "Delete layer")
                    .clicked()
                {
                    action = Some(self.request_delete(state));
                }
            });
        });
        action
    }

    fn needs_floating_commit(state: &AppState) -> bool {
        state.floating.is_some()
    }

    fn add_layer(&mut self, state: &mut AppState) -> LayersAction {
        if Self::needs_floating_commit(state) {
            return LayersAction::CommitFloatingFirst;
        }
        add_layer_above_active(state);
        LayersAction::None
    }

    fn duplicate_layer(&mut self, state: &mut AppState) -> LayersAction {
        if Self::needs_floating_commit(state) {
            return LayersAction::CommitFloatingFirst;
        }
        duplicate_active_layer(state);
        LayersAction::None
    }

    fn move_layer_up(&mut self, state: &mut AppState) -> LayersAction {
        if Self::needs_floating_commit(state) {
            return LayersAction::CommitFloatingFirst;
        }
        move_active_layer_up(state);
        LayersAction::None
    }

    fn move_layer_down(&mut self, state: &mut AppState) -> LayersAction {
        if Self::needs_floating_commit(state) {
            return LayersAction::CommitFloatingFirst;
        }
        move_active_layer_down(state);
        LayersAction::None
    }

    fn merge_down(&mut self, state: &mut AppState) -> LayersAction {
        if Self::needs_floating_commit(state) {
            return LayersAction::CommitFloatingFirst;
        }
        merge_active_down(state);
        LayersAction::None
    }

    fn request_delete(&mut self, state: &AppState) -> LayersAction {
        if Self::needs_floating_commit(state) {
            return LayersAction::CommitFloatingFirst;
        }
        if state.doc.layers.len() <= 1 {
            return LayersAction::None;
        }
        let idx = state.doc.active_layer;
        let name = display_name(&state.doc.layers[idx].name, idx);
        LayersAction::RequestDeleteLayer {
            tab_id: state.active_tab_id,
            layer_idx: idx,
            layer_name: name,
        }
    }
}

/// Delete `layer_idx` only when the request still belongs to the active tab.
pub fn execute_delete_layer(state: &mut AppState, owner_tab_id: u64, layer_idx: usize) -> bool {
    if state.active_tab_id != owner_tab_id {
        return false;
    }
    if state.doc.layers.len() <= 1 || layer_idx >= state.doc.layers.len() {
        return false;
    }
    if !state.doc.remove_layer(layer_idx) {
        return false;
    }
    state.history.clear();
    state.bump_stack_revision();
    state.modified = true;
    true
}

pub fn add_layer_above_active(state: &mut AppState) {
    let insert_at = (state.doc.active_layer + 1).min(state.doc.layers.len());
    state.doc.add_layer();
    let last = state.doc.layers.len() - 1;
    if last != insert_at {
        state.doc.move_layer(last, insert_at);
        state.history.remap_layer_move(last, insert_at);
    }
    state.doc.active_layer = insert_at;
    state.history.clear();
    state.bump_stack_revision();
    state.modified = true;
}

pub fn duplicate_active_layer(state: &mut AppState) {
    let i = state.doc.active_layer;
    if i >= state.doc.layers.len() {
        return;
    }
    let mut clone = state.doc.layers[i].clone();
    if clone.name.is_empty() {
        clone.name = format!("Layer {}", i + 1);
    }
    clone.name = format!("{} copy", clone.name);
    let insert_at = i + 1;
    state.doc.layers.insert(insert_at, clone);
    state.doc.active_layer = insert_at;
    state.history.clear();
    state.bump_stack_revision();
    state.modified = true;
}

pub fn move_active_layer_up(state: &mut AppState) -> bool {
    let i = state.doc.active_layer;
    if i + 1 >= state.doc.layers.len() {
        return false;
    }
    state.doc.move_layer(i, i + 1);
    state.history.remap_layer_move(i, i + 1);
    state.bump_stack_revision();
    state.modified = true;
    true
}

pub fn move_active_layer_down(state: &mut AppState) -> bool {
    let i = state.doc.active_layer;
    if i == 0 {
        return false;
    }
    state.doc.move_layer(i, i - 1);
    state.history.remap_layer_move(i, i - 1);
    state.bump_stack_revision();
    state.modified = true;
    true
}

pub fn merge_active_down(state: &mut AppState) -> bool {
    let i = state.doc.active_layer;
    if i == 0 {
        return false;
    }
    if !state.doc.merge_down(i) {
        return false;
    }
    state.history.clear();
    state.bump_stack_revision();
    state.modified = true;
    true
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
        BlendMode::Multiply => parts.push("Mul".to_string()),
        BlendMode::Add => parts.push("Add".to_string()),
        BlendMode::Normal => {}
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;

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
}
