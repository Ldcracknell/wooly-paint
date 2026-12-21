//! egui application shell: Darkline layout around [`AppState`].

pub mod canvas;
pub mod color_panel;
pub mod dialogs;
mod gpu;
pub mod io;
pub mod layers_panel;
mod theme;
pub mod top_bar;
mod widgets;

pub use theme::{apply_theme, ThemeColors};

use crate::assets_embed::{install_fonts, IconAtlas};
use crate::document::{straight_to_premul, Document};
use crate::palette::parse_palette_text;
use crate::selection::Selection;
use crate::settings::{self, ColorTheme};
use crate::state::{AppState, FloatingSelection};
use crate::tools::{copy_rect, copy_region_selection, ToolKind};
use crate::updater::{self, UpdateApplyResult, UpdateCheckResult};
use color_panel::{ColorPanelAction, ColorPanelState};
use dialogs::{
    resize_document_with_anchor, CanvasFillMode, DialogOutcome, ModalDialog, ResizeAnchor,
    UpdateDialogState,
};
use io::{
    clone_tab_doc_with_floating_committed, copy_premul_to_clipboard, initial_dialog_dir,
    paste_premul_from_clipboard, IoEvent, IoManager,
};
use layers_panel::{execute_delete_layer, LayersAction, LayersPanelState};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use top_bar::TopBarAction;

const TOAST_SECS: f32 = 2.4;

pub struct WoolyApp {
    pub state: AppState,
    atlas: IconAtlas,
    theme: ThemeColors,
    canvas: canvas::CanvasViewState,
    color_panel: ColorPanelState,
    layers_panel: LayersPanelState,
    io: IoManager,
    modal: Option<ModalDialog>,
    layers_open: bool,
    sidebar_open: bool,
    pending_open_paths: Vec<PathBuf>,
    toast: Option<(String, Instant)>,
    allow_close: bool,
    pending_close_after_update: bool,
    theme_applied: bool,
    cursor_doc_pos: Option<(f64, f64)>,
}

