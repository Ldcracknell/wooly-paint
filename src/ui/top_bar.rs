//! Darkline top tab strip, inset workspace toolbar, and status HUD.

use super::theme::ThemeColors;
use super::widgets;
use crate::assets_embed::{IconAtlas, UiIcon};
use crate::settings::ColorTheme;
use crate::state::AppState;
use crate::tools::ToolKind;
use crate::ui::io::IoManager;
use std::path::PathBuf;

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
    SetTheme(ColorTheme),
    SetGpuCompositing(bool),
    SetPressureSize(bool),
    SetPressureOpacity(bool),
    SetCheckUpdatesOnLaunch(bool),
    Keybinds,
    CheckUpdates,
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

pub fn show_tab_strip(
    ui: &mut egui::Ui,
    state: &AppState,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    has_closed_tabs: bool,
    actions: &mut Vec<TopBarAction>,
) {
    let is_maximized = ui
        .ctx()
        .input(|i| i.viewport().maximized.unwrap_or(false));
    let controls_w =
        3.0 * widgets::WINDOW_CONTROL_W + 2.0 * widgets::WINDOW_CONTROL_SPACING;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let menu_btn = widgets::icon_button(ui, atlas, theme, UiIcon::Menu, false, "Menu");
        egui::Popup::menu(&menu_btn).show(|ui| {
            ui.set_min_width(220.0);
            show_app_menu(ui, state, has_closed_tabs, actions);
        });

        let tab_count = state.tabs.len();
        // Leave room for the + button and right-aligned CSD window controls.
        let tabs_width = (ui.available_width() - 36.0 - controls_w - 16.0).max(80.0);
        let drag_tab_state_id = egui::Id::unique("wooly_dragging_tab");
        let mut dragging_tab: Option<u64> = ui.data(|d| d.get_temp(drag_tab_state_id));
        let mut tab_rects: Vec<(u64, egui::Rect)> = Vec::with_capacity(tab_count);
        let scroll_out = egui::ScrollArea::horizontal()
            .id_salt("tab_strip_scroll")
            .max_width(tabs_width)
            .auto_shrink([true, true])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for (tab_pos, slot) in state.tabs.iter().enumerate() {
                        let id = slot.id;
                        let has_right = tab_pos + 1 < tab_count;
                        let title = state.tab_display_base_name(id);
                        let active = id == state.active_tab_id;
                        let modified = match slot.inactive.as_ref() {
                            Some(d) => d.modified || d.floating.is_some(),
                            None => state.modified || state.floating.is_some(),
                        };
                        let (resp, close_clicked) = widgets::tab_pill_with_tooltip(
                            ui,
                            atlas,
                            theme,
                            title,
                            || state.tab_tooltip(id),
                            active,
                            modified,
                        );
                        tab_rects.push((id, resp.rect));
                        if dragging_tab == Some(id) {
                            ui.painter().rect_stroke(
                                resp.rect,
                                egui::CornerRadius::same(6),
                                egui::Stroke::new(1.0, theme.accent),
                                egui::StrokeKind::Inside,
                            );
                        }
                        if close_clicked || resp.middle_clicked() {
                            actions.push(TopBarAction::CloseTab(id));
                        } else if tab_count > 1
                            && dragging_tab.is_none()
                            && resp.dragged_by(egui::PointerButton::Primary)
                            && ui.input(|i| match (i.pointer.press_origin(), i.pointer.interact_pos()) {
                                (Some(origin), Some(cur)) => {
                                    // Don't start a tab drag if the press originated on the close button.
                                    let close_zone_x = resp.rect.right() - 22.0;
                                    origin.x < close_zone_x && origin.distance(cur) >= 4.0
                                }
                                _ => false,
                            })
                        {
                            dragging_tab = Some(id);
                        } else if resp.clicked() {
                            actions.push(TopBarAction::SelectTab(id));
                        }
                        resp.context_menu(|ui| {
                            if ui.button("Close").clicked() {
                                actions.push(TopBarAction::CloseTab(id));
                                ui.close();
                            }
                            if ui.button("Close Others").clicked() {
                                actions.push(TopBarAction::CloseOthers(id));
                                ui.close();
                            }
                            ui.add_enabled_ui(has_right, |ui| {
                                if ui.button("Close Tabs to the Right").clicked() {
                                    actions.push(TopBarAction::CloseTabsToRight(id));
                                    ui.close();
                                }
                            });
                            if ui.button("Duplicate Tab").clicked() {
                                actions.push(TopBarAction::DuplicateTab(id));
                                ui.close();
                            }
                        });
                    }
                });
            });
        paint_horizontal_overflow_hints(ui, theme, &scroll_out, theme.bg_base);
        if let Some(from_id) = dragging_tab {
            if !state.tabs.iter().any(|t| t.id == from_id) {
                dragging_tab = None;
            } else {
                let ptr = ui.ctx().pointer_interact_pos();
                let target = ptr.and_then(|p| {
                    tab_rects
                        .iter()
                        .min_by(|(_, a), (_, b)| {
                            (p.x - a.center().x)
                                .abs()
                                .total_cmp(&(p.x - b.center().x).abs())
                        })
                        .copied()
                });
                if let Some((to_id, rect)) = target {
                    if to_id != from_id {
                        let from_pos = state.tabs.iter().position(|t| t.id == from_id);
                        let to_pos = state.tabs.iter().position(|t| t.id == to_id);
                        let indicator_x = if from_pos < to_pos {
                            rect.right() + 2.0
                        } else {
                            rect.left() - 2.0
                        };
                        ui.painter().vline(
                            indicator_x,
                            rect.y_range(),
                            egui::Stroke::new(2.0, theme.accent),
                        );
                    }
                }
                if !ui.input(|i| i.pointer.primary_down()) {
                    if let Some((to_id, _)) = target {
                        if to_id != from_id {
                            actions.push(TopBarAction::ReorderTab {
                                from: from_id,
                                to: to_id,
                            });
                        }
                    }
                    dragging_tab = None;
                }
            }
        }
        ui.data_mut(|d| {
            if let Some(id) = dragging_tab {
                d.insert_temp(drag_tab_state_id, id);
            } else {
                d.remove_temp::<u64>(drag_tab_state_id);
            }
        });
        if widgets::icon_button(ui, atlas, theme, UiIcon::Plus, false, "New tab").clicked() {
            actions.push(TopBarAction::QuickNewTab);
        }

        // Empty titlebar drag region (click+drag moves window, double-click toggles maximize).
        let drag_w = (ui.available_width() - controls_w - 4.0).max(0.0);
        if drag_w > 0.0 {
            let (_drag_rect, drag_resp) = ui.allocate_exact_size(
                egui::vec2(drag_w, widgets::WINDOW_CONTROL_H),
                egui::Sense::click_and_drag(),
            );
            if drag_resp.double_clicked() {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
            } else if drag_resp.drag_started_by(egui::PointerButton::Primary) {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = widgets::WINDOW_CONTROL_SPACING;
            if widgets::window_control_button(
                ui,
                theme,
                widgets::WindowControlKind::Close,
                is_maximized,
            )
            .clicked()
            {
                actions.push(TopBarAction::Quit);
            }
            if widgets::window_control_button(
                ui,
                theme,
                widgets::WindowControlKind::Maximize,
                is_maximized,
            )
            .clicked()
            {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
            }
            if widgets::window_control_button(
                ui,
                theme,
                widgets::WindowControlKind::Minimize,
                is_maximized,
            )
            .clicked()
            {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
        });
    });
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
    text: &str,
    action: TopBarAction,
    actions: &mut Vec<TopBarAction>,
) {
    if ui.button(text).clicked() {
        actions.push(action);
        ui.close();
    }
}

