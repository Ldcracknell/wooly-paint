//! Top tab strip, inset workspace toolbar, and status HUD.

use super::theme::ThemeColors;
use super::widgets;
use crate::assets_embed::{IconAtlas, UiIcon};
use crate::state::AppState;
use crate::tools::ToolKind;
use crate::ui::io::IoManager;
use std::path::PathBuf;
use wooly_ui::chrome::{
    cached_galley, cached_keyed_galley, check_menu_item, horizontal_toolbar_scroll,
    menu_item as chrome_menu_item, recent_files_menu, show_tab_strip as chrome_show_tab_strip,
    RecentFilesAction, TabStripAction, TabStripEntry, TabStripIcons,
};

const TOOL_GROUPS: [&[ToolKind]; 5] = [
    &[ToolKind::Brush, ToolKind::Pixel, ToolKind::Eraser],
    &[ToolKind::Eyedropper, ToolKind::Fill, ToolKind::Gradient],
    &[
        ToolKind::Line,
        ToolKind::Curve,
        ToolKind::Rect,
        ToolKind::Ellipse,
        ToolKind::Polygon,
        ToolKind::Text,
    ],
    &[
        ToolKind::SelectRect,
        ToolKind::SelectEllipse,
        ToolKind::SelectLasso,
        ToolKind::MagicSelect,
    ],
    &[ToolKind::Crop, ToolKind::Move, ToolKind::Hand],
];

#[derive(Debug)]
pub enum TopBarAction {
    NewTab,
    QuickNewTab,
    Open,
    OpenRecent(PathBuf),
    ClearRecent,
    Save,
    SaveAs,
    Export,
    CloseTab(u64),
    CloseOthers(u64),
    CloseTabsToRight(u64),
    DuplicateTab(u64),
    ReopenClosedTab,
    Quit,
    Undo,
    Redo,
    Cut,
    Copy,
    CopyMerged,
    Paste,
    PasteAsNewLayer,
    SelectAll,
    Deselect,
    InvertSelection,
    Delete,
    ResizeCanvas,
    ScaleImage,
    CropToSelection,
    FlipHorizontal,
    FlipVertical,
    RotateCw,
    RotateCcw,
    Rotate180,
    LayerAdd,
    LayerDuplicate,
    LayerDelete,
    LayerClear,
    LayerMergeDown,
    LayerMergeVisible,
    LayerFlatten,
    LayerToggleAlphaLock,
    LayerToggleLock,
    LayerFlipX,
    LayerFlipY,
    LayerRotateCw,
    LayerRotateCcw,
    LayerRotate180,
    FilterInvert,
    FilterDesaturate,
    FilterBrightnessContrast,
    FilterHueSaturation,
    FilterLevels,
    FilterCurves,
    FilterGaussianBlur,
    TogglePixelGrid,
    ZoomIn,
    ZoomOut,
    Zoom100,
    ZoomFit,
    ToggleSidebar,
    ToggleLayers,
    NewPalette,
    ManagePalettes,
    ImportPalette,
    ExportPalette,
    Settings,
    Keybinds,
    About,
    SelectTab(u64),
    ReorderTab { from: u64, to: u64 },
    SwitchTool(ToolKind),
    CommitActiveDraft,
    CancelActiveDraft,
    FloatFlipH,
    FloatFlipV,
    FloatRotateCw,
    FloatRotateCcw,
}

#[derive(Clone, Copy, Debug)]
pub struct TopBarMenuFlags {
    pub has_closed_tabs: bool,
    pub sidebar_open: bool,
    pub layers_open: bool,
}

pub fn show_tab_strip(
    ui: &mut egui::Ui,
    state: &AppState,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    flags: TopBarMenuFlags,
    actions: &mut Vec<TopBarAction>,
) {
    let tab_data: Vec<(u64, String, bool, bool)> = state
        .tabs
        .iter()
        .map(|slot| {
            let id = slot.id;
            let title = state.tab_display_base_name(id);
            let active = id == state.active_tab_id;
            let modified = match slot.inactive.as_ref() {
                Some(d) => d.modified || d.floating.is_some(),
                None => state.modified || state.floating.is_some(),
            };
            (id, title, active, modified)
        })
        .collect();
    let entries: Vec<TabStripEntry<'_, u64>> = tab_data
        .iter()
        .map(|(id, title, active, modified)| TabStripEntry {
            id: *id,
            title: title.as_str(),
            active: *active,
            modified: *modified,
        })
        .collect();

    let icons = TabStripIcons {
        menu: UiIcon::Menu,
        file: UiIcon::File,
        close: UiIcon::Close,
        plus: UiIcon::Plus,
    };

    let mut strip_actions = Vec::new();
    chrome_show_tab_strip(
        ui,
        atlas,
        icons,
        theme,
        &entries,
        |id| state.tab_tooltip(id),
        |ui| show_app_menu(ui, state, flags, actions),
        &mut strip_actions,
    );

    for action in strip_actions {
        match action {
            TabStripAction::Select(id) => actions.push(TopBarAction::SelectTab(id)),
            TabStripAction::Close(id) => actions.push(TopBarAction::CloseTab(id)),
            TabStripAction::CloseOthers(id) => actions.push(TopBarAction::CloseOthers(id)),
            TabStripAction::CloseTabsToRight(id) => {
                actions.push(TopBarAction::CloseTabsToRight(id))
            }
            TabStripAction::Duplicate(id) => actions.push(TopBarAction::DuplicateTab(id)),
            TabStripAction::Reorder { from, to } => {
                actions.push(TopBarAction::ReorderTab { from, to })
            }
            TabStripAction::NewTab => actions.push(TopBarAction::QuickNewTab),
            TabStripAction::Quit => actions.push(TopBarAction::Quit),
            _ => {}
        }
    }
}

/// Enablement for Delete, Merge Down, Merge Visible, and Flatten Image.
fn layer_menu_flags(state: &AppState) -> (bool, bool, bool, bool) {
    let locked = state.active_layer_locked();
    let layer_count = state.doc.layers.len();
    let active_idx = state.doc.active_layer;
    let mut visible_count = 0usize;
    let mut visible_locked = false;
    let mut any_locked = false;
    for layer in &state.doc.layers {
        if layer.visible {
            visible_count += 1;
            visible_locked |= layer.locked;
        }
        any_locked |= layer.locked;
    }
    let below_locked = active_idx > 0
        && state
            .doc
            .layers
            .get(active_idx - 1)
            .is_some_and(|l| l.locked);
    (
        layer_count > 1 && !locked,
        active_idx > 0 && !locked && !below_locked,
        visible_count >= 2 && !visible_locked,
        layer_count > 1 && !any_locked,
    )
}

fn check_button(
    ui: &mut egui::Ui,
    checked: bool,
    label: &str,
    action: TopBarAction,
    actions: &mut Vec<TopBarAction>,
) {
    if check_menu_item(ui, checked, label, "") {
        actions.push(action);
    }
}

