//! Darkline top tab strip, inset workspace toolbar, and status HUD.

use super::theme::ThemeColors;
use super::widgets::{self, tab_pill};
use crate::assets_embed::{IconAtlas, UiIcon};
use crate::settings::ColorTheme;
use crate::state::AppState;
use crate::tools::ToolKind;
use crate::ui::io::IoManager;
use std::path::PathBuf;

const TOOL_GROUPS: [&[ToolKind]; 4] = [
    &[ToolKind::Brush, ToolKind::Pixel, ToolKind::Eraser],
    &[ToolKind::Eyedropper, ToolKind::Fill],
    &[ToolKind::Line, ToolKind::Rect, ToolKind::Ellipse],
    &[
        ToolKind::SelectRect,
        ToolKind::MagicSelect,
        ToolKind::Move,
        ToolKind::Hand,
    ],
];

#[derive(Clone, Debug)]
pub enum TopBarAction {
    NewTab,
    QuickNewTab,
    Open,
    OpenRecent(PathBuf),
    ClearRecent,
    Save,
    SaveAs,
    CloseTab(u64),
    CloseOthers(u64),
    DuplicateTab(u64),
    Quit,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
    Deselect,
    Delete,
    ResizeCanvas,
    FlipHorizontal,
    FlipVertical,
    RotateCw,
    RotateCcw,
    Rotate180,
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
    Keybinds,
    CheckUpdates,
    SelectTab(u64),
    SwitchTool(ToolKind),
}

pub fn show_tab_strip(
    ui: &mut egui::Ui,
    state: &mut AppState,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    actions: &mut Vec<TopBarAction>,
) {
    let is_maximized = ui
        .ctx()
        .input(|i| i.viewport().maximized.unwrap_or(false));
    let controls_w = 3.0 * 34.0 + 2.0 * 2.0;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let menu_btn = widgets::icon_button(ui, atlas, theme, UiIcon::Menu, false, "Menu");
        egui::Popup::menu(&menu_btn).show(|ui| {
            ui.set_min_width(220.0);
            show_app_menu(ui, state, actions);
        });

        let ids = state.tab_ids();
        // Leave room for the + button and right-aligned CSD window controls.
        let tabs_width = (ui.available_width() - 36.0 - controls_w - 16.0).max(80.0);
        egui::ScrollArea::horizontal()
            .id_salt("tab_strip_scroll")
            .max_width(tabs_width)
            .auto_shrink([true, true])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for id in ids {
                        let title = state.tab_display_base_name(id);
                        let tooltip = state.tab_tooltip(id);
                        let active = id == state.active_tab_id;
                        let modified =
                            state.tab_modified(id).unwrap_or(false) || state.tab_has_floating(id);
                        let (resp, close_clicked) = tab_pill(
                            ui, atlas, theme, &title, &tooltip, active, modified,
                        );
                        if close_clicked || resp.middle_clicked() {
                            actions.push(TopBarAction::CloseTab(id));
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
                            if ui.button("Duplicate Tab").clicked() {
                                actions.push(TopBarAction::DuplicateTab(id));
                                ui.close();
                            }
                        });
                    }
                });
            });
        if widgets::icon_button(ui, atlas, theme, UiIcon::Plus, false, "New tab").clicked() {
            actions.push(TopBarAction::QuickNewTab);
        }

        // Empty titlebar drag region (click+drag moves window, double-click toggles maximize).
        let drag_w = (ui.available_width() - controls_w - 4.0).max(0.0);
        if drag_w > 0.0 {
            let (_drag_rect, drag_resp) =
                ui.allocate_exact_size(egui::vec2(drag_w, 26.0), egui::Sense::click_and_drag());
            if drag_resp.double_clicked() {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
            } else if drag_resp.drag_started_by(egui::PointerButton::Primary) {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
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

fn show_app_menu(ui: &mut egui::Ui, state: &AppState, actions: &mut Vec<TopBarAction>) {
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
        menu_item(
            ui,
            "Close Tab",
            "Ctrl+W",
            TopBarAction::CloseTab(state.active_tab_id),
            actions,
        );
        ui.separator();
        menu_item(ui, "Quit", "Ctrl+Q", TopBarAction::Quit, actions);
    });
    ui.menu_button("Edit", |ui| {
        menu_item(ui, "Undo", "Ctrl+Z", TopBarAction::Undo, actions);
        menu_item(ui, "Redo", "Ctrl+Shift+Z", TopBarAction::Redo, actions);
        ui.separator();
        menu_item(ui, "Cut", "Ctrl+X", TopBarAction::Cut, actions);
        menu_item(ui, "Copy", "Ctrl+C", TopBarAction::Copy, actions);
        menu_item(ui, "Paste", "Ctrl+V", TopBarAction::Paste, actions);
        ui.separator();
        menu_item(ui, "Select All", "Ctrl+A", TopBarAction::SelectAll, actions);
        menu_item(ui, "Deselect", "Ctrl+D", TopBarAction::Deselect, actions);
        menu_item(ui, "Delete", "Del", TopBarAction::Delete, actions);
    });
    ui.menu_button("Canvas", |ui| {
        menu_item(ui, "Resize Canvas…", "", TopBarAction::ResizeCanvas, actions);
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
        if ui.button(grid_label).clicked() {
            actions.push(TopBarAction::TogglePixelGrid);
            ui.close();
        }
    });
    ui.menu_button("View", |ui| {
        menu_item(ui, "Zoom In", "Ctrl+=", TopBarAction::ZoomIn, actions);
        menu_item(ui, "Zoom Out", "Ctrl+-", TopBarAction::ZoomOut, actions);
        menu_item(ui, "Zoom 100%", "Ctrl+1", TopBarAction::Zoom100, actions);
        menu_item(ui, "Fit to Screen", "Ctrl+0", TopBarAction::ZoomFit, actions);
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
        menu_item(ui, "Keybinds…", "", TopBarAction::Keybinds, actions);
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
    if ui.button(text).clicked() {
        actions.push(TopBarAction::SetTheme(theme));
        ui.close();
    }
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
    let right_w = 228.0;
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
        egui::ScrollArea::horizontal()
            .id_salt("workspace_toolbar_left")
            .auto_shrink([false, true])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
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
                            let tooltip = tool_tooltip(state, tool);
                            if widgets::icon_button_compact(
                                ui,
                                atlas,
                                theme,
                                UiIcon::Tool(tool),
                                active,
                                &tooltip,
                            )
                            .clicked()
                            {
                                actions.push(TopBarAction::SwitchTool(tool));
                            }
                        }
                    }
                    widgets::subtle_divider(ui, theme);
                    show_tool_options(ui, state, theme);
                });
            });
    });

    ui.scope_builder(egui::UiBuilder::new().max_rect(right_rect), |ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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
            let zoom_label = format!("{:.0}%", state.zoom * 100.0);
            let zoom_btn = ui.add_sized(
                egui::vec2(36.0, 20.0),
                egui::Button::new(
                    egui::RichText::new(zoom_label)
                        .monospace()
                        .size(11.5)
                        .color(theme.text_secondary),
                )
                .frame(false),
            );
            if zoom_btn.clicked() {
                actions.push(TopBarAction::Zoom100);
            }
            zoom_btn.on_hover_text("Reset zoom to 100%");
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
            ui.add_enabled_ui(can_redo, |ui| {
                if widgets::icon_button_compact(ui, atlas, theme, UiIcon::Redo, false, "Redo")
                    .clicked()
                {
                    actions.push(TopBarAction::Redo);
                }
            });
            ui.add_enabled_ui(can_undo, |ui| {
                if widgets::icon_button_compact(ui, atlas, theme, UiIcon::Undo, false, "Undo")
                    .clicked()
                {
                    actions.push(TopBarAction::Undo);
                }
            });
        });
    });
}