impl WoolyApp {
    pub fn new(cc: &eframe::CreationContext<'_>, open_paths: Vec<PathBuf>) -> Self {
        install_fonts(&cc.egui_ctx);
        let mut state = AppState::new();
        settings::load_into(&mut state);
        state.gpu_compositing_override = match std::env::var("WOOLY_PAINT_GPU").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        };
        let theme = resolve_theme(&cc.egui_ctx, state.color_theme);
        apply_theme(&cc.egui_ctx, &theme);
        Self::from_parts(state, theme, open_paths, true)
    }

    /// Construct without an eframe window, for `egui_kittest`.
    #[cfg(test)]
    pub fn new_for_test(state: AppState) -> Self {
        let theme = match state.color_theme {
            ColorTheme::Light => ThemeColors::light(),
            _ => ThemeColors::dark(),
        };
        Self::from_parts(state, theme, Vec::new(), false)
    }

    fn from_parts(
        state: AppState,
        theme: ThemeColors,
        open_paths: Vec<PathBuf>,
        theme_applied: bool,
    ) -> Self {
        Self {
            state,
            atlas: IconAtlas::new(),
            theme,
            canvas: canvas::CanvasViewState::new(),
            color_panel: ColorPanelState::new(),
            layers_panel: LayersPanelState::new(),
            io: IoManager::new(),
            modal: None,
            layers_open: true,
            sidebar_open: true,
            pending_open_paths: open_paths,
            toast: None,
            allow_close: false,
            pending_close_after_update: false,
            theme_applied,
            cursor_doc_pos: None,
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

    fn show_toast(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), Instant::now()));
    }

    fn active_toast(&self) -> Option<&str> {
        self.toast.as_ref().and_then(|(msg, at)| {
            if at.elapsed() < Duration::from_secs_f32(TOAST_SECS) {
                Some(msg.as_str())
            } else {
                None
            }
        })
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.sync_theme(&ctx);
        self.expire_toast();
        self.open_pending_paths(&ctx);
        self.handle_dropped_files(&ctx);
        self.handle_window_close(&ctx);
        self.poll_io(&ctx);

        let shortcuts_blocked =
            self.modal.is_some() || ctx.egui_wants_keyboard_input();
        if !shortcuts_blocked {
            self.handle_shortcuts(&ctx);
        }
        self.handle_csd_resize(&ctx, self.modal.is_some());

        let theme = self.theme;
        let mut actions = Vec::new();

        egui::Panel::top("tab_strip")
            .exact_size(38.0)
            .frame(
                egui::Frame::new()
                    .fill(theme.bg_base)
                    .inner_margin(egui::Margin::symmetric(8, 5)),
            )
            .show(ui, |ui| {
                top_bar::show_tab_strip(
                    ui,
                    &mut self.state,
                    &mut self.atlas,
                    &theme,
                    &mut actions,
                );
            });

        if self.sidebar_open {
            egui::Panel::left("sidebar")
                .resizable(false)
                .exact_size(236.0)
                .frame(
                    egui::Frame::new()
                        .fill(theme.bg_base)
                        .inner_margin(egui::Margin::same(8)),
                )
                .show(ui, |ui| {
                    match self.color_panel.show_color_panel(
                        ui,
                        &mut self.state,
                        &mut self.atlas,
                        &theme,
                    ) {
                        ColorPanelAction::None => {}
                        ColorPanelAction::OpenNewPaletteDialog => {
                            self.modal = Some(ModalDialog::NewPalette {
                                name: String::new(),
                                error: None,
                                focus_requested: false,
                            });
                        }
                        ColorPanelAction::OpenManagePalettesDialog => {
                            self.open_manage_palettes();
                        }
                        ColorPanelAction::PersistSettings => settings::persist(&self.state),
                    }
                });
        }

        if self.layers_open {
            egui::Panel::right("layers")
                .resizable(false)
                .exact_size(228.0)
                .frame(
                    egui::Frame::new()
                        .fill(theme.bg_base)
                        .inner_margin(egui::Margin::same(8)),
                )
                .show(ui, |ui| {
                    match self.layers_panel.show_layers_panel(
                        ui,
                        &mut self.state,
                        &mut self.atlas,
                        &theme,
                    ) {
                        LayersAction::None => {}
                        LayersAction::CommitFloatingFirst => {
                            canvas::CanvasViewState::commit_floating(&mut self.state);
                        }
                        LayersAction::RequestDeleteLayer {
                            tab_id,
                            layer_idx,
                            layer_name,
                        } => {
                            self.modal = Some(ModalDialog::DeleteLayerConfirm {
                                owner_tab_id: tab_id,
                                layer_idx,
                                layer_name,
                            });
                        }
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
                    ui.set_min_size(ui.available_size());
                    let card = ui.max_rect();
                    let toolbar_h = 40.0;
                    let hud_h = 24.0;
                    let toolbar_rect = egui::Rect::from_min_max(
                        card.min,
                        egui::pos2(card.right(), card.top() + toolbar_h),
                    );
                    let hud_rect = egui::Rect::from_min_max(
                        egui::pos2(card.left(), card.bottom() - hud_h),
                        card.max,
                    );
                    let canvas_rect = egui::Rect::from_min_max(
                        egui::pos2(card.left(), toolbar_rect.bottom() + 1.0),
                        egui::pos2(card.right(), hud_rect.top() - 1.0),
                    );

                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .max_rect(toolbar_rect.shrink2(egui::vec2(8.0, 4.0))),
                        |ui| {
                            ui.horizontal_centered(|ui| {
                                top_bar::show_workspace_toolbar(
                                    ui,
                                    &mut self.state,
                                    &mut self.atlas,
                                    &theme,
                                    self.sidebar_open,
                                    self.layers_open,
                                    &mut actions,
                                );
                            });
                        },
                    );
                    ui.painter().hline(
                        card.x_range(),
                        toolbar_rect.bottom(),
                        egui::Stroke::new(1.0, theme.border_subtle),
                    );

                    ui.scope_builder(egui::UiBuilder::new().max_rect(canvas_rect), |ui| {
                        ui.painter()
                            .rect_filled(canvas_rect, 0.0, theme.canvas_well);
                        let space_held = ui.input(|i| i.key_down(egui::Key::Space));
                        let outcome = self.canvas.show_canvas(
                            ui,
                            &mut self.state,
                            &mut self.atlas,
                            &theme,
                            self.modal.is_some(),
                            space_held,
                        );
                        self.cursor_doc_pos = outcome.cursor_doc_pos;
                        if outcome.hidden_layer_paint_warning {
                            self.show_toast("Layer is hidden");
                        }
                        if outcome.color_picked.is_some() || outcome.recent_color_used.is_some() {
                            self.color_panel.sync_from_state(&self.state);
                        }
                    });

                    ui.painter().hline(
                        card.x_range(),
                        hud_rect.top(),
                        egui::Stroke::new(1.0, theme.border_subtle),
                    );
                    ui.scope_builder(
                        egui::UiBuilder::new().max_rect(hud_rect.shrink2(egui::vec2(8.0, 2.0))),
                        |ui| {
                            ui.horizontal_centered(|ui| {
                                let toast = self.active_toast().map(str::to_owned);
                                top_bar::show_status_hud(
                                    ui,
                                    &self.state,
                                    &self.io,
                                    &theme,
                                    self.cursor_doc_pos,
                                    toast.as_deref(),
                                );
                            });
                        },
                    );
                });
            });

        for action in actions {
            self.handle_top_bar_action(&ctx, action);
        }

        if let Some(modal) = self.modal.as_mut() {
            let outcome = dialogs::show_modal_dialog(
                &ctx,
                modal,
                &mut self.state,
                &mut self.atlas,
                &theme,
            );
            self.handle_dialog_outcome(&ctx, outcome);
        }

        if let Some((_, at)) = self.toast.as_ref() {
            ctx.request_repaint_after(Duration::from_secs_f32(TOAST_SECS).saturating_sub(at.elapsed()));
        }
        if !ctx.input(|i| i.viewport().maximized.unwrap_or(false)) {
            let border = ctx.content_rect();
            ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("csd_window_border"),
            ))
            .rect_stroke(
                border,
                egui::CornerRadius::ZERO,
                egui::Stroke::new(1.0, theme.border_subtle),
                egui::StrokeKind::Inside,
            );
        }

    }

    fn handle_csd_resize(&self, ctx: &egui::Context, modal_open: bool) {
        if modal_open
            || ctx.input(|i| i.viewport().maximized.unwrap_or(false))
            || self.state.brush_stroke_in_progress
            || self.state.active_drag_tool.is_some()
        {
            return;
        }
        let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
            return;
        };
        let rect = ctx.content_rect();
        if !rect.is_positive() {
            return;
        }
        const EDGE: f32 = 5.0;
        const TOP_EDGE: f32 = 3.0;
        let left = (pos.x - rect.left()).abs() <= EDGE;
        let right = (rect.right() - pos.x).abs() <= EDGE;
        let top = (pos.y - rect.top()).abs() <= TOP_EDGE;
        let bottom = (rect.bottom() - pos.y).abs() <= EDGE;

        let dir = match (left, right, top, bottom) {
            (true, false, true, false) => Some((egui::ResizeDirection::NorthWest, egui::CursorIcon::ResizeNwSe)),
            (false, true, true, false) => Some((egui::ResizeDirection::NorthEast, egui::CursorIcon::ResizeNeSw)),
            (true, false, false, true) => Some((egui::ResizeDirection::SouthWest, egui::CursorIcon::ResizeNeSw)),
            (false, true, false, true) => Some((egui::ResizeDirection::SouthEast, egui::CursorIcon::ResizeNwSe)),
            (true, false, false, false) => Some((egui::ResizeDirection::West, egui::CursorIcon::ResizeHorizontal)),
            (false, true, false, false) => Some((egui::ResizeDirection::East, egui::CursorIcon::ResizeHorizontal)),
            (false, false, true, false) => Some((egui::ResizeDirection::North, egui::CursorIcon::ResizeVertical)),
            (false, false, false, true) => Some((egui::ResizeDirection::South, egui::CursorIcon::ResizeVertical)),
            _ => None,
        };
        if let Some((resize_dir, cursor)) = dir {
            if !ctx.egui_is_using_pointer() {
                ctx.set_cursor_icon(cursor);
                if ctx.input(|i| i.pointer.primary_pressed()) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(resize_dir));
                }
            }
        }
    }

    fn expire_toast(&mut self) {
        if let Some((_, at)) = &self.toast {
            if at.elapsed() >= Duration::from_secs_f32(TOAST_SECS) {
                self.toast = None;
            }
        }
    }

    fn open_pending_paths(&mut self, ctx: &egui::Context) {
        if self.pending_open_paths.is_empty() {
            return;
        }
        let paths = std::mem::take(&mut self.pending_open_paths);
        for path in paths {
            self.io.spawn_load_file(ctx.clone(), path);
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        for file in dropped {
            let path = egui::DroppedFile::path(file.as_ref()).to_path_buf();
            if path.as_os_str().is_empty() {
                continue;
            }
            self.io.spawn_load_file(ctx.clone(), path);
        }
    }

    fn handle_window_close(&mut self, ctx: &egui::Context) {
        if self.allow_close {
            return;
        }
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if self.io.has_in_flight_saves() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.show_toast("Waiting for save to finish…");
            return;
        }
        let dirty = self.dirty_tab_ids();
        if !dirty.is_empty() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.modal = Some(ModalDialog::UnsavedChanges {
                tab_queue: dirty,
                quit_after: true,
            });
            return;
        }
        self.allow_close = true;
        settings::persist(&self.state);
    }

    fn dirty_tab_ids(&self) -> Vec<u64> {
        self.state
            .tab_ids()
            .into_iter()
            .filter(|id| self.state.tab_needs_save_prompt(*id))
            .collect()
    }

    fn poll_io(&mut self, ctx: &egui::Context) {
        let events = self.io.poll_events();
        let mut recorded_recent = false;
        for event in events {
            match event {
                IoEvent::OpenPicked(paths) => {
                    for path in paths {
                        self.io.spawn_load_file(ctx.clone(), path);
                    }
                }
                IoEvent::DocumentLoaded { path, result } => match result {
                    Ok(doc) => {
                        self.adopt_loaded_document(doc);
                        if !recorded_recent {
                            settings::record_recent_open(&mut self.state, path);
                            recorded_recent = true;
                        } else {
                            self.state.recent_files.retain(|p| p != &path);
                            self.state.recent_files.insert(0, path);
                            self.state
                                .recent_files
                                .truncate(settings::MAX_RECENT_FILES);
                        }
                    }
                    Err(err) => {
                        self.modal = Some(ModalDialog::Alert {
                            title: "Could not open file".into(),
                            message: err,
                        });
                    }
                },
                IoEvent::SavePathPicked {
                    tab_id,
                    path,
                    close_after,
                    quit_after,
                } => {
                    self.start_save(ctx, tab_id, path, close_after, quit_after);
                }
                IoEvent::DocumentSaved {
                    tab_id,
                    path,
                    started_save_revision,
                    close_after,
                    quit_after,
                    result,
                } => match result {
                    Ok(()) => {
                        let unchanged = self.state.tab_save_revision(tab_id)
                            == Some(started_save_revision)
                            && !(tab_id == self.state.active_tab_id
                                && self.state.brush_stroke_in_progress);
                        if unchanged {
                            self.state.set_tab_saved(tab_id, Some(path.clone()));
                        } else {
                            self.state.set_tab_path_keep_modified(tab_id, path.clone());
                        }
                        let _ = self.state.tab_visual_revision(tab_id);
                        settings::record_recent_open(&mut self.state, path);
                        self.show_toast("Saved");
                        if close_after {
                            if self.state.tab_needs_save_prompt(tab_id) {
                                self.modal = Some(ModalDialog::UnsavedChanges {
                                    tab_queue: vec![tab_id],
                                    quit_after,
                                });
                            } else {
                                self.close_tab_now(tab_id);
                                if quit_after {
                                    self.try_quit(ctx);
                                } else {
                                    self.continue_unsaved_queue(ctx);
                                }
                            }
                        } else if quit_after {
                            self.try_quit(ctx);
                        }
                    }
                    Err(err) => {
                        self.modal = Some(ModalDialog::Alert {
                            title: "Could not save".into(),
                            message: err,
                        });
                    }
                },
                IoEvent::PaletteImportPicked { path, content } => match content {
                    Ok(text) => match parse_palette_text(&text) {
                        Ok(colors) => {
                            let name = path
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("Imported");
                            self.state.palette_book.push_palette(name, colors);
                            settings::persist(&self.state);
                            self.show_toast("Palette imported");
                        }
                        Err(err) => {
                            self.modal = Some(ModalDialog::Alert {
                                title: "Could not import palette".into(),
                                message: err,
                            });
                        }
                    },
                    Err(err) => {
                        self.modal = Some(ModalDialog::Alert {
                            title: "Could not import palette".into(),
                            message: err,
                        });
                    }
                },
                IoEvent::PaletteExportDone { path, result } => match result {
                    Ok(()) => {
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("palette");
                        self.show_toast(format!("Palette exported ({name})"));
                    }
                    Err(err) => {
                        self.modal = Some(ModalDialog::Alert {
                            title: "Could not export palette".into(),
                            message: err,
                        });
                    }
                },
                IoEvent::UpdateCheckDone(result) => {
                    let next = match result {
                        Ok(UpdateCheckResult::UpToDate { version }) => {
                            UpdateDialogState::UpToDate {
                                current_version: version.to_string(),
                            }
                        }
                        Ok(UpdateCheckResult::UpdateAvailable(info)) => {
                            UpdateDialogState::Available(info)
                        }
                        Err(err) => UpdateDialogState::Error(err),
                    };
                    self.modal = Some(ModalDialog::Update(next));
                }
                IoEvent::UpdateApplyDone(result) => match result {
                    Ok(UpdateApplyResult::ReadyToRelaunch { exe, args }) => {
                        settings::persist(&self.state);
                        if let Err(err) = updater::spawn_relaunch_helper(&exe, &args) {
                            self.modal = Some(ModalDialog::Update(UpdateDialogState::Error(
                                err.to_string(),
                            )));
                        } else {
                            self.allow_close = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }
                    Ok(UpdateApplyResult::ExitForWindowsReplace) => {
                        settings::persist(&self.state);
                        self.allow_close = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    Err(err) => {
                        self.modal = Some(ModalDialog::Update(UpdateDialogState::Error(err)));
                    }
                },
            }
        }
        if recorded_recent {
            settings::persist(&self.state);
        }
    }

    fn adopt_loaded_document(&mut self, doc: Document) {
        if let Some(path) = doc.path.as_deref() {
            if let Some(existing) = self.state.find_tab_by_path(path) {
                canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
                if self.state.switch_to_tab(existing) {
                    self.canvas.invalidate_textures();
                }
                return;
            }
        }
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if self.state.can_reuse_active_pristine_tab() {
            self.state.replace_active_tab_document(doc, false, false);
        } else {
            self.state.add_tab(doc, false, false, true);
        }
        self.canvas.invalidate_textures();
        self.state.active_tab_needs_fit = true;
    }

    fn start_save(
        &mut self,
        ctx: &egui::Context,
        tab_id: u64,
        path: PathBuf,
        close_after: bool,
        quit_after: bool,
    ) {
        let Some(doc) = clone_tab_doc_with_floating_committed(&self.state, tab_id) else {
            return;
        };
        let Some(started_save_revision) = self.state.tab_save_revision(tab_id) else {
            return;
        };
        if !self.io.spawn_save_document(
            ctx.clone(),
            tab_id,
            doc,
            path,
            started_save_revision,
            close_after,
            quit_after,
        ) {
            self.show_toast("Already saving…");
        }
    }

    fn request_save(&mut self, ctx: &egui::Context, tab_id: u64, close_after: bool, quit_after: bool) {
        if self.io.is_saving_tab(tab_id) {
            self.show_toast("Waiting for save to finish…");
            return;
        }
        let path = self.state.tab_doc(tab_id).and_then(|d| d.path.clone());
        if let Some(path) = path {
            self.start_save(ctx, tab_id, path, close_after, quit_after);
        } else {
            self.spawn_save_as(ctx, tab_id, close_after, quit_after);
        }
    }

    fn spawn_save_as(
        &self,
        ctx: &egui::Context,
        tab_id: u64,
        close_after: bool,
        quit_after: bool,
    ) {
        let default_name = self.state.tab_display_base_name(tab_id);
        let is_multi_layer = self
            .state
            .tab_doc(tab_id)
            .map(|d| d.layers.len() > 1)
            .unwrap_or(false);
        self.io.spawn_save_as_dialog(
            ctx.clone(),
            tab_id,
            initial_dialog_dir(&self.state),
            default_name,
            is_multi_layer,
            close_after,
            quit_after,
        );
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let (ctrl, shift, alt, command_or_ctrl) = ctx.input(|i| {
            (
                i.modifiers.ctrl,
                i.modifiers.shift,
                i.modifiers.alt,
                i.modifiers.command || i.modifiers.ctrl,
            )
        });
        let _ = ctrl;

        let consume = |key: egui::Key, modifiers: egui::Modifiers| {
            ctx.input_mut(|i| i.consume_key(modifiers, key))
        };

        if consume(egui::Key::N, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::NewTab);
        }
        if consume(egui::Key::O, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::Open);
        }
        if consume(egui::Key::S, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT) {
            self.handle_top_bar_action(ctx, TopBarAction::SaveAs);
        } else if consume(egui::Key::S, egui::Modifiers::COMMAND) {
            self.handle_top_bar_action(ctx, TopBarAction::Save);
        }
        if consume(egui::Key::W, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::CloseTab(self.state.active_tab_id));
        }
        if consume(egui::Key::Q, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::Quit);
        }
        if consume(egui::Key::Tab, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT) {
            self.cycle_tab(-1);
        } else if consume(egui::Key::Tab, egui::Modifiers::COMMAND) {
            self.cycle_tab(1);
        }

        if consume(egui::Key::Z, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT)
            || consume(egui::Key::Y, egui::Modifiers::COMMAND)
        {
            self.handle_top_bar_action(ctx, TopBarAction::Redo);
        } else if consume(egui::Key::Z, egui::Modifiers::COMMAND) {
            self.handle_top_bar_action(ctx, TopBarAction::Undo);
        }
        if consume(egui::Key::X, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::Cut);
        }
        if consume(egui::Key::C, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::Copy);
        }
        if consume(egui::Key::V, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::Paste);
        }
        if consume(egui::Key::A, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::SelectAll);
        }
        if consume(egui::Key::D, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::Deselect);
        }
        if consume(egui::Key::Delete, egui::Modifiers::NONE)
            || consume(egui::Key::Backspace, egui::Modifiers::NONE)
        {
            self.handle_top_bar_action(ctx, TopBarAction::Delete);
        }
        if consume(egui::Key::Enter, egui::Modifiers::NONE) {
            if self.state.floating.is_some() {
                canvas::CanvasViewState::commit_floating(&mut self.state);
            }
        }
        if consume(egui::Key::Escape, egui::Modifiers::NONE) {
            if self.state.floating.is_some() {
                canvas::CanvasViewState::commit_floating(&mut self.state);
            } else {
                canvas::CanvasViewState::deselect(&mut self.state);
            }
        }

        if consume(egui::Key::Equals, egui::Modifiers::COMMAND)
            || consume(egui::Key::Plus, egui::Modifiers::COMMAND)
        {
            self.handle_top_bar_action(ctx, TopBarAction::ZoomIn);
        }
        if consume(egui::Key::Minus, egui::Modifiers::COMMAND) {
            self.handle_top_bar_action(ctx, TopBarAction::ZoomOut);
        }
        if consume(egui::Key::Num0, egui::Modifiers::COMMAND) {
            self.handle_top_bar_action(ctx, TopBarAction::ZoomFit);
        }
        if consume(egui::Key::Num1, egui::Modifiers::COMMAND) {
            self.handle_top_bar_action(ctx, TopBarAction::Zoom100);
        }

        if !command_or_ctrl && !alt {
            if consume(egui::Key::OpenBracket, egui::Modifiers::NONE) {
                self.nudge_brush_size(false);
            }
            if consume(egui::Key::CloseBracket, egui::Modifiers::NONE) {
                self.nudge_brush_size(true);
            }
            if consume(egui::Key::X, egui::Modifiers::NONE) && !shift {
                self.color_panel.swap_fg_bg(&mut self.state);
            }
            if consume(egui::Key::D, egui::Modifiers::NONE) && !shift {
                self.color_panel.reset_default_colors(&mut self.state);
            }
            self.handle_tool_keybinds(ctx);
        }
    }

    fn handle_tool_keybinds(&mut self, ctx: &egui::Context) {
        let binds = self.state.tool_keybinds.clone();
        for (tool, bound) in binds {
            let Some(ch) = bound else {
                continue;
            };
            let mut matched = false;
            if let Some(key) = char_to_egui_key(ch) {
                matched = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key));
            }
            if !matched {
                matched = ctx.input(|i| {
                    i.events.iter().any(|e| match e {
                        egui::Event::Text(t) => t
                            .chars()
                            .next()
                            .is_some_and(|c| c.to_ascii_lowercase() == ch.to_ascii_lowercase()),
                        _ => false,
                    })
                });
            }
            if matched {
                canvas::CanvasViewState::switch_tool(&mut self.state, tool);
                break;
            }
        }
    }

    fn nudge_brush_size(&mut self, grow: bool) {
        let max = if self.state.tool == ToolKind::Pixel {
            64.0
        } else {
            256.0
        };
        let size = self.state.brush_size;
        let next = if grow {
            (size + brush_size_step(size)).min(max)
        } else {
            (size - brush_size_step((size - 0.001).max(1.0))).max(1.0)
        };
        self.state.brush_size = next;
    }

    fn cycle_tab(&mut self, delta: i32) {
        let ids = self.state.tab_ids();
        if ids.len() < 2 {
            return;
        }
        let idx = self.state.active_tab_index() as i32;
        let next = (idx + delta).rem_euclid(ids.len() as i32) as usize;
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if self.state.switch_to_tab(ids[next]) {
            self.canvas.invalidate_textures();
        }
    }

    fn handle_top_bar_action(&mut self, ctx: &egui::Context, action: TopBarAction) {
        match action {
            TopBarAction::NewTab => self.open_new_document_dialog(),
            TopBarAction::QuickNewTab => {
                self.create_new_document(800, 600, CanvasFillMode::White);
            }
            TopBarAction::Open => {
                self.io
                    .spawn_open_dialog(ctx.clone(), initial_dialog_dir(&self.state));
            }
            TopBarAction::OpenRecent(path) => {
                self.io.spawn_load_file(ctx.clone(), path);
            }
            TopBarAction::ClearRecent => {
                self.state.recent_files.clear();
                settings::persist(&self.state);
            }
            TopBarAction::Save => {
                self.request_save(ctx, self.state.active_tab_id, false, false);
            }
            TopBarAction::SaveAs => {
                self.spawn_save_as(ctx, self.state.active_tab_id, false, false);
            }
            TopBarAction::CloseTab(id) => self.request_close_tab(ctx, id),
            TopBarAction::CloseOthers(keep) => self.request_close_others(ctx, keep),
            TopBarAction::DuplicateTab(id) => self.duplicate_tab(id),
            TopBarAction::Quit => self.request_quit(ctx),
            TopBarAction::Undo => self.undo(),
            TopBarAction::Redo => self.redo(),
            TopBarAction::Cut => self.cut(),
            TopBarAction::Copy => self.copy(),
            TopBarAction::Paste => self.paste(),
            TopBarAction::SelectAll => canvas::CanvasViewState::select_all(&mut self.state),
            TopBarAction::Deselect => canvas::CanvasViewState::deselect(&mut self.state),
            TopBarAction::Delete => {
                canvas::CanvasViewState::delete_selection_or_floating(&mut self.state);
            }
            TopBarAction::ResizeCanvas => self.open_resize_dialog(),
            TopBarAction::FlipHorizontal => self.transform_canvas(|doc| doc.flip_x()),
            TopBarAction::FlipVertical => self.transform_canvas(|doc| doc.flip_y()),
            TopBarAction::RotateCw => self.transform_canvas(|doc| doc.rotate_90_cw()),
            TopBarAction::RotateCcw => self.transform_canvas(|doc| doc.rotate_90_ccw()),
            TopBarAction::Rotate180 => self.transform_canvas(|doc| doc.rotate_180()),
            TopBarAction::TogglePixelGrid => {
                self.state.show_pixel_grid = !self.state.show_pixel_grid;
                settings::persist(&self.state);
            }
            TopBarAction::ZoomIn => {
                canvas::CanvasViewState::zoom_step(
                    &mut self.state,
                    self.canvas.last_viewport_rect,
                    1.25,
                );
            }
            TopBarAction::ZoomOut => {
                canvas::CanvasViewState::zoom_step(
                    &mut self.state,
                    self.canvas.last_viewport_rect,
                    1.0 / 1.25,
                );
            }
            TopBarAction::Zoom100 => {
                canvas::CanvasViewState::zoom_100(&mut self.state, self.canvas.last_viewport_rect);
            }
            TopBarAction::ZoomFit => {
                canvas::CanvasViewState::zoom_to_fit(
                    &mut self.state,
                    self.canvas.last_viewport_rect,
                );
            }
            TopBarAction::ToggleSidebar => self.sidebar_open = !self.sidebar_open,
            TopBarAction::ToggleLayers => self.layers_open = !self.layers_open,
            TopBarAction::NewPalette => {
                self.modal = Some(ModalDialog::NewPalette {
                    name: String::new(),
                    error: None,
                    focus_requested: false,
                });
            }
            TopBarAction::ManagePalettes => self.open_manage_palettes(),
            TopBarAction::ImportPalette => {
                self.io.spawn_import_palette_dialog(
                    ctx.clone(),
                    initial_dialog_dir(&self.state),
                );
            }
            TopBarAction::ExportPalette => self.export_active_palette(ctx),
            TopBarAction::SetTheme(theme) => {
                self.state.color_theme = theme;
                self.theme_applied = false;
                settings::persist(&self.state);
            }
            TopBarAction::SetGpuCompositing(enabled) => {
                self.state.gpu_compositing_override = None;
                self.state.gpu_compositing = enabled;
                settings::persist(&self.state);
                ctx.request_repaint();
            }
            TopBarAction::Keybinds => {
                self.modal = Some(ModalDialog::Keybinds {
                    draft: self.state.tool_keybinds.clone(),
                    capturing: None,
                    error: None,
                });
            }
            TopBarAction::CheckUpdates => {
                self.modal = Some(ModalDialog::Update(UpdateDialogState::Checking));
                self.io.spawn_check_updates(ctx.clone());
            }
            TopBarAction::SelectTab(id) => {
                canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
                if self.state.switch_to_tab(id) {
                    self.canvas.invalidate_textures();
                }
            }
            TopBarAction::SwitchTool(tool) => {
                canvas::CanvasViewState::switch_tool(&mut self.state, tool);
            }
        }
    }

    fn open_new_document_dialog(&mut self) {
        self.modal = Some(ModalDialog::NewDocument {
            width: 800,
            height: 600,
            fill: CanvasFillMode::White,
        });
    }

    fn open_resize_dialog(&mut self) {
        canvas::CanvasViewState::commit_floating(&mut self.state);
        self.modal = Some(ModalDialog::ResizeCanvas {
            width: self.state.doc.width as i32,
            height: self.state.doc.height as i32,
            anchor: ResizeAnchor::Center,
            fill: CanvasFillMode::Transparent,
        });
    }

    fn open_manage_palettes(&mut self) {
        let selected = self.state.palette_book.active;
        let rename_buf = self
            .state
            .palette_book
            .entries
            .get(selected)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        self.modal = Some(ModalDialog::ManagePalettes {
            selected,
            rename_buf,
            new_name_buf: String::new(),
            error: None,
        });
    }

    fn export_active_palette(&self, ctx: &egui::Context) {
        let palette = self.state.palette_book.active_palette();
        let content = crate::palette::format_hex_palette(&palette.colors);
        self.io.spawn_export_palette_dialog(
            ctx.clone(),
            initial_dialog_dir(&self.state),
            format!("{}.hex", palette.name),
            content,
        );
    }

    fn undo(&mut self) {
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if let Some(floating) = self.state.floating.take() {
            self.state.floating_drag = None;
            if floating.lifted_from_layer {
                self.state.undo();
            }
            return;
        }
        self.state.undo();
    }

    fn redo(&mut self) {
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if self.state.floating.is_some() {
            canvas::CanvasViewState::commit_floating(&mut self.state);
        }
        self.state.redo();
    }

    fn copy(&mut self) {
        if let Some((w, h, data)) = self.copy_source_premul() {
            copy_premul_to_clipboard(w, h, data, &mut self.state.clipboard);
            self.show_toast("Copied");
        }
    }

    fn cut(&mut self) {
        self.copy();
        canvas::CanvasViewState::delete_selection_or_floating(&mut self.state);
    }

    fn copy_source_premul(&self) -> Option<(i32, i32, Vec<u8>)> {
        if let Some(f) = &self.state.floating {
            return Some((f.w, f.h, f.data.clone()));
        }
        let layer = self.state.doc.active_layer_ref()?;
        match &self.state.selection {
            Some(Selection::Rect(x, y, w, h)) => {
                Some((*w, *h, copy_rect(layer, *x, *y, *w, *h)))
            }
            Some(Selection::Region {
                mask,
                tight_bbox,
                width,
                height,
                seed_color,
                ..
            }) => {
                let bbox = tight_bbox.or_else(|| {
                    crate::tools::region_tight_bbox(mask, *width, *height)
                })?;
                let (x, y, w, h) = bbox;
                Some((
                    w,
                    h,
                    copy_region_selection(layer, mask, x, y, w, h, *seed_color),
                ))
            }
            None => {
                let w = self.state.doc.width as i32;
                let h = self.state.doc.height as i32;
                Some((w, h, copy_rect(layer, 0, 0, w, h)))
            }
        }
    }

    fn paste(&mut self) {
        let Some((w, h, premul)) = paste_premul_from_clipboard(&self.state.clipboard) else {
            return;
        };
        if w > self.state.doc.width as i32 || h > self.state.doc.height as i32 {
            self.modal = Some(ModalDialog::OversizePaste {
                w,
                h,
                premul_data: premul,
            });
            return;
        }
        self.place_pasted_float(w, h, premul);
    }

    fn place_pasted_float(&mut self, w: i32, h: i32, premul: Vec<u8>) {
        canvas::CanvasViewState::commit_floating(&mut self.state);
        canvas::CanvasViewState::switch_tool(&mut self.state, ToolKind::Move);
        let viewport = self.canvas.last_viewport_rect;
        let (cx, cy) = if viewport.is_positive() {
            let center = viewport.center();
            let lx = (center.x - viewport.min.x) as f64;
            let ly = (center.y - viewport.min.y) as f64;
            self.state.widget_to_doc(lx, ly)
        } else {
            (
                self.state.doc.width as f64 * 0.5,
                self.state.doc.height as f64 * 0.5,
            )
        };
        let x = cx - w as f64 * 0.5;
        let y = cy - h as f64 * 0.5;
        self.state.floating = Some(FloatingSelection::new_pasted(w, h, premul, x, y));
        self.state.modified = true;
        self.state.bump_document_revision();
        self.canvas.invalidate_textures();
    }

    fn transform_canvas(&mut self, op: impl FnOnce(&mut Document)) {
        canvas::CanvasViewState::commit_floating(&mut self.state);
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        self.state.selection = None;
        op(&mut self.state.doc);
        self.state.history.clear();
        self.state.bump_stack_revision();
        self.state.modified = true;
        self.state.active_tab_needs_fit = true;
        self.canvas.invalidate_textures();
    }

    fn request_close_tab(&mut self, ctx: &egui::Context, tab_id: u64) {
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if self.io.is_saving_tab(tab_id) {
            self.show_toast("Waiting for save to finish…");
            return;
        }
        if self.state.tab_needs_save_prompt(tab_id) {
            self.modal = Some(ModalDialog::UnsavedChanges {
                tab_queue: vec![tab_id],
                quit_after: false,
            });
            return;
        }
        self.close_tab_now(tab_id);
        let _ = ctx;
    }

    fn request_close_others(&mut self, ctx: &egui::Context, keep: u64) {
        let others: Vec<u64> = self
            .state
            .tab_ids()
            .into_iter()
            .filter(|id| *id != keep)
            .collect();
        let dirty: Vec<u64> = others
            .iter()
            .copied()
            .filter(|id| self.state.tab_needs_save_prompt(*id))
            .collect();
        if !dirty.is_empty() {
            self.modal = Some(ModalDialog::UnsavedChanges {
                tab_queue: dirty,
                quit_after: false,
            });
            return;
        }
        for id in others {
            self.close_tab_now(id);
        }
        let _ = ctx;
    }

    fn close_tab_now(&mut self, tab_id: u64) {
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if self.state.tab_count() <= 1 {
            if tab_id == self.state.active_tab_id {
                self.state.reset_active_tab_to_pristine_untitled();
                self.canvas.invalidate_textures();
            }
            return;
        }
        if self.state.close_tab(tab_id, None).is_some() {
            self.canvas.invalidate_textures();
        }
    }

    fn duplicate_tab(&mut self, tab_id: u64) {
        let Some(mut doc) = clone_tab_doc_with_floating_committed(&self.state, tab_id) else {
            return;
        };
        doc.path = None;
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        self.state.add_tab(doc, true, false, true);
        self.canvas.invalidate_textures();
    }

    fn request_quit(&mut self, ctx: &egui::Context) {
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if self.io.has_in_flight_saves() {
            self.show_toast("Waiting for save to finish…");
            return;
        }
        let dirty = self.dirty_tab_ids();
        if !dirty.is_empty() {
            self.modal = Some(ModalDialog::UnsavedChanges {
                tab_queue: dirty,
                quit_after: true,
            });
            return;
        }
        self.allow_close = true;
        settings::persist(&self.state);
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn try_quit(&mut self, ctx: &egui::Context) {
        if self.io.has_in_flight_saves() {
            self.show_toast("Waiting for save to finish…");
            return;
        }
        let dirty = self.dirty_tab_ids();
        if !dirty.is_empty() {
            self.modal = Some(ModalDialog::UnsavedChanges {
                tab_queue: dirty,
                quit_after: true,
            });
            return;
        }
        self.allow_close = true;
        settings::persist(&self.state);
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn continue_unsaved_queue(&mut self, ctx: &egui::Context) {
        let Some(ModalDialog::UnsavedChanges {
            tab_queue,
            quit_after,
        }) = self.modal.clone()
        else {
            return;
        };
        if tab_queue.is_empty() {
            self.modal = None;
            if quit_after {
                self.try_quit(ctx);
            }
            return;
        }
        self.modal = Some(ModalDialog::UnsavedChanges {
            tab_queue,
            quit_after,
        });
    }

    fn handle_dialog_outcome(&mut self, ctx: &egui::Context, outcome: DialogOutcome) {
        match outcome {
            DialogOutcome::KeepOpen => {}
            DialogOutcome::Closed => {
                if matches!(self.modal, Some(ModalDialog::ManagePalettes { .. })) {
                    settings::persist(&self.state);
                }
                self.modal = None;
            }
            DialogOutcome::CreateNewDocument {
                width,
                height,
                fill,
            } => {
                self.modal = None;
                self.create_new_document(width, height, fill);
            }
            DialogOutcome::ResizeCanvas {
                width,
                height,
                anchor,
                fill,
            } => {
                self.modal = None;
                canvas::CanvasViewState::commit_floating(&mut self.state);
                canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
                resize_document_with_anchor(
                    &mut self.state.doc,
                    width,
                    height,
                    anchor,
                    fill,
                    self.state.bg,
                );
                self.state.selection = None;
                self.state.history.clear();
                self.state.bump_stack_revision();
                self.state.modified = true;
                self.state.active_tab_needs_fit = true;
                self.canvas.invalidate_textures();
            }
            DialogOutcome::UnsavedSave {
                tab_id,
                remaining_queue,
                quit_after,
            } => {
                self.modal = Some(ModalDialog::UnsavedChanges {
                    tab_queue: remaining_queue,
                    quit_after,
                });
                self.request_save(ctx, tab_id, true, quit_after);
            }
            DialogOutcome::UnsavedDiscard {
                tab_id,
                remaining_queue,
                quit_after,
            } => {
                self.close_tab_now(tab_id);
                if remaining_queue.is_empty() {
                    self.modal = None;
                    if quit_after {
                        self.try_quit(ctx);
                    }
                } else {
                    self.modal = Some(ModalDialog::UnsavedChanges {
                        tab_queue: remaining_queue,
                        quit_after,
                    });
                }
            }
            DialogOutcome::OversizePasteApply {
                w,
                h,
                premul_data,
                expand_canvas,
            } => {
                self.modal = None;
                if expand_canvas {
                    canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
                    let new_w = self.state.doc.width.max(w as u32);
                    let new_h = self.state.doc.height.max(h as u32);
                    resize_document_with_anchor(
                        &mut self.state.doc,
                        new_w,
                        new_h,
                        ResizeAnchor::TopLeft,
                        CanvasFillMode::Transparent,
                        self.state.bg,
                    );
                    self.state.bump_stack_revision();
                    self.state.modified = true;
                    self.canvas.invalidate_textures();
                }
                self.place_pasted_float(w, h, premul_data);
            }
            DialogOutcome::CreatePalette(name) => {
                self.modal = None;
                self.state
                    .palette_book
                    .push_palette(name, vec![self.state.fg]);
                settings::persist(&self.state);
            }
            DialogOutcome::ImportPalette => {
                self.modal = None;
                self.io.spawn_import_palette_dialog(
                    ctx.clone(),
                    initial_dialog_dir(&self.state),
                );
            }
            DialogOutcome::ExportPalette => {
                self.modal = None;
                self.export_active_palette(ctx);
            }
            DialogOutcome::SaveKeybinds(binds) => {
                self.modal = None;
                self.state.tool_keybinds = binds;
                settings::persist(&self.state);
            }
            DialogOutcome::ConfirmDeleteLayer {
                owner_tab_id,
                layer_idx,
            } => {
                self.modal = None;
                if execute_delete_layer(&mut self.state, owner_tab_id, layer_idx) {
                    self.canvas.invalidate_textures();
                }
            }
            DialogOutcome::DownloadUpdate(info) => {
                self.modal = Some(ModalDialog::Update(UpdateDialogState::Downloading {
                    version: info.version.to_string(),
                }));
                if self.dirty_tab_ids().is_empty() && !self.io.has_in_flight_saves() {
                    self.io.spawn_download_and_apply_update(ctx.clone(), info);
                } else {
                    self.pending_close_after_update = true;
                    self.modal = Some(ModalDialog::UnsavedChanges {
                        tab_queue: self.dirty_tab_ids(),
                        quit_after: true,
                    });
                }
            }
            DialogOutcome::OpenUrl(url) => {
                open_url(&url);
            }
        }
    }

    fn create_new_document(&mut self, width: u32, height: u32, fill: CanvasFillMode) {
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        let mut doc = Document::new(width.max(1), height.max(1));
        apply_canvas_fill(&mut doc, fill, self.state.bg);
        if self.state.can_reuse_active_pristine_tab() {
            self.state.replace_active_tab_document(doc, false, false);
        } else {
            self.state.add_tab(doc, false, false, true);
        }
        self.canvas.invalidate_textures();
        self.state.active_tab_needs_fit = true;
    }
}

fn apply_canvas_fill(doc: &mut Document, fill: CanvasFillMode, bg: [u8; 4]) {
    let px = match fill {
        CanvasFillMode::White => [255, 255, 255, 255],
        CanvasFillMode::Transparent => [0, 0, 0, 0],
        CanvasFillMode::BgColor => {
            let p = straight_to_premul(&bg);
            [p[0], p[1], p[2], p[3]]
        }
    };
    if let Some(layer) = doc.layers.get_mut(0) {
        layer.pixels.fill_color(px);
    }
}

fn char_to_egui_key(ch: char) -> Option<egui::Key> {
    Some(match ch.to_ascii_lowercase() {
        'a' => egui::Key::A,
        'b' => egui::Key::B,
        'c' => egui::Key::C,
        'd' => egui::Key::D,
        'e' => egui::Key::E,
        'f' => egui::Key::F,
        'g' => egui::Key::G,
        'h' => egui::Key::H,
        'i' => egui::Key::I,
        'j' => egui::Key::J,
        'k' => egui::Key::K,
        'l' => egui::Key::L,
        'm' => egui::Key::M,
        'n' => egui::Key::N,
        'o' => egui::Key::O,
        'p' => egui::Key::P,
        'q' => egui::Key::Q,
        'r' => egui::Key::R,
        's' => egui::Key::S,
        't' => egui::Key::T,
        'u' => egui::Key::U,
        'v' => egui::Key::V,
        'w' => egui::Key::W,
        'x' => egui::Key::X,
        'y' => egui::Key::Y,
        'z' => egui::Key::Z,
        '0' => egui::Key::Num0,
        '1' => egui::Key::Num1,
        '2' => egui::Key::Num2,
        '3' => egui::Key::Num3,
        '4' => egui::Key::Num4,
        '5' => egui::Key::Num5,
        '6' => egui::Key::Num6,
        '7' => egui::Key::Num7,
        '8' => egui::Key::Num8,
        '9' => egui::Key::Num9,
        _ => return None,
    })
}

fn brush_size_step(size: f64) -> f64 {
    if size < 10.0 {
        1.0
    } else if size < 32.0 {
        2.0
    } else if size < 64.0 {
        4.0
    } else {
        8.0
    }
}

fn open_url(url: &str) {
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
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
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if let Err(message) = self.canvas.sync_gpu_preference(
            self.state.gpu_compositing_enabled(),
            frame.wgpu_render_state(),
        ) {
            self.show_toast(message);
        }
        self.show(ui);
    }

    fn on_exit(&mut self) {
        settings::persist(&self.state);
    }
}