fn show_app_menu(
    ui: &mut egui::Ui,
    state: &AppState,
    flags: TopBarMenuFlags,
    actions: &mut Vec<TopBarAction>,
) {
    ui.menu_button("File", |ui| {
        menu_item(ui, "New…", "Ctrl+N", TopBarAction::NewTab, actions);
        menu_item(ui, "Open…", "Ctrl+O", TopBarAction::Open, actions);
        if let Some(recent_action) = recent_files_menu(ui, &state.recent_files) {
            match recent_action {
                RecentFilesAction::Open(path) => actions.push(TopBarAction::OpenRecent(path)),
                RecentFilesAction::ClearRecent => actions.push(TopBarAction::ClearRecent),
            }
        }
        ui.separator();
        menu_item(ui, "Save", "Ctrl+S", TopBarAction::Save, actions);
        menu_item(ui, "Save As…", "Ctrl+Shift+S", TopBarAction::SaveAs, actions);
        menu_item(ui, "Export…", "Ctrl+E", TopBarAction::Export, actions);
        ui.separator();
        menu_item(
            ui,
            "Close Tab",
            "Ctrl+W",
            TopBarAction::CloseTab(state.active_tab_id),
            actions,
        );
        ui.add_enabled_ui(flags.has_closed_tabs, |ui| {
            menu_item(
                ui,
                "Reopen Closed Tab",
                "Ctrl+Shift+T",
                TopBarAction::ReopenClosedTab,
                actions,
            );
        });
        ui.separator();
        menu_item(ui, "Quit", "Ctrl+Q", TopBarAction::Quit, actions);
    });
    ui.menu_button("Edit", |ui| {
        let can_undo = state.history.can_undo() || state.floating.is_some();
        let can_redo = state.history.can_redo();
        ui.add_enabled_ui(can_undo, |ui| {
            menu_item(ui, "Undo", "Ctrl+Z", TopBarAction::Undo, actions);
        });
        ui.add_enabled_ui(can_redo, |ui| {
            menu_item(ui, "Redo", "Ctrl+Shift+Z", TopBarAction::Redo, actions);
        });
        ui.separator();
        menu_item(ui, "Cut", "Ctrl+X", TopBarAction::Cut, actions);
        menu_item(ui, "Copy", "Ctrl+C", TopBarAction::Copy, actions);
        menu_item(
            ui,
            "Copy Merged",
            "Ctrl+Shift+C",
            TopBarAction::CopyMerged,
            actions,
        );
        menu_item(ui, "Paste", "Ctrl+V", TopBarAction::Paste, actions);
        menu_item(
            ui,
            "Paste as New Layer",
            "Ctrl+Shift+V",
            TopBarAction::PasteAsNewLayer,
            actions,
        );
        ui.separator();
        menu_item(ui, "Select All", "Ctrl+A", TopBarAction::SelectAll, actions);
        menu_item(ui, "Deselect", "Ctrl+D", TopBarAction::Deselect, actions);
        menu_item(
            ui,
            "Invert Selection",
            "Ctrl+Shift+I",
            TopBarAction::InvertSelection,
            actions,
        );
        menu_item(ui, "Delete", "Del", TopBarAction::Delete, actions);
    });
    ui.menu_button("Canvas", |ui| {
        menu_item(ui, "Resize Canvas…", "", TopBarAction::ResizeCanvas, actions);
        menu_item(ui, "Scale Image…", "", TopBarAction::ScaleImage, actions);
        ui.add_enabled_ui(state.selection.is_some(), |ui| {
            menu_item(
                ui,
                "Crop to Selection",
                "",
                TopBarAction::CropToSelection,
                actions,
            );
        });
        ui.separator();
        ui.menu_button("Transform", |ui| {
            menu_item(
                ui,
                "Flip Horizontal",
                "",
                TopBarAction::FlipHorizontal,
                actions,
            );
            menu_item(ui, "Flip Vertical", "", TopBarAction::FlipVertical, actions);
            ui.separator();
            menu_item(ui, "Rotate 90° CW", "", TopBarAction::RotateCw, actions);
            menu_item(ui, "Rotate 90° CCW", "", TopBarAction::RotateCcw, actions);
            menu_item(ui, "Rotate 180°", "", TopBarAction::Rotate180, actions);
        });
    });
    ui.menu_button("Layer", |ui| {
        let locked = state.active_layer_locked();
        let active_layer = state.doc.active_layer_ref();
        let alpha_locked = active_layer.is_some_and(|l| l.alpha_lock);
        let (can_delete, can_merge_down, can_merge_visible, can_flatten) =
            layer_menu_flags(state);

        menu_item(ui, "New Layer", "Ctrl+Shift+N", TopBarAction::LayerAdd, actions);
        menu_item(
            ui,
            "Duplicate Layer",
            "Ctrl+J",
            TopBarAction::LayerDuplicate,
            actions,
        );
        ui.add_enabled_ui(!locked, |ui| {
            menu_item(ui, "Clear Layer", "", TopBarAction::LayerClear, actions);
        });
        ui.add_enabled_ui(can_delete, |ui| {
            menu_item(ui, "Delete Layer", "", TopBarAction::LayerDelete, actions);
        });
        ui.separator();
        check_button(
            ui,
            alpha_locked,
            "Alpha Lock",
            TopBarAction::LayerToggleAlphaLock,
            actions,
        );
        check_button(
            ui,
            locked,
            "Lock Layer",
            TopBarAction::LayerToggleLock,
            actions,
        );
        ui.separator();
        ui.add_enabled_ui(can_merge_down || can_merge_visible || can_flatten, |ui| {
            ui.menu_button("Merge", |ui| {
                ui.add_enabled_ui(can_merge_down, |ui| {
                    menu_item(ui, "Merge Down", "", TopBarAction::LayerMergeDown, actions);
                });
                ui.add_enabled_ui(can_merge_visible, |ui| {
                    menu_item(
                        ui,
                        "Merge Visible",
                        "",
                        TopBarAction::LayerMergeVisible,
                        actions,
                    );
                });
                ui.add_enabled_ui(can_flatten, |ui| {
                    menu_item(ui, "Flatten Image", "", TopBarAction::LayerFlatten, actions);
                });
            });
        });
        ui.add_enabled_ui(!locked, |ui| {
            ui.menu_button("Transform", |ui| {
                menu_item(ui, "Flip Horizontal", "", TopBarAction::LayerFlipX, actions);
                menu_item(ui, "Flip Vertical", "", TopBarAction::LayerFlipY, actions);
                ui.separator();
                menu_item(ui, "Rotate 90° CW", "", TopBarAction::LayerRotateCw, actions);
                menu_item(
                    ui,
                    "Rotate 90° CCW",
                    "",
                    TopBarAction::LayerRotateCcw,
                    actions,
                );
                menu_item(ui, "Rotate 180°", "", TopBarAction::LayerRotate180, actions);
            });
        });
    });
    ui.menu_button("Adjustments", |ui| {
        ui.add_enabled_ui(!state.active_layer_locked(), |ui| {
            menu_item(
                ui,
                "Invert Colors",
                "Ctrl+I",
                TopBarAction::FilterInvert,
                actions,
            );
            menu_item(
                ui,
                "Black and White",
                "",
                TopBarAction::FilterDesaturate,
                actions,
            );
            ui.separator();
            menu_item(
                ui,
                "Brightness / Contrast…",
                "",
                TopBarAction::FilterBrightnessContrast,
                actions,
            );
            menu_item(
                ui,
                "Hue / Saturation…",
                "",
                TopBarAction::FilterHueSaturation,
                actions,
            );
            menu_item(
                ui,
                "Levels…",
                "Ctrl+L",
                TopBarAction::FilterLevels,
                actions,
            );
            menu_item(
                ui,
                "Curves…",
                "Ctrl+M",
                TopBarAction::FilterCurves,
                actions,
            );
            ui.separator();
            menu_item(
                ui,
                "Gaussian Blur…",
                "",
                TopBarAction::FilterGaussianBlur,
                actions,
            );
        });
    });
    ui.menu_button("Palettes", |ui| {
        menu_item(
            ui,
            "Manage Palettes…",
            "",
            TopBarAction::ManagePalettes,
            actions,
        );
        menu_item(ui, "New Palette…", "", TopBarAction::NewPalette, actions);
        ui.separator();
        menu_item(ui, "Import Palette…", "", TopBarAction::ImportPalette, actions);
        menu_item(ui, "Export Palette…", "", TopBarAction::ExportPalette, actions);
    });
    ui.menu_button("View", |ui| {
        menu_item(ui, "Zoom In", "Ctrl+=", TopBarAction::ZoomIn, actions);
        menu_item(ui, "Zoom Out", "Ctrl+-", TopBarAction::ZoomOut, actions);
        menu_item(ui, "Zoom 100%", "Ctrl+1", TopBarAction::Zoom100, actions);
        menu_item(ui, "Fit to Screen", "Ctrl+0", TopBarAction::ZoomFit, actions);
        ui.separator();
        if check_menu_item(ui, state.show_pixel_grid, "Pixel Grid", "'") {
            actions.push(TopBarAction::TogglePixelGrid);
        }
        ui.separator();
        check_button(
            ui,
            flags.sidebar_open,
            "Color Sidebar",
            TopBarAction::ToggleSidebar,
            actions,
        );
        check_button(
            ui,
            flags.layers_open,
            "Layers Panel",
            TopBarAction::ToggleLayers,
            actions,
        );
    });
    ui.separator();
    menu_item(ui, "Settings…", "Ctrl+,", TopBarAction::Settings, actions);
    menu_item(ui, "Keybinds…", "", TopBarAction::Keybinds, actions);
    menu_item(ui, "About Wooly Paint…", "", TopBarAction::About, actions);
}

