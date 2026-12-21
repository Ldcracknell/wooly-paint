//! egui application shell: Darkline layout skeleton around [`AppState`].

pub mod canvas;
mod theme;
mod widgets;

pub use theme::{apply_theme, ThemeColors};
#[allow(unused_imports)]
pub use widgets::{
    hairline_frame, icon_button, labeled_icon_button, section_label, segmented_control, stepper_f64,
    stepper_i32, tab_pill, workspace_card_frame,
};

use crate::assets_embed::{install_fonts, IconAtlas, UiIcon};
use crate::settings::{self, ColorTheme};
use crate::state::AppState;
use crate::tools::ToolKind;
use std::path::PathBuf;

const TOOLS: [ToolKind; 12] = [
    ToolKind::Brush,
    ToolKind::Pixel,
    ToolKind::Eraser,
    ToolKind::Eyedropper,
    ToolKind::Fill,
    ToolKind::Line,
    ToolKind::Rect,
    ToolKind::Ellipse,
    ToolKind::SelectRect,
    ToolKind::MagicSelect,
    ToolKind::Move,
    ToolKind::Hand,
];

pub struct WoolyApp {
    pub state: AppState,
    canvas: canvas::CanvasViewState,
    atlas: IconAtlas,
    theme: ThemeColors,
    layers_open: bool,
    sidebar_open: bool,
    pending_open_paths: Vec<PathBuf>,
    theme_applied: bool,
}

impl WoolyApp {
    pub fn new(cc: &eframe::CreationContext<'_>, open_paths: Vec<PathBuf>) -> Self {
        install_fonts(&cc.egui_ctx);
        let mut state = AppState::new();
        settings::load_into(&mut state);
        let theme = resolve_theme(&cc.egui_ctx, state.color_theme);
        apply_theme(&cc.egui_ctx, &theme);
        Self {
            state,
            canvas: canvas::CanvasViewState::new(),
            atlas: IconAtlas::new(),
            theme,
            layers_open: true,
            sidebar_open: true,
            pending_open_paths: open_paths,
            theme_applied: true,
        }
    }

    /// Construct without an eframe window, for `egui_kittest`.
    pub fn new_for_test(state: AppState) -> Self {
        let theme = ThemeColors::dark();
        Self {
            state,
            canvas: canvas::CanvasViewState::new(),
            atlas: IconAtlas::new(),
            theme,
            layers_open: true,
            sidebar_open: true,
            pending_open_paths: Vec::new(),
            theme_applied: false,
        }
    }

    fn sync_theme(&mut self, ctx: &egui::Context) {
        let next = resolve_theme(ctx, self.state.color_theme);
        if !self.theme_applied
            || next.dark != self.theme.dark
            || next.bg_base != self.theme.bg_base
        {
            self.theme = next;
            apply_theme(ctx, &self.theme);
            self.theme_applied = true;
        }
    }
}

fn resolve_theme(ctx: &egui::Context, pref: ColorTheme) -> ThemeColors {
    match pref {
        ColorTheme::Light => ThemeColors::light(),
        ColorTheme::Dark => ThemeColors::dark(),
        ColorTheme::System => {
            if ctx.system_theme() == Some(egui::Theme::Light) {
                ThemeColors::light()
            } else {
                ThemeColors::dark()
            }
        }
    }
}