fn show_app_menu(
    ui: &mut egui::Ui,
    state: &AppState,
    has_closed_tabs: bool,
    actions: &mut Vec<TopBarAction>,
) {
    ui.menu_button("File", |ui| {
        menu_item(ui, "New", "Ctrl+N", TopBarAction::NewTab, actions);
        menu_item(ui, "Open…", "Ctrl+O", TopBarAction::Open, actions);
        ui.menu_button("Recent Files", |ui| {
            if state.recent_files.is_empty() {
                ui.add_enabled(false, egui::Button::new("No recent files"));
            } else {
                for path in &state.recent_files {
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_owned)
                        .unwrap_or_else(|| path.to_string_lossy().into_owned());
                    if ui.button(name).clicked() {
                        actions.push(TopBarAction::OpenRecent(path.clone()));
                        ui.close();
                    }
                }
                ui.separator();
                if ui.button("Clear Recent").clicked() {
                    actions.push(TopBarAction::ClearRecent);
                    ui.close();
                }
            }
        });
        ui.separator();
        menu_item(ui, "Save", "Ctrl+S", TopBarAction::Save, actions);
        menu_item(ui, "Save As…", "Ctrl+Shift+S", TopBarAction::SaveAs, actions);
        menu_item(ui, "Export…", "Ctrl+E", TopBarAction::Export, actions);
        menu_item(
            ui,
            "Close Tab",
            "Ctrl+W",
            TopBarAction::CloseTab(state.active_tab_id),
            actions,
        );
        ui.add_enabled_ui(has_closed_tabs, |ui| {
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
        menu_item(ui, "Undo", "Ctrl+Z", TopBarAction::Undo, actions);
        menu_item(ui, "Redo", "Ctrl+Shift+Z", TopBarAction::Redo, actions);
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
        menu_item(ui, "Flip Horizontal", "", TopBarAction::FlipHorizontal, actions);
        menu_item(ui, "Flip Vertical", "", TopBarAction::FlipVertical, actions);
        menu_item(ui, "Rotate 90° CW", "", TopBarAction::RotateCw, actions);
        menu_item(ui, "Rotate 90° CCW", "", TopBarAction::RotateCcw, actions);
        menu_item(ui, "Rotate 180°", "", TopBarAction::Rotate180, actions);
        ui.separator();
        let grid_label = if state.show_pixel_grid {
            "✓  Pixel Grid"
        } else {
            "    Pixel Grid"
        };
        check_button(ui, grid_label, TopBarAction::TogglePixelGrid, actions);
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
        ui.add_enabled_ui(can_delete, |ui| {
            menu_item(ui, "Delete Layer", "", TopBarAction::LayerDelete, actions);
        });
        ui.add_enabled_ui(!locked, |ui| {
            menu_item(ui, "Clear Layer", "", TopBarAction::LayerClear, actions);
        });
        ui.separator();
        let alpha_label = if alpha_locked {
            "✓  Alpha Lock"
        } else {
            "    Alpha Lock"
        };
        check_button(ui, alpha_label, TopBarAction::LayerToggleAlphaLock, actions);
        let lock_label = if locked {
            "✓  Lock Layer"
        } else {
            "    Lock Layer"
        };
        check_button(ui, lock_label, TopBarAction::LayerToggleLock, actions);
        ui.separator();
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
        ui.separator();
        ui.add_enabled_ui(!locked, |ui| {
            menu_item(
                ui,
                "Flip Layer Horizontal",
                "",
                TopBarAction::LayerFlipX,
                actions,
            );
            menu_item(
                ui,
                "Flip Layer Vertical",
                "",
                TopBarAction::LayerFlipY,
                actions,
            );
            menu_item(
                ui,
                "Rotate Layer 90° CW",
                "",
                TopBarAction::LayerRotateCw,
                actions,
            );
            menu_item(
                ui,
                "Rotate Layer 90° CCW",
                "",
                TopBarAction::LayerRotateCcw,
                actions,
            );
            menu_item(
                ui,
                "Rotate Layer 180°",
                "",
                TopBarAction::LayerRotate180,
                actions,
            );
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
    ui.menu_button("View", |ui| {
        menu_item(ui, "Zoom In", "Ctrl+=", TopBarAction::ZoomIn, actions);
        menu_item(ui, "Zoom Out", "Ctrl+-", TopBarAction::ZoomOut, actions);
        menu_item(ui, "Zoom 100%", "Ctrl+1", TopBarAction::Zoom100, actions);
        menu_item(ui, "Fit to Screen", "Ctrl+0", TopBarAction::ZoomFit, actions);
        ui.separator();
        let grid_label = if state.show_pixel_grid {
            "✓  Pixel Grid"
        } else {
            "    Pixel Grid"
        };
        check_button(ui, grid_label, TopBarAction::TogglePixelGrid, actions);
        ui.separator();
        menu_item(
            ui,
            "Toggle Color Sidebar",
            "",
            TopBarAction::ToggleSidebar,
            actions,
        );
        menu_item(
            ui,
            "Toggle Layers Panel",
            "",
            TopBarAction::ToggleLayers,
            actions,
        );
    });
    ui.menu_button("Palettes", |ui| {
        menu_item(ui, "New Palette…", "", TopBarAction::NewPalette, actions);
        menu_item(
            ui,
            "Manage Palettes…",
            "",
            TopBarAction::ManagePalettes,
            actions,
        );
        menu_item(ui, "Import Palette…", "", TopBarAction::ImportPalette, actions);
        menu_item(ui, "Export Palette…", "", TopBarAction::ExportPalette, actions);
    });
    ui.menu_button("Settings", |ui| {
        ui.menu_button("Appearance", |ui| {
            appearance_item(ui, "System", ColorTheme::System, state.color_theme, actions);
            appearance_item(ui, "Dark", ColorTheme::Dark, state.color_theme, actions);
            appearance_item(ui, "Light", ColorTheme::Light, state.color_theme, actions);
        });
        let mut enabled = state.gpu_compositing_enabled();
        if ui
            .checkbox(&mut enabled, "GPU Compositing")
            .on_hover_text(
                "Blend layers on the GPU for faster opacity and visibility changes. \
                 Uses more video memory. Unsupported documents use the CPU.",
            )
            .changed()
        {
            actions.push(TopBarAction::SetGpuCompositing(enabled));
            ui.close();
        }
        ui.menu_button("Stylus Pressure", |ui| {
            let mut p_size = state.pressure_size;
            if ui.checkbox(&mut p_size, "Size").changed() {
                actions.push(TopBarAction::SetPressureSize(p_size));
            }
            let mut p_opacity = state.pressure_opacity;
            if ui.checkbox(&mut p_opacity, "Opacity").changed() {
                actions.push(TopBarAction::SetPressureOpacity(p_opacity));
            }
        });
        menu_item(ui, "Keybinds…", "", TopBarAction::Keybinds, actions);
        let mut check_launch = state.check_updates_on_launch;
        if ui
            .checkbox(&mut check_launch, "Check for Updates on Launch")
            .changed()
        {
            actions.push(TopBarAction::SetCheckUpdatesOnLaunch(check_launch));
        }
        menu_item(ui, "Check for Updates…", "", TopBarAction::CheckUpdates, actions);
    });
}

fn appearance_item(
    ui: &mut egui::Ui,
    label: &str,
    theme: ColorTheme,
    current: ColorTheme,
    actions: &mut Vec<TopBarAction>,
) {
    let text = if current == theme {
        format!("✓  {label}")
    } else {
        format!("    {label}")
    };
    check_button(ui, &text, TopBarAction::SetTheme(theme), actions);
}

fn menu_item(
    ui: &mut egui::Ui,
    label: &str,
    shortcut: &str,
    action: TopBarAction,
    actions: &mut Vec<TopBarAction>,
) {
    let button = if shortcut.is_empty() {
        egui::Button::new(label)
    } else {
        egui::Button::new(label).shortcut_text(shortcut)
    };
    if ui.add(button).clicked() {
        actions.push(action);
        ui.close();
    }
}

fn horizontal_toolbar_scroll(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    id_salt: &str,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    let out = egui::ScrollArea::horizontal()
        .id_salt(id_salt)
        .auto_shrink([false, true])
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .show(ui, add_contents);
    paint_horizontal_overflow_hints(ui, theme, &out, theme.bg_surface);
}

fn paint_horizontal_overflow_hints<R>(
    ui: &egui::Ui,
    theme: &ThemeColors,
    out: &egui::scroll_area::ScrollAreaOutput<R>,
    bg: egui::Color32,
) {
    let rect = out.inner_rect;
    let max_offset = (out.content_size.x - rect.width()).max(0.0);
    if max_offset <= 2.0 {
        return;
    }
    let painter = ui.painter().with_clip_rect(rect);
    let fade_w = 14.0_f32.min(rect.width() * 0.25);
    let offset_x = out.state.clamped_offset().x;
    if offset_x > 1.0 {
        for (i, alpha) in [(0, 210u8), (1, 130), (2, 50)] {
            let x0 = rect.left() + i as f32 * (fade_w / 3.0);
            let x1 = x0 + fade_w / 3.0;
            painter.rect_filled(
                egui::Rect::from_min_max(egui::pos2(x0, rect.top()), egui::pos2(x1, rect.bottom())),
                0.0,
                egui::Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), alpha),
            );
        }
        painter.vline(
            rect.left() + 1.0,
            rect.y_range().shrink(4.0),
            egui::Stroke::new(1.5, theme.text_muted),
        );
    }
    if offset_x < max_offset - 1.0 {
        for (i, alpha) in [(0, 50u8), (1, 130), (2, 210)] {
            let x0 = rect.right() - fade_w + i as f32 * (fade_w / 3.0);
            let x1 = x0 + fade_w / 3.0;
            painter.rect_filled(
                egui::Rect::from_min_max(egui::pos2(x0, rect.top()), egui::pos2(x1, rect.bottom())),
                0.0,
                egui::Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), alpha),
            );
        }
        painter.vline(
            rect.right() - 1.0,
            rect.y_range().shrink(4.0),
            egui::Stroke::new(1.5, theme.text_muted),
        );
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
            if widgets::icon_button_compact(ui, atlas, theme, UiIcon::Resize, false, "Fit to screen")
                .clicked()
            {
                actions.push(TopBarAction::ZoomFit);
            }
            if widgets::icon_button_compact(ui, atlas, theme, UiIcon::Plus, false, "Zoom in")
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
            widgets::hover_tooltip(zoom_btn, "Reset zoom to 100%");
            if widgets::icon_button_compact(ui, atlas, theme, UiIcon::Minus, false, "Zoom out")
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
                "Pixel grid",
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
            history_button(ui, can_redo, UiIcon::Redo, "Redo", TopBarAction::Redo);
            history_button(ui, can_undo, UiIcon::Undo, "Undo", TopBarAction::Undo);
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
                if compact_action_button(ui, theme, "Flip H", false) {
                    actions.push(TopBarAction::FloatFlipH);
                }
                if compact_action_button(ui, theme, "Flip V", false) {
                    actions.push(TopBarAction::FloatFlipV);
                }
                if compact_action_button(ui, theme, "90° CW", false) {
                    actions.push(TopBarAction::FloatRotateCw);
                }
                if compact_action_button(ui, theme, "90° CCW", false) {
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
    if show_commit && compact_action_button(ui, theme, commit_label, true) {
        actions.push(TopBarAction::CommitActiveDraft);
    }
    if compact_action_button(ui, theme, "Cancel", false) {
        actions.push(TopBarAction::CancelActiveDraft);
    }
}

fn compact_action_button(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    label: &str,
    primary: bool,
) -> bool {
    let text_color = if primary {
        if theme.dark {
            egui::Color32::from_rgb(0x09, 0x09, 0x0b)
        } else {
            egui::Color32::WHITE
        }
    } else {
        theme.text_primary
    };
    let fill = if primary {
        theme.accent
    } else {
        theme.bg_elevated
    };
    let id = egui::Id::unique(("compact_action_button", label, primary, theme.dark));
    let text = cached_galley(ui, id, || {
        (
            label.to_owned(),
            egui::FontId::proportional(11.5),
            text_color,
        )
    });
    let btn = egui::Button::new(text)
        .fill(fill)
        .stroke(if primary {
            egui::Stroke::NONE
        } else {
            egui::Stroke::new(1.0, theme.border_subtle)
        })
        .corner_radius(egui::CornerRadius::same(5))
        .min_size(egui::vec2(0.0, 22.0));
    ui.add(btn).clicked()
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
        if compact_action_button(ui, theme, "Invert", false) {
            actions.push(TopBarAction::InvertSelection);
        }
        if compact_action_button(ui, theme, "Crop", false) {
            actions.push(TopBarAction::CropToSelection);
        }
        if compact_action_button(ui, theme, "Deselect", false) {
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
    if widgets::darkline_slider(ui, theme, &mut slider_pos, 0, 1000, 68.0).changed() {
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
    let slider = widgets::darkline_slider(ui, theme, value, min, max, 56.0);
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
    let slider = widgets::darkline_slider(ui, theme, value, min, max, 58.0);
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

fn cached_galley(
    ui: &egui::Ui,
    id: egui::Id,
    build: impl FnOnce() -> (String, egui::FontId, egui::Color32),
) -> std::sync::Arc<egui::Galley> {
    let atlas_epoch = super::theme::font_atlas_epoch(ui.ctx());
    if let Some((cached_epoch, galley)) =
        ui.data(|d| d.get_temp::<(u64, std::sync::Arc<egui::Galley>)>(id))
    {
        if cached_epoch == atlas_epoch {
            return galley;
        }
    }
    let (text, font_id, color) = build();
    let galley = ui.painter().layout_no_wrap(text, font_id, color);
    ui.data_mut(|d| d.insert_temp(id, (atlas_epoch, galley.clone())));
    galley
}

fn cached_keyed_galley<K: PartialEq + Clone + Send + Sync + 'static>(
    ui: &egui::Ui,
    id: egui::Id,
    key: K,
    build: impl FnOnce() -> (String, egui::FontId, egui::Color32),
) -> std::sync::Arc<egui::Galley> {
    let atlas_epoch = super::theme::font_atlas_epoch(ui.ctx());
    if let Some((cached_epoch, cached_key, galley)) =
        ui.data(|d| d.get_temp::<(u64, K, std::sync::Arc<egui::Galley>)>(id))
    {
        if cached_epoch == atlas_epoch && cached_key == key {
            return galley;
        }
    }
    let (text, font_id, color) = build();
    let galley = ui.painter().layout_no_wrap(text, font_id, color);
    ui.data_mut(|d| d.insert_temp(id, (atlas_epoch, key, galley.clone())));
    galley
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
    toast: Option<&str>,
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
            if let Some(msg) = toast {
                let atlas_epoch = super::theme::font_atlas_epoch(ui.ctx());
                let id = egui::Id::unique(("hud_toast", theme.dark));
                let hit = ui.data_mut(|d| {
                    let entry = d.get_temp_mut_or_insert_with(id, || {
                        (0u64, None::<String>, None::<std::sync::Arc<egui::Galley>>)
                    });
                    if entry.0 == atlas_epoch && entry.1.as_deref() == Some(msg) {
                        entry.2.clone()
                    } else {
                        None
                    }
                });
                let text = match hit {
                    Some(text) => text,
                    None => {
                        let text = ui.painter().layout_no_wrap(
                            msg.to_owned(),
                            egui::FontId::proportional(11.0),
                            theme.text_primary,
                        );
                        ui.data_mut(|d| {
                            d.insert_temp(
                                id,
                                (atlas_epoch, Some(msg.to_owned()), Some(text.clone())),
                            )
                        });
                        text
                    }
                };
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
                "✓  Pixel Grid",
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
                "✓  Pixel Grid",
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
}