fn menu_item(
    ui: &mut egui::Ui,
    label: &str,
    shortcut: &str,
    action: TopBarAction,
    actions: &mut Vec<TopBarAction>,
) {
    if chrome_menu_item(ui, label, shortcut) {
        actions.push(action);
    }
}

pub fn show_workspace_toolbar(
    ui: &mut egui::Ui,
    state: &mut AppState,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    sidebar_open: bool,
    layers_open: bool,
    actions: &mut Vec<TopBarAction>,
) {
    let full = ui.available_rect_before_wrap();
    ui.set_min_size(full.size());
    let right_w = 222.0;
    let right_rect = egui::Rect::from_min_max(
        egui::pos2((full.right() - right_w).max(full.left()), full.top()),
        full.max,
    );
    let left_rect = egui::Rect::from_min_max(
        full.min,
        egui::pos2((right_rect.left() - 6.0).max(full.left()), full.bottom()),
    );

    let can_undo = state.history.can_undo() || state.floating.is_some();
    let can_redo = state.history.can_redo();

    ui.scope_builder(egui::UiBuilder::new().max_rect(left_rect), |ui| {
        ui.set_clip_rect(left_rect);
        horizontal_toolbar_scroll(ui, theme, "workspace_toolbar_left", |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 1.5;
                if widgets::icon_button_compact(
                    ui,
                    atlas,
                    theme,
                    UiIcon::PanelLeft,
                    sidebar_open,
                    "Color sidebar",
                )
                .clicked()
                {
                    actions.push(TopBarAction::ToggleSidebar);
                }
                widgets::subtle_divider(ui, theme);
                for (group_idx, group) in TOOL_GROUPS.iter().enumerate() {
                    if group_idx > 0 {
                        widgets::subtle_divider(ui, theme);
                    }
                    for &tool in *group {
                        let active = state.tool == tool;
                        if widgets::icon_button_compact_lazy(
                            ui,
                            atlas,
                            theme,
                            UiIcon::Tool(tool),
                            active,
                            || tool_tooltip(state, tool),
                        )
                        .clicked()
                        {
                            actions.push(TopBarAction::SwitchTool(tool));
                        }
                    }
                }
            });
        });
    });

    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(right_rect)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
        |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            if widgets::icon_button_compact(
                ui,
                atlas,
                theme,
                UiIcon::Layers,
                layers_open,
                "Layers panel",
            )
            .clicked()
            {
                actions.push(TopBarAction::ToggleLayers);
            }
            widgets::subtle_divider(ui, theme);
            if widgets::icon_button_compact(
                ui,
                atlas,
                theme,
                UiIcon::Resize,
                false,
                "Fit to screen (Ctrl+0)",
            )
            .clicked()
            {
                actions.push(TopBarAction::ZoomFit);
            }
            if widgets::icon_button_compact(
                ui,
                atlas,
                theme,
                UiIcon::Plus,
                false,
                "Zoom in (Ctrl+=)",
            )
            .clicked()
            {
                actions.push(TopBarAction::ZoomIn);
            }
            let zoom_id = egui::Id::unique(("zoom_label", theme.dark));
            let zoom_text = cached_keyed_galley(ui, zoom_id, state.zoom.to_bits(), || {
                (
                    format!("{:.0}%", state.zoom * 100.0),
                    egui::FontId::monospace(11.5),
                    theme.text_secondary,
                )
            });
            let zoom_btn = ui.add_sized(
                egui::vec2(36.0, 20.0),
                egui::Button::new(zoom_text).frame(false),
            );
            if zoom_btn.clicked() {
                actions.push(TopBarAction::Zoom100);
            }
            widgets::hover_tooltip(zoom_btn, "Reset zoom to 100% (Ctrl+1)");
            if widgets::icon_button_compact(
                ui,
                atlas,
                theme,
                UiIcon::Minus,
                false,
                "Zoom out (Ctrl+-)",
            )
            .clicked()
            {
                actions.push(TopBarAction::ZoomOut);
            }
            if widgets::icon_button_compact(
                ui,
                atlas,
                theme,
                UiIcon::Grid,
                state.show_pixel_grid,
                "Pixel grid (')",
            )
            .clicked()
            {
                actions.push(TopBarAction::TogglePixelGrid);
            }
            widgets::subtle_divider(ui, theme);
            let mut history_button =
                |ui: &mut egui::Ui, enabled: bool, icon: UiIcon, label: &str, action: TopBarAction| {
                    if enabled {
                        if widgets::icon_button_compact(ui, atlas, theme, icon, false, label)
                            .clicked()
                        {
                            actions.push(action);
                        }
                    } else {
                        ui.add_enabled_ui(false, |ui| {
                            if widgets::icon_button_compact(ui, atlas, theme, icon, false, label)
                                .clicked()
                            {
                                actions.push(action);
                            }
                        });
                    }
                };
            history_button(
                ui,
                can_redo,
                UiIcon::Redo,
                "Redo (Ctrl+Shift+Z)",
                TopBarAction::Redo,
            );
            history_button(
                ui,
                can_undo,
                UiIcon::Undo,
                "Undo (Ctrl+Z)",
                TopBarAction::Undo,
            );
        },
    );
}

pub fn show_tool_options_bar(
    ui: &mut egui::Ui,
    state: &mut AppState,
    theme: &ThemeColors,
    actions: &mut Vec<TopBarAction>,
) {
    let full = ui.available_rect_before_wrap();
    ui.set_min_size(full.size());
    horizontal_toolbar_scroll(ui, theme, "workspace_tool_options", |ui| {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            show_tool_options(ui, state, theme, actions);
        });
    });
}