impl eframe::App for WoolyApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.sync_theme(ui.ctx());
        let theme = self.theme;

        egui::Panel::top("tab_strip")
            .exact_size(36.0)
            .frame(
                egui::Frame::new()
                    .fill(theme.bg_base)
                    .inner_margin(egui::Margin::symmetric(8, 4)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    widgets::icon_button(
                        ui,
                        &mut self.atlas,
                        &theme,
                        UiIcon::Menu,
                        false,
                        "Menu",
                    );
                    let ids = self.state.tab_ids();
                    for id in ids {
                        let title = self.state.tab_display_base_name(id);
                        let active = id == self.state.active_tab_id;
                        let modified = self.state.tab_modified(id).unwrap_or(false);
                        let resp = widgets::tab_pill(
                            ui,
                            &mut self.atlas,
                            &theme,
                            &title,
                            active,
                            modified,
                        );
                        if resp.clicked() {
                            canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
                            if self.state.switch_to_tab(id) {
                                self.canvas.invalidate_textures();
                            }
                        }
                    }
                    if widgets::icon_button(
                        ui,
                        &mut self.atlas,
                        &theme,
                        UiIcon::Plus,
                        false,
                        "New tab",
                    )
                    .clicked()
                    {
                        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
                        self.state.add_tab(
                            crate::document::Document::new(800, 600),
                            false,
                            false,
                            true,
                        );
                        self.canvas.invalidate_textures();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if widgets::icon_button(
                            ui,
                            &mut self.atlas,
                            &theme,
                            UiIcon::Layers,
                            self.layers_open,
                            "Layers",
                        )
                        .clicked()
                        {
                            self.layers_open = !self.layers_open;
                        }
                    });
                });
            });

        if self.sidebar_open {
            egui::Panel::left("sidebar")
                .default_size(212.0)
                .frame(
                    egui::Frame::new()
                        .fill(theme.bg_base)
                        .inner_margin(egui::Margin::same(8)),
                )
                .show(ui, |ui| {
                    widgets::section_label(ui, &theme, "TOOLS");
                    ui.add_space(4.0);
                    egui::Grid::new("tool_grid")
                        .num_columns(4)
                        .spacing(egui::vec2(4.0, 4.0))
                        .show(ui, |ui| {
                            for (i, tool) in TOOLS.iter().copied().enumerate() {
                                let active = self.state.tool == tool;
                                if widgets::icon_button(
                                    ui,
                                    &mut self.atlas,
                                    &theme,
                                    UiIcon::Tool(tool),
                                    active,
                                    tool.display_name(),
                                )
                                .clicked()
                                {
                                    canvas::CanvasViewState::switch_tool(&mut self.state, tool);
                                }
                                if i % 4 == 3 {
                                    ui.end_row();
                                }
                            }
                        });
                    ui.add_space(12.0);
                    widgets::section_label(ui, &theme, "COLOR");
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let fg = egui::Color32::from_rgba_unmultiplied(
                            self.state.fg[0],
                            self.state.fg[1],
                            self.state.fg[2],
                            self.state.fg[3],
                        );
                        let bg = egui::Color32::from_rgba_unmultiplied(
                            self.state.bg[0],
                            self.state.bg[1],
                            self.state.bg[2],
                            self.state.bg[3],
                        );
                        let (fg_rect, _) =
                            ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::hover());
                        ui.painter().rect_filled(fg_rect, 4.0, fg);
                        let (bg_rect, _) =
                            ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::hover());
                        ui.painter().rect_filled(bg_rect, 4.0, bg);
                    });
                    ui.add_space(12.0);
                    widgets::section_label(ui, &theme, "BRUSH");
                    widgets::stepper_f64(
                        ui,
                        &mut self.atlas,
                        &theme,
                        &mut self.state.brush_size,
                        1.0,
                        1.0,
                        256.0,
                    );
                });
        }

        if self.layers_open {
            egui::Panel::right("layers")
                .default_size(220.0)
                .frame(
                    egui::Frame::new()
                        .fill(theme.bg_base)
                        .inner_margin(egui::Margin::same(8)),
                )
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        widgets::section_label(ui, &theme, "LAYERS");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let _ = widgets::icon_button(
                                ui,
                                &mut self.atlas,
                                &theme,
                                UiIcon::Plus,
                                false,
                                "Add layer",
                            );
                        });
                    });
                    ui.add_space(6.0);
                    // Top of the list is the top of the stack (highest index).
                    for i in (0..self.state.doc.layers.len()).rev() {
                        let layer = &self.state.doc.layers[i];
                        let active = i == self.state.doc.active_layer;
                        let name = if layer.name.is_empty() {
                            format!("Layer {}", i + 1)
                        } else {
                            layer.name.clone()
                        };
                        widgets::hairline_frame(&theme).show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let eye = if layer.visible {
                                    UiIcon::Eye
                                } else {
                                    UiIcon::EyeOff
                                };
                                let _ = widgets::icon_button(
                                    ui,
                                    &mut self.atlas,
                                    &theme,
                                    eye,
                                    false,
                                    "Visibility",
                                );
                                let label = if active {
                                    egui::RichText::new(name).color(theme.text_primary)
                                } else {
                                    egui::RichText::new(name).color(theme.text_secondary)
                                };
                                if ui.selectable_label(active, label).clicked() {
                                    self.state.doc.active_layer = i;
                                }
                            });
                        });
                        ui.add_space(4.0);
                    }
                });
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme.bg_base)
                    .inner_margin(egui::Margin::same(8)),
            )
            .show(ui, |ui| {
                widgets::workspace_card_frame(&theme).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        widgets::labeled_icon_button(
                            ui,
                            &mut self.atlas,
                            &theme,
                            UiIcon::Undo,
                            "Undo",
                            false,
                        );
                        widgets::labeled_icon_button(
                            ui,
                            &mut self.atlas,
                            &theme,
                            UiIcon::Redo,
                            "Redo",
                            false,
                        );
                        ui.separator();
                        if widgets::icon_button(
                            ui,
                            &mut self.atlas,
                            &theme,
                            UiIcon::ZoomOut,
                            false,
                            "Zoom out",
                        )
                        .clicked()
                        {
                            canvas::CanvasViewState::zoom_step(
                                &mut self.state,
                                self.canvas.last_viewport_rect,
                                1.0 / 1.25,
                            );
                        }
                        ui.label(
                            egui::RichText::new(format!("{:.0}%", self.state.zoom * 100.0))
                                .color(theme.text_secondary)
                                .monospace(),
                        );
                        if widgets::icon_button(
                            ui,
                            &mut self.atlas,
                            &theme,
                            UiIcon::ZoomIn,
                            false,
                            "Zoom in",
                        )
                        .clicked()
                        {
                            canvas::CanvasViewState::zoom_step(
                                &mut self.state,
                                self.canvas.last_viewport_rect,
                                1.25,
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if widgets::icon_button(
                                ui,
                                &mut self.atlas,
                                &theme,
                                UiIcon::PanelLeft,
                                self.sidebar_open,
                                "Sidebar",
                            )
                            .clicked()
                            {
                                self.sidebar_open = !self.sidebar_open;
                            }
                        });
                    });
                    ui.add_space(6.0);
                    let space_held = ui.input(|i| i.key_down(egui::Key::Space));
                    let _outcome = self.canvas.show_canvas(
                        ui,
                        &mut self.state,
                        &mut self.atlas,
                        &theme,
                        false,
                        space_held,
                    );
                });
            });

        let _ = &self.pending_open_paths;
    }

    fn on_exit(&mut self) {
        settings::persist(&self.state);
    }
}
