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
use crate::document::{straight_to_premul, Document, HistoryRestore, ScaleFilter};
use crate::palette::parse_palette_bytes;
use crate::recovery::RecoveryEntry;
use crate::selection::Selection;
use crate::settings::{self, ColorTheme};
use crate::state::{AppState, FloatingSelection, LiveFilterBackup};
use crate::tools::{copy_rect, copy_region_selection, ToolKind};
use crate::updater::{self, UpdateApplyResult, UpdateCheckResult};
use color_panel::{ColorPanelAction, ColorPanelState};
use dialogs::{
    resize_document_with_anchor, CanvasFillMode, DialogOutcome, ExportFormat, ModalDialog,
    PendingOverwrite, ResizeAnchor, UpdateDialogState,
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
#[cfg(not(test))]
const AUTOSAVE_SECS: u64 = 30;
const SIDEBAR_MIN_W: f32 = 196.0;
const SIDEBAR_MAX_W: f32 = 360.0;
const MAX_CLOSED_TABS: usize = 10;
const MAX_CLOSED_TAB_BYTES: usize = 128 * 1024 * 1024;

struct ClosedTab {
    doc: Document,
    modified: bool,
    zoom: f64,
    pan_x: f64,
    pan_y: f64,
}

type PastePayload = Option<(i32, i32, Vec<u8>)>;

struct PendingPaste {
    as_new_layer: bool,
    rx: std::sync::mpsc::Receiver<(PastePayload, PastePayload)>,
}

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
    pending_recovery: Vec<RecoveryEntry>,
    unsaved_queue: Vec<u64>,
    unsaved_quit_after: bool,
    pending_quit: bool,
    pending_close_tab: Option<u64>,
    pending_relaunch: bool,
    pending_paste: Option<PendingPaste>,
    #[cfg(not(test))]
    last_autosave_check: Instant,
    toast: Option<(String, Instant)>,
    allow_close: bool,
    pending_update: Option<crate::updater::UpdateInfo>,
    closed_tabs: Vec<ClosedTab>,
    recent_dirty: bool,
    magic_select_seq: u64,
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
        let mut app = Self::from_parts(state, theme, open_paths, true);
        let recovered = crate::recovery::load_recovery_manifest(&crate::recovery::recovery_dir());
        if !recovered.is_empty() {
            let entries = recovered
                .iter()
                .map(|e| (e.tab_id, e.title.clone(), e.original_path.clone()))
                .collect();
            app.pending_recovery = recovered;
            app.modal = Some(ModalDialog::CrashRecovery { entries });
        }
        if app.modal.is_none() {
            if let Some(log) = take_windows_update_failure_log() {
                app.modal = Some(ModalDialog::Alert {
                    title: "Update failed".into(),
                    message: log,
                });
            }
        }
        if app.state.check_updates_on_launch {
            app.io.spawn_check_updates(cc.egui_ctx.clone(), true);
        }
        app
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
            pending_recovery: Vec::new(),
            unsaved_queue: Vec::new(),
            unsaved_quit_after: false,
            pending_quit: false,
            pending_close_tab: None,
            pending_relaunch: false,
            pending_paste: None,
            #[cfg(not(test))]
            last_autosave_check: Instant::now(),
            toast: None,
            allow_close: false,
            pending_update: None,
            closed_tabs: Vec::new(),
            recent_dirty: false,
            magic_select_seq: 0,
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

    fn replace_modal(&mut self, modal: ModalDialog) {
        if self.state.live_filter_backup.is_some() && !dialogs::is_live_filter_modal(&modal) {
            self.cancel_live_filter();
        }
        self.modal = Some(modal);
    }

    fn crash_recovery_entries(&self) -> Vec<(u64, String, Option<PathBuf>)> {
        self.pending_recovery
            .iter()
            .map(|e| (e.tab_id, e.title.clone(), e.original_path.clone()))
            .collect()
    }

    fn show_crash_recovery_modal(&mut self) {
        self.cancel_live_filter();
        let entries = self.crash_recovery_entries();
        self.modal = Some(ModalDialog::CrashRecovery { entries });
    }

    fn begin_unsaved_queue(&mut self, queue: Vec<u64>, quit_after: bool) {
        self.unsaved_queue = queue;
        self.unsaved_quit_after = quit_after;
        self.show_unsaved_modal();
    }

    fn show_unsaved_modal(&mut self) {
        self.cancel_live_filter();
        if self.unsaved_queue.is_empty() {
            self.modal = None;
            return;
        }
        self.modal = Some(ModalDialog::UnsavedChanges {
            tab_queue: self.unsaved_queue.clone(),
            quit_after: self.unsaved_quit_after,
        });
    }

    fn commit_floating_or_warn(&mut self) -> bool {
        if self.state.floating.is_none() {
            return true;
        }
        if canvas::CanvasViewState::commit_floating(&mut self.state) {
            return true;
        }
        if self.state.active_layer_locked() {
            self.show_toast("Layer is locked");
        }
        false
    }

    fn commit_floating_for_tab(&mut self, tab_id: u64) -> bool {
        if !self.state.tab_has_floating(tab_id) {
            return true;
        }
        if tab_id == self.state.active_tab_id {
            return canvas::CanvasViewState::commit_floating(&mut self.state);
        }
        let Some(slot) = self.state.tabs.iter_mut().find(|t| t.id == tab_id) else {
            return false;
        };
        let Some(d) = slot.inactive.as_mut() else {
            return false;
        };
        let Some(floating) = d.floating.take() else {
            return true;
        };
        let active = d.doc.active_layer;
        if d.doc.layers.get(active).is_some_and(|layer| layer.locked) {
            d.floating = Some(floating);
            return false;
        }
        let rasterized = crate::floating::rasterize_floating_to_premul_clipped(
            &floating,
            d.doc.width,
            d.doc.height,
        );
        if let Some((orig_idx, before)) = floating.lifted_before {
            if orig_idx == active {
                if let Some((x, y, w, h, pixels)) = rasterized {
                    if let Some(layer) = d.doc.layers.get_mut(active) {
                        crate::tools::paste_rect_ex(layer, x, y, w, h, &pixels, layer.alpha_lock);
                    }
                }
                if let Some(layer) = d.doc.layers.get_mut(orig_idx) {
                    d.history
                        .commit_pixels(orig_idx, &before, &mut layer.pixels);
                }
                d.modified = true;
            } else {
                let mut doc_before = d.doc.clone();
                if let Some(layer) = doc_before.layers.get_mut(orig_idx) {
                    layer.pixels = before;
                }
                if let Some((x, y, w, h, pixels)) = rasterized {
                    if let Some(layer) = d.doc.layers.get_mut(active) {
                        crate::tools::paste_rect_ex(layer, x, y, w, h, &pixels, layer.alpha_lock);
                    }
                }
                d.history.push_document_snapshot(&doc_before);
                d.modified = true;
            }
        } else {
            match rasterized {
                Some((x, y, w, h, pixels)) => {
                    let before = d.doc.layers.get(active).map(|layer| layer.pixels.clone());
                    if let Some(layer) = d.doc.layers.get_mut(active) {
                        crate::tools::paste_rect_ex(layer, x, y, w, h, &pixels, layer.alpha_lock);
                    }
                    if let (Some(before), Some(layer)) =
                        (before, d.doc.layers.get_mut(active))
                    {
                        d.history
                            .commit_pixels(active, &before, &mut layer.pixels);
                    }
                    d.modified = true;
                }
                None => {
                    if floating.lifted_from_layer {
                        d.modified = true;
                    } else {
                        d.floating = Some(floating);
                        return false;
                    }
                }
            }
        }
        d.document_visual_revision = d.document_visual_revision.wrapping_add(1);
        d.layers_stack_revision = d.layers_stack_revision.wrapping_add(1);
        d.save_revision = d.save_revision.wrapping_add(1);
        true
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.sync_theme(&ctx);
        self.expire_toast();
        self.open_pending_paths(&ctx);
        self.handle_dropped_files(&ctx);
        self.handle_window_close(&ctx);
        self.poll_io(&ctx);
        self.poll_pending_paste(&ctx);
        #[cfg(not(test))]
        self.tick_autosave(&ctx);

        if self.modal.is_none() {
            let prev_tab = consume_key_logical_or_physical(
                &ctx,
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::Tab,
            );
            let next_tab = !prev_tab
                && consume_key_logical_or_physical(
                    &ctx,
                    egui::Modifiers::COMMAND,
                    egui::Key::Tab,
                );
            if prev_tab || next_tab {
                if let Some(focused) = ctx.memory(|m| m.focused()) {
                    ctx.memory_mut(|m| m.surrender_focus(focused));
                }
                self.cycle_tab(if prev_tab { -1 } else { 1 });
            }
        }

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
                    !self.closed_tabs.is_empty(),
                    &mut actions,
                );
            });

        if self.sidebar_open {
            let left_w = self.state.left_sidebar_width.clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W);
            let resp = egui::Panel::left("sidebar")
                .resizable(false)
                .exact_size(left_w)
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
                            self.replace_modal(ModalDialog::NewPalette {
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
            if self.modal.is_none() {
                if let Some((delta_x, stopped)) = show_sidebar_resize_handle(
                    &ctx,
                    "sidebar_resize_handle",
                    resp.response.rect.right(),
                    resp.response.rect.y_range(),
                    &theme,
                ) {
                    if delta_x != 0.0 {
                        self.state.left_sidebar_width =
                            (self.state.left_sidebar_width + delta_x).clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W);
                    }
                    if stopped {
                        settings::persist(&self.state);
                    }
                }
            }
        }

        if self.layers_open {
            let right_w = self.state.right_sidebar_width.clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W);
            let mut layers_action = LayersAction::None;
            let resp = egui::Panel::right("layers")
                .resizable(false)
                .exact_size(right_w)
                .frame(
                    egui::Frame::new()
                        .fill(theme.bg_base)
                        .inner_margin(egui::Margin::same(8)),
                )
                .show(ui, |ui| {
                    layers_action = self.layers_panel.show_layers_panel(
                        ui,
                        &mut self.state,
                        &mut self.atlas,
                        &theme,
                    );
                });
            if self.modal.is_none() {
                if let Some((delta_x, stopped)) = show_sidebar_resize_handle(
                    &ctx,
                    "layers_resize_handle",
                    resp.response.rect.left(),
                    resp.response.rect.y_range(),
                    &theme,
                ) {
                    if delta_x != 0.0 {
                        self.state.right_sidebar_width =
                            (self.state.right_sidebar_width - delta_x).clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W);
                    }
                    if stopped {
                        settings::persist(&self.state);
                    }
                }
            }
            self.handle_layers_action(layers_action);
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
                    let tools_h = 36.0;
                    let options_h = 30.0;
                    let hud_h = 24.0;
                    let tools_rect = egui::Rect::from_min_max(
                        card.min,
                        egui::pos2(card.right(), card.top() + tools_h),
                    );
                    let options_rect = egui::Rect::from_min_max(
                        egui::pos2(card.left(), tools_rect.bottom() + 1.0),
                        egui::pos2(card.right(), tools_rect.bottom() + 1.0 + options_h),
                    );
                    let hud_rect = egui::Rect::from_min_max(
                        egui::pos2(card.left(), card.bottom() - hud_h),
                        card.max,
                    );
                    let canvas_rect = egui::Rect::from_min_max(
                        egui::pos2(card.left(), options_rect.bottom() + 1.0),
                        egui::pos2(card.right(), hud_rect.top() - 1.0),
                    );

                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .max_rect(tools_rect.shrink2(egui::vec2(8.0, 4.0))),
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
                        tools_rect.bottom(),
                        egui::Stroke::new(1.0, theme.border_subtle),
                    );

                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .max_rect(options_rect.shrink2(egui::vec2(8.0, 2.0))),
                        |ui| {
                            ui.horizontal_centered(|ui| {
                                top_bar::show_tool_options_bar(
                                    ui,
                                    &mut self.state,
                                    &theme,
                                    &mut actions,
                                );
                            });
                        },
                    );
                    ui.painter().hline(
                        card.x_range(),
                        options_rect.bottom(),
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
                        if outcome.locked_layer_warning {
                            self.show_toast("Layer is locked");
                        } else if outcome.hidden_layer_paint_warning {
                            self.show_toast("Layer is hidden");
                        }
                        if outcome.color_picked.is_some() || outcome.recent_color_used.is_some() {
                            self.color_panel.sync_from_state(&self.state);
                        }
                        if let Some((x, y, op)) = outcome.pending_magic_select {
                            self.magic_select_seq = self.magic_select_seq.wrapping_add(1);
                            self.io.spawn_magic_select(
                                ctx.clone(),
                                self.magic_select_seq,
                                self.state.active_tab_id,
                                self.state.document_visual_revision,
                                self.state.doc.clone(),
                                x,
                                y,
                                self.state.fill_tolerance,
                                self.state.fill_contiguous,
                                self.state.fill_sample_all_layers,
                                op,
                            );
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
            || canvas::CanvasViewState::has_active_draft(&self.state)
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
        self.cancel_live_filter();
        if !self.pending_recovery.is_empty() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !matches!(self.modal, Some(ModalDialog::CrashRecovery { .. })) {
                self.show_crash_recovery_modal();
            }
            return;
        }
        if self.io.has_in_flight_saves() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.pending_quit = true;
            self.show_toast("Waiting for save to finish…");
            return;
        }
        let dirty = self.dirty_tab_ids();
        if !dirty.is_empty() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.begin_unsaved_queue(dirty, true);
            return;
        }
        self.cancel_live_filter();
        self.allow_close = true;
        #[cfg(not(test))]
        crate::recovery::clear_recovery_dir(&crate::recovery::recovery_dir());
        settings::persist(&self.state);
    }

    #[cfg(not(test))]
    fn tick_autosave(&mut self, ctx: &egui::Context) {
        let any_dirty = self
            .state
            .tab_ids()
            .into_iter()
            .any(|id| self.state.tab_needs_save_prompt(id));
        if any_dirty {
            ctx.request_repaint_after(Duration::from_secs(AUTOSAVE_SECS));
        }
        if self.last_autosave_check.elapsed() < Duration::from_secs(AUTOSAVE_SECS) {
            return;
        }
        self.last_autosave_check = Instant::now();
        let dir = crate::recovery::recovery_dir();
        for tab_id in self.state.tab_ids() {
            if !self.state.tab_needs_save_prompt(tab_id) {
                continue;
            }
            let Some(rev) = self.state.tab_save_revision(tab_id) else {
                continue;
            };
            if self.state.autosaved_revisions.get(&tab_id) == Some(&rev) {
                continue;
            }
            let Some(doc) = clone_tab_doc_with_floating_committed(&self.state, tab_id) else {
                continue;
            };
            let title = self.state.tab_display_base_name(tab_id);
            self.io
                .spawn_recovery_write(ctx.clone(), dir.clone(), tab_id, rev, doc, title);
        }
    }

    fn cancel_live_filter(&mut self) {
        if let Some(backup) = self.state.live_filter_backup.take() {
            if backup.tab_id == self.state.active_tab_id {
                if let Some(layer) = self.state.doc.layers.get_mut(backup.layer_index) {
                    layer.pixels = backup.before;
                    self.state.modified = backup.was_modified;
                    self.state.bump_stack_revision();
                }
            }
        }
        if self
            .modal
            .as_ref()
            .is_some_and(dialogs::is_live_filter_modal)
        {
            self.modal = None;
        }
    }

    fn handle_layers_action(&mut self, action: LayersAction) {
        if matches!(action, LayersAction::None) {
            return;
        }
        self.cancel_live_filter();
        match action {
            LayersAction::None => {}
            LayersAction::CommitFloatingFirst(next) => {
                if self.commit_floating_or_warn() {
                    self.handle_layers_action(*next);
                }
            }
            LayersAction::AddLayer => {
                if self.commit_floating_or_warn() {
                    self.state.add_layer_above_active_undoable();
                }
            }
            LayersAction::DuplicateActive => {
                if self.commit_floating_or_warn() {
                    self.state.duplicate_active_layer_undoable();
                }
            }
            LayersAction::MoveLayerUp => {
                if self.commit_floating_or_warn() {
                    layers_panel::move_active_layer_up(&mut self.state);
                }
            }
            LayersAction::MoveLayerDown => {
                if self.commit_floating_or_warn() {
                    layers_panel::move_active_layer_down(&mut self.state);
                }
            }
            LayersAction::MergeDownActive => {
                if self.commit_floating_or_warn() {
                    layers_panel::merge_active_down(&mut self.state);
                }
            }
            LayersAction::DuplicateAt(idx) => {
                if self.commit_floating_or_warn() && idx < self.state.doc.layers.len() {
                    self.state.doc.active_layer = idx;
                    self.state.duplicate_active_layer_undoable();
                }
            }
            LayersAction::MergeDownAt(idx) => {
                if self.commit_floating_or_warn() && idx < self.state.doc.layers.len() {
                    self.state.doc.active_layer = idx;
                    if self.state.merge_down_undoable(idx) {
                        self.canvas.invalidate_textures();
                    }
                }
            }
            LayersAction::MoveLayer { from, to } => {
                if self.commit_floating_or_warn() {
                    self.state.move_layer_undoable(from, to);
                }
            }
            LayersAction::RequestDeleteLayer {
                tab_id,
                layer_idx,
                layer_name,
            } => {
                self.replace_modal(ModalDialog::DeleteLayerConfirm {
                    owner_tab_id: tab_id,
                    layer_idx,
                    layer_name,
                });
            }
            LayersAction::ClearLayer(idx) => {
                if self.commit_floating_or_warn() {
                    if self.state.doc.layers.get(idx).is_some_and(|l| l.locked) {
                        self.show_toast("Layer is locked");
                    } else {
                        self.state.clear_layer_undoable(idx);
                    }
                }
            }
            LayersAction::MergeVisible => {
                if self.commit_floating_or_warn() && self.state.merge_visible_undoable() {
                    self.canvas.invalidate_textures();
                }
            }
            LayersAction::FlattenImage => {
                if self.commit_floating_or_warn() && self.state.flatten_visible_undoable() {
                    self.canvas.invalidate_textures();
                }
            }
            LayersAction::FlipLayerX(idx) => self.run_layer_transform(idx, |s, i| s.flip_layer_x_undoable(i)),
            LayersAction::FlipLayerY(idx) => self.run_layer_transform(idx, |s, i| s.flip_layer_y_undoable(i)),
            LayersAction::RotateLayerCw(idx) => self.run_layer_transform(idx, |s, i| s.rotate_layer_90_cw_undoable(i)),
            LayersAction::RotateLayerCcw(idx) => self.run_layer_transform(idx, |s, i| s.rotate_layer_90_ccw_undoable(i)),
            LayersAction::RotateLayer180(idx) => self.run_layer_transform(idx, |s, i| s.rotate_layer_180_undoable(i)),
        }
    }

    fn run_layer_transform(&mut self, idx: usize, op: impl FnOnce(&mut AppState, usize) -> bool) {
        if !self.commit_floating_or_warn() {
            return;
        }
        if self.state.doc.layers.get(idx).is_some_and(|l| l.locked) {
            self.show_toast("Layer is locked");
            return;
        }
        op(&mut self.state, idx);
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
        for event in events {
            match event {
                IoEvent::OpenPicked(paths) => {
                    for path in paths {
                        self.io.spawn_load_file(ctx.clone(), path);
                    }
                }
                IoEvent::DocumentLoaded {
                    path,
                    result,
                    notice,
                } => match result {
                    Ok(doc) => {
                        self.adopt_loaded_document(doc);
                        settings::record_recent_open_no_persist(&mut self.state, path);
                        self.recent_dirty = true;
                        if let Some(msg) = notice {
                            self.show_toast(msg);
                        }
                    }
                    Err(err) => {
                        self.replace_modal(ModalDialog::Alert {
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
                    needs_overwrite_confirm,
                } => {
                    if needs_overwrite_confirm {
                        self.replace_modal(ModalDialog::OverwriteConfirm {
                            path,
                            pending: PendingOverwrite::Save {
                                tab_id,
                                close_after,
                                quit_after,
                            },
                        });
                    } else {
                        self.handle_save_path_picked(ctx, tab_id, path, close_after, quit_after);
                    }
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
                            self.state.autosaved_revisions.remove(&tab_id);
                            #[cfg(not(test))]
                            crate::recovery::remove_recovery_entry(
                                &crate::recovery::recovery_dir(),
                                tab_id,
                            );
                        } else {
                            self.state.set_tab_path_keep_modified(tab_id, path.clone());
                        }
                        settings::record_recent_open_no_persist(&mut self.state, path);
                        self.recent_dirty = true;
                        self.show_toast("Saved");
                        if close_after {
                            if self.state.tab_needs_save_prompt(tab_id) {
                                if self.unsaved_queue.first() != Some(&tab_id) {
                                    self.unsaved_queue.retain(|&id| id != tab_id);
                                    self.unsaved_queue.insert(0, tab_id);
                                }
                                self.show_unsaved_modal();
                            } else {
                                self.close_tab_now(tab_id);
                                self.unsaved_queue.retain(|&id| id != tab_id);
                                if quit_after || self.unsaved_quit_after {
                                    self.try_quit(ctx);
                                } else {
                                    self.continue_unsaved_queue(ctx);
                                }
                            }
                        } else if quit_after {
                            self.try_quit(ctx);
                        } else if self.unsaved_queue.first() == Some(&tab_id)
                            && !self.state.tab_needs_save_prompt(tab_id)
                        {
                            self.close_tab_now(tab_id);
                            self.unsaved_queue.retain(|&id| id != tab_id);
                            if self.unsaved_quit_after {
                                self.try_quit(ctx);
                            } else {
                                self.continue_unsaved_queue(ctx);
                            }
                        } else if self.pending_update.is_some()
                            && !self.io.has_in_flight_saves()
                            && self.modal.is_none()
                            && self.unsaved_queue.is_empty()
                        {
                            self.try_quit(ctx);
                        }
                        if self.pending_close_tab == Some(tab_id)
                            && self.state.tab_doc(tab_id).is_some()
                        {
                            self.pending_close_tab = None;
                            self.request_close_tab(tab_id);
                        }
                    }
                    Err(err) => {
                        self.pending_quit = false;
                        self.pending_close_tab = None;
                        self.replace_modal(ModalDialog::Alert {
                            title: "Could not save".into(),
                            message: err,
                        });
                    }
                },
                IoEvent::PaletteImportPicked { path, bytes } => match bytes {
                    Ok(raw) => match parse_palette_bytes(&raw) {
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
                            self.replace_modal(ModalDialog::Alert {
                                title: "Could not import palette".into(),
                                message: err,
                            });
                        }
                    },
                    Err(err) => {
                        self.replace_modal(ModalDialog::Alert {
                            title: "Could not import palette".into(),
                            message: err,
                        });
                    }
                },
                IoEvent::PaletteExportPathPicked {
                    path,
                    suggested_name,
                    colors,
                    needs_overwrite_confirm,
                } => {
                    if needs_overwrite_confirm {
                        self.replace_modal(ModalDialog::OverwriteConfirm {
                            path,
                            pending: PendingOverwrite::Palette {
                                suggested_name,
                                colors,
                            },
                        });
                    } else {
                        self.io.spawn_write_palette_file(
                            ctx.clone(),
                            path,
                            suggested_name,
                            colors,
                        );
                    }
                }
                IoEvent::ExportPathPicked {
                    tab_id,
                    path,
                    jpeg_quality,
                    needs_overwrite_confirm,
                } => {
                    if needs_overwrite_confirm {
                        self.replace_modal(ModalDialog::OverwriteConfirm {
                            path,
                            pending: PendingOverwrite::Export {
                                tab_id,
                                jpeg_quality,
                            },
                        });
                    } else if let Some(doc) =
                        clone_tab_doc_with_floating_committed(&self.state, tab_id)
                    {
                        self.io
                            .spawn_export_document(ctx.clone(), doc, path, jpeg_quality);
                    }
                }
                IoEvent::DocumentExported { path, result } => match result {
                    Ok(()) => {
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("image");
                        self.show_toast(format!("Exported ({name})"));
                    }
                    Err(err) => {
                        self.pending_quit = false;
                        self.replace_modal(ModalDialog::Alert {
                            title: "Could not export image".into(),
                            message: err,
                        });
                    }
                },
                IoEvent::RecoverySaved { tab_id, revision } => {
                    self.state.autosaved_revisions.insert(tab_id, revision);
                }
                IoEvent::MagicSelectDone {
                    seq,
                    tab_id,
                    doc_revision,
                    op,
                    selection,
                } => {
                    if seq == self.magic_select_seq
                        && tab_id == self.state.active_tab_id
                        && doc_revision == self.state.document_visual_revision
                    {
                        match selection {
                            Some(incoming) => {
                                if op == crate::selection::SelectionOp::Replace
                                    || self.state.selection.is_none()
                                {
                                    self.state.selection = Some(incoming);
                                } else {
                                    self.state.selection = Selection::combine(
                                        self.state.selection.as_ref(),
                                        incoming,
                                        op,
                                        self.state.doc.width,
                                        self.state.doc.height,
                                    );
                                }
                            }
                            None => {
                                if op == crate::selection::SelectionOp::Replace {
                                    self.state.selection = None;
                                }
                            }
                        }
                    }
                }
                IoEvent::PaletteExportDone { path, result } => match result {
                    Ok(()) => {
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("palette");
                        self.show_toast(format!("Palette exported ({name})"));
                    }
                    Err(err) => {
                        self.pending_quit = false;
                        self.replace_modal(ModalDialog::Alert {
                            title: "Could not export palette".into(),
                            message: err,
                        });
                    }
                },
                IoEvent::UpdateCheckDone { result, silent } => {
                    if silent {
                        if let Ok(UpdateCheckResult::UpdateAvailable(info)) = result {
                            if self.modal.is_none() {
                                self.replace_modal(ModalDialog::Update(
                                    UpdateDialogState::Available(info),
                                ));
                            }
                        }
                    } else {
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
                        self.replace_modal(ModalDialog::Update(next));
                    }
                }
                IoEvent::UpdateApplyDone(result) => match result {
                    Ok(UpdateApplyResult::ReadyToRelaunch { exe, args }) => {
                        settings::persist(&self.state);
                        if let Err(err) = updater::spawn_relaunch_helper(&exe, &args) {
                            self.replace_modal(ModalDialog::Update(UpdateDialogState::Error(
                                err.to_string(),
                            )));
                        } else {
                            self.pending_relaunch = true;
                            self.try_quit(ctx);
                        }
                    }
                    Ok(UpdateApplyResult::ExitForWindowsReplace) => {
                        settings::persist(&self.state);
                        self.pending_relaunch = true;
                        self.try_quit(ctx);
                    }
                    Err(err) => {
                        self.replace_modal(ModalDialog::Update(UpdateDialogState::Error(err)));
                    }
                },
            }
        }
        if self.pending_quit
            && !self.io.has_in_flight_saves()
            && self.modal.is_none()
            && self.unsaved_queue.is_empty()
        {
            self.pending_quit = false;
            self.try_quit(ctx);
        }
        if self.recent_dirty && self.io.pending_load_count() == 0 {
            settings::persist(&self.state);
            self.recent_dirty = false;
        }
    }

    fn poll_pending_paste(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.pending_paste.as_ref() else {
            return;
        };
        let Ok((fallback, result)) = pending.rx.try_recv() else {
            return;
        };
        let as_new_layer = pending.as_new_layer;
        self.pending_paste = None;
        if self.state.clipboard.is_none() {
            self.state.clipboard = fallback;
        }
        let Some((w, h, premul)) = result else {
            return;
        };
        if as_new_layer {
            self.finish_paste_as_new_layer(w, h, premul);
        } else {
            self.finish_paste(w, h, premul);
        }
        ctx.request_repaint();
    }

    fn adopt_loaded_document(&mut self, doc: Document) {
        if let Some(path) = doc.path.as_deref() {
            if let Some(existing) = self.state.find_tab_by_path(path) {
                self.cancel_live_filter();
                self.layers_panel.flush_pending_edits(&mut self.state);
                canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
                if self.state.switch_to_tab(existing) {
                    self.canvas.invalidate_textures();
                }
                return;
            }
        }
        self.cancel_live_filter();
        self.layers_panel.flush_pending_edits(&mut self.state);
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if self.state.can_reuse_active_pristine_tab() {
            self.state.replace_active_tab_document(doc, false, false);
        } else {
            self.state.add_tab(doc, false, false, true);
        }
        self.canvas.invalidate_textures();
        self.state.active_tab_needs_fit = true;
    }

    fn should_warn_flatten_save(&self, tab_id: u64, path: &std::path::Path) -> bool {
        let is_multi_layer = self
            .state
            .tab_doc(tab_id)
            .is_some_and(|d| d.layers.len() > 1);
        let is_ora = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("ora"));
        is_multi_layer && !is_ora
    }

    fn handle_save_path_picked(
        &mut self,
        ctx: &egui::Context,
        tab_id: u64,
        path: PathBuf,
        close_after: bool,
        quit_after: bool,
    ) {
        if self.should_warn_flatten_save(tab_id, &path) {
            self.replace_modal(ModalDialog::FlattenSaveWarning {
                tab_id,
                path,
                close_after,
                quit_after,
            });
        } else {
            self.start_save_or_continue(ctx, tab_id, path, close_after, quit_after);
        }
    }

    fn start_save_or_continue(
        &mut self,
        ctx: &egui::Context,
        tab_id: u64,
        path: PathBuf,
        close_after: bool,
        quit_after: bool,
    ) {
        if !self.start_save(ctx, tab_id, path, close_after, quit_after) && close_after {
            self.unsaved_queue.retain(|&id| id != tab_id);
            self.continue_unsaved_queue(ctx);
        }
    }

    fn start_save(
        &mut self,
        ctx: &egui::Context,
        tab_id: u64,
        path: PathBuf,
        close_after: bool,
        quit_after: bool,
    ) -> bool {
        if !self.commit_floating_for_tab(tab_id) {
            return false;
        }
        let Some(doc) = clone_tab_doc_with_floating_committed(&self.state, tab_id) else {
            return false;
        };
        let Some(started_save_revision) = self.state.tab_save_revision(tab_id) else {
            return false;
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
            return false;
        }
        true
    }

    fn request_save(&mut self, ctx: &egui::Context, tab_id: u64, close_after: bool, quit_after: bool) {
        if self.io.is_saving_tab(tab_id) {
            self.show_toast("Waiting for save to finish…");
            return;
        }
        let path = self.state.tab_doc(tab_id).and_then(|d| d.path.clone());
        if let Some(path) = path {
            self.start_save_or_continue(ctx, tab_id, path, close_after, quit_after);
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
        let (shift, alt, command_or_ctrl) = ctx.input(|i| {
            (
                i.modifiers.shift,
                i.modifiers.alt,
                i.modifiers.command || i.modifiers.ctrl,
            )
        });
        let _ = (alt, command_or_ctrl);

        let shortcuts_blocked = self.modal.is_some()
            || self.state.brush_stroke_in_progress
            || self.state.floating_drag.is_some()
            || self.state.crop_draft.is_some()
            || self.state.text_draft.is_some()
            || self.state.curve_draft.is_some()
            || self.state.polygon_draft.is_some()
            || !self.state.lasso_points.is_empty()
            || self.state.shape_drag_preview.is_some();
        if shortcuts_blocked {
            return;
        }

        let consume = |key: egui::Key, modifiers: egui::Modifiers| {
            consume_key_logical_or_physical(ctx, modifiers, key)
        };

        if consume(egui::Key::N, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::NewTab);
        }
        if consume(egui::Key::O, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::Open);
        }
        if consume(egui::Key::T, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT) {
            self.handle_top_bar_action(ctx, TopBarAction::ReopenClosedTab);
        }
        if consume(egui::Key::S, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT) {
            self.handle_top_bar_action(ctx, TopBarAction::SaveAs);
        } else if consume(egui::Key::S, egui::Modifiers::COMMAND) {
            self.handle_top_bar_action(ctx, TopBarAction::Save);
        }
        if consume(egui::Key::E, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::Export);
        }
        if consume(egui::Key::W, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::CloseTab(self.state.active_tab_id));
        }
        if consume(egui::Key::Q, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::Quit);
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
        if consume(egui::Key::C, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT) {
            self.handle_top_bar_action(ctx, TopBarAction::CopyMerged);
        } else if consume(egui::Key::C, egui::Modifiers::COMMAND) {
            self.handle_top_bar_action(ctx, TopBarAction::Copy);
        }
        if consume(egui::Key::V, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT) {
            self.handle_top_bar_action(ctx, TopBarAction::PasteAsNewLayer);
        } else if consume(egui::Key::V, egui::Modifiers::COMMAND) {
            self.handle_top_bar_action(ctx, TopBarAction::Paste);
        }
        if consume(egui::Key::I, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT) {
            self.handle_top_bar_action(ctx, TopBarAction::InvertSelection);
        } else if consume(egui::Key::I, egui::Modifiers::COMMAND) {
            self.handle_top_bar_action(ctx, TopBarAction::FilterInvert);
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
                if !canvas::CanvasViewState::commit_floating(&mut self.state)
                    && self.state.active_layer_locked()
                {
                    self.show_toast("Layer is locked");
                }
            } else if self.state.curve_draft.is_some() {
                if !canvas::CanvasViewState::commit_curve_draft(&mut self.state)
                    && self.state.active_layer_locked()
                {
                    self.show_toast("Layer is locked");
                }
            } else if self.state.polygon_draft.is_some() {
                if !canvas::CanvasViewState::commit_polygon_draft(&mut self.state)
                    && self.state.active_layer_locked()
                {
                    self.show_toast("Layer is locked");
                }
            } else if self.state.crop_draft.is_some()
                && canvas::CanvasViewState::apply_crop_draft(&mut self.state)
            {
                self.canvas.invalidate_textures();
            }
        }
        if consume(egui::Key::Escape, egui::Modifiers::NONE) {
            if !canvas::CanvasViewState::cancel_text_draft(&mut self.state)
                && !canvas::CanvasViewState::cancel_curve_draft(&mut self.state)
                && !canvas::CanvasViewState::cancel_polygon_draft(&mut self.state)
                && !canvas::CanvasViewState::cancel_crop_draft(&mut self.state)
                && !canvas::CanvasViewState::cancel_floating(&mut self.state)
            {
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
            if self.state.floating.is_some() {
                for (key, vx, vy) in [
                    (egui::Key::ArrowLeft, -1.0, 0.0),
                    (egui::Key::ArrowRight, 1.0, 0.0),
                    (egui::Key::ArrowUp, 0.0, -1.0),
                    (egui::Key::ArrowDown, 0.0, 1.0),
                ] {
                    if consume(key, egui::Modifiers::SHIFT) {
                        canvas::CanvasViewState::nudge_floating(&mut self.state, vx * 10.0, vy * 10.0);
                    } else if consume(key, egui::Modifiers::NONE) {
                        canvas::CanvasViewState::nudge_floating(&mut self.state, vx, vy);
                    }
                }
            }
            if consume(egui::Key::OpenBracket, egui::Modifiers::NONE) {
                self.nudge_brush_size(false);
            }
            if consume(egui::Key::CloseBracket, egui::Modifiers::NONE) {
                self.nudge_brush_size(true);
            }
            let tool_matched = self.handle_tool_keybinds(ctx);
            if !tool_matched {
                if consume(egui::Key::X, egui::Modifiers::NONE) && !shift {
                    self.color_panel.swap_fg_bg(&mut self.state);
                }
                if consume(egui::Key::D, egui::Modifiers::NONE) && !shift {
                    self.color_panel.reset_default_colors(&mut self.state);
                }
            }
        }
    }

    fn handle_tool_keybinds(&mut self, ctx: &egui::Context) -> bool {
        let binds = self.state.tool_keybinds.clone();
        for (tool, bound) in binds {
            let Some(ch) = bound else {
                continue;
            };
            let key_matched = char_to_egui_key(ch).is_some_and(|key| {
                consume_key_logical_or_physical(ctx, egui::Modifiers::NONE, key)
            });
            let text_matched = ctx.input_mut(|i| {
                let before = i.events.len();
                i.events.retain(|e| match e {
                    egui::Event::Text(t) => !t
                        .chars()
                        .next()
                        .is_some_and(|c| c.eq_ignore_ascii_case(&ch)),
                    _ => true,
                });
                i.events.len() != before
            });
            if key_matched || text_matched {
                canvas::CanvasViewState::switch_tool(&mut self.state, tool);
                return true;
            }
        }
        false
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
        self.cancel_live_filter();
        self.layers_panel.flush_pending_edits(&mut self.state);
        let idx = self.state.active_tab_index() as i32;
        let next = (idx + delta).rem_euclid(ids.len() as i32) as usize;
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if self.state.switch_to_tab(ids[next]) {
            self.canvas.invalidate_textures();
        }
    }

    fn handle_top_bar_action(&mut self, ctx: &egui::Context, action: TopBarAction) {
        if self.state.live_filter_backup.is_some()
            && self
                .modal
                .as_ref()
                .is_some_and(dialogs::is_live_filter_modal)
        {
            self.cancel_live_filter();
        }
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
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
            TopBarAction::Export => self.open_export_dialog(),
            TopBarAction::CloseTab(id) => self.request_close_tab(id),
            TopBarAction::CloseOthers(keep) => self.request_close_others(keep),
            TopBarAction::CloseTabsToRight(anchor) => self.request_close_tabs_to_right(anchor),
            TopBarAction::DuplicateTab(id) => self.duplicate_tab(id),
            TopBarAction::ReopenClosedTab => self.reopen_closed_tab(),
            TopBarAction::Quit => self.request_quit(ctx),
            TopBarAction::Undo => self.undo(),
            TopBarAction::Redo => self.redo(),
            TopBarAction::Cut => self.cut(),
            TopBarAction::Copy => self.copy(),
            TopBarAction::CopyMerged => self.copy_merged(),
            TopBarAction::Paste => self.paste(ctx),
            TopBarAction::PasteAsNewLayer => self.paste_as_new_layer(ctx),
            TopBarAction::SelectAll => canvas::CanvasViewState::select_all(&mut self.state),
            TopBarAction::Deselect => canvas::CanvasViewState::deselect(&mut self.state),
            TopBarAction::InvertSelection => {
                canvas::CanvasViewState::invert_selection(&mut self.state);
            }
            TopBarAction::Delete => {
                if self.state.active_layer_locked() && self.state.floating.is_none() {
                    self.show_toast("Layer is locked");
                } else {
                    canvas::CanvasViewState::delete_selection_or_floating(&mut self.state);
                }
            }
            TopBarAction::ResizeCanvas => self.open_resize_dialog(),
            TopBarAction::ScaleImage => self.open_scale_image_dialog(),
            TopBarAction::CropToSelection => self.crop_to_selection(),
            TopBarAction::FlipHorizontal => self.transform_canvas(|doc| doc.flip_x()),
            TopBarAction::FlipVertical => self.transform_canvas(|doc| doc.flip_y()),
            TopBarAction::RotateCw => self.transform_canvas(|doc| doc.rotate_90_cw()),
            TopBarAction::RotateCcw => self.transform_canvas(|doc| doc.rotate_90_ccw()),
            TopBarAction::Rotate180 => self.transform_canvas(|doc| doc.rotate_180()),
            TopBarAction::LayerAdd => {
                if self.commit_floating_or_warn() {
                    self.state.add_layer_above_active_undoable();
                }
            }
            TopBarAction::LayerDuplicate => {
                if self.commit_floating_or_warn() {
                    self.state.duplicate_active_layer_undoable();
                }
            }
            TopBarAction::LayerDelete => {
                if self.state.active_layer_locked() {
                    self.show_toast("Layer is locked");
                } else if self.commit_floating_or_warn() && self.state.doc.layers.len() > 1 {
                    let idx = self.state.doc.active_layer;
                    let name = self
                        .state
                        .doc
                        .layers
                        .get(idx)
                        .map(|l| {
                            if l.name.is_empty() {
                                format!("Layer {}", idx + 1)
                            } else {
                                l.name.clone()
                            }
                        })
                        .unwrap_or_default();
                    self.replace_modal(ModalDialog::DeleteLayerConfirm {
                        owner_tab_id: self.state.active_tab_id,
                        layer_idx: idx,
                        layer_name: name,
                    });
                }
            }
            TopBarAction::LayerClear => {
                let idx = self.state.doc.active_layer;
                self.handle_layers_action(LayersAction::ClearLayer(idx));
            }
            TopBarAction::LayerMergeDown => {
                if self.commit_floating_or_warn() {
                    let idx = self.state.doc.active_layer;
                    if self.state.merge_down_undoable(idx) {
                        self.canvas.invalidate_textures();
                    }
                }
            }
            TopBarAction::LayerMergeVisible => {
                self.handle_layers_action(LayersAction::MergeVisible);
            }
            TopBarAction::LayerFlatten => {
                self.handle_layers_action(LayersAction::FlattenImage);
            }
            TopBarAction::LayerToggleAlphaLock => {
                if self.commit_floating_or_warn() {
                    let idx = self.state.doc.active_layer;
                    if let Some(layer) = self.state.doc.layers.get(idx) {
                        let next = !layer.alpha_lock;
                        self.state.set_layer_alpha_lock_undoable(idx, next);
                    }
                }
            }
            TopBarAction::LayerToggleLock => {
                if self.commit_floating_or_warn() {
                    let idx = self.state.doc.active_layer;
                    if let Some(layer) = self.state.doc.layers.get(idx) {
                        let next = !layer.locked;
                        self.state.set_layer_locked_undoable(idx, next);
                    }
                }
            }
            TopBarAction::LayerFlipX => {
                let idx = self.state.doc.active_layer;
                self.handle_layers_action(LayersAction::FlipLayerX(idx));
            }
            TopBarAction::LayerFlipY => {
                let idx = self.state.doc.active_layer;
                self.handle_layers_action(LayersAction::FlipLayerY(idx));
            }
            TopBarAction::LayerRotateCw => {
                let idx = self.state.doc.active_layer;
                self.handle_layers_action(LayersAction::RotateLayerCw(idx));
            }
            TopBarAction::LayerRotateCcw => {
                let idx = self.state.doc.active_layer;
                self.handle_layers_action(LayersAction::RotateLayerCcw(idx));
            }
            TopBarAction::LayerRotate180 => {
                let idx = self.state.doc.active_layer;
                self.handle_layers_action(LayersAction::RotateLayer180(idx));
            }
            TopBarAction::FilterInvert => self.apply_instant_filter(|layer, clip| {
                crate::document::filters::invert_colors(layer, clip)
            }),
            TopBarAction::FilterDesaturate => self.apply_instant_filter(|layer, clip| {
                crate::document::filters::desaturate(layer, clip)
            }),
            TopBarAction::FilterBrightnessContrast => {
                self.open_live_filter(ModalDialog::BrightnessContrast {
                    brightness: 0.0,
                    contrast: 0.0,
                    last_applied: (0.0, 0.0),
                });
            }
            TopBarAction::FilterHueSaturation => {
                self.open_live_filter(ModalDialog::HueSaturation {
                    hue: 0.0,
                    saturation: 0.0,
                    lightness: 0.0,
                    last_applied: (0.0, 0.0, 0.0),
                });
            }
            TopBarAction::FilterGaussianBlur => {
                self.open_live_filter(ModalDialog::GaussianBlur {
                    radius: 0.0,
                    last_applied: 0.0,
                });
            }
            TopBarAction::TogglePixelGrid => {
                self.state.show_pixel_grid = !self.state.show_pixel_grid;
                settings::persist(&self.state);
            }
            TopBarAction::ZoomIn => {
                if self.canvas.last_viewport_rect.is_positive() {
                    canvas::CanvasViewState::zoom_step(
                        &mut self.state,
                        self.canvas.last_viewport_rect,
                        1.25,
                    );
                }
            }
            TopBarAction::ZoomOut => {
                if self.canvas.last_viewport_rect.is_positive() {
                    canvas::CanvasViewState::zoom_step(
                        &mut self.state,
                        self.canvas.last_viewport_rect,
                        1.0 / 1.25,
                    );
                }
            }
            TopBarAction::Zoom100 => {
                if self.canvas.last_viewport_rect.is_positive() {
                    canvas::CanvasViewState::zoom_100(
                        &mut self.state,
                        self.canvas.last_viewport_rect,
                    );
                }
            }
            TopBarAction::ZoomFit => {
                if self.canvas.last_viewport_rect.is_positive() {
                    canvas::CanvasViewState::zoom_to_fit(
                        &mut self.state,
                        self.canvas.last_viewport_rect,
                    );
                }
            }
            TopBarAction::ToggleSidebar => self.sidebar_open = !self.sidebar_open,
            TopBarAction::ToggleLayers => self.layers_open = !self.layers_open,
            TopBarAction::NewPalette => {
                self.replace_modal(ModalDialog::NewPalette {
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
            TopBarAction::SetPressureSize(enabled) => {
                self.state.pressure_size = enabled;
                settings::persist(&self.state);
            }
            TopBarAction::SetPressureOpacity(enabled) => {
                self.state.pressure_opacity = enabled;
                settings::persist(&self.state);
            }
            TopBarAction::SetCheckUpdatesOnLaunch(enabled) => {
                self.state.check_updates_on_launch = enabled;
                settings::persist(&self.state);
            }
            TopBarAction::Keybinds => {
                self.replace_modal(ModalDialog::Keybinds {
                    draft: self.state.tool_keybinds.clone(),
                    capturing: None,
                    error: None,
                });
            }
            TopBarAction::CheckUpdates => {
                self.replace_modal(ModalDialog::Update(UpdateDialogState::Checking));
                self.io.spawn_check_updates(ctx.clone(), false);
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
            TopBarAction::CommitActiveDraft => {
                if self.state.floating.is_some() {
                    if !canvas::CanvasViewState::commit_floating(&mut self.state)
                        && self.state.active_layer_locked()
                    {
                        self.show_toast("Layer is locked");
                    }
                } else if self.state.curve_draft.is_some() {
                    if !canvas::CanvasViewState::commit_curve_draft(&mut self.state)
                        && self.state.active_layer_locked()
                    {
                        self.show_toast("Layer is locked");
                    }
                } else if self.state.polygon_draft.is_some() {
                    if !canvas::CanvasViewState::commit_polygon_draft(&mut self.state)
                        && self.state.active_layer_locked()
                    {
                        self.show_toast("Layer is locked");
                    }
                } else if self.state.text_draft.is_some() {
                    if !canvas::CanvasViewState::commit_text_draft(&mut self.state)
                        && self.state.active_layer_locked()
                    {
                        self.show_toast("Layer is locked");
                    }
                } else if self.state.crop_draft.is_some()
                    && canvas::CanvasViewState::apply_crop_draft(&mut self.state)
                {
                    self.canvas.invalidate_textures();
                }
            }
            TopBarAction::CancelActiveDraft => {
                if !canvas::CanvasViewState::cancel_text_draft(&mut self.state)
                    && !canvas::CanvasViewState::cancel_curve_draft(&mut self.state)
                    && !canvas::CanvasViewState::cancel_polygon_draft(&mut self.state)
                    && !canvas::CanvasViewState::cancel_crop_draft(&mut self.state)
                {
                    canvas::CanvasViewState::cancel_floating(&mut self.state);
                }
            }
            TopBarAction::FloatFlipH => {
                if let Some(f) = self.state.floating.as_mut() {
                    f.flip_h = !f.flip_h;
                    self.state.modified = true;
                    self.state.bump_floating_revision();
                }
            }
            TopBarAction::FloatFlipV => {
                if let Some(f) = self.state.floating.as_mut() {
                    f.flip_v = !f.flip_v;
                    self.state.modified = true;
                    self.state.bump_floating_revision();
                }
            }
            TopBarAction::FloatRotateCw => {
                if let Some(f) = self.state.floating.as_mut() {
                    f.angle_deg = (f.angle_deg + 90.0).rem_euclid(360.0);
                    self.state.modified = true;
                    self.state.bump_floating_revision();
                }
            }
            TopBarAction::FloatRotateCcw => {
                if let Some(f) = self.state.floating.as_mut() {
                    f.angle_deg = (f.angle_deg - 90.0).rem_euclid(360.0);
                    self.state.modified = true;
                    self.state.bump_floating_revision();
                }
            }
        }
    }

    fn open_scale_image_dialog(&mut self) {
        if !self.commit_floating_or_warn() {
            return;
        }
        let dw = self.state.doc.width;
        let dh = self.state.doc.height;
        self.replace_modal(ModalDialog::ScaleImage {
            width: dw as i32,
            height: dh as i32,
            lock_aspect: true,
            aspect: dw as f64 / dh.max(1) as f64,
            filter: ScaleFilter::Lanczos3,
        });
    }

    fn open_export_dialog(&mut self) {
        if !self.commit_floating_or_warn() {
            return;
        }
        self.replace_modal(ModalDialog::ExportImage {
            format: ExportFormat::Png,
            jpeg_quality: 90,
        });
    }

    fn crop_to_selection(&mut self) {
        if !self.commit_floating_or_warn() {
            return;
        }
        let Some(sel) = &self.state.selection else {
            return;
        };
        let Some((sx, sy, sw, sh)) = sel.bounds() else {
            return;
        };
        let dw = self.state.doc.width as i32;
        let dh = self.state.doc.height as i32;
        let x0 = sx.max(0);
        let y0 = sy.max(0);
        let x1 = sx.saturating_add(sw).min(dw);
        let y1 = sy.saturating_add(sh).min(dh);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let w = (x1 - x0) as u32;
        let h = (y1 - y0) as u32;
        if self
            .state
            .push_document_snapshot_and_apply(true, |doc| doc.crop(x0, y0, w, h))
        {
            self.state.active_tab_needs_fit = true;
            self.canvas.invalidate_textures();
        }
    }

    fn apply_instant_filter(
        &mut self,
        f: impl FnOnce(&mut crate::document::Layer, Option<&Selection>) -> Option<crate::tools::DirtyRect>,
    ) {
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if !self.commit_floating_or_warn() {
            return;
        }
        if self.state.active_layer_locked() {
            self.show_toast("Layer is locked");
            return;
        }
        self.state.begin_stroke_undo();
        let dirty = {
            let clip = self.state.selection.as_ref();
            let Some(layer) = self.state.doc.active_layer_mut() else {
                self.state.undo_snapshot = None;
                return;
            };
            f(layer, clip)
        };
        if dirty.is_some() {
            self.state.commit_stroke_undo();
        } else {
            self.state.undo_snapshot = None;
        }
    }

    fn open_live_filter(&mut self, modal: ModalDialog) {
        self.cancel_live_filter();
        if !self.commit_floating_or_warn() {
            return;
        }
        if self.state.active_layer_locked() {
            self.show_toast("Layer is locked");
            return;
        }
        let idx = self.state.doc.active_layer;
        let Some(layer) = self.state.doc.layers.get(idx) else {
            return;
        };
        self.state.live_filter_backup = Some(LiveFilterBackup {
            layer_index: idx,
            tab_id: self.state.active_tab_id,
            was_modified: self.state.modified,
            before: layer.pixels.clone(),
        });
        self.modal = Some(modal);
    }

    fn preview_live_filter(
        &mut self,
        f: impl FnOnce(&mut crate::document::Layer, Option<&Selection>) -> Option<crate::tools::DirtyRect>,
    ) {
        let Some(backup) = self.state.live_filter_backup.as_ref() else {
            return;
        };
        let idx = backup.layer_index;
        let before = backup.before.clone();
        let clip = self.state.selection.as_ref();
        let Some(layer) = self.state.doc.layers.get_mut(idx) else {
            return;
        };
        layer.pixels = before;
        let _ = f(layer, clip);
        self.state.modified = true;
        self.state.bump_layer_pixels(idx);
    }

    fn commit_live_filter(
        &mut self,
        f: impl FnOnce(&mut crate::document::Layer, Option<&Selection>) -> Option<crate::tools::DirtyRect>,
    ) {
        self.modal = None;
        let Some(backup) = self.state.live_filter_backup.take() else {
            return;
        };
        let idx = backup.layer_index;
        let clip = self.state.selection.as_ref();
        let Some(layer) = self.state.doc.layers.get_mut(idx) else {
            return;
        };
        layer.pixels = backup.before.clone();
        let _ = f(layer, clip);
        if let Some(bounds) = self
            .state
            .history
            .commit_pixels(idx, &backup.before, &mut layer.pixels)
        {
            self.state.finish_history_mutation();
            self.state.bump_layer_pixels_bounds(idx, bounds);
            self.state.add_stroke_dirty_rect(Some(bounds));
        } else {
            self.state.modified = backup.was_modified;
            self.state.bump_layer_pixels(idx);
        }
    }

    fn open_new_document_dialog(&mut self) {
        self.replace_modal(ModalDialog::NewDocument {
            width: 800,
            height: 600,
            fill: CanvasFillMode::White,
        });
    }

    fn open_resize_dialog(&mut self) {
        if !self.commit_floating_or_warn() {
            return;
        }
        self.replace_modal(ModalDialog::ResizeCanvas {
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
        self.replace_modal(ModalDialog::ManagePalettes {
            selected,
            rename_buf,
            new_name_buf: String::new(),
            error: None,
        });
    }

    fn export_active_palette(&self, ctx: &egui::Context) {
        self.export_palette(ctx, self.state.palette_book.active);
    }

    fn export_palette(&self, ctx: &egui::Context, index: usize) {
        let Some(palette) = self.state.palette_book.entries.get(index) else {
            return;
        };
        self.io.spawn_export_palette_dialog_formats(
            ctx.clone(),
            initial_dialog_dir(&self.state),
            palette.name.clone(),
            palette.colors.clone(),
        );
    }

    fn undo(&mut self) {
        self.cancel_live_filter();
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if canvas::CanvasViewState::cancel_floating(&mut self.state) {
            return;
        }
        if matches!(
            self.state.undo_restore(),
            Some(HistoryRestore::GeometryChanged | HistoryRestore::StackChanged)
        ) {
            self.canvas.invalidate_textures();
        }
    }

    fn redo(&mut self) {
        self.cancel_live_filter();
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if self.state.floating.is_some() {
            if !self.state.history.can_redo() {
                return;
            }
            canvas::CanvasViewState::cancel_floating(&mut self.state);
        }
        if matches!(
            self.state.redo_restore(),
            Some(HistoryRestore::GeometryChanged | HistoryRestore::StackChanged)
        ) {
            self.canvas.invalidate_textures();
        }
    }

    fn copy(&mut self) {
        if let Some((w, h, data)) = self.copy_source_premul() {
            copy_premul_to_clipboard(w, h, data, &mut self.state.clipboard);
            self.show_toast("Copied");
        }
    }

    fn copy_merged(&mut self) {
        let Some(doc) =
            clone_tab_doc_with_floating_committed(&self.state, self.state.active_tab_id)
        else {
            return;
        };
        let merged = doc.composite();
        let mut temp = crate::document::Layer::new(doc.width, doc.height, "Merged");
        temp.pixels.copy_from_slice(&merged);
        if let Some((w, h, data)) = copy_from_layer_and_selection(&temp, &self.state.selection, doc.width, doc.height) {
            copy_premul_to_clipboard(w, h, data, &mut self.state.clipboard);
            self.show_toast("Copied merged");
        }
    }

    fn cut(&mut self) {
        self.copy();
        if self.state.active_layer_locked() && self.state.floating.is_none() {
            self.show_toast("Layer is locked");
            return;
        }
        canvas::CanvasViewState::delete_selection_or_floating(&mut self.state);
    }

    fn copy_source_premul(&self) -> Option<(i32, i32, Vec<u8>)> {
        if let Some(f) = &self.state.floating {
            let (_x, _y, w, h, data) = crate::floating::rasterize_floating_to_premul_clipped(
                f,
                self.state.doc.width,
                self.state.doc.height,
            )?;
            return Some((w, h, data));
        }
        let layer = self.state.doc.active_layer_ref()?;
        copy_from_layer_and_selection(
            layer,
            &self.state.selection,
            self.state.doc.width,
            self.state.doc.height,
        )
    }

    fn paste(&mut self, ctx: &egui::Context) {
        self.spawn_paste(ctx, false);
    }

    fn paste_as_new_layer(&mut self, ctx: &egui::Context) {
        self.spawn_paste(ctx, true);
    }

    fn spawn_paste(&mut self, ctx: &egui::Context, as_new_layer: bool) {
        if self.pending_paste.is_some() {
            return;
        }
        let fallback = self.state.clipboard.take();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_fallback = fallback.clone();
        std::thread::spawn(move || {
            let result = paste_premul_from_clipboard(&worker_fallback);
            let _ = tx.send((worker_fallback, result));
        });
        self.pending_paste = Some(PendingPaste { as_new_layer, rx });
        ctx.request_repaint();
    }

    fn finish_paste(&mut self, w: i32, h: i32, premul: Vec<u8>) {
        if w > self.state.doc.width as i32 || h > self.state.doc.height as i32 {
            self.replace_modal(ModalDialog::OversizePaste {
                w,
                h,
                premul_data: premul,
            });
            return;
        }
        self.place_pasted_float(w, h, premul);
    }

    fn finish_paste_as_new_layer(&mut self, w: i32, h: i32, premul: Vec<u8>) {
        if !self.commit_floating_or_warn() {
            return;
        }
        let (cx, cy) = self.viewport_center_doc();
        let x = (cx - w as f64 * 0.5).round() as i32;
        let y = (cy - h as f64 * 0.5).round() as i32;
        if self
            .state
            .paste_as_new_layer_undoable(w, h, &premul, x, y)
            .is_some()
        {
            self.canvas.invalidate_textures();
            self.show_toast("Pasted as new layer");
        }
    }

    fn viewport_center_doc(&self) -> (f64, f64) {
        let viewport = self.canvas.last_viewport_rect;
        if viewport.is_positive() {
            let center = viewport.center();
            let lx = (center.x - viewport.min.x) as f64;
            let ly = (center.y - viewport.min.y) as f64;
            self.state.widget_to_doc(lx, ly)
        } else {
            (
                self.state.doc.width as f64 * 0.5,
                self.state.doc.height as f64 * 0.5,
            )
        }
    }

    fn place_pasted_float(&mut self, w: i32, h: i32, premul: Vec<u8>) {
        if !self.commit_floating_or_warn() {
            return;
        }
        let was_clean = !self.state.modified;
        canvas::CanvasViewState::switch_tool(&mut self.state, ToolKind::Move);
        let (cx, cy) = self.viewport_center_doc();
        let x = (cx - w as f64 * 0.5).round();
        let y = (cy - h as f64 * 0.5).round();
        let mut f = FloatingSelection::new_pasted(w, h, premul, x, y);
        f.was_clean_before_paste = was_clean;
        self.state.floating = Some(f);
        self.state.modified = true;
        self.state.bump_document_revision();
        self.canvas.invalidate_textures();
    }

    fn transform_canvas(&mut self, op: impl FnOnce(&mut Document)) {
        canvas::CanvasViewState::commit_floating(&mut self.state);
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        let applied = self.state.push_document_snapshot_and_apply(true, |doc| {
            op(doc);
            true
        });
        if applied {
            self.state.active_tab_needs_fit = true;
            self.canvas.invalidate_textures();
        }
    }

    fn request_close_tab(&mut self, tab_id: u64) {
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if self.io.is_saving_tab(tab_id) {
            self.pending_close_tab = Some(tab_id);
            self.show_toast("Waiting for save to finish…");
            return;
        }
        if self.state.tab_needs_save_prompt(tab_id) {
            self.begin_unsaved_queue(vec![tab_id], false);
            return;
        }
        self.close_tab_now(tab_id);
    }

    fn request_close_others(&mut self, keep: u64) {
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
            self.begin_unsaved_queue(dirty, false);
            return;
        }
        for id in others {
            self.close_tab_now(id);
        }
    }

    fn request_close_tabs_to_right(&mut self, anchor: u64) {
        let ids = self.state.tab_ids();
        let Some(pos) = ids.iter().position(|id| *id == anchor) else {
            return;
        };
        let to_close: Vec<u64> = ids.into_iter().skip(pos + 1).collect();
        if to_close.is_empty() {
            return;
        }
        let dirty: Vec<u64> = to_close
            .iter()
            .copied()
            .filter(|id| self.state.tab_needs_save_prompt(*id))
            .collect();
        if !dirty.is_empty() {
            self.begin_unsaved_queue(dirty, false);
            return;
        }
        for id in to_close {
            self.close_tab_now(id);
        }
    }

    fn record_closed_tab(&mut self, tab_id: u64) {
        let Some(slot) = self.state.tabs.iter().find(|t| t.id == tab_id) else {
            return;
        };
        let Some(doc) = clone_tab_doc_with_floating_committed(&self.state, tab_id) else {
            return;
        };
        let modified = self.state.tab_modified(tab_id).unwrap_or(false)
            || self.state.tab_has_floating(tab_id);
        if slot.pristine_initial && doc.path.is_none() && !modified {
            return;
        }
        let (zoom, pan_x, pan_y) = if tab_id == self.state.active_tab_id {
            (self.state.zoom, self.state.pan_x, self.state.pan_y)
        } else if let Some(d) = slot.inactive.as_ref() {
            (d.zoom, d.pan_x, d.pan_y)
        } else {
            (1.0, 0.0, 0.0)
        };
        self.closed_tabs.push(ClosedTab {
            doc,
            modified,
            zoom,
            pan_x,
            pan_y,
        });
        while self.closed_tabs.len() > MAX_CLOSED_TABS {
            self.closed_tabs.remove(0);
        }
        let mut total_bytes: usize = self
            .closed_tabs
            .iter()
            .map(|c| doc_pixel_bytes(&c.doc))
            .fold(0usize, usize::saturating_add);
        while total_bytes > MAX_CLOSED_TAB_BYTES && self.closed_tabs.len() > 1 {
            let evicted = self.closed_tabs.remove(0);
            total_bytes = total_bytes.saturating_sub(doc_pixel_bytes(&evicted.doc));
        }
    }

    fn reopen_closed_tab(&mut self) {
        let Some(closed) = self.closed_tabs.pop() else {
            return;
        };
        self.cancel_live_filter();
        self.layers_panel.flush_pending_edits(&mut self.state);
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if self.state.can_reuse_active_pristine_tab() {
            self.state
                .replace_active_tab_document(closed.doc, closed.modified, false);
        } else {
            self.state
                .add_tab(closed.doc, closed.modified, false, true);
        }
        self.state.zoom = closed.zoom;
        self.state.pan_x = closed.pan_x;
        self.state.pan_y = closed.pan_y;
        self.state.active_tab_needs_fit = false;
        self.canvas.invalidate_textures();
    }

    fn close_tab_now(&mut self, tab_id: u64) {
        self.cancel_live_filter();
        self.layers_panel.flush_pending_edits(&mut self.state);
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        self.record_closed_tab(tab_id);
        self.state.autosaved_revisions.remove(&tab_id);
        #[cfg(not(test))]
        crate::recovery::remove_recovery_entry(&crate::recovery::recovery_dir(), tab_id);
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
        self.cancel_live_filter();
        if !self.pending_recovery.is_empty() {
            self.show_crash_recovery_modal();
            return;
        }
        if self.io.has_in_flight_saves() {
            self.pending_quit = true;
            self.show_toast("Waiting for save to finish…");
            return;
        }
        let dirty = self.dirty_tab_ids();
        if !dirty.is_empty() {
            self.begin_unsaved_queue(dirty, true);
            return;
        }
        self.finish_quit(ctx);
    }

    fn try_quit(&mut self, ctx: &egui::Context) {
        self.pending_quit = false;
        self.cancel_live_filter();
        if !self.pending_recovery.is_empty() {
            self.show_crash_recovery_modal();
            return;
        }
        if self.io.has_in_flight_saves() {
            self.pending_quit = true;
            self.show_toast("Waiting for save to finish…");
            return;
        }
        let dirty = self.dirty_tab_ids();
        if !dirty.is_empty() {
            self.begin_unsaved_queue(dirty, true);
            return;
        }
        if let Some(info) = self.pending_update.take() {
            self.modal = Some(ModalDialog::Update(UpdateDialogState::Downloading {
                version: info.version.to_string(),
            }));
            self.io.spawn_download_and_apply_update(ctx.clone(), info);
            return;
        }
        self.finish_quit(ctx);
    }

    fn finish_quit(&mut self, ctx: &egui::Context) {
        self.cancel_live_filter();
        self.allow_close = true;
        #[cfg(not(test))]
        if self.pending_recovery.is_empty() {
            crate::recovery::clear_recovery_dir(&crate::recovery::recovery_dir());
        }
        settings::persist(&self.state);
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn continue_unsaved_queue(&mut self, ctx: &egui::Context) {
        if self.unsaved_queue.is_empty() {
            self.modal = None;
            if self.unsaved_quit_after {
                self.try_quit(ctx);
            }
            return;
        }
        self.show_unsaved_modal();
    }

    fn handle_dialog_outcome(&mut self, ctx: &egui::Context, outcome: DialogOutcome) {
        match outcome {
            DialogOutcome::KeepOpen => {}
            DialogOutcome::Closed => {
                if matches!(self.modal, Some(ModalDialog::CrashRecovery { .. })) {
                    self.show_crash_recovery_modal();
                    return;
                }
                if matches!(self.modal, Some(ModalDialog::ManagePalettes { .. })) {
                    settings::persist(&self.state);
                }
                if matches!(self.modal, Some(ModalDialog::UnsavedChanges { .. })) {
                    self.pending_update = None;
                    self.pending_relaunch = false;
                    self.unsaved_queue.clear();
                    self.unsaved_quit_after = false;
                }
                self.modal = None;
                if !self.pending_recovery.is_empty() {
                    self.show_crash_recovery_modal();
                }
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
                let bg = self.state.bg;
                let applied = self.state.push_document_snapshot_and_apply(true, |doc| {
                    let prev = (doc.width, doc.height);
                    resize_document_with_anchor(doc, width, height, anchor, fill, bg);
                    (doc.width, doc.height) != prev
                });
                if applied {
                    self.state.active_tab_needs_fit = true;
                    self.canvas.invalidate_textures();
                }
            }
            DialogOutcome::UnsavedSave {
                tab_id,
                remaining_queue,
                quit_after,
            } => {
                self.unsaved_queue = remaining_queue;
                self.unsaved_quit_after = quit_after;
                self.show_unsaved_modal();
                self.request_save(ctx, tab_id, true, quit_after);
            }
            DialogOutcome::UnsavedDiscard {
                tab_id,
                remaining_queue,
                quit_after,
            } => {
                self.close_tab_now(tab_id);
                self.unsaved_queue = remaining_queue;
                self.unsaved_quit_after = quit_after;
                if self.unsaved_queue.is_empty() {
                    self.modal = None;
                    if quit_after {
                        self.try_quit(ctx);
                    }
                } else {
                    self.show_unsaved_modal();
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
                    let max_dim = crate::document::MAX_CANVAS_DIMENSION;
                    let raw_w = self.state.doc.width.max(w.max(1) as u32);
                    let raw_h = self.state.doc.height.max(h.max(1) as u32);
                    let new_w = raw_w.min(max_dim);
                    let new_h = raw_h.min(max_dim);
                    if raw_w > max_dim || raw_h > max_dim {
                        self.show_toast(format!("Canvas expand capped at {max_dim}×{max_dim}"));
                    }
                    let bg = self.state.bg;
                    if self.state.push_document_snapshot_and_apply(false, |doc| {
                        let prev = (doc.width, doc.height);
                        resize_document_with_anchor(
                            doc,
                            new_w,
                            new_h,
                            ResizeAnchor::TopLeft,
                            CanvasFillMode::Transparent,
                            bg,
                        );
                        (doc.width, doc.height) != prev
                    }) {
                        self.canvas.invalidate_textures();
                    }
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
            DialogOutcome::ExportPalette(index) => {
                self.modal = None;
                self.export_palette(ctx, index);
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
                let dirty = self.dirty_tab_ids();
                if !dirty.is_empty() {
                    self.pending_update = Some(info);
                    self.begin_unsaved_queue(dirty, true);
                } else if self.io.has_in_flight_saves() {
                    self.pending_update = Some(info);
                    self.modal = None;
                    self.show_toast("Waiting for save to finish…");
                } else {
                    self.modal = Some(ModalDialog::Update(UpdateDialogState::Downloading {
                        version: info.version.to_string(),
                    }));
                    self.io.spawn_download_and_apply_update(ctx.clone(), info);
                }
            }
            DialogOutcome::OpenUrl(url) => {
                open_url(&url);
            }
            DialogOutcome::ScaleImage {
                width,
                height,
                filter,
            } => {
                self.modal = None;
                if self.state.push_document_snapshot_and_apply(true, |doc| {
                    let nw = width.clamp(1, 16384);
                    let nh = height.clamp(1, 16384);
                    if (nw, nh) == (doc.width, doc.height) {
                        return false;
                    }
                    doc.scale_image(nw, nh, filter);
                    true
                }) {
                    self.state.active_tab_needs_fit = true;
                    self.canvas.invalidate_textures();
                }
            }
            DialogOutcome::ExportImage {
                format,
                jpeg_quality,
            } => {
                self.modal = None;
                let base = self.state.tab_display_base_name(self.state.active_tab_id);
                let stem = std::path::Path::new(&base)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&base)
                    .to_string();
                self.io.spawn_export_dialog(
                    ctx.clone(),
                    self.state.active_tab_id,
                    initial_dialog_dir(&self.state),
                    stem,
                    format,
                    jpeg_quality,
                );
            }
            DialogOutcome::FlattenWarningSaveOra {
                tab_id,
                path,
                close_after,
                quit_after,
            } => {
                self.modal = None;
                let mut ora_path = path;
                ora_path.set_extension("ora");
                if io::save_path_needs_overwrite_confirm(&ora_path) {
                    self.replace_modal(ModalDialog::OverwriteConfirm {
                        path: ora_path,
                        pending: PendingOverwrite::Save {
                            tab_id,
                            close_after,
                            quit_after,
                        },
                    });
                } else {
                    self.start_save_or_continue(ctx, tab_id, ora_path, close_after, quit_after);
                }
            }
            DialogOutcome::FlattenWarningExportCopy { tab_id, path, .. } => {
                self.modal = None;
                if let Some(doc) = clone_tab_doc_with_floating_committed(&self.state, tab_id) {
                    self.io.spawn_export_document(ctx.clone(), doc, path, 92);
                }
            }
            DialogOutcome::FlattenWarningFlattenAndSave {
                tab_id,
                path,
                close_after,
                quit_after,
            } => {
                self.modal = None;
                self.start_save_or_continue(ctx, tab_id, path, close_after, quit_after);
            }
            DialogOutcome::PreviewBrightnessContrast {
                brightness,
                contrast,
            } => {
                self.preview_live_filter(|layer, clip| {
                    crate::document::filters::adjust_brightness_contrast(
                        layer, brightness, contrast, clip,
                    )
                });
            }
            DialogOutcome::ApplyBrightnessContrast {
                brightness,
                contrast,
            } => {
                self.commit_live_filter(|layer, clip| {
                    crate::document::filters::adjust_brightness_contrast(
                        layer, brightness, contrast, clip,
                    )
                });
            }
            DialogOutcome::PreviewHueSaturation {
                hue,
                saturation,
                lightness,
            } => {
                self.preview_live_filter(|layer, clip| {
                    crate::document::filters::adjust_hsl(layer, hue, saturation, lightness, clip)
                });
            }
            DialogOutcome::ApplyHueSaturation {
                hue,
                saturation,
                lightness,
            } => {
                self.commit_live_filter(|layer, clip| {
                    crate::document::filters::adjust_hsl(layer, hue, saturation, lightness, clip)
                });
            }
            DialogOutcome::PreviewGaussianBlur { radius } => {
                self.preview_live_filter(|layer, clip| {
                    crate::document::filters::gaussian_blur(layer, radius, clip)
                });
            }
            DialogOutcome::ApplyGaussianBlur { radius } => {
                self.commit_live_filter(|layer, clip| {
                    crate::document::filters::gaussian_blur(layer, radius, clip)
                });
            }
            DialogOutcome::CancelLiveFilter => {
                self.cancel_live_filter();
            }
            DialogOutcome::RecoverTabs => {
                self.modal = None;
                let recovered = std::mem::take(&mut self.pending_recovery);
                let dir = crate::recovery::recovery_dir();
                let mut failed = Vec::new();
                for entry in recovered {
                    let Some(doc) = crate::recovery::load_recovery_document(&dir, &entry) else {
                        failed.push(entry);
                        continue;
                    };
                    if self.state.can_reuse_active_pristine_tab() {
                        self.state.replace_active_tab_document(doc, true, false);
                    } else {
                        self.state.add_tab(doc, true, false, true);
                    }
                    self.state.active_tab_needs_fit = true;
                }
                self.canvas.invalidate_textures();
                if failed.is_empty() {
                    #[cfg(not(test))]
                    crate::recovery::clear_recovery_dir(&dir);
                    if self.pending_relaunch {
                        self.try_quit(ctx);
                    }
                } else {
                    self.pending_recovery = failed;
                    self.replace_modal(ModalDialog::Alert {
                        title: "Could not recover tabs".into(),
                        message: "Some recovered documents could not be decoded. The recovery files were kept.".into(),
                    });
                }
            }
            DialogOutcome::DiscardRecovery => {
                self.modal = None;
                self.pending_recovery.clear();
                #[cfg(not(test))]
                crate::recovery::clear_recovery_dir(&crate::recovery::recovery_dir());
                if self.pending_relaunch {
                    self.try_quit(ctx);
                }
            }
            DialogOutcome::ConfirmOverwrite { path, pending } => {
                self.modal = None;
                match pending {
                    PendingOverwrite::Save {
                        tab_id,
                        close_after,
                        quit_after,
                    } => {
                        self.handle_save_path_picked(ctx, tab_id, path, close_after, quit_after);
                    }
                    PendingOverwrite::Export {
                        tab_id,
                        jpeg_quality,
                    } => {
                        if let Some(doc) =
                            clone_tab_doc_with_floating_committed(&self.state, tab_id)
                        {
                            self.io
                                .spawn_export_document(ctx.clone(), doc, path, jpeg_quality);
                        }
                    }
                    PendingOverwrite::Palette {
                        suggested_name,
                        colors,
                    } => {
                        self.io
                            .spawn_write_palette_file(ctx.clone(), path, suggested_name, colors);
                    }
                }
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

fn show_sidebar_resize_handle(
    ctx: &egui::Context,
    id: &'static str,
    edge_x: f32,
    y_range: egui::Rangef,
    theme: &ThemeColors,
) -> Option<(f32, bool)> {
    let height = (y_range.max - y_range.min).max(1.0);
    let mut result = None;
    egui::Area::new(egui::Id::unique(id))
        .order(egui::Order::Middle)
        .fixed_pos(egui::pos2(edge_x - 3.0, y_range.min))
        .interactable(true)
        .show(ctx, |ui| {
            let (rect, resp) =
                ui.allocate_exact_size(egui::vec2(6.0, height), egui::Sense::drag());
            if resp.hovered() || resp.dragged() {
                ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                let color = if resp.dragged() {
                    theme.accent
                } else {
                    theme.border_strong
                };
                ui.painter().vline(
                    rect.center().x,
                    rect.y_range(),
                    egui::Stroke::new(2.0, color),
                );
            }
            if resp.dragged() || resp.drag_stopped() {
                let dx = if resp.dragged() {
                    resp.drag_delta().x
                } else {
                    0.0
                };
                result = Some((dx, resp.drag_stopped()));
            }
        });
    result
}

fn copy_from_layer_and_selection(
    layer: &crate::document::Layer,
    selection: &Option<Selection>,
    doc_w: u32,
    doc_h: u32,
) -> Option<(i32, i32, Vec<u8>)> {
    match selection {
        Some(Selection::Rect(x, y, w, h)) => Some((*w, *h, copy_rect(layer, *x, *y, *w, *h))),
        Some(Selection::Region {
            mask,
            tight_bbox,
            width,
            height,
            seed_color,
            ..
        }) => {
            let bbox = tight_bbox
                .or_else(|| crate::tools::region_tight_bbox(mask, *width, *height))?;
            let (x, y, w, h) = bbox;
            Some((
                w,
                h,
                copy_region_selection(layer, mask, x, y, w, h, *seed_color),
            ))
        }
        None => {
            let w = doc_w as i32;
            let h = doc_h as i32;
            Some((w, h, copy_rect(layer, 0, 0, w, h)))
        }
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

fn doc_pixel_bytes(doc: &Document) -> usize {
    doc.layers
        .iter()
        .map(|l| l.pixels.len())
        .fold(0usize, usize::saturating_add)
}

fn consume_key_logical_or_physical(
    ctx: &egui::Context,
    modifiers: egui::Modifiers,
    target: egui::Key,
) -> bool {
    ctx.input_mut(|i| {
        if i.consume_key(modifiers, target) {
            return true;
        }
        let pos = i.events.iter().position(|e| match e {
            egui::Event::Key {
                key,
                physical_key: Some(pk),
                pressed: true,
                modifiers: m,
                ..
            } if *pk == target && *key == target => {
                let cmd_ok = if modifiers.command {
                    m.command || m.ctrl
                } else {
                    !m.command && !m.ctrl && !m.mac_cmd
                };
                cmd_ok && m.shift == modifiers.shift && m.alt == modifiers.alt
            }
            _ => false,
        });
        if let Some(idx) = pos {
            i.events.remove(idx);
            true
        } else {
            false
        }
    })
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

fn allowed_external_url(url: &str) -> bool {
    url.starts_with("https://") && url.len() > "https://".len()
}

fn open_url(url: &str) {
    if !allowed_external_url(url) {
        return;
    }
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
        let _ = std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn();
    }
}

fn take_windows_update_failure_log() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let path = std::env::temp_dir().join("wooly-paint-update.log");
        let text = std::fs::read_to_string(&path).ok()?;
        let _ = std::fs::remove_file(&path);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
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
        if self.allow_close && self.pending_recovery.is_empty() {
            #[cfg(not(test))]
            crate::recovery::clear_recovery_dir(&crate::recovery::recovery_dir());
        }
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

    static VISUAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_visual_tests() -> std::sync::MutexGuard<'static, ()> {
        VISUAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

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
        let _guard = lock_visual_tests();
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
        let _guard = lock_visual_tests();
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
        let _guard = lock_visual_tests();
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
        let _guard = lock_visual_tests();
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
        let _guard = lock_visual_tests();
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
        let _guard = lock_visual_tests();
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
        let _guard = lock_visual_tests();
        run_panel_drift(egui::vec2(1280.0, 800.0), 120);
        run_panel_drift(egui::vec2(900.0, 600.0), 60);
    }

    #[test]
    fn qa_cursor_always_visible_everywhere() {
        let _guard = lock_visual_tests();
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

        let tools = ToolKind::ALL;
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
        let _guard = lock_visual_tests();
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
        harness.state_mut().state.shape_fill_mode = crate::tools::ShapeFillMode::Fill;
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
            let (w, h, data) = app.state.clipboard.clone().expect("copy stashed clipboard");
            app.finish_paste(w, h, data);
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
    fn qa_text_tool_focuses_inline_editor_after_placement_click() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(160, 120);
        state.active_tab_needs_fit = true;
        state.tool = ToolKind::Text;
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);

        let click_pos = canvas_doc_to_screen(harness.state(), 40.0, 40.0);
        pointer_click(&mut harness, click_pos);
        let draft = harness
            .state()
            .state
            .text_draft
            .as_ref()
            .expect("placing text should open the inline editor");
        assert!(
            !draft.focus_requested,
            "focus should be requested once the placement click is released"
        );

        harness.event(egui::Event::Text("Typed".to_owned()));
        harness.run_steps(2);
        assert_eq!(
            harness.state().state.text_draft.as_ref().unwrap().text,
            "Typed",
            "typing after placement should go directly into the text draft"
        );
    }

    #[test]
    fn qa_menu_click_does_not_paint_canvas() {
        let _guard = lock_visual_tests();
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
        let _guard = lock_visual_tests();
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
        let _guard = lock_visual_tests();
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
        let _guard = lock_visual_tests();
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

    #[test]
    fn qa_undoable_canvas_and_layer_ops() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(40, 30);
        state.doc.layers[0].pixels.fill(255);
        state.doc.add_layer();
        for y in 4..12 {
            for x in 4..12 {
                let i = state.doc.layers[1].idx(x, y);
                state.doc.layers[1].pixels[i..i + 4].copy_from_slice(&[200, 30, 30, 255]);
            }
        }
        state.doc.active_layer = 1;
        let ctx = egui::Context::default();
        let mut app = WoolyApp::new_for_test(state);

        // ResizeCanvas undo/redo
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::ResizeCanvas {
                width: 60,
                height: 50,
                anchor: ResizeAnchor::TopLeft,
                fill: CanvasFillMode::Transparent,
            },
        );
        assert_eq!((app.state.doc.width, app.state.doc.height), (60, 50));
        app.undo();
        assert_eq!((app.state.doc.width, app.state.doc.height), (40, 30));
        app.redo();
        assert_eq!((app.state.doc.width, app.state.doc.height), (60, 50));
        app.undo();

        // ScaleImage undo/redo
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::ScaleImage {
                width: 20,
                height: 15,
                filter: ScaleFilter::Nearest,
            },
        );
        assert_eq!((app.state.doc.width, app.state.doc.height), (20, 15));
        app.undo();
        assert_eq!((app.state.doc.width, app.state.doc.height), (40, 30));

        // FlipHorizontal undo/redo
        let orig_px = app.state.doc.layers[1].pixel_premul(4, 4);
        app.handle_top_bar_action(&ctx, TopBarAction::FlipHorizontal);
        assert_eq!(app.state.doc.layers[1].pixel_premul(35, 4), orig_px);
        app.undo();
        assert_eq!(app.state.doc.layers[1].pixel_premul(4, 4), orig_px);

        // CropToSelection undo/redo
        app.state.selection = Some(Selection::Rect(4, 4, 10, 10));
        app.handle_top_bar_action(&ctx, TopBarAction::CropToSelection);
        assert_eq!((app.state.doc.width, app.state.doc.height), (10, 10));
        assert!(app.state.selection.is_none());
        app.undo();
        assert_eq!((app.state.doc.width, app.state.doc.height), (40, 30));

        // ClearLayer undo/redo
        app.handle_layers_action(LayersAction::ClearLayer(1));
        assert_eq!(app.state.doc.layers[1].pixel_premul(4, 4)[3], 0);
        app.undo();
        assert_eq!(app.state.doc.layers[1].pixel_premul(4, 4), orig_px);

        // MergeVisible undo/redo
        app.handle_layers_action(LayersAction::MergeVisible);
        assert_eq!(app.state.doc.layers.len(), 1);
        app.undo();
        assert_eq!(app.state.doc.layers.len(), 2);

        // FlattenImage undo/redo
        app.handle_layers_action(LayersAction::FlattenImage);
        assert_eq!(app.state.doc.layers.len(), 1);
        app.undo();
        assert_eq!(app.state.doc.layers.len(), 2);
    }

    #[test]
    fn qa_live_filter_preview_cancel_apply_and_lock_guard() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        for y in 0..16 {
            for x in 0..16 {
                let i = state.doc.layers[0].idx(x, y);
                state.doc.layers[0].pixels[i..i + 4].copy_from_slice(&[100, 100, 100, 255]);
            }
        }
        let orig = state.doc.layers[0].pixel_premul(8, 8);
        let ctx = egui::Context::default();
        let mut app = WoolyApp::new_for_test(state);

        // Preview + Cancel restores exact pixels without adding undo history.
        app.handle_top_bar_action(&ctx, TopBarAction::FilterBrightnessContrast);
        assert!(app.modal.is_some());
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::PreviewBrightnessContrast {
                brightness: 40.0,
                contrast: 0.0,
            },
        );
        assert!(app.state.doc.layers[0].pixel_premul(8, 8)[0] > orig[0]);
        app.handle_dialog_outcome(&ctx, DialogOutcome::CancelLiveFilter);
        assert!(app.modal.is_none());
        assert_eq!(app.state.doc.layers[0].pixel_premul(8, 8), orig);
        assert!(!app.state.history.can_undo());

        // Preview + Apply commits a single undoable step.
        app.handle_top_bar_action(&ctx, TopBarAction::FilterBrightnessContrast);
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::PreviewBrightnessContrast {
                brightness: 30.0,
                contrast: 10.0,
            },
        );
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::ApplyBrightnessContrast {
                brightness: 30.0,
                contrast: 10.0,
            },
        );
        let applied_px = app.state.doc.layers[0].pixel_premul(8, 8);
        assert_ne!(applied_px, orig);
        app.undo();
        assert_eq!(app.state.doc.layers[0].pixel_premul(8, 8), orig);
        app.redo();
        assert_eq!(app.state.doc.layers[0].pixel_premul(8, 8), applied_px);

        // Gaussian Blur live filter works similarly.
        app.handle_top_bar_action(&ctx, TopBarAction::FilterGaussianBlur);
        app.handle_dialog_outcome(&ctx, DialogOutcome::PreviewGaussianBlur { radius: 2.0 });
        app.handle_dialog_outcome(&ctx, DialogOutcome::CancelLiveFilter);
        assert_eq!(app.state.doc.layers[0].pixel_premul(8, 8), applied_px);

        // Locked layer blocks filters and layer transforms and shows a toast.
        app.state.doc.layers[0].locked = true;
        app.handle_top_bar_action(&ctx, TopBarAction::FilterInvert);
        assert_eq!(app.active_toast(), Some("Layer is locked"));
        assert_eq!(app.state.doc.layers[0].pixel_premul(8, 8), applied_px);
        app.toast = None;
        app.handle_layers_action(LayersAction::FlipLayerX(0));
        assert_eq!(app.active_toast(), Some("Layer is locked"));
    }

    #[test]
    fn qa_copy_merged_paste_new_layer_and_flatten_warning() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(20, 20);
        for y in 0..20 {
            for x in 0..20 {
                let i = state.doc.layers[0].idx(x, y);
                state.doc.layers[0].pixels[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
            }
        }
        state.doc.add_layer();
        for y in 5..15 {
            for x in 5..15 {
                let i = state.doc.layers[1].idx(x, y);
                state.doc.layers[1].pixels[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
            }
        }
        state.doc.active_layer = 1;
        let ctx = egui::Context::default();
        let mut app = WoolyApp::new_for_test(state);

        app.handle_top_bar_action(&ctx, TopBarAction::CopyMerged);
        assert!(app.state.clipboard.is_some());
        let before_layers = app.state.doc.layers.len();
        app.handle_top_bar_action(&ctx, TopBarAction::PasteAsNewLayer);
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.pending_paste.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            app.poll_pending_paste(&ctx);
        }
        assert!(app.pending_paste.is_none(), "async paste should complete");
        assert_eq!(app.state.doc.layers.len(), before_layers + 1);
        assert_eq!(app.state.doc.layers[2].pixel_premul(1, 1), [0, 0, 255, 255]);
        assert_eq!(app.state.doc.layers[2].pixel_premul(10, 10), [255, 0, 0, 255]);
        app.undo();
        assert_eq!(app.state.doc.layers.len(), before_layers);

        // Flatten warning triggers on SavePathPicked with non-.ora for multi-layer doc, not .ora.
        let tab_id = app.state.active_tab_id;
        app.state.doc.layers[1].name = "Top".into();
        let png_path = PathBuf::from("/tmp/wooly_test_flat.png");
        let ora_path = PathBuf::from("/tmp/wooly_test_flat.ora");
        assert!(app.should_warn_flatten_save(tab_id, &png_path));
        assert!(!app.should_warn_flatten_save(tab_id, &ora_path));
        app.handle_save_path_picked(&ctx, tab_id, png_path, false, false);
        assert!(matches!(app.modal, Some(ModalDialog::FlattenSaveWarning { .. })));
        app.handle_dialog_outcome(&ctx, DialogOutcome::Closed);
        assert!(app.modal.is_none());
    }

    #[test]
    fn qa_arrow_nudge_and_escape_cancels_lifted_float() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        for y in 4..12 {
            for x in 4..12 {
                let i = state.doc.layers[0].idx(x, y);
                state.doc.layers[0].pixels[i..i + 4].copy_from_slice(&[20, 200, 50, 255]);
            }
        }
        let orig_layer = state.doc.layers[0].pixels.clone();
        let lifted_data = copy_rect(&state.doc.layers[0], 4, 4, 8, 8);
        crate::tools::clear_rect(&mut state.doc.layers[0], 4, 4, 8, 8);
        state.floating = Some(FloatingSelection::new_lifted_with_backup(
            8,
            8,
            lifted_data,
            4.0,
            4.0,
            0,
            orig_layer.clone(),
        ));
        state.tool = ToolKind::Move;
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(2);

        harness.key_press(egui::Key::ArrowRight);
        harness.run_steps(2);
        assert_eq!(harness.state().state.floating.as_ref().unwrap().x, 5.0);

        harness.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowDown);
        harness.run_steps(2);
        assert_eq!(harness.state().state.floating.as_ref().unwrap().y, 14.0);

        harness.key_press(egui::Key::Escape);
        harness.run_steps(2);
        assert!(harness.state().state.floating.is_none());
        assert_eq!(harness.state().state.doc.layers[0].pixels, orig_layer);
    }

    #[test]
    fn qa_sidebar_resize_drag_updates_and_clamps_width() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        paint_sample(&mut state);
        let start_w = state.left_sidebar_width;
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);

        let edge_x = panel_outer_rect(&harness, "sidebar").right();
        let start = egui::pos2(edge_x, 300.0);
        pointer_drag(&mut harness, start, egui::pos2(edge_x + 40.0, 300.0));
        let grown = harness.state().state.left_sidebar_width;
        assert!(
            grown > start_w + 20.0 && grown <= SIDEBAR_MAX_W,
            "expected left sidebar to grow from {start_w}, got {grown}"
        );

        let edge_x2 = panel_outer_rect(&harness, "sidebar").right();
        pointer_drag(&mut harness, egui::pos2(edge_x2, 300.0), egui::pos2(edge_x2 + 400.0, 300.0));
        assert_eq!(harness.state().state.left_sidebar_width, SIDEBAR_MAX_W);
    }

    #[test]
    fn redo_with_float_preserves_redo_and_resize_noop_skips_undo() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].pixels.fill_color([255, 255, 255, 255]);
        let ctx = egui::Context::default();
        let mut app = WoolyApp::new_for_test(state);

        // Same-size ResizeCanvas must not push undo or mark dirty.
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::ResizeCanvas {
                width: 16,
                height: 16,
                anchor: ResizeAnchor::Center,
                fill: CanvasFillMode::Transparent,
            },
        );
        assert!(!app.state.modified);
        assert!(!app.state.history.can_undo());

        // Paint one pixel, undo it so redo stack is non-empty, paste a float, then redo.
        app.state.begin_stroke_undo();
        app.state.doc.layers[0].pixels[0..4].copy_from_slice(&[10, 20, 30, 255]);
        app.state.commit_stroke_undo();
        app.undo();
        assert!(app.state.history.can_redo());

        app.place_pasted_float(2, 2, vec![255; 16]);
        app.redo();
        assert!(app.state.floating.is_none());
        assert_eq!(app.state.doc.layers[0].pixel_premul(0, 0), [10, 20, 30, 255]);

        // With empty redo stack, redo with active float leaves float intact (does not stamp).
        app.place_pasted_float(2, 2, [255, 0, 0, 255].repeat(4));
        assert!(!app.state.history.can_redo());
        app.redo();
        assert!(app.state.floating.is_some());
    }

    #[test]
    fn dirty_update_install_retains_pending_update_and_tab_qol_works() {
        let _guard = lock_visual_tests();
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let t1 = state.active_tab_id;
        let t2 = state.add_tab(Document::new(10, 10), false, false, false);
        let t3 = state.add_tab(Document::new(12, 12), false, false, false);
        let mut app = WoolyApp::new_for_test(state);

        // CloseTabsToRight closes t2 and t3 while keeping t1.
        app.request_close_tabs_to_right(t1);
        assert_eq!(app.state.tab_ids(), vec![t1]);
        assert_eq!(app.closed_tabs.len(), 2);

        // ReopenClosedTab restores t3 then t2.
        app.reopen_closed_tab();
        assert_eq!(app.state.doc.width, 12);
        app.reopen_closed_tab();
        assert_eq!(app.state.doc.width, 10);
        assert!(app.closed_tabs.is_empty());
        let _ = (t2, t3);

        // Dirty tab DownloadUpdate retains pending_update and Cancel clears it.
        app.state.modified = true;
        let info = crate::updater::UpdateInfo {
            version: semver::Version::new(9, 9, 9),
            tag_name: "v9.9.9".into(),
            release_page_url: "https://example.com".into(),
            download_url: "https://example.com/pkg.tar.gz".into(),
            asset_name: "pkg.tar.gz".into(),
            checksum_url: None,
        };
        app.handle_dialog_outcome(&ctx, DialogOutcome::DownloadUpdate(info));
        assert!(app.pending_update.is_some());
        assert!(matches!(app.modal, Some(ModalDialog::UnsavedChanges { .. })));
        app.handle_dialog_outcome(&ctx, DialogOutcome::Closed);
        assert!(app.pending_update.is_none());
    }

    #[test]
    fn physical_keycode_shortcut_switches_tool_and_ctrl_tab_blurs_focus() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.add_tab(Document::new(12, 12), false, false, false);
        let first_tab = state.active_tab_id;
        let mut app = WoolyApp::new_for_test(state);

        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key: egui::Key::M,
            physical_key: Some(egui::Key::M),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut out1 = ctx.run_ui(raw, |_| {
            assert!(consume_key_logical_or_physical(
                &ctx,
                egui::Modifiers::NONE,
                egui::Key::M
            ));
        });
        out1.textures_delta.clear();

        let mut raw_tab = egui::RawInput::default();
        raw_tab.events.push(egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: Some(egui::Key::Tab),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                ctrl: true,
                command: true,
                ..Default::default()
            },
        });
        let mut out2 = ctx.run_ui(raw_tab, |ui| {
            let mut buf = String::from("hello");
            let edit = ui.text_edit_singleline(&mut buf);
            edit.request_focus();
            app.show(ui);
        });
        out2.textures_delta.clear();
        assert_ne!(app.state.active_tab_id, first_tab);
    }

    #[test]
    fn shortcuts_are_gated_during_brush_stroke() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.begin_stroke_undo();
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[1, 1, 1, 255]);
        assert!(state.commit_stroke_undo());
        let mut app = WoolyApp::new_for_test(state);
        let ctx = egui::Context::default();

        app.state.begin_stroke_undo();
        app.state.brush_stroke_in_progress = true;
        app.state.doc.layers[0].pixels[0..4].copy_from_slice(&[2, 2, 2, 255]);
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key: egui::Key::Z,
            physical_key: Some(egui::Key::Z),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        });
        let mut out = ctx.run_ui(raw, |_| {
            app.handle_shortcuts(&ctx);
        });
        out.textures_delta.clear();
        assert_eq!(app.state.doc.layers[0].pixel_premul(0, 0), [2, 2, 2, 255]);
        assert!(app.state.history.can_undo());
    }

    #[test]
    fn tool_keybind_consumes_text_and_prevents_color_swap() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.fg = [10, 20, 30, 255];
        state.bg = [40, 50, 60, 255];
        state.tool_keybinds = vec![(ToolKind::Eraser, Some('x'))];
        let mut app = WoolyApp::new_for_test(state);
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key: egui::Key::X,
            physical_key: Some(egui::Key::X),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        raw.events.push(egui::Event::Text("x".into()));
        let mut text_left = true;
        let mut out = ctx.run_ui(raw, |_| {
            app.handle_shortcuts(&ctx);
            text_left = ctx.input(|i| {
                i.events
                    .iter()
                    .any(|e| matches!(e, egui::Event::Text(t) if t == "x"))
            });
        });
        out.textures_delta.clear();
        assert_eq!(app.state.tool, ToolKind::Eraser);
        assert_eq!(app.state.fg, [10, 20, 30, 255]);
        assert_eq!(app.state.bg, [40, 50, 60, 255]);
        assert!(!text_left, "matched tool keybind must consume the Text event");
    }

    #[test]
    fn physical_key_fallback_requires_matching_logical_key() {
        let _guard = lock_visual_tests();
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key: egui::Key::Y,
            physical_key: Some(egui::Key::Z),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        });
        let mut z = false;
        let mut y = false;
        let mut out = ctx.run_ui(raw, |_| {
            z = consume_key_logical_or_physical(&ctx, egui::Modifiers::COMMAND, egui::Key::Z);
            y = consume_key_logical_or_physical(&ctx, egui::Modifiers::COMMAND, egui::Key::Y);
        });
        out.textures_delta.clear();
        assert!(!z, "physical Z must not trigger when logical key is Y");
        assert!(y);

        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key: egui::Key::Z,
            physical_key: Some(egui::Key::Z),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        });
        let mut z = false;
        let mut out = ctx.run_ui(raw, |_| {
            z = consume_key_logical_or_physical(&ctx, egui::Modifiers::COMMAND, egui::Key::Z);
        });
        out.textures_delta.clear();
        assert!(z);
    }

    #[test]
    fn zoom_shortcuts_ignore_unlaid_out_viewport() {
        let _guard = lock_visual_tests();
        let ctx = egui::Context::default();
        let mut app = WoolyApp::new_for_test(AppState::new());
        assert!(!app.canvas.last_viewport_rect.is_positive());
        app.handle_top_bar_action(&ctx, TopBarAction::ZoomIn);
        app.handle_top_bar_action(&ctx, TopBarAction::ZoomOut);
        app.handle_top_bar_action(&ctx, TopBarAction::Zoom100);
        assert_eq!(app.state.zoom, 1.0);
        assert!(app.state.pan_x.is_finite());
        assert!(app.state.pan_y.is_finite());
    }

    #[test]
    fn copy_source_premul_applies_floating_transform() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let mut data = vec![0u8; 16];
        data[0..4].copy_from_slice(&[255, 0, 0, 255]);
        data[4..8].copy_from_slice(&[0, 255, 0, 255]);
        data[8..12].copy_from_slice(&[0, 0, 255, 255]);
        data[12..16].copy_from_slice(&[255, 255, 255, 255]);
        let mut f = FloatingSelection::new_pasted(2, 2, data, 0.0, 0.0);
        f.flip_h = true;
        state.floating = Some(f);
        let app = WoolyApp::new_for_test(state);
        let (w, h, out) = app.copy_source_premul().expect("floating copy");
        assert_eq!((w, h), (2, 2));
        assert_eq!(&out[0..4], &[0, 255, 0, 255]);
        assert_eq!(&out[4..8], &[255, 0, 0, 255]);
    }

    #[test]
    fn live_filter_preview_is_cancelled_on_modal_replace_and_document_adopt() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].pixels.fill_color([100, 100, 100, 255]);
        let orig = state.doc.layers[0].pixel_premul(8, 8);
        let old_tab = state.active_tab_id;
        let mut app = WoolyApp::new_for_test(state);
        let ctx = egui::Context::default();

        app.handle_top_bar_action(&ctx, TopBarAction::FilterBrightnessContrast);
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::PreviewBrightnessContrast {
                brightness: 50.0,
                contrast: 0.0,
            },
        );
        assert_ne!(app.state.doc.layers[0].pixel_premul(8, 8), orig);
        app.replace_modal(ModalDialog::Alert {
            title: "Note".into(),
            message: "Replaced".into(),
        });
        assert_eq!(app.state.doc.layers[0].pixel_premul(8, 8), orig);
        assert!(app.state.live_filter_backup.is_none());
        assert!(matches!(app.modal, Some(ModalDialog::Alert { .. })));

        app.modal = None;
        app.handle_top_bar_action(&ctx, TopBarAction::FilterBrightnessContrast);
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::PreviewBrightnessContrast {
                brightness: 50.0,
                contrast: 0.0,
            },
        );
        app.adopt_loaded_document(Document::new(16, 16));
        assert!(app.state.live_filter_backup.is_none());
        assert!(app.modal.is_none());
        assert!(app.state.switch_to_tab(old_tab));
        assert_eq!(app.state.doc.layers[0].pixel_premul(8, 8), orig);
        assert!(!app.state.modified);
    }

    #[test]
    fn closed_tab_reopen_preserves_modified_and_floating() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.modified = true;
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            [255, 0, 0, 255].repeat(4),
            0.0,
            0.0,
        ));
        let tab_id = state.active_tab_id;
        let mut app = WoolyApp::new_for_test(state);
        app.record_closed_tab(tab_id);
        assert_eq!(app.closed_tabs.len(), 1);
        assert!(app.closed_tabs[0].modified);
        assert_eq!(
            app.closed_tabs[0].doc.layers[0].pixel_premul(0, 0),
            [255, 0, 0, 255]
        );
        app.reopen_closed_tab();
        assert!(app.state.modified);
        assert_eq!(
            app.state.doc.layers[0].pixel_premul(0, 0),
            [255, 0, 0, 255]
        );
    }

    #[test]
    fn flatten_warning_save_ora_checks_overwrite() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.add_layer();
        let tab_id = state.active_tab_id;
        let mut app = WoolyApp::new_for_test(state);
        let ctx = egui::Context::default();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir();
        let png_path = dir.join(format!("wooly_flat_{stamp}.png"));
        let ora_path = dir.join(format!("wooly_flat_{stamp}.ora"));
        fs::write(&ora_path, b"existing").unwrap();
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::FlattenWarningSaveOra {
                tab_id,
                path: png_path,
                close_after: false,
                quit_after: false,
            },
        );
        match &app.modal {
            Some(ModalDialog::OverwriteConfirm { path, pending }) => {
                assert_eq!(path, &ora_path);
                assert!(matches!(pending, PendingOverwrite::Save { tab_id: id, .. } if *id == tab_id));
            }
            _ => panic!("expected OverwriteConfirm for existing .ora"),
        }
        let _ = fs::remove_file(&ora_path);
    }

    #[test]
    fn pending_recovery_blocks_quit_and_closed_keeps_modal() {
        let _guard = lock_visual_tests();
        let ctx = egui::Context::default();
        let mut app = WoolyApp::new_for_test(AppState::new());
        app.pending_recovery.push(RecoveryEntry {
            tab_id: 1,
            file_name: "tab_1.ora".into(),
            original_path: None,
            title: "Sketch".into(),
            session_id: 1,
        });
        app.request_quit(&ctx);
        assert!(!app.allow_close);
        assert!(matches!(app.modal, Some(ModalDialog::CrashRecovery { .. })));
        app.handle_dialog_outcome(&ctx, DialogOutcome::Closed);
        assert!(matches!(app.modal, Some(ModalDialog::CrashRecovery { .. })));
        assert_eq!(app.pending_recovery.len(), 1);
    }

    #[test]
    fn layers_action_commits_floating_and_locked_menu_actions_warn() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.add_layer();
        state.doc.add_layer();
        state.doc.active_layer = 1;
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            [255, 0, 0, 255].repeat(4),
            0.0,
            0.0,
        ));
        let mut app = WoolyApp::new_for_test(state);
        let ctx = egui::Context::default();
        app.handle_layers_action(LayersAction::CommitFloatingFirst(Box::new(
            LayersAction::AddLayer,
        )));
        assert!(app.state.floating.is_none());
        assert_eq!(app.state.doc.layers.len(), 4);
        assert_eq!(
            app.state.doc.layers[1].pixel_premul(0, 0),
            [255, 0, 0, 255]
        );

        app.state.doc.active_layer = 1;
        app.state.doc.layers[1].locked = true;
        app.handle_top_bar_action(&ctx, TopBarAction::LayerDelete);
        assert_eq!(app.active_toast(), Some("Layer is locked"));
        assert!(app.modal.is_none());

        app.state.doc.active_layer = 2;
        let before = app.state.doc.layers.len();
        app.handle_top_bar_action(&ctx, TopBarAction::LayerMergeDown);
        assert_eq!(app.state.doc.layers.len(), before);
    }

    #[test]
    fn start_save_commits_floating_for_active_and_inactive_tabs() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            [255, 0, 0, 255].repeat(4),
            0.0,
            0.0,
        ));
        let tab_a = state.active_tab_id;
        let mut app = WoolyApp::new_for_test(state);
        assert!(app.commit_floating_for_tab(tab_a));
        assert!(app.state.floating.is_none());
        assert_eq!(
            app.state.doc.layers[0].pixel_premul(0, 0),
            [255, 0, 0, 255]
        );

        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let tab_a = state.active_tab_id;
        let tab_b = state.add_tab(Document::new(8, 8), false, false, true);
        assert_eq!(state.active_tab_id, tab_b);
        let slot = state.tabs.iter_mut().find(|t| t.id == tab_a).unwrap();
        slot.inactive.as_mut().unwrap().floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            [255, 0, 0, 255].repeat(4),
            0.0,
            0.0,
        ));
        let mut app = WoolyApp::new_for_test(state);
        assert!(app.commit_floating_for_tab(tab_a));
        let slot = app.state.tabs.iter().find(|t| t.id == tab_a).unwrap();
        let d = slot.inactive.as_ref().unwrap();
        assert!(d.floating.is_none());
        assert!(d.modified);
        assert_eq!(d.doc.layers[0].pixel_premul(0, 0), [255, 0, 0, 255]);

        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.layers[0].locked = true;
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            [255, 0, 0, 255].repeat(4),
            0.0,
            0.0,
        ));
        let tab_id = state.active_tab_id;
        let mut app = WoolyApp::new_for_test(state);
        let ctx = egui::Context::default();
        assert!(!app.start_save(
            &ctx,
            tab_id,
            PathBuf::from("/tmp/wooly_locked_save.png"),
            false,
            false,
        ));
        assert!(app.state.floating.is_some());
    }

    #[test]
    fn async_paste_places_float_and_oversize_paste_prompts() {
        let _guard = lock_visual_tests();
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.clipboard = Some((2, 2, [255, 0, 0, 255].repeat(4)));
        let mut app = WoolyApp::new_for_test(state);
        app.paste(&ctx);
        assert!(app.pending_paste.is_some());
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.pending_paste.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            app.poll_pending_paste(&ctx);
        }
        assert!(app.pending_paste.is_none());

        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((None, Some((2, 2, [255, 0, 0, 255].repeat(4)))))
            .unwrap();
        app.pending_paste = Some(PendingPaste {
            as_new_layer: false,
            rx,
        });
        app.poll_pending_paste(&ctx);
        assert!(app.state.floating.is_some());

        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((None, Some((16, 16, vec![255u8; 16 * 16 * 4])))).unwrap();
        app.pending_paste = Some(PendingPaste {
            as_new_layer: false,
            rx,
        });
        app.poll_pending_paste(&ctx);
        assert!(matches!(app.modal, Some(ModalDialog::OversizePaste { .. })));
    }

    #[test]
    fn unsaved_queue_discard_advances_and_cancel_clears_queue() {
        let _guard = lock_visual_tests();
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let t1 = state.active_tab_id;
        let t2 = state.add_tab(Document::new(10, 10), true, false, true);
        let mut app = WoolyApp::new_for_test(state);
        app.begin_unsaved_queue(vec![t1, t2], false);
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::UnsavedDiscard {
                tab_id: t1,
                remaining_queue: vec![t2],
                quit_after: false,
            },
        );
        assert_eq!(app.state.tab_ids(), vec![t2]);
        match &app.modal {
            Some(ModalDialog::UnsavedChanges { tab_queue, .. }) => {
                assert_eq!(tab_queue, &vec![t2]);
            }
            _ => panic!("expected UnsavedChanges for remaining tab"),
        }
        app.handle_dialog_outcome(&ctx, DialogOutcome::Closed);
        assert!(app.modal.is_none());
        assert!(app.unsaved_queue.is_empty());
    }

    #[test]
    fn float_transform_keeps_visual_revision_and_bumps_save_revision() {
        let _guard = lock_visual_tests();
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            [255, 0, 0, 255].repeat(4),
            0.0,
            0.0,
        ));
        let mut app = WoolyApp::new_for_test(state);
        let visual = app.state.document_visual_revision;
        let save = app.state.save_revision;
        app.handle_top_bar_action(&ctx, TopBarAction::FloatFlipH);
        assert!(app.state.floating.as_ref().unwrap().flip_h);
        assert_eq!(app.state.document_visual_revision, visual);
        assert_eq!(app.state.save_revision, save + 1);
    }

    #[test]
    fn cursor_doc_pos_clears_when_pointer_leaves_canvas() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(64, 64);
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);
        let center = harness.state().canvas.last_viewport_rect.center();
        harness.hover_at(center);
        harness.run_steps(2);
        assert!(harness.state().cursor_doc_pos.is_some());
        harness.hover_at(egui::pos2(90.0, 220.0));
        harness.run_steps(2);
        assert!(harness.state().cursor_doc_pos.is_none());
    }

    #[test]
    fn external_urls_must_be_https() {
        let _guard = lock_visual_tests();
        assert!(allowed_external_url("https://example.com/release"));
        assert!(!allowed_external_url("http://example.com"));
        assert!(!allowed_external_url("file:///tmp/x"));
        assert!(!allowed_external_url("https://"));
        open_url("file:///tmp/x");
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn windows_update_failure_log_is_none_off_windows() {
        let _guard = lock_visual_tests();
        assert!(take_windows_update_failure_log().is_none());
    }
}