fn show_tool_options(
    ui: &mut egui::Ui,
    state: &mut AppState,
    theme: &ThemeColors,
    actions: &mut Vec<TopBarAction>,
) {
    use crate::text::TextAlign;
    use crate::tools::{GradientColorMode, GradientKind, ShapeFillMode};

    match state.tool {
        ToolKind::Brush => {
            compact_size_slider_field(ui, theme, &mut state.brush_size, 1.0, 256.0);
            compact_label(ui, theme, "Hard");
            let mut hardness_pct = (state.brush_hardness * 100.0).round() as i32;
            if compact_pct_slider(ui, theme, &mut hardness_pct, 0, 100) {
                state.brush_hardness = (hardness_pct as f64 / 100.0).clamp(0.0, 1.0);
            }
            compact_label(ui, theme, "Opacity");
            let mut opacity_pct = (state.brush_opacity * 100.0).round() as i32;
            if compact_pct_slider(ui, theme, &mut opacity_pct, 1, 100) {
                state.brush_opacity = (opacity_pct as f32 / 100.0).clamp(0.01, 1.0);
            }
        }
        ToolKind::Pixel => {
            compact_size_slider_field(ui, theme, &mut state.brush_size, 1.0, 64.0);
            compact_label(ui, theme, "Opacity");
            let mut opacity_pct = (state.brush_opacity * 100.0).round() as i32;
            if compact_pct_slider(ui, theme, &mut opacity_pct, 1, 100) {
                state.brush_opacity = (opacity_pct as f32 / 100.0).clamp(0.01, 1.0);
            }
        }
        ToolKind::Eraser => {
            let mut mode = usize::from(state.eraser_pixel_mode);
            if widgets::segmented_control(ui, theme, &["Smooth", "Pixel"], &mut mode).changed() {
                state.eraser_pixel_mode = mode == 1;
            }
            let max_size = if state.eraser_pixel_mode { 64.0 } else { 256.0 };
            compact_size_slider_field(ui, theme, &mut state.brush_size, 1.0, max_size);
            if !state.eraser_pixel_mode {
                compact_label(ui, theme, "Hard");
                let mut hardness_pct = (state.brush_hardness * 100.0).round() as i32;
                if compact_pct_slider(ui, theme, &mut hardness_pct, 0, 100) {
                    state.brush_hardness = (hardness_pct as f64 / 100.0).clamp(0.0, 1.0);
                }
            }
            compact_label(ui, theme, "Opacity");
            let mut opacity_pct = (state.eraser_opacity * 100.0).round() as i32;
            if compact_pct_slider(ui, theme, &mut opacity_pct, 1, 100) {
                state.eraser_opacity = (opacity_pct as f32 / 100.0).clamp(0.01, 1.0);
            }
        }
        ToolKind::Eyedropper => {
            compact_label(ui, theme, "Sample");
            let mut mode = if state.eyedropper_sample_all_layers { 0 } else { 1 };
            if widgets::segmented_control(ui, theme, &["Merged", "Active Layer"], &mut mode)
                .changed()
            {
                state.eyedropper_sample_all_layers = mode == 0;
            }
        }
        ToolKind::Fill => {
            show_tolerance_controls(ui, theme, state);
        }
        ToolKind::Gradient => {
            let mut kind = match state.gradient_kind {
                GradientKind::Linear => 0,
                GradientKind::Radial => 1,
            };
            if widgets::segmented_control(ui, theme, &["Linear", "Radial"], &mut kind).changed() {
                state.gradient_kind = if kind == 1 {
                    GradientKind::Radial
                } else {
                    GradientKind::Linear
                };
            }
            let mut mode = match state.gradient_mode {
                GradientColorMode::FgToBg => 0,
                GradientColorMode::FgToTransparent => 1,
            };
            if widgets::segmented_control(ui, theme, &["FG → BG", "FG → Clear"], &mut mode)
                .changed()
            {
                state.gradient_mode = if mode == 1 {
                    GradientColorMode::FgToTransparent
                } else {
                    GradientColorMode::FgToBg
                };
            }
        }
        ToolKind::Line => {
            compact_size_field(ui, theme, &mut state.brush_size, 1.0, 256.0);
            ui.checkbox(&mut state.shape_anti_alias, "Anti-alias");
        }
        ToolKind::Curve => {
            compact_size_field(ui, theme, &mut state.brush_size, 1.0, 256.0);
            ui.checkbox(&mut state.shape_anti_alias, "Anti-alias");
            if state.curve_draft.is_some() {
                widgets::subtle_divider(ui, theme);
                draft_action_buttons(ui, theme, actions, "Commit", true);
            }
        }
        ToolKind::Rect | ToolKind::Ellipse | ToolKind::Polygon => {
            let mut mode = match state.shape_fill_mode {
                ShapeFillMode::Outline => 0,
                ShapeFillMode::Fill => 1,
                ShapeFillMode::FillAndOutline => 2,
            };
            if widgets::segmented_control(ui, theme, &["Outline", "Fill", "Both"], &mut mode)
                .changed()
            {
                state.shape_fill_mode = match mode {
                    1 => ShapeFillMode::Fill,
                    2 => ShapeFillMode::FillAndOutline,
                    _ => ShapeFillMode::Outline,
                };
            }
            if state.shape_fill_mode != ShapeFillMode::Fill {
                compact_size_field(ui, theme, &mut state.brush_size, 1.0, 256.0);
            }
            ui.checkbox(&mut state.shape_anti_alias, "Anti-alias");
            if state.tool == ToolKind::Polygon {
                if let Some(draft) = &state.polygon_draft {
                    if !draft.points.is_empty() {
                        widgets::subtle_divider(ui, theme);
                        draft_action_buttons(ui, theme, actions, "Commit", draft.points.len() >= 3);
                    }
                }
            }
        }
        ToolKind::Text => {
            let font_names = crate::text::available_font_names();
            egui::ComboBox::from_id_salt("text_font_combo")
                .width(140.0)
                .selected_text(state.text_style.font_name.as_str())
                .show_ui(ui, |ui| {
                    for name in font_names {
                        let selected = state.text_style.font_name == *name;
                        if ui.selectable_label(selected, name.as_str()).clicked() {
                            state.text_style.font_name = name.clone();
                        }
                    }
                });
            let mut sz = state.text_style.size_px as f64;
            compact_size_field(ui, theme, &mut sz, 6.0, 256.0);
            state.text_style.size_px = sz as f32;
            if ui
                .selectable_label(state.text_style.bold, egui::RichText::new("B").strong())
                .on_hover_text("Bold")
                .clicked()
            {
                state.text_style.bold = !state.text_style.bold;
            }
            ui.checkbox(&mut state.text_style.anti_alias, "AA")
                .on_hover_text("Anti-alias text");
            let mut align = match state.text_style.align {
                TextAlign::Left => 0,
                TextAlign::Center => 1,
                TextAlign::Right => 2,
            };
            if widgets::segmented_control(ui, theme, &["L", "C", "R"], &mut align).changed() {
                state.text_style.align = match align {
                    1 => TextAlign::Center,
                    2 => TextAlign::Right,
                    _ => TextAlign::Left,
                };
            }
            if state.text_draft.is_some() {
                widgets::subtle_divider(ui, theme);
                draft_action_buttons(ui, theme, actions, "Commit", true);
            }
        }
        ToolKind::SelectRect | ToolKind::SelectEllipse | ToolKind::SelectLasso => {
            show_selection_op_control(ui, theme, &mut state.selection_op);
            show_active_selection_actions(ui, theme, state, actions);
        }
        ToolKind::MagicSelect => {
            show_tolerance_controls(ui, theme, state);
            show_selection_op_control(ui, theme, &mut state.selection_op);
            show_active_selection_actions(ui, theme, state, actions);
        }
        ToolKind::Crop => {
            if let Some(d) = state.crop_draft {
                ui.label(
                    egui::RichText::new(format!("{} × {} px", d.w.max(0), d.h.max(0)))
                        .monospace()
                        .size(11.5)
                        .color(theme.text_secondary),
                );
                draft_action_buttons(ui, theme, actions, "Apply Crop", true);
            } else {
                compact_hint(ui, theme, "Drag on canvas to set crop area · Enter: apply");
            }
        }
        ToolKind::Move => {
            if state.floating.is_some() {
                if widgets::toolbar_action_button(ui, theme, "Flip H", false) {
                    actions.push(TopBarAction::FloatFlipH);
                }
                if widgets::toolbar_action_button(ui, theme, "Flip V", false) {
                    actions.push(TopBarAction::FloatFlipV);
                }
                if widgets::toolbar_action_button(ui, theme, "90° CW", false) {
                    actions.push(TopBarAction::FloatRotateCw);
                }
                if widgets::toolbar_action_button(ui, theme, "90° CCW", false) {
                    actions.push(TopBarAction::FloatRotateCcw);
                }
                widgets::subtle_divider(ui, theme);
                draft_action_buttons(ui, theme, actions, "Commit", true);
            } else {
                compact_hint(
                    ui,
                    theme,
                    "Drag to lift layer or selection · Shift: 15° rotate / lock aspect · Arrows: nudge",
                );
            }
        }
        ToolKind::Hand => {
            compact_hint(ui, theme, "Drag to pan · Scroll or pinch to zoom · Space: temporary pan");
        }
    }
}

fn show_selection_op_control(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    op: &mut crate::selection::SelectionOp,
) {
    use crate::selection::SelectionOp;
    compact_label(ui, theme, "Mode");
    let mut mode = match *op {
        SelectionOp::Replace => 0,
        SelectionOp::Add => 1,
        SelectionOp::Subtract => 2,
        SelectionOp::Intersect => 3,
    };
    if widgets::segmented_control(ui, theme, &["New", "Add", "Sub", "Int"], &mut mode).changed() {
        *op = match mode {
            1 => SelectionOp::Add,
            2 => SelectionOp::Subtract,
            3 => SelectionOp::Intersect,
            _ => SelectionOp::Replace,
        };
    }
}

fn show_tolerance_controls(ui: &mut egui::Ui, theme: &ThemeColors, state: &mut AppState) {
    compact_label(ui, theme, "Tol");
    let mut tol = state.fill_tolerance as i32;
    if compact_int_slider(ui, theme, &mut tol, 0, 255) {
        state.fill_tolerance = tol.clamp(0, 255) as u8;
    }
    ui.checkbox(&mut state.fill_contiguous, "Contiguous");
    ui.checkbox(&mut state.fill_sample_all_layers, "All Layers");
}