#[cfg(test)]
mod visual_tests {
    use super::*;
    use crate::assets_embed::install_fonts;
    use crate::settings::ColorTheme;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::fs;
    use std::path::PathBuf;

    fn screenshot_dir() -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-screenshots");
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn paint_sample(state: &mut AppState) {
        state.doc = Document::new(640, 480);
        state.doc.layers[0].pixels.fill(255);
        // Colorful sample painting.
        for y in 40..200 {
            for x in 40..280 {
                let i = state.doc.layers[0].idx(x, y);
                state.doc.layers[0].pixels[i..i + 4].copy_from_slice(&[220, 70, 70, 255]);
            }
        }
        for y in 120..320 {
            for x in 200..420 {
                let i = state.doc.layers[0].idx(x, y);
                state.doc.layers[0].pixels[i..i + 4].copy_from_slice(&[50, 140, 220, 255]);
            }
        }
        state.doc.add_layer();
        for y in 220..400 {
            for x in 300..560 {
                let i = state.doc.layers[1].idx(x, y);
                state.doc.layers[1].pixels[i..i + 4].copy_from_slice(&[240, 190, 40, 180]);
            }
        }
        state.doc.layers[0].name = "Background".into();
        state.doc.layers[1].name = "Layer 2".into();
        state.doc.layers[1].opacity = 0.8;
        state.doc.active_layer = 1;
        state.fg = [255, 107, 92, 255];
        state.bg = [64, 140, 255, 255];
        state.recent_colors = vec![[255, 107, 92, 255], [64, 140, 255, 255]];
        state.tool = ToolKind::Brush;
        state.brush_size = 8.0;
        state.brush_hardness = 0.85;
        state.bump_stack_revision();
        let mut second = Document::new(320, 240);
        second.layers[0].pixels.fill(255);
        state.add_tab(second, false, false, false);
        state.active_tab_needs_fit = true;
        state.color_theme = ColorTheme::Dark;
    }