fn show_tool_options(ui: &mut egui::Ui, state: &mut AppState, theme: &ThemeColors) {
    ui.spacing_mut().item_spacing.x = 4.0;
    match state.tool {
        ToolKind::Brush | ToolKind::Eraser => {
            compact_label(ui, theme, "Size");
            compact_size(ui, &mut state.brush_size, 1.0, 256.0);
            ui.add_space(2.0);
            compact_label(ui, theme, "Hard");
            let mut hardness_pct = (state.brush_hardness * 100.0).round() as i32;
            if compact_pct_slider(ui, theme, &mut hardness_pct, 0, 100) {
                state.brush_hardness = (hardness_pct as f64 / 100.0).clamp(0.0, 1.0);
            }
        }
        ToolKind::Pixel => {
            compact_label(ui, theme, "Size");
            compact_size(ui, &mut state.brush_size, 1.0, 64.0);
        }
        ToolKind::Fill | ToolKind::MagicSelect => {
            compact_label(ui, theme, "Tol");
            let mut tol = state.fill_tolerance as i32;
            if compact_int_slider(ui, theme, &mut tol, 0, 255) {
                state.fill_tolerance = tol.clamp(0, 255) as u8;
            }
        }
        ToolKind::Line => {
            compact_label(ui, theme, "Size");
            compact_size(ui, &mut state.brush_size, 1.0, 256.0);
        }
        ToolKind::Rect | ToolKind::Ellipse => {
            let mut mode = if state.shape_filled { 1 } else { 0 };
            widgets::segmented_control(ui, theme, &["Outline", "Fill"], &mut mode);
            state.shape_filled = mode == 1;
            if !state.shape_filled {
                ui.add_space(2.0);
                compact_label(ui, theme, "Size");
                compact_size(ui, &mut state.brush_size, 1.0, 256.0);
            }
        }
        ToolKind::Move if state.floating.is_some() => {
            ui.label(
                egui::RichText::new("Handles · Shift snap · Enter")
                    .size(11.5)
                    .color(theme.text_muted),
            );
        }
        _ => {}
    }
}