fn draft_action_buttons(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    actions: &mut Vec<TopBarAction>,
    commit_label: &str,
    show_commit: bool,
) {
    if show_commit && widgets::toolbar_action_button(ui, theme, commit_label, true) {
        actions.push(TopBarAction::CommitActiveDraft);
    }
    if widgets::toolbar_action_button(ui, theme, "Cancel", false) {
        actions.push(TopBarAction::CancelActiveDraft);
    }
}

const WHEEL_POINTS_PER_STEP: f64 = 15.0;
const WHEEL_LINES_PER_PAGE: f64 = 5.0;

fn consume_vertical_wheel_steps(ui: &egui::Ui, id: egui::Id, active: bool) -> i32 {
    let accum_id = id.with("wheel_accum");
    if !active {
        if ui.data(|d| d.get_temp::<f64>(accum_id)).is_some() {
            ui.data_mut(|d| d.remove_temp::<f64>(accum_id));
        }
        return 0;
    }

    let delta_notches: f64 = ui.input(|i| {
        i.events
            .iter()
            .filter_map(|event| match event {
                egui::Event::MouseWheel {
                    unit,
                    delta,
                    phase,
                    modifiers,
                    ..
                } if *phase != egui::TouchPhase::End
                    && *phase != egui::TouchPhase::Cancel
                    && !modifiers.ctrl
                    && !modifiers.command
                    && !modifiers.mac_cmd
                    && !modifiers.alt
                    && !modifiers.shift
                    && delta.y != 0.0 =>
                {
                    let dy = delta.y as f64;
                    Some(match unit {
                        egui::MouseWheelUnit::Line => dy,
                        egui::MouseWheelUnit::Point => dy / WHEEL_POINTS_PER_STEP,
                        egui::MouseWheelUnit::Page => dy * WHEEL_LINES_PER_PAGE,
                    })
                }
                _ => None,
            })
            .sum()
    });

    // Clear vertical delta while hovered so the parent horizontal ScrollArea does not
    // consume vertical wheel events (including smoothed tail frames).
    ui.input_mut(|i| {
        i.smooth_scroll_delta.y = 0.0;
    });

    if delta_notches == 0.0 {
        return 0;
    }

    let prev = ui.data(|d| d.get_temp::<f64>(accum_id)).unwrap_or(0.0);
    let base = if prev != 0.0 && prev.is_sign_positive() != delta_notches.is_sign_positive() {
        0.0
    } else {
        prev
    };
    let total = base + delta_notches;
    let steps = if total > 0.0 {
        (total + 1e-9).floor() as i32
    } else {
        (total - 1e-9).ceil() as i32
    };
    let rem = if steps != 0 && (total - steps as f64).abs() < 1e-9 {
        0.0
    } else {
        total - steps as f64
    };
    ui.data_mut(|d| d.insert_temp(accum_id, rem));
    steps
}

fn show_active_selection_actions(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    state: &AppState,
    actions: &mut Vec<TopBarAction>,
) {
    if state.selection.is_some() {
        widgets::subtle_divider(ui, theme);
        if widgets::toolbar_action_button(ui, theme, "Invert", false) {
            actions.push(TopBarAction::InvertSelection);
        }
        if widgets::toolbar_action_button(ui, theme, "Crop", false) {
            actions.push(TopBarAction::CropToSelection);
        }
        if widgets::toolbar_action_button(ui, theme, "Deselect", false) {
            actions.push(TopBarAction::Deselect);
        }
    }
}

fn compact_hint(ui: &mut egui::Ui, theme: &ThemeColors, text: &'static str) {
    let id = egui::Id::unique(("compact_hint", text, theme.dark));
    let galley = cached_galley(ui, id, || {
        (
            text.to_owned(),
            egui::FontId::proportional(11.0),
            theme.text_muted,
        )
    });
    ui.label(galley);
}

fn compact_size_slider_field(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    value: &mut f64,
    min: f64,
    max: f64,
) {
    compact_label(ui, theme, "Size");
    // Quadratic mapping gives fine 1px control at small sizes while reaching max smoothly.
    let clamped = value.clamp(min, max);
    let span = (max - min).max(1.0);
    let t = ((clamped - min) / span).clamp(0.0, 1.0).sqrt();
    let mut slider_pos = (t * 1000.0).round() as i32;
    if widgets::slider(ui, theme, &mut slider_pos, 0, 1000, 68.0).changed() {
        let nt = (slider_pos as f64 / 1000.0).clamp(0.0, 1.0);
        *value = (min + nt * nt * span).round().clamp(min, max);
    }
    compact_size(ui, value, min, max);
}

fn compact_size_field(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    value: &mut f64,
    min: f64,
    max: f64,
) {
    compact_label(ui, theme, "Size");
    compact_size(ui, value, min, max);
}

fn compact_size(ui: &mut egui::Ui, value: &mut f64, min: f64, max: f64) {
    let mut shown = value.clamp(min, max);
    let resp = ui.add_sized(
        egui::vec2(38.0, 20.0),
        egui::DragValue::new(&mut shown)
            .range(min..=max)
            .speed(1.0)
            .max_decimals(0),
    );
    let mut changed = resp.changed();
    let steps = consume_vertical_wheel_steps(ui, resp.id, resp.hovered() && !resp.dragged());
    if steps != 0 {
        let next = (shown + steps as f64).round().clamp(min, max);
        if (next - shown).abs() > f64::EPSILON {
            shown = next;
            changed = true;
            ui.ctx().request_repaint();
        }
    }
    if changed {
        *value = shown;
    }
}

fn compact_pct_slider(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    value: &mut i32,
    min: i32,
    max: i32,
) -> bool {
    let slider = widgets::slider(ui, theme, value, min, max, 56.0);
    let id = egui::Id::unique(("compact_pct_slider", *value, theme.dark));
    let text = cached_galley(ui, id, || {
        (
            format!("{}%", *value),
            egui::FontId::monospace(11.0),
            theme.text_secondary,
        )
    });
    ui.label(text);
    slider.changed()
}

fn compact_int_slider(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    value: &mut i32,
    min: i32,
    max: i32,
) -> bool {
    let slider = widgets::slider(ui, theme, value, min, max, 58.0);
    let drag = ui.add_sized(
        egui::vec2(32.0, 20.0),
        egui::DragValue::new(value)
            .range(min..=max)
            .speed(1.0)
            .max_decimals(0),
    );
    slider.changed() || drag.changed()
}

fn compact_label(ui: &mut egui::Ui, theme: &ThemeColors, text: &str) {
    let id = egui::Id::unique(("compact_label", text, theme.dark));
    let galley = cached_galley(ui, id, || {
        (
            text.to_owned(),
            egui::FontId::proportional(11.0),
            theme.text_muted,
        )
    });
    ui.label(galley);
}

fn tool_tooltip(state: &AppState, tool: ToolKind) -> String {
    let key = state
        .tool_keybinds
        .iter()
        .find(|(t, _)| *t == tool)
        .and_then(|(_, k)| *k);
    match key {
        Some(ch) => format!("{} ({})", tool.display_name(), ch.to_ascii_uppercase()),
        None => tool.display_name().to_string(),
    }
}