    fn harness_for(app: WoolyApp) -> Harness<'static, WoolyApp> {
        harness_for_size(app, egui::vec2(1280.0, 800.0))
    }

    fn harness_for_size(app: WoolyApp, size: egui::Vec2) -> Harness<'static, WoolyApp> {
        Harness::builder()
            .wgpu()
            .with_size(size)
            .with_accessibility_check(false)
            .with_max_steps(8)
            .with_context_setup(|ctx| {
                install_fonts(ctx);
            })
            .build_ui_state(|ui, app| app.show(ui), app)
    }

    fn canvas_doc_to_screen(app: &WoolyApp, x: f64, y: f64) -> egui::Pos2 {
        let vp = app.canvas.last_viewport_rect;
        egui::pos2(
            vp.min.x + (x * app.state.zoom + app.state.pan_x) as f32,
            vp.min.y + (y * app.state.zoom + app.state.pan_y) as f32,
        )
    }

    fn pointer_click(harness: &mut Harness<'static, WoolyApp>, pos: egui::Pos2) {
        harness.hover_at(pos);
        harness.step();
        harness.drag_at(pos);
        harness.step();
        harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(2);
    }

    fn pointer_drag(
        harness: &mut Harness<'static, WoolyApp>,
        from: egui::Pos2,
        to: egui::Pos2,
    ) {
        harness.hover_at(from);
        harness.step();
        harness.drag_at(from);
        harness.step();
        harness.hover_at(to);
        harness.step();
        harness.event(egui::Event::PointerButton {
            pos: to,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(2);
    }

    fn hover_and_cursor(
        harness: &mut Harness<'static, WoolyApp>,
        pos: egui::Pos2,
    ) -> egui::CursorIcon {
        harness.hover_at(pos);
        harness.run_steps(2);
        harness.output().platform_output.cursor_icon
    }

    fn panel_outer_rect(harness: &Harness<'static, WoolyApp>, salt: &str) -> egui::Rect {
        egui::PanelState::load(&harness.ctx, harness.ui_id().with(salt))
            .map(|s| s.outer_rect)
            .unwrap_or(egui::Rect::NOTHING)
    }

    fn panel_width(harness: &Harness<'static, WoolyApp>, salt: &str) -> f32 {
        panel_outer_rect(harness, salt).width()
    }

    fn save_png(image: &image::RgbaImage, name: &str) {
        let path = screenshot_dir().join(name);
        image.save(&path).unwrap();
        assert!(path.is_file(), "missing screenshot {}", path.display());
    }

    fn assert_frame(image: &image::RgbaImage) {
        assert_eq!(image.width(), 1280);
        assert_eq!(image.height(), 800);
        let mut unique = std::collections::HashSet::new();
        for px in image.pixels().step_by(97) {
            unique.insert(px.0);
        }
        assert!(unique.len() > 4, "screenshot looks blank");
    }

    #[test]
    fn visual_dark_workspace() {
        let mut state = AppState::new();
        paint_sample(&mut state);
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);
        let image = harness.render().expect("wgpu render dark");
        assert_frame(&image);
        let corner = image.get_pixel(4, 4).0;
        assert!(
            corner[0] < 40 && corner[1] < 40 && corner[2] < 40,
            "expected OLED-dark background, got {corner:?}"
        );
        save_png(&image, "wooly_dark.png");
    }

    #[test]
    fn visual_light_workspace() {
        let mut state = AppState::new();
        paint_sample(&mut state);
        state.color_theme = ColorTheme::Light;
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);
        let image = harness.render().expect("wgpu render light");
        assert_frame(&image);
        save_png(&image, "wooly_light.png");
    }

    #[test]
    fn visual_resize_dialog() {
        let mut state = AppState::new();
        paint_sample(&mut state);
        let mut app = WoolyApp::new_for_test(state);
        app.modal = Some(ModalDialog::ResizeCanvas {
            width: 640,
            height: 480,
            anchor: ResizeAnchor::Center,
            fill: CanvasFillMode::Transparent,
        });
        let mut harness = harness_for(app);
        harness.run_steps(3);
        let image = harness.render().expect("wgpu render dialog");
        assert_frame(&image);
        save_png(&image, "wooly_dialog_resize.png");
    }

    #[test]
    fn visual_keybinds_dialog() {
        let mut state = AppState::new();
        paint_sample(&mut state);
        let mut app = WoolyApp::new_for_test(state);
        app.modal = Some(ModalDialog::Keybinds {
            draft: app.state.tool_keybinds.clone(),
            capturing: None,
            error: None,
        });
        let mut harness = harness_for(app);
        harness.run_steps(3);
        let image = harness.render().expect("wgpu render keybinds");
        assert_frame(&image);
        save_png(&image, "wooly_dialog_keybinds.png");
    }

    #[test]
    fn visual_canvas_float_grid() {
        let mut state = AppState::new();
        paint_sample(&mut state);
        state.show_pixel_grid = true;
        state.zoom = 8.0;
        // Frame the floating selection in the canvas viewport at 800% zoom.
        state.pan_x = -1180.0;
        state.pan_y = -860.0;
        state.active_tab_needs_fit = false;
        state.tool = ToolKind::Move;
        let mut data = vec![0u8; 48 * 48 * 4];
        for y in 0..48 {
            for x in 0..48 {
                let i = (y * 48 + x) * 4;
                let edge = x < 2 || y < 2 || x >= 46 || y >= 46;
                let color = if edge {
                    [255, 255, 255, 255]
                } else {
                    [255, 107, 92, 255]
                };
                data[i..i + 4].copy_from_slice(&color);
            }
        }
        let mut floating = FloatingSelection::new_lifted(48, 48, data, 180.0, 140.0);
        floating.angle_deg = 28.0;
        floating.scale_x = 1.15;
        floating.scale_y = 0.9;
        state.floating = Some(floating);
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);
        let image = harness.render().expect("wgpu render float grid");
        assert_frame(&image);
        save_png(&image, "wooly_canvas_float_grid.png");
    }

    #[test]
    fn interactive_tools_layers_modal_and_blocked_shortcuts() {
        let mut state = AppState::new();
        paint_sample(&mut state);
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(2);

        harness.key_press(egui::Key::P);
        harness.run_steps(2);
        assert_eq!(harness.state().state.tool, ToolKind::Pixel);

        harness.state_mut().state.zoom = 2.5;
        harness.state_mut().state.pan_x = 33.0;
        harness.state_mut().state.pan_y = -12.0;
        harness.state_mut().state.active_tab_needs_fit = false;
        let zoom_before = harness.state().state.zoom;
        let pan_before = (harness.state().state.pan_x, harness.state().state.pan_y);
        harness.state_mut().layers_open = !harness.state().layers_open;
        harness.run_steps(2);
        assert!((harness.state().state.zoom - zoom_before).abs() < 1e-9);
        assert_eq!(
            (harness.state().state.pan_x, harness.state().state.pan_y),
            pan_before
        );

        harness.state_mut().modal = Some(ModalDialog::ResizeCanvas {
            width: 640,
            height: 480,
            anchor: ResizeAnchor::Center,
            fill: CanvasFillMode::Transparent,
        });
        harness.run_steps(2);
        assert!(harness.state().modal.is_some());

        let tool_before = harness.state().state.tool;
        harness.key_press(egui::Key::B);
        harness.run_steps(2);
        assert_eq!(
            harness.state().state.tool,
            tool_before,
            "shortcuts must be blocked while a modal is open"
        );

        harness.key_press(egui::Key::Escape);
        harness.run_steps(2);
        assert!(harness.state().modal.is_none());
    }

    fn run_panel_drift(size: egui::Vec2, frames: usize) {
        let mut state = AppState::new();
        paint_sample(&mut state);
        let mut harness = harness_for_size(WoolyApp::new_for_test(state), size);
        harness.run_steps(3);

        let baseline_sidebar = panel_width(&harness, "sidebar");
        let baseline_layers = panel_width(&harness, "layers");
        let baseline_vp = harness.state().canvas.last_viewport_rect;
        assert!(
            baseline_sidebar > 200.0 && baseline_sidebar < 260.0,
            "sidebar width {baseline_sidebar} at {size:?}"
        );
        assert!(
            baseline_layers > 200.0 && baseline_layers < 250.0,
            "layers width {baseline_layers} at {size:?}"
        );
        assert!(baseline_vp.width() > 64.0 && baseline_vp.height() > 64.0);

        for frame in 3..frames {
            if frame % 10 == 0 {
                harness.state_mut().color_panel.mode = if frame % 20 == 0 {
                    color_panel::ColorMode::Rgb
                } else {
                    color_panel::ColorMode::Hsv
                };
            }
            let hover = match frame % 5 {
                0 => egui::pos2(80.0, 180.0),
                1 => egui::pos2(size.x * 0.5, 18.0),
                2 => egui::pos2(size.x * 0.5, 70.0),
                3 => egui::pos2(size.x - 80.0, 200.0),
                _ => baseline_vp.center(),
            };
            harness.hover_at(hover);
            harness.step();

            let sidebar = panel_width(&harness, "sidebar");
            let layers = panel_width(&harness, "layers");
            let vp = harness.state().canvas.last_viewport_rect;
            assert!(
                (sidebar - baseline_sidebar).abs() < 0.5,
                "sidebar drifted {baseline_sidebar} -> {sidebar} at frame {frame}"
            );
            assert!(
                (layers - baseline_layers).abs() < 0.5,
                "layers drifted {baseline_layers} -> {layers} at frame {frame}"
            );
            assert!(
                (vp.width() - baseline_vp.width()).abs() < 0.5
                    && (vp.height() - baseline_vp.height()).abs() < 0.5
                    && (vp.min.x - baseline_vp.min.x).abs() < 0.5
                    && (vp.min.y - baseline_vp.min.y).abs() < 0.5,
                "canvas viewport drifted {baseline_vp:?} -> {vp:?} at frame {frame}"
            );
        }
    }

    #[test]
    fn qa_120_frames_no_panel_drift() {
        run_panel_drift(egui::vec2(1280.0, 800.0), 120);
        run_panel_drift(egui::vec2(900.0, 600.0), 60);
    }

    #[test]
    fn qa_cursor_always_visible_everywhere() {
        let mut state = AppState::new();
        paint_sample(&mut state);
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);

        let vp = harness.state().canvas.last_viewport_rect;
        let outside = [
            ("sidebar", egui::pos2(90.0, 220.0)),
            ("tab bar", egui::pos2(420.0, 18.0)),
            ("toolbar", egui::pos2(vp.center().x, 58.0)),
            ("layers", egui::pos2(1200.0, 220.0)),
        ];
        for (name, pos) in outside {
            let icon = hover_and_cursor(&mut harness, pos);
            assert_ne!(
                icon,
                egui::CursorIcon::None,
                "cursor hidden over {name}"
            );
            assert_ne!(
                icon,
                egui::CursorIcon::Crosshair,
                "canvas crosshair leaked over {name}: {icon:?}"
            );
            assert!(
                matches!(
                    icon,
                    egui::CursorIcon::Default
                        | egui::CursorIcon::PointingHand
                        | egui::CursorIcon::Text
                        | egui::CursorIcon::ResizeHorizontal
                        | egui::CursorIcon::ResizeVertical
                        | egui::CursorIcon::Grab
                ),
                "unexpected cursor over {name}: {icon:?}"
            );
        }

        harness.state_mut().modal = Some(ModalDialog::ResizeCanvas {
            width: 640,
            height: 480,
            anchor: ResizeAnchor::Center,
            fill: CanvasFillMode::Transparent,
        });
        harness.run_steps(2);
        let modal_icon = hover_and_cursor(&mut harness, egui::pos2(640.0, 400.0));
        assert_ne!(modal_icon, egui::CursorIcon::None, "cursor hidden over modal");
        assert_ne!(
            modal_icon,
            egui::CursorIcon::Crosshair,
            "canvas cursor leaked over modal"
        );
        harness.state_mut().modal = None;
        harness.run_steps(2);

        let tools = [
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
        let canvas_pos = harness.state().canvas.last_viewport_rect.center();
        for tool in tools {
            harness.state_mut().state.tool = tool;
            let icon = hover_and_cursor(&mut harness, canvas_pos);
            // Over the canvas, the custom white-haloed Lucide tool cursor is painted on the
            // foreground layer while the OS cursor is hidden to prevent double cursors.
            assert_eq!(
                icon,
                egui::CursorIcon::None,
                "expected custom tool cursor (OS hidden) over canvas for {tool:?}, got {icon:?}"
            );
            if tool == ToolKind::Brush {
                let img = harness.render().expect("render brush cursor");
                save_png(&img, "wooly_cursor_brush.png");
            }
        }
        // Moving back off the canvas must immediately restore the normal OS cursor.
        let back_sidebar = hover_and_cursor(&mut harness, egui::pos2(90.0, 220.0));
        assert_ne!(
            back_sidebar,
            egui::CursorIcon::None,
            "OS cursor must return immediately when leaving canvas"
        );
    }

    #[test]
    fn qa_single_click_and_drag_all_core_tools() {
        let mut state = AppState::new();
        state.doc = Document::new(160, 120);
        state.doc.layers[0].pixels.fill(255);
        state.fg = [20, 40, 200, 255];
        state.brush_size = 6.0;
        state.brush_hardness = 1.0;
        state.tool = ToolKind::Brush;
        state.active_tab_needs_fit = true;
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);

        let click_doc = (40.0, 40.0);
        let click_pos = canvas_doc_to_screen(harness.state(), click_doc.0, click_doc.1);
        pointer_click(&mut harness, click_pos);
        let painted = harness.state().state.doc.layers[0].pixel_premul(40, 40);
        assert_ne!(painted, [255, 255, 255, 255], "brush click should paint a dab");
        assert!(
            harness.state().state.history.can_undo(),
            "brush click must commit undo on release"
        );
        assert!(!harness.state().state.brush_stroke_in_progress);

        let drag_from = canvas_doc_to_screen(harness.state(), 50.0, 50.0);
        let drag_to = canvas_doc_to_screen(harness.state(), 80.0, 70.0);
        pointer_drag(&mut harness, drag_from, drag_to);
        let dragged = harness.state().state.doc.layers[0].pixel_premul(65, 60);
        assert_ne!(dragged, [255, 255, 255, 255], "brush drag should paint a stroke");

        harness.state_mut().state.tool = ToolKind::Pixel;
        harness.state_mut().state.brush_size = 1.0;
        harness.run_steps(1);
        let pixel_pos = canvas_doc_to_screen(harness.state(), 20.0, 20.0);
        pointer_click(&mut harness, pixel_pos);
        assert_eq!(
            harness.state().state.doc.layers[0].pixel_premul(20, 20),
            [20, 40, 200, 255]
        );

        harness.state_mut().state.tool = ToolKind::Eraser;
        harness.state_mut().state.brush_size = 8.0;
        harness.run_steps(1);
        let erase_pos = canvas_doc_to_screen(harness.state(), 20.0, 20.0);
        pointer_click(&mut harness, erase_pos);
        assert_eq!(
            harness.state().state.doc.layers[0].pixel_premul(20, 20)[3],
            0,
            "eraser should clear to transparent"
        );

        harness.state_mut().state.tool = ToolKind::Fill;
        harness.state_mut().state.fg = [200, 30, 30, 255];
        harness.run_steps(1);
        let fill_pos = canvas_doc_to_screen(harness.state(), 10.0, 100.0);
        pointer_click(&mut harness, fill_pos);
        assert_eq!(
            harness.state().state.doc.layers[0].pixel_premul(10, 100),
            [200, 30, 30, 255],
            "fill should apply immediately on click"
        );

        harness.state_mut().state.tool = ToolKind::Rect;
        harness.state_mut().state.fg = [10, 180, 40, 255];
        harness.state_mut().state.shape_filled = true;
        harness.run_steps(1);
        let rect_a = canvas_doc_to_screen(harness.state(), 90.0, 20.0);
        let rect_b = canvas_doc_to_screen(harness.state(), 120.0, 45.0);
        pointer_drag(&mut harness, rect_a, rect_b);
        assert_eq!(
            harness.state().state.doc.layers[0].pixel_premul(105, 32),
            [10, 180, 40, 255],
            "filled rect drag should commit on release"
        );

        harness.state_mut().state.tool = ToolKind::SelectRect;
        harness.run_steps(1);
        let sel_a = canvas_doc_to_screen(harness.state(), 88.0, 18.0);
        let sel_b = canvas_doc_to_screen(harness.state(), 122.0, 48.0);
        pointer_drag(&mut harness, sel_a, sel_b);
        assert!(
            harness.state().state.selection.is_some(),
            "select rect drag should create a selection"
        );

        harness.state_mut().state.tool = ToolKind::Move;
        harness.run_steps(1);
        let move_from = canvas_doc_to_screen(harness.state(), 105.0, 32.0);
        let move_to = canvas_doc_to_screen(harness.state(), 115.0, 42.0);
        pointer_drag(&mut harness, move_from, move_to);
        assert!(
            harness.state().state.floating.is_some(),
            "move should lift the selection into a floating paste"
        );
        harness.key_press(egui::Key::Enter);
        harness.run_steps(2);
        assert!(
            harness.state().state.floating.is_none(),
            "enter should commit the floating selection"
        );

        let undo_pixel = harness.state().state.doc.layers[0].pixel_premul(40, 40);
        harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Z);
        harness.run_steps(2);
        harness.key_press_modifiers(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::Z);
        harness.run_steps(2);
        assert_eq!(
            harness.state().state.doc.layers[0].pixel_premul(40, 40),
            undo_pixel,
            "undo/redo should restore the painted dab"
        );

        {
            let app = harness.state_mut();
            app.state.selection = Some(crate::selection::Selection::Rect(20, 20, 8, 8));
            app.copy();
            app.paste();
        }
        harness.run_steps(2);
        assert!(
            harness.state().state.floating.is_some(),
            "paste must leave a FloatingSelection"
        );
        assert_eq!(harness.state().state.tool, ToolKind::Move);
        harness.run_steps(2);
        assert!(
            harness.state().state.floating.is_some(),
            "pasted float must not auto-commit"
        );
    }

    #[test]
    fn qa_menu_click_does_not_paint_canvas() {
        let mut state = AppState::new();
        state.doc = Document::new(160, 120);
        state.doc.layers[0].pixels.fill(255);
        state.fg = [0, 0, 0, 255];
        state.tool = ToolKind::Brush;
        state.brush_size = 12.0;
        state.active_tab_needs_fit = true;
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);

        let revision = harness.state().state.document_visual_revision;
        let before = harness.state().state.doc.layers[0].pixels.clone();

        pointer_click(&mut harness, egui::pos2(22.0, 19.0));
        harness.run_steps(2);
        // Open File so the submenu can overlap the canvas, then click inside it.
        pointer_click(&mut harness, egui::pos2(42.0, 56.0));
        harness.run_steps(2);
        let canvas = harness.state().canvas.last_viewport_rect;
        let overlap = egui::pos2(canvas.left() + 12.0, canvas.top() + 18.0);
        pointer_click(&mut harness, overlap);
        harness.run_steps(2);

        assert_eq!(
            harness.state().state.document_visual_revision,
            revision,
            "menu click must not paint the canvas"
        );
        assert_eq!(harness.state().state.doc.layers[0].pixels, before);
        assert!(!harness.state().state.brush_stroke_in_progress);
    }

    #[test]
    fn qa_layer_rename_and_new_palette_focus() {
        let mut state = AppState::new();
        paint_sample(&mut state);
        state.doc.layers[1].name = "Layer 2".into();
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);

        harness
            .state_mut()
            .layers_panel
            .begin_rename_for_test(1, "Renamed Layer");
        harness.run_steps(3);
        assert!(harness.state().layers_panel.is_renaming());

        let canvas = harness.state().canvas.last_viewport_rect.center();
        pointer_click(&mut harness, canvas);
        harness.run_steps(3);
        assert!(
            !harness.state().layers_panel.is_renaming(),
            "clicking outside must commit rename without a focus-steal loop"
        );
        assert_eq!(harness.state().state.doc.layers[1].name, "Renamed Layer");

        harness.state_mut().modal = Some(ModalDialog::NewPalette {
            name: String::new(),
            error: None,
            focus_requested: false,
        });
        harness.run_steps(3);
        assert!(harness.state().modal.is_some());

        let cancel = harness.get_by_label("Cancel");
        cancel.click();
        harness.run_steps(3);
        assert!(
            harness.state().modal.is_none(),
            "NewPalette Cancel must work without the name field stealing focus every frame"
        );
    }

    fn assert_rect_close(a: egui::Rect, b: egui::Rect, label: &str) {
        assert!(
            (a.min.x - b.min.x).abs() < 0.5
                && (a.min.y - b.min.y).abs() < 0.5
                && (a.max.x - b.max.x).abs() < 0.5
                && (a.max.y - b.max.y).abs() < 0.5,
            "{label} shifted: {a:?} -> {b:?}"
        );
    }

    #[test]
    fn qa_palette_switch_does_not_shift_color_picker() {
        for size in [egui::vec2(1280.0, 800.0), egui::vec2(900.0, 600.0)] {
            let mut state = AppState::new();
            paint_sample(&mut state);
            let big_colors: Vec<[u8; 4]> = (0..120u8)
                .map(|i| [i.wrapping_mul(2), i.wrapping_mul(5), i.wrapping_mul(9), 255])
                .collect();
            let big_idx = state.palette_book.entries.len();
            state
                .palette_book
                .entries
                .push(crate::palette::NamedPalette::new("Stress 120", big_colors));
            let default_idx = state
                .palette_book
                .entries
                .iter()
                .position(|p| p.colors.len() == 14)
                .expect("built-in Default 14-color palette");
            let endesga_idx = state
                .palette_book
                .entries
                .iter()
                .position(|p| p.name.to_ascii_lowercase().contains("endesga"))
                .expect("built-in Endesga 32 palette");
            state.palette_book.active = default_idx;

            let mut harness = harness_for_size(WoolyApp::new_for_test(state), size);
            harness.run_steps(3);

            let base_sv = harness.state().color_panel.last_sv_rect();
            let base_hex = harness.state().color_panel.last_hex_rect();
            let base_header = harness.state().color_panel.last_palette_header_rect();
            let base_used = harness.state().color_panel.last_used_rect();
            let base_sidebar = panel_outer_rect(&harness, "sidebar");

            assert!(base_sv.is_positive(), "sv rect missing at {size:?}");
            assert!(base_hex.is_positive(), "hex rect missing at {size:?}");
            assert!(
                base_header.is_positive(),
                "palette header rect missing at {size:?}"
            );
            assert!(base_used.is_positive(), "last used rect missing at {size:?}");
            assert!(
                base_hex.top() < base_hex.bottom()
                    && base_hex.bottom() < base_sv.top()
                    && base_sv.bottom() < base_header.top()
                    && base_header.top() < base_used.top(),
                "unexpected vertical order at {size:?}: hex={base_hex:?} sv={base_sv:?} header={base_header:?} used={base_used:?}"
            );
            assert!(
                base_used.bottom() <= base_sidebar.bottom(),
                "LAST USED clipped past sidebar bottom at {size:?}: used={base_used:?} sidebar={base_sidebar:?}"
            );

            for (name, idx) in [
                ("Endesga 32", endesga_idx),
                ("Stress 120", big_idx),
                ("Default 14", default_idx),
            ] {
                harness.state_mut().state.palette_book.active = idx;
                harness.run_steps(3);
                assert_rect_close(
                    base_sv,
                    harness.state().color_panel.last_sv_rect(),
                    &format!("sv on {name} @ {size:?}"),
                );
                assert_rect_close(
                    base_hex,
                    harness.state().color_panel.last_hex_rect(),
                    &format!("hex on {name} @ {size:?}"),
                );
                assert_rect_close(
                    base_header,
                    harness.state().color_panel.last_palette_header_rect(),
                    &format!("palette header on {name} @ {size:?}"),
                );
                assert_rect_close(
                    base_used,
                    harness.state().color_panel.last_used_rect(),
                    &format!("last used on {name} @ {size:?}"),
                );
                let sidebar = panel_outer_rect(&harness, "sidebar");
                assert!(
                    (sidebar.width() - base_sidebar.width()).abs() < 0.5,
                    "sidebar width drifted on {name} @ {size:?}: {} -> {}",
                    base_sidebar.width(),
                    sidebar.width()
                );
                assert!(
                    harness.state().color_panel.last_used_rect().bottom() <= sidebar.bottom(),
                    "LAST USED clipped on {name} @ {size:?}"
                );
            }

            // Toggling recent_colors empty <-> populated must not shift the top controls or palette header.
            let saved_recents = std::mem::take(&mut harness.state_mut().state.recent_colors);
            harness.run_steps(3);
            assert_rect_close(
                base_sv,
                harness.state().color_panel.last_sv_rect(),
                &format!("sv with empty recents @ {size:?}"),
            );
            assert_rect_close(
                base_hex,
                harness.state().color_panel.last_hex_rect(),
                &format!("hex with empty recents @ {size:?}"),
            );
            assert_rect_close(
                base_header,
                harness.state().color_panel.last_palette_header_rect(),
                &format!("palette header with empty recents @ {size:?}"),
            );

            harness.state_mut().state.recent_colors = saved_recents;
            harness.run_steps(3);
            assert_rect_close(
                base_sv,
                harness.state().color_panel.last_sv_rect(),
                &format!("sv with restored recents @ {size:?}"),
            );
            assert_rect_close(
                base_hex,
                harness.state().color_panel.last_hex_rect(),
                &format!("hex with restored recents @ {size:?}"),
            );
            assert_rect_close(
                base_header,
                harness.state().color_panel.last_palette_header_rect(),
                &format!("palette header with restored recents @ {size:?}"),
            );
            assert_rect_close(
                base_used,
                harness.state().color_panel.last_used_rect(),
                &format!("last used restored @ {size:?}"),
            );
        }
    }

    fn save_zoomed_crop(image: &image::RgbaImage, rect: egui::Rect, scale: u32, name: &str) {
        let max_x = image.width() as f32;
        let max_y = image.height() as f32;
        let x0 = rect.left().floor().clamp(0.0, max_x - 1.0) as u32;
        let y0 = rect.top().floor().clamp(0.0, max_y - 1.0) as u32;
        let x1 = rect.right().ceil().clamp((x0 + 1) as f32, max_x) as u32;
        let y1 = rect.bottom().ceil().clamp((y0 + 1) as f32, max_y) as u32;
        let cw = x1 - x0;
        let ch = y1 - y0;
        let mut out = image::RgbaImage::new(cw * scale, ch * scale);
        for y in 0..ch {
            for x in 0..cw {
                let px = *image.get_pixel(x0 + x, y0 + y);
                for dy in 0..scale {
                    for dx in 0..scale {
                        out.put_pixel(x * scale + dx, y * scale + dy, px);
                    }
                }
            }
        }
        save_png(&out, name);
    }

    #[test]
    fn qa_fg_bg_swatch_overlap_and_selection() {
        use crate::state::ColorSlot;
        let mut state = AppState::new();
        paint_sample(&mut state);
        state.fg = [255, 65, 65, 255];
        state.bg = [229, 165, 110, 255];
        state.picker_target = ColorSlot::Left;

        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);

        let fg_rect = harness.state().color_panel.last_fg_rect();
        let bg_rect = harness.state().color_panel.last_bg_rect();
        assert!(fg_rect.is_positive() && bg_rect.is_positive());

        // Click exposed bottom-right of BG swatch.
        let bg_only = egui::pos2(bg_rect.right() - 4.0, bg_rect.bottom() - 4.0);
        assert!(!fg_rect.contains(bg_only));
        pointer_click(&mut harness, bg_only);
        assert_eq!(
            harness.state().state.picker_target,
            ColorSlot::Right,
            "clicking exposed BG area must select BG"
        );
        let bg_active_img = harness.render().expect("render fg/bg with bg active");
        let crop_rect = fg_rect.union(bg_rect).expand(8.0);
        save_zoomed_crop(&bg_active_img, crop_rect, 4, "wooly_fg_bg_bg_active.png");

        // Click overlapped corner: front FG swatch must win.
        let overlap = fg_rect.intersect(bg_rect);
        assert!(overlap.is_positive(), "FG and BG should overlap slightly");
        pointer_click(&mut harness, overlap.center());
        assert_eq!(
            harness.state().state.picker_target,
            ColorSlot::Left,
            "front FG swatch must win overlap click priority"
        );

        // Semi-transparent swatches: verify rounded checkerboard renders without corner bleed.
        harness.state_mut().state.fg[3] = 140;
        harness.state_mut().state.bg[3] = 140;
        harness.run_steps(3);
        let alpha_img = harness.render().expect("render fg/bg with alpha");
        save_zoomed_crop(&alpha_img, crop_rect, 4, "wooly_fg_bg_alpha.png");
    }
}