fn compact_size(ui: &mut egui::Ui, value: &mut f64, min: f64, max: f64) {
    ui.add_sized(
        egui::vec2(38.0, 20.0),
        egui::DragValue::new(value)
            .range(min..=max)
            .speed(1.0)
            .max_decimals(0),
    );
    *value = value.clamp(min, max);
}

fn compact_pct_slider(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    value: &mut i32,
    min: i32,
    max: i32,
) -> bool {
    let slider = widgets::darkline_slider(ui, theme, value, min, max, 56.0);
    ui.label(
        egui::RichText::new(format!("{}%", *value))
            .size(11.0)
            .color(theme.text_secondary)
            .monospace(),
    );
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
    *value = (*value).clamp(min, max);
    slider.changed() || drag.changed()
}

fn compact_label(ui: &mut egui::Ui, theme: &ThemeColors, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .size(11.0)
            .color(theme.text_muted),
    );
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
        ui.label(
            egui::RichText::new(format!("{} × {} px", state.doc.width, state.doc.height))
                .size(11.0)
                .color(theme.text_secondary)
                .monospace(),
        );
        if let Some((x, y)) = cursor_doc_pos {
            ui.label(
                egui::RichText::new(format!("({:.0}, {:.0})", x.floor(), y.floor()))
                    .size(11.0)
                    .color(theme.text_muted)
                    .monospace(),
            );
        }
        if let Some(sel) = selection_size(state) {
            ui.label(
                egui::RichText::new(sel)
                    .size(11.0)
                    .color(theme.text_secondary)
                    .monospace(),
            );
        }
        let layer_idx = state.doc.active_layer.min(state.doc.layers.len().saturating_sub(1));
        if let Some(layer) = state.doc.layers.get(layer_idx) {
            let name = if layer.name.is_empty() {
                format!("Layer {}", layer_idx + 1)
            } else {
                layer.name.clone()
            };
            let warn = !layer.visible || layer.opacity <= 0.0;
            let color = if warn {
                theme.danger
            } else {
                theme.text_secondary
            };
            ui.label(egui::RichText::new(name).size(11.0).color(color));
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let hint = tool_hud_hint(state);
            ui.label(
                egui::RichText::new(hint)
                    .size(11.0)
                    .color(theme.text_muted),
            );
            if io.is_saving_tab(state.active_tab_id) {
                // The I/O worker requests a repaint on completion.
                ui.label(egui::RichText::new("Saving…").size(11.0).color(theme.text_secondary));
            }
            if let Some(msg) = toast {
                ui.label(
                    egui::RichText::new(msg)
                        .size(11.0)
                        .color(theme.text_primary),
                );
            }
        });
    });
}

fn tool_hud_hint(state: &AppState) -> String {
    let name = tool_tooltip(state, state.tool);
    match state.tool {
        ToolKind::Brush | ToolKind::Eraser | ToolKind::Pixel => {
            format!("{name} · Shift: line · Space: pan")
        }
        ToolKind::Eyedropper => format!("{name} · LMB: FG · RMB: BG"),
        ToolKind::Fill => format!("{name} · LMB: FG · RMB: BG · Tol: {}", state.fill_tolerance),
        ToolKind::Line => format!("{name} · Shift: 15° snap · Space: pan"),
        ToolKind::Rect | ToolKind::Ellipse => format!("{name} · Shift: 1:1 · Space: pan"),
        ToolKind::SelectRect => format!("{name} · Shift: 1:1 · Del: clear"),
        ToolKind::MagicSelect => format!("{name} · Click region · Del: clear"),
        ToolKind::Move => {
            if state.floating.is_some() {
                format!("{name} · Drag handles · Shift: snap · Enter: commit")
            } else {
                format!("{name} · Click selection to lift")
            }
        }
        ToolKind::Hand => format!("{name} · Drag to pan · Scroll: zoom"),
    }
}

fn selection_size(state: &AppState) -> Option<String> {
    if let Some(f) = &state.floating {
        let w = (f.w as f64 * f.scale_x.abs()).round() as i32;
        let h = (f.h as f64 * f.scale_y.abs()).round() as i32;
        return Some(format!("{w} × {h}"));
    }
    match &state.selection {
        Some(crate::selection::Selection::Rect(_, _, w, h)) => Some(format!("{w} × {h}")),
        Some(crate::selection::Selection::Region { tight_bbox, .. }) => {
            tight_bbox.map(|(_, _, w, h)| format!("{w} × {h}"))
        }
        None => None,
    }
}