pub fn show_status_hud(
    ui: &mut egui::Ui,
    state: &AppState,
    io: &IoManager,
    theme: &ThemeColors,
    cursor_doc_pos: Option<(f64, f64)>,
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let doc_id = egui::Id::unique(("hud_doc", theme.dark));
        let doc_text = cached_keyed_galley(
            ui,
            doc_id,
            (state.doc.width, state.doc.height),
            || {
                (
                    format!("{} × {} px", state.doc.width, state.doc.height),
                    egui::FontId::monospace(11.0),
                    theme.text_secondary,
                )
            },
        );
        ui.label(doc_text);
        if let Some((sw, sh)) = selection_size(state) {
            let id = egui::Id::unique(("hud_sel", theme.dark));
            let text = cached_keyed_galley(ui, id, (sw, sh), || {
                (
                    format!("{sw} × {sh}"),
                    egui::FontId::monospace(11.0),
                    theme.text_secondary,
                )
            });
            ui.label(text);
        }
        let layer_idx = state.doc.active_layer.min(state.doc.layers.len().saturating_sub(1));
        if let Some(layer) = state.doc.layers.get(layer_idx) {
            let warn = !layer.visible || layer.opacity <= 0.0;
            let color = if warn {
                theme.danger
            } else {
                theme.text_secondary
            };
            let atlas_epoch = super::theme::font_atlas_epoch(ui.ctx());
            let id = egui::Id::unique(("hud_layer", theme.dark));
            let hit = ui.data_mut(|d| {
                let entry = d.get_temp_mut_or_insert_with(id, || {
                    (
                        0u64,
                        (usize::MAX, String::new(), false),
                        None::<std::sync::Arc<egui::Galley>>,
                    )
                });
                if entry.0 == atlas_epoch
                    && entry.1 .0 == layer_idx
                    && entry.1 .2 == warn
                    && entry.1 .1 == layer.name
                {
                    entry.2.clone()
                } else {
                    None
                }
            });
            let text = match hit {
                Some(text) => text,
                None => {
                    let name = if layer.name.is_empty() {
                        format!("Layer {}", layer_idx + 1)
                    } else {
                        layer.name.clone()
                    };
                    let key = (layer_idx, name.clone(), warn);
                    let text = ui.painter().layout_no_wrap(
                        name,
                        egui::FontId::proportional(11.0),
                        color,
                    );
                    ui.data_mut(|d| d.insert_temp(id, (atlas_epoch, key, Some(text.clone()))));
                    text
                }
            };
            ui.label(text);
            if layer.locked {
                let id = egui::Id::unique(("hud_locked", theme.dark));
                let text = cached_galley(ui, id, || {
                    (
                        "[Locked]".to_owned(),
                        egui::FontId::proportional(11.0),
                        theme.danger,
                    )
                });
                ui.label(text);
            }
            if layer.alpha_lock {
                let id = egui::Id::unique(("hud_alpha", theme.dark));
                let text = cached_galley(ui, id, || {
                    (
                        "[α]".to_owned(),
                        egui::FontId::proportional(11.0),
                        theme.text_muted,
                    )
                });
                ui.label(text);
            }
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let coords_key = cursor_doc_pos.map(|(x, y)| (x.floor() as i64, y.floor() as i64));
            let coords_id = egui::Id::unique(("hud_coords", theme.dark));
            let coords = cached_keyed_galley(ui, coords_id, coords_key, || {
                let coords = match coords_key {
                    Some((x, y)) => format!("({x}, {y})"),
                    None => "(—, —)".to_owned(),
                };
                (
                    coords,
                    egui::FontId::monospace(11.0),
                    theme.text_muted,
                )
            });
            ui.label(coords);
            if io.is_saving_tab(state.active_tab_id) {
                // The I/O worker requests a repaint on completion.
                let id = egui::Id::unique(("hud_saving", theme.dark));
                let text = cached_galley(ui, id, || {
                    (
                        "Saving…".to_owned(),
                        egui::FontId::proportional(11.0),
                        theme.text_secondary,
                    )
                });
                ui.label(text);
            }
        });
    });
}

fn selection_size(state: &AppState) -> Option<(i32, i32)> {
    if let Some(f) = &state.floating {
        let w = (f.w as f64 * f.scale_x.abs()).round() as i32;
        let h = (f.h as f64 * f.scale_y.abs()).round() as i32;
        return Some((w, h));
    }
    match &state.selection {
        Some(crate::selection::Selection::Rect(_, _, w, h)) => Some((*w, *h)),
        Some(crate::selection::Selection::Region { tight_bbox, .. }) => {
            tight_bbox.map(|(_, _, w, h)| (w, h))
        }
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets_embed::IconAtlas;
    use crate::state::AppState;
    use crate::ui::theme::ThemeColors;
    use egui::{
        Event, Modifiers, MouseWheelSource, MouseWheelUnit, Pos2, RawInput, Rect, Role, TouchPhase,
        Vec2,
    };

    fn raw_input(screen_rect: Rect, time: f64, events: Vec<Event>) -> RawInput {
        RawInput {
            screen_rect: Some(screen_rect),
            time: Some(time),
            predicted_dt: 1.0 / 60.0,
            events,
            ..Default::default()
        }
    }

    fn spin_button_rect_from_output(out: &egui::FullOutput) -> Rect {
        let update = out
            .platform_output
            .accesskit_update
            .as_ref()
            .expect("accesskit update");
        let (_id, node) = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::SpinButton)
            .expect("size SpinButton node");
        let b = node.bounds().expect("SpinButton bounds");
        Rect::from_min_max(
            Pos2::new(b.x0 as f32, b.y0 as f32),
            Pos2::new(b.x1 as f32, b.y1 as f32),
        )
    }

    struct ToolbarHarness {
        ctx: egui::Context,
        state: AppState,
        atlas: IconAtlas,
        theme: ThemeColors,
        time: f64,
        screen_rect: Rect,
        pointer_pos: Option<Pos2>,
        remaining_smooth_delta: Vec2,
    }

    impl ToolbarHarness {
        fn new(tool: ToolKind, brush_size: f64, width: f32) -> Self {
            let ctx = egui::Context::default();
            let mut state = AppState::new();
            state.tool = tool;
            state.brush_size = brush_size;
            Self {
                ctx,
                state,
                atlas: IconAtlas::new(),
                theme: ThemeColors::dark(),
                time: 0.0,
                screen_rect: Rect::from_min_size(Pos2::ZERO, egui::vec2(width, 70.0)),
                pointer_pos: None,
                remaining_smooth_delta: Vec2::ZERO,
            }
        }

        fn step(&mut self, mut events: Vec<Event>) -> egui::FullOutput {
            self.time += 1.0 / 60.0;
            if let Some(pos) = self.pointer_pos {
                events.insert(0, Event::PointerMoved(pos));
            }
            let input = raw_input(self.screen_rect, self.time, events);
            let mut actions = Vec::new();
            let mut remaining = Vec2::ZERO;
            let mut output = self.ctx.run_ui(input, |ui| {
                ui.vertical(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(self.screen_rect.width(), 36.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            show_workspace_toolbar(
                                ui,
                                &mut self.state,
                                &mut self.atlas,
                                &self.theme,
                                true,
                                true,
                                &mut actions,
                            );
                        },
                    );
                    ui.allocate_ui_with_layout(
                        egui::vec2(self.screen_rect.width(), 30.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            show_tool_options_bar(
                                ui,
                                &mut self.state,
                                &self.theme,
                                &mut actions,
                            );
                        },
                    );
                });
                remaining = ui.input(|i| i.smooth_scroll_delta);
            });
            output.textures_delta.clear();
            self.remaining_smooth_delta = remaining;
            output
        }

        fn spin_button_rect(&mut self) -> Rect {
            self.ctx.enable_accesskit();
            let output = self.step(Vec::new());
            spin_button_rect_from_output(&output)
        }

        fn hover(&mut self, pos: Pos2) {
            self.pointer_pos = Some(pos);
            self.step(Vec::new());
        }

        fn wheel(&mut self, unit: MouseWheelUnit, delta: Vec2, modifiers: Modifiers) {
            let source = match unit {
                MouseWheelUnit::Point => MouseWheelSource::Trackpad,
                _ => MouseWheelSource::Wheel,
            };
            self.step(vec![Event::MouseWheel {
                unit,
                delta,
                phase: TouchPhase::Move,
                source,
                modifiers,
            }]);
        }
    }

    #[test]
    fn scroll_line_changes_brush_size_once_and_ignores_smoothing_tail() {
        let mut h = ToolbarHarness::new(ToolKind::Brush, 8.0, 1280.0);
        let rect = h.spin_button_rect();
        h.hover(rect.center());

        h.wheel(MouseWheelUnit::Line, egui::vec2(0.0, 1.0), Modifiers::NONE);
        assert_eq!(h.state.brush_size, 9.0);
        assert_eq!(h.remaining_smooth_delta.y, 0.0);

        for _ in 0..10 {
            h.step(Vec::new());
            assert_eq!(h.state.brush_size, 9.0);
            assert_eq!(h.remaining_smooth_delta.y, 0.0);
        }

        h.wheel(MouseWheelUnit::Line, egui::vec2(0.0, -1.0), Modifiers::NONE);
        assert_eq!(h.state.brush_size, 8.0);
        for _ in 0..10 {
            h.step(Vec::new());
            assert_eq!(h.state.brush_size, 8.0);
        }
    }

    #[test]
    fn scroll_clamps_to_brush_and_pixel_bounds() {
        let mut brush = ToolbarHarness::new(ToolKind::Brush, 255.0, 1280.0);
        let rect = brush.spin_button_rect();
        brush.hover(rect.center());
        brush.wheel(MouseWheelUnit::Line, egui::vec2(0.0, 5.0), Modifiers::NONE);
        assert_eq!(brush.state.brush_size, 256.0);

        brush.state.tool = ToolKind::Pixel;
        brush.state.brush_size = 63.0;
        let rect = brush.spin_button_rect();
        brush.hover(rect.center());
        brush.wheel(MouseWheelUnit::Line, egui::vec2(0.0, 5.0), Modifiers::NONE);
        assert_eq!(brush.state.brush_size, 64.0);

        brush.state.brush_size = 2.0;
        brush.wheel(MouseWheelUnit::Line, egui::vec2(0.0, -5.0), Modifiers::NONE);
        assert_eq!(brush.state.brush_size, 1.0);
    }

    #[test]
    fn trackpad_point_deltas_accumulate_and_reset_on_reversal() {
        let mut h = ToolbarHarness::new(ToolKind::Brush, 8.0, 1280.0);
        let rect = h.spin_button_rect();
        h.hover(rect.center());

        h.wheel(MouseWheelUnit::Point, egui::vec2(0.0, 5.0), Modifiers::NONE);
        assert_eq!(h.state.brush_size, 8.0);
        h.wheel(MouseWheelUnit::Point, egui::vec2(0.0, 5.0), Modifiers::NONE);
        assert_eq!(h.state.brush_size, 8.0);
        h.wheel(MouseWheelUnit::Point, egui::vec2(0.0, 5.0), Modifiers::NONE);
        assert_eq!(h.state.brush_size, 9.0);

        // Build partial positive remainder (+10/15), then reverse (-10/15): remainder resets,
        // so it must not step down until a full -15 is accumulated in the new direction.
        h.wheel(MouseWheelUnit::Point, egui::vec2(0.0, 10.0), Modifiers::NONE);
        assert_eq!(h.state.brush_size, 9.0);
        h.wheel(MouseWheelUnit::Point, egui::vec2(0.0, -10.0), Modifiers::NONE);
        assert_eq!(h.state.brush_size, 9.0);
        h.wheel(MouseWheelUnit::Point, egui::vec2(0.0, -5.0), Modifiers::NONE);
        assert_eq!(h.state.brush_size, 8.0);
    }

    #[test]
    fn scroll_ignored_when_not_hovered_or_with_modifiers() {
        let mut h = ToolbarHarness::new(ToolKind::Brush, 8.0, 1280.0);
        let rect = h.spin_button_rect();

        h.hover(egui::pos2(rect.right() + 60.0, rect.center().y));
        h.wheel(MouseWheelUnit::Line, egui::vec2(0.0, 2.0), Modifiers::NONE);
        assert_eq!(h.state.brush_size, 8.0);

        h.hover(rect.center());
        for mods in [Modifiers::SHIFT, Modifiers::CTRL, Modifiers::COMMAND] {
            h.wheel(MouseWheelUnit::Line, egui::vec2(0.0, 2.0), mods);
            assert_eq!(h.state.brush_size, 8.0);
        }
    }

    #[test]
    fn vertical_wheel_over_size_box_does_not_scroll_horizontal_toolbar() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        ctx.all_styles_mut(|s| s.always_scroll_the_only_direction = true);
        let mut value = 8.0;
        let mut time = 0.0;
        let screen_rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(100.0, 32.0));

        let mut run = |events: Vec<Event>| -> (egui::FullOutput, Vec2, f64) {
            time += 1.0 / 60.0;
            let input = raw_input(screen_rect, time, events);
            let mut offset = Vec2::ZERO;
            let mut out = ctx.run_ui(input, |ui| {
                let res = egui::ScrollArea::horizontal()
                    .id_salt("test_narrow_toolbar")
                    .auto_shrink([false, true])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            compact_size(ui, &mut value, 1.0, 256.0);
                            ui.add_space(200.0);
                            ui.label("overflow");
                        });
                    });
                offset = res.state.clamped_offset();
            });
            out.textures_delta.clear();
            (out, offset, value)
        };

        let _ = run(Vec::new());
        let (out, _, _) = run(Vec::new());
        let center = spin_button_rect_from_output(&out).center();

        let _ = run(vec![Event::PointerMoved(center)]);
        let (_, offset_after_wheel, val_after_wheel) = run(vec![
            Event::PointerMoved(center),
            Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                delta: egui::vec2(0.0, -2.0),
                phase: TouchPhase::Move,
                source: MouseWheelSource::Wheel,
                modifiers: Modifiers::NONE,
            },
        ]);
        assert_eq!(val_after_wheel, 6.0);
        assert_eq!(offset_after_wheel.x, 0.0);

        for _ in 0..10 {
            let (_, offset, val) = run(vec![Event::PointerMoved(center)]);
            assert_eq!(offset.x, 0.0);
            assert_eq!(val, 6.0);
        }

        // Positive control: outside the size box, vertical wheel still scrolls the toolbar horizontally.
        let outside = Pos2::new(75.0, center.y);
        let _ = run(vec![Event::PointerMoved(outside)]);
        let (_, mut outside_offset, outside_val) = run(vec![
            Event::PointerMoved(outside),
            Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                delta: egui::vec2(0.0, -2.0),
                phase: TouchPhase::Move,
                source: MouseWheelSource::Wheel,
                modifiers: Modifiers::NONE,
            },
        ]);
        for _ in 0..5 {
            let (_, offset, val) = run(vec![Event::PointerMoved(outside)]);
            outside_offset = offset;
            assert_eq!(val, 6.0);
        }
        assert!(outside_offset.x > 0.0, "expected horizontal scroll, got {outside_offset:?}");
        assert_eq!(outside_val, 6.0);
        assert_eq!(value, 6.0);
    }

    #[test]
    fn tool_options_bar_renders_for_all_tools() {
        let mut h = ToolbarHarness::new(ToolKind::Brush, 8.0, 1280.0);
        for tool in ToolKind::ALL {
            h.state.tool = tool;
            h.state.crop_draft = if tool == ToolKind::Crop {
                Some(crate::state::CropDraft {
                    x: 0,
                    y: 0,
                    w: 100,
                    h: 80,
                    drag: None,
                })
            } else {
                None
            };
            let _ = h.step(Vec::new());
            let _ = h.step(Vec::new());
        }
    }

    #[test]
    fn check_button_pushes_action_on_click() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(200.0, 60.0));
        let mut actions = Vec::new();
        let mut button_rect = Rect::NOTHING;
        let mut out = ctx.run_ui(raw_input(screen, 0.0, Vec::new()), |ui| {
            check_button(
                ui,
                true,
                "Pixel Grid",
                TopBarAction::TogglePixelGrid,
                &mut actions,
            );
            button_rect = ui.min_rect();
        });
        out.textures_delta.clear();
        assert!(actions.is_empty());
        let pos = button_rect.center();
        let events = vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ];
        let mut out = ctx.run_ui(raw_input(screen, 1.0, events), |ui| {
            check_button(
                ui,
                true,
                "Pixel Grid",
                TopBarAction::TogglePixelGrid,
                &mut actions,
            );
        });
        out.textures_delta.clear();
        assert!(matches!(
            actions.as_slice(),
            [TopBarAction::TogglePixelGrid]
        ));
    }

    #[test]
    fn layer_menu_flags_disable_locked_and_single_layer_operations() {
        let mut state = AppState::new();
        state.doc = crate::document::Document::new(8, 8);
        state.doc.add_layer();
        state.doc.add_layer();
        state.doc.active_layer = 1;
        assert_eq!(layer_menu_flags(&state), (true, true, true, true));

        state.doc.layers[1].locked = true;
        assert_eq!(layer_menu_flags(&state), (false, false, false, false));

        state.doc.layers[1].locked = false;
        state.doc.layers[0].locked = true;
        assert_eq!(layer_menu_flags(&state), (true, false, false, false));

        state.doc.layers[0].locked = false;
        state.doc.layers[2].locked = true;
        assert_eq!(layer_menu_flags(&state), (true, true, false, false));

        state.doc.layers[2].visible = false;
        assert_eq!(layer_menu_flags(&state), (true, true, true, false));

        state.doc.layers[2].locked = false;
        assert_eq!(layer_menu_flags(&state), (true, true, true, true));

        let mut single = AppState::new();
        single.doc = crate::document::Document::new(8, 8);
        assert_eq!(layer_menu_flags(&single), (false, false, false, false));
    }

    #[test]
    fn compact_size_does_not_clamp_shared_value_on_render() {
        let ctx = egui::Context::default();
        let mut value = 200.0;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(200.0, 40.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            compact_size(ui, &mut value, 1.0, 64.0);
        });
        out.textures_delta.clear();
        assert_eq!(value, 200.0);
    }

    #[test]
    fn app_menu_and_toolbar_suite_consistency() {
        use egui_kittest::kittest::{NodeT, Queryable};
        let mut state = AppState::new();
        state.doc = crate::document::Document::new(8, 8);
        state.doc.add_layer();
        state.doc.active_layer = 1;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(900.0, 600.0))
            .with_accessibility_check(false)
            .with_context_setup(|ctx| {
                crate::assets_embed::install_fonts(ctx);
            })
            .build_ui_state(
                |ui, (state, actions): &mut (AppState, Vec<TopBarAction>)| {
                    show_app_menu(
                        ui,
                        state,
                        TopBarMenuFlags {
                            has_closed_tabs: false,
                            sidebar_open: true,
                            layers_open: false,
                        },
                        actions,
                    );
                },
                (state, Vec::new()),
            );
        harness.step();

        // Domain menu Palettes precedes View, and there is no nested Settings submenu.
        let palettes_y = harness.get_by_label("Palettes").rect().top();
        let view_y = harness.get_by_label("View").rect().top();
        assert!(
            palettes_y < view_y,
            "Palettes ({palettes_y}) should precede View ({view_y})"
        );
        assert!(harness.query_by_label("Settings").is_none());

        // File -> New… has ellipsis.
        harness.get_by_label("File").click();
        harness.run_steps(2);
        harness.get_by_label("New… Ctrl+N");
        harness.key_press(egui::Key::Escape);
        harness.run_steps(2);

        // Edit -> Undo/Redo disabled when history is empty.
        harness.get_by_label("Edit").click();
        harness.run_steps(2);
        assert!(harness
            .get_by_label("Undo Ctrl+Z")
            .accesskit_node()
            .is_disabled());
        assert!(harness
            .get_by_label("Redo Ctrl+Shift+Z")
            .accesskit_node()
            .is_disabled());
        harness.key_press(egui::Key::Escape);
        harness.run_steps(2);

        // Canvas -> no duplicate Pixel Grid; Transform submenu emits canvas transforms.
        harness.get_by_label("Canvas").click();
        harness.run_steps(2);
        assert!(harness.query_by_label("Pixel Grid").is_none());
        harness.get_by_label("Transform").click();
        harness.run_steps(2);
        harness.get_by_label("Flip Horizontal");
        harness.get_by_label("Flip Vertical");
        harness.get_by_label("Rotate 90° CW").click();
        harness.run_steps(2);
        let actions_out = std::mem::take(&mut harness.state_mut().1);
        assert!(actions_out
            .iter()
            .any(|a| matches!(a, TopBarAction::RotateCw)));

        // Layer -> compact width (< 260px), checkable Alpha Lock & Lock Layer,
        // and nested Merge / Transform submenus.
        harness.get_by_label("Layer").click();
        harness.run_steps(2);
        let new_layer_rect = harness.get_by_label("New Layer Ctrl+Shift+N").rect();
        let alpha_lock = harness.get_by_label("Alpha Lock");
        assert_eq!(alpha_lock.accesskit_node().role(), Role::MenuItemCheckBox);
        let lock_layer = harness.get_by_label("Lock Layer");
        assert_eq!(lock_layer.accesskit_node().role(), Role::MenuItemCheckBox);
        let layer_menu_w = new_layer_rect
            .width()
            .max(alpha_lock.rect().width())
            .max(lock_layer.rect().width());
        assert!(
            layer_menu_w < 260.0,
            "Layer submenu width must stay compact (< 260px), got {layer_menu_w}"
        );
        harness.get_by_label("Merge").click();
        harness.run_steps(2);
        harness.get_by_label("Merge Visible");
        harness.get_by_label("Flatten Image");
        harness.get_by_label("Merge Down").click();
        harness.run_steps(2);
        let actions_out = std::mem::take(&mut harness.state_mut().1);
        assert!(actions_out
            .iter()
            .any(|a| matches!(a, TopBarAction::LayerMergeDown)));

        harness.get_by_label("Layer").click();
        harness.run_steps(2);
        harness.get_by_label("Transform").click();
        harness.run_steps(2);
        harness.get_by_label("Flip Horizontal");
        harness.get_by_label("Flip Vertical");
        harness.get_by_label("Rotate 90° CCW");
        harness.get_by_label("Rotate 180°");
        harness.get_by_label("Rotate 90° CW").click();
        harness.run_steps(2);
        let actions_out = std::mem::take(&mut harness.state_mut().1);
        assert!(actions_out
            .iter()
            .any(|a| matches!(a, TopBarAction::LayerRotateCw)));

        // Palettes menu contains Manage, New, Import, Export.
        harness.get_by_label("Palettes").click();
        harness.run_steps(2);
        harness.get_by_label("New Palette…");
        harness.get_by_label("Import Palette…");
        harness.get_by_label("Export Palette…");
        harness.get_by_label("Manage Palettes…").click();
        harness.run_steps(2);
        let actions_out = std::mem::take(&mut harness.state_mut().1);
        assert!(actions_out
            .iter()
            .any(|a| matches!(a, TopBarAction::ManagePalettes)));

        // View menu keeps compact width (< 260px) and exposes checkable items.
        harness.get_by_label("View").click();
        harness.run_steps(2);
        let zoom_rect = harness.get_by_label("Fit to Screen Ctrl+0").rect();
        let pixel_grid = harness.get_by_label("Pixel Grid");
        let color_sb = harness.get_by_label("Color Sidebar");
        assert_eq!(color_sb.accesskit_node().role(), Role::MenuItemCheckBox);
        assert_eq!(
            color_sb.accesskit_node().toggled(),
            Some(egui::accesskit::Toggled::True)
        );
        let layers_p = harness.get_by_label("Layers Panel");
        assert_eq!(layers_p.accesskit_node().role(), Role::MenuItemCheckBox);
        assert_eq!(
            layers_p.accesskit_node().toggled(),
            Some(egui::accesskit::Toggled::False)
        );
        let view_menu_w = zoom_rect
            .width()
            .max(pixel_grid.rect().width())
            .max(color_sb.rect().width())
            .max(layers_p.rect().width());
        assert!(
            view_menu_w < 260.0,
            "View submenu width must stay compact (< 260px), got {view_menu_w}"
        );
        harness.key_press(egui::Key::Escape);
        harness.run_steps(2);

        // Bottom app section: direct Settings…, Keybinds…, About Wooly Paint… items.
        harness.get_by_label("Settings… Ctrl+,").click();
        harness.run_steps(2);
        let actions_out = std::mem::take(&mut harness.state_mut().1);
        assert!(actions_out
            .iter()
            .any(|a| matches!(a, TopBarAction::Settings)));

        harness.get_by_label("Keybinds…").click();
        harness.run_steps(2);
        let actions_out = std::mem::take(&mut harness.state_mut().1);
        assert!(actions_out
            .iter()
            .any(|a| matches!(a, TopBarAction::Keybinds)));

        harness.get_by_label("About Wooly Paint…").click();
        harness.run_steps(2);
        let actions_out = std::mem::take(&mut harness.state_mut().1);
        assert!(actions_out.iter().any(|a| matches!(a, TopBarAction::About)));
    }
}
