//! egui application shell: Wooly UI layout around [`AppState`].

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
use crate::document::pixels::LayerPixels;
use crate::document::{Document, ScaleFilter};
use crate::palette::parse_palette_bytes;
use crate::recovery::RecoveryEntry;
use crate::selection::Selection;
use crate::settings;
use crate::state::{AppState, ClipboardImage, FloatingSelection, LiveFilterBackup};
use crate::tools::{copy_rect, copy_region_selection, DirtyRect, ToolKind};
use crate::updater::{self, UpdateApplyResult, UpdateCheckResult};
use color_panel::{ColorPanelAction, ColorPanelState};
use dialogs::{
    CanvasFillMode, DialogOutcome, ExportFormat, ModalDialog, PendingOverwrite, ResizeAnchor,
    UpdateDialogState,
};
use io::{
    clone_tab_doc_with_floating_committed, color_image_to_premul, copy_premul_to_clipboard,
    initial_dialog_dir, paste_premul_from_clipboard, read_text_from_clipboard, IoEvent, IoManager,
};
use layers_panel::{execute_delete_layer, LayersAction, LayersPanelState};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use theme::resolve_theme;
use top_bar::TopBarAction;
use wooly_settings::{SIDEBAR_MAX_W, SIDEBAR_MIN_W};
use wooly_ui::chrome::{
    disable_ui_zoom_with_keyboard, paint_busy_overlay, paint_csd_border, paint_drop_files_overlay,
    show_sidebar_resize_handle, sync_window_title as chrome_sync_window_title, ToastState,
    OPTIONS_BAR_HEIGHT, STATUS_HUD_HEIGHT, TOP_BAR_HEIGHT, WORKSPACE_TOOLBAR_HEIGHT,
};
#[cfg(test)]
use wooly_updater::allowed_external_url;
use wooly_updater::open_https_url;

#[cfg(not(test))]
const AUTOSAVE_SECS: u64 = 30;
const MAX_CLOSED_TABS: usize = 10;
const MAX_CLOSED_TAB_BYTES: usize = 128 * 1024 * 1024;

struct ClosedTab {
    doc: Document,
    modified: bool,
    zoom: f64,
    pan_x: f64,
    pan_y: f64,
    bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum LiveFilterSpec {
    BrightnessContrast { brightness: f32, contrast: f32 },
    HueSaturation { hue: f32, saturation: f32, lightness: f32 },
    GaussianBlur { radius: f32 },
    Levels(crate::document::filters::LevelsParams),
    Curves(([u8; 256], [u8; 256], [u8; 256])),
}

const LIVE_FILTER_PREVIEW_DEBOUNCE: Duration = Duration::from_millis(16);

type LiveFilterFn = Box<
    dyn FnOnce(&LayerPixels, &mut LayerPixels, bool, Option<&Selection>) -> Option<DirtyRect>
        + Send,
>;

struct PendingLiveFilter {
    generation: u64,
    spec: LiveFilterSpec,
    f: LiveFilterFn,
    due: Instant,
}

struct LiveFilterJob {
    ctx: egui::Context,
    session: u64,
    generation: u64,
    spec: LiveFilterSpec,
    src: LayerPixels,
    dst: LayerPixels,
    alpha_lock: bool,
    clip: Option<Selection>,
    f: LiveFilterFn,
}

struct LiveFilterResult {
    session: u64,
    generation: u64,
    spec: LiveFilterSpec,
    dst: LayerPixels,
    bounds: Option<DirtyRect>,
}

struct LiveFilterWorker {
    jobs: std::sync::mpsc::Sender<LiveFilterJob>,
    results: std::sync::mpsc::Receiver<LiveFilterResult>,
}

impl LiveFilterWorker {
    fn spawn() -> Self {
        let (job_tx, job_rx) = std::sync::mpsc::channel::<LiveFilterJob>();
        let (result_tx, result_rx) = std::sync::mpsc::channel::<LiveFilterResult>();
        std::thread::Builder::new()
            .name("wooly-live-filter".into())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let LiveFilterJob {
                        ctx,
                        session,
                        generation,
                        spec,
                        src,
                        mut dst,
                        alpha_lock,
                        clip,
                        f,
                    } = job;
                    let bounds = f(&src, &mut dst, alpha_lock, clip.as_ref());
                    let _ = result_tx.send(LiveFilterResult {
                        session,
                        generation,
                        spec,
                        dst,
                        bounds,
                    });
                    ctx.request_repaint();
                }
            })
            .expect("failed to spawn live filter worker");
        Self {
            jobs: job_tx,
            results: result_rx,
        }
    }

    fn submit(&self, job: LiveFilterJob) -> bool {
        self.jobs.send(job).is_ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingTransformKind {
    ScaleImage,
    ResizeCanvas {
        clear_selection: bool,
        needs_fit: bool,
    },
    OversizePasteExpand,
}

impl PendingTransformKind {
    fn label(self) -> &'static str {
        match self {
            Self::ScaleImage => "Scaling image…",
            Self::ResizeCanvas { .. } => "Resizing canvas…",
            Self::OversizePasteExpand => "Expanding canvas…",
        }
    }
}

struct PendingTransform {
    id: u64,
    tab_id: u64,
    start_revision: u64,
    before: Document,
    kind: PendingTransformKind,
    paste: Option<(i32, i32, Vec<u8>)>,
}

struct RecoveryLoadState {
    seq: u64,
    total: usize,
    loaded: usize,
    failed: Vec<RecoveryEntry>,
    dir: PathBuf,
}

type ClipboardFallback = Option<ClipboardImage>;
type PastePayload = Option<(i32, i32, Vec<u8>)>;

struct PendingPaste {
    as_new_layer: bool,
    rx: std::sync::mpsc::Receiver<(ClipboardFallback, PastePayload)>,
    fallback: ClipboardFallback,
}

fn run_paste_worker(
    fallback: ClipboardFallback,
    tx: std::sync::mpsc::Sender<(ClipboardFallback, PastePayload)>,
    ctx: egui::Context,
) {
    let result = paste_premul_from_clipboard(&fallback);
    let _ = tx.send((fallback, result));
    ctx.request_repaint();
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
    zen_restore: Option<(bool, bool)>,
    live_filter_comparing: bool,
    pending_open_paths: Vec<PathBuf>,
    pending_recovery: Vec<RecoveryEntry>,
    recovery_dir: PathBuf,
    recovery_load: Option<RecoveryLoadState>,
    recovery_load_seq: u64,
    unsaved_queue: Vec<u64>,
    pending_clean_close: Vec<u64>,
    unsaved_quit_after: bool,
    pending_quit: bool,
    pending_close_tab: Option<u64>,
    pending_relaunch: bool,
    pending_paste: Option<PendingPaste>,
    #[cfg(not(test))]
    last_autosave_check: Instant,
    #[cfg(not(test))]
    autosave_repaint_scheduled: bool,
    live_filter_preview_spec: Option<LiveFilterSpec>,
    live_filter_preview_bounds: Option<DirtyRect>,
    live_filter_preview_applied: bool,
    live_filter_worker: Option<LiveFilterWorker>,
    live_filter_generation: u64,
    live_filter_session: u64,
    live_filter_in_flight: Option<u64>,
    pending_live_filter: Option<PendingLiveFilter>,
    live_filter_debounce: Duration,
    pending_transform: Option<PendingTransform>,
    transform_seq: u64,
    toast: ToastState,
    #[cfg(test)]
    last_toast: Option<String>,
    allow_close: bool,
    pending_update: Option<crate::updater::UpdateInfo>,
    closed_tabs: std::collections::VecDeque<ClosedTab>,
    recent_dirty: bool,
    magic_select_seq: u64,
    theme_applied: bool,
    options_initialized: bool,
    last_window_title: String,
    cursor_doc_pos: Option<(f64, f64)>,
}

impl WoolyApp {
    pub fn new(cc: &eframe::CreationContext<'_>, open_paths: Vec<PathBuf>) -> Self {
        install_fonts(&cc.egui_ctx);
        disable_ui_zoom_with_keyboard(&cc.egui_ctx);
        let mut state = AppState::new();
        settings::load_into(&mut state);
        state.gpu_compositing_override = match std::env::var("WOOLY_PAINT_GPU").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        };
        let theme = resolve_theme(&cc.egui_ctx, state.color_theme);
        apply_theme(&cc.egui_ctx, &theme);
        let mut app = Self::from_parts(state, theme, open_paths, true, true);
        let recovered = crate::recovery::load_recovery_manifest(&app.recovery_dir);
        if !recovered.is_empty() {
            app.pending_recovery = recovered;
            app.show_crash_recovery_modal();
        }
        if app.modal.is_none() {
            if let Some(log) = updater::take_windows_update_failure_log() {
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
        let mut app = Self::from_parts(state, ThemeColors::dark(), Vec::new(), false, false);
        app.live_filter_debounce = Duration::ZERO;
        app.recovery_dir = test_recovery_dir();
        app
    }

    fn from_parts(
        state: AppState,
        theme: ThemeColors,
        open_paths: Vec<PathBuf>,
        theme_applied: bool,
        options_initialized: bool,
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
            zen_restore: None,
            live_filter_comparing: false,
            pending_open_paths: open_paths,
            pending_recovery: Vec::new(),
            recovery_dir: crate::recovery::recovery_dir(),
            recovery_load: None,
            recovery_load_seq: 0,
            unsaved_queue: Vec::new(),
            pending_clean_close: Vec::new(),
            unsaved_quit_after: false,
            pending_quit: false,
            pending_close_tab: None,
            pending_relaunch: false,
            pending_paste: None,
            #[cfg(not(test))]
            last_autosave_check: Instant::now(),
            #[cfg(not(test))]
            autosave_repaint_scheduled: false,
            live_filter_preview_spec: None,
            live_filter_preview_bounds: None,
            live_filter_preview_applied: false,
            live_filter_worker: None,
            live_filter_generation: 0,
            live_filter_session: 0,
            live_filter_in_flight: None,
            pending_live_filter: None,
            live_filter_debounce: LIVE_FILTER_PREVIEW_DEBOUNCE,
            pending_transform: None,
            transform_seq: 0,
            toast: ToastState::new(),
            #[cfg(test)]
            last_toast: None,
            allow_close: false,
            pending_update: None,
            closed_tabs: std::collections::VecDeque::new(),
            recent_dirty: false,
            magic_select_seq: 0,
            theme_applied,
            options_initialized,
            last_window_title: String::new(),
            cursor_doc_pos: None,
        }
    }

    fn sync_window_title(&mut self, ctx: &egui::Context) {
        let active_id = self.state.active_tab_id;
        let doc_name = self.state.tab_display_base_name(active_id);
        let dirty = self.state.tab_needs_save_prompt(active_id);
        chrome_sync_window_title(
            ctx,
            &mut self.last_window_title,
            &doc_name,
            dirty,
            "Wooly Paint",
        );
    }

    fn has_blocking_modal(&self) -> bool {
        self.modal
            .as_ref()
            .is_some_and(|modal| !dialogs::is_live_filter_modal(modal))
    }

    fn is_update_downloading(&self) -> bool {
        matches!(
            self.modal,
            Some(ModalDialog::Update(UpdateDialogState::Downloading { .. }))
        )
    }

    fn sync_theme(&mut self, ctx: &egui::Context) {
        let next = resolve_theme(ctx, self.state.color_theme);
        if !self.theme_applied || next.dark != self.theme.dark {
            self.theme = next;
            apply_theme(ctx, &self.theme);
            self.theme_applied = true;
        }
    }

    fn set_color_theme(&mut self, ctx: &egui::Context, theme: crate::settings::ColorTheme) {
        if self.state.color_theme != theme {
            self.state.color_theme = theme;
            self.theme_applied = false;
            self.sync_theme(ctx);
            settings::persist(&self.state);
            ctx.request_repaint();
        }
    }

    fn show_toast(&mut self, message: impl Into<String>) {
        let message = message.into();
        #[cfg(test)]
        {
            self.last_toast = Some(message.clone());
        }
        self.toast.show(message);
    }

    #[cfg(test)]
    fn active_toast(&self) -> Option<&str> {
        self.toast
            .is_active()
            .then_some(self.last_toast.as_deref())
            .flatten()
    }

    fn replace_modal(&mut self, modal: ModalDialog) {
        if self.state.live_filter_backup.is_some() && !dialogs::is_live_filter_modal(&modal) {
            self.cancel_live_filter();
        }
        self.modal = Some(modal);
    }

    fn is_busy(&self) -> bool {
        self.pending_transform.is_some() || self.recovery_load.is_some()
    }

    fn show_crash_recovery_modal(&mut self) {
        let entries = self
            .pending_recovery
            .iter()
            .map(|e| (e.tab_id, e.title.clone(), e.original_path.clone()))
            .collect();
        self.replace_modal(ModalDialog::CrashRecovery { entries });
    }

    fn begin_unsaved_queue(&mut self, queue: Vec<u64>, quit_after: bool) {
        self.begin_unsaved_queue_with_clean(queue, Vec::new(), quit_after);
    }

    fn begin_unsaved_queue_with_clean(
        &mut self,
        queue: Vec<u64>,
        clean: Vec<u64>,
        quit_after: bool,
    ) {
        self.unsaved_queue = queue;
        self.pending_clean_close = clean;
        self.unsaved_quit_after = quit_after;
        self.show_unsaved_modal();
    }

    fn flush_pending_clean_close(&mut self) {
        let clean: Vec<u64> = std::mem::take(&mut self.pending_clean_close)
            .into_iter()
            .filter(|&id| {
                self.state.tab_doc(id).is_some()
                    && !self.state.tab_needs_save_prompt(id)
                    && !self.io.is_saving_tab(id)
            })
            .collect();
        if !clean.is_empty() {
            self.close_tabs_now(&clean);
        }
    }

    fn show_unsaved_modal(&mut self) {
        if self.unsaved_queue.is_empty() {
            self.cancel_live_filter();
            self.modal = None;
            return;
        }
        self.replace_modal(ModalDialog::UnsavedChanges {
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
        self.state.trim_global_history();
        true
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if !self.options_initialized {
            disable_ui_zoom_with_keyboard(&ctx);
            self.options_initialized = true;
        }
        self.sync_theme(&ctx);
        self.open_pending_paths(&ctx);
        self.handle_dropped_files(&ctx);
        self.handle_window_close(&ctx);
        self.poll_io(&ctx);
        self.poll_pending_paste();
        self.poll_live_filter_preview(&ctx);
        #[cfg(not(test))]
        self.tick_autosave(&ctx);
        let busy = self.is_busy();

        if self.modal.is_none() && !busy {
            let tab_shortcut_pressed = ctx.input(|i| {
                i.events.iter().any(|e| {
                    matches!(
                        e,
                        egui::Event::Key {
                            key: egui::Key::Tab,
                            pressed: true,
                            modifiers,
                            ..
                        } if modifiers.command || modifiers.ctrl || modifiers.mac_cmd
                    )
                })
            });
            if tab_shortcut_pressed {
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

            // Plain Tab toggles zen mode (hide/restore sidebars). Handle it before egui's
            // focus pass consumes `FocusDirection::Next` on a toolbar widget, which would
            // otherwise leave `egui_wants_keyboard_input()` true and block the next Tab press.
            let canvas_drag_active = self.state.brush_stroke_in_progress
                || self.state.floating_drag.is_some()
                || !self.state.lasso_points.is_empty()
                || self.state.shape_drag_preview.is_some();
            let popup_open = ctx.any_popup_open() || egui::Popup::is_any_open(&ctx);
            let zen_tab_allowed = !canvas_drag_active
                && !ctx.text_edit_focused()
                && !popup_open
                && self.state.text_draft.is_none()
                && !self.layers_panel.is_renaming();
            if zen_tab_allowed {
                let mut any_plain_tab = false;
                let mut fresh_plain_tab = false;
                ctx.input_mut(|i| {
                    i.events.retain(|e| match e {
                        egui::Event::Key {
                            key: egui::Key::Tab,
                            pressed: true,
                            repeat,
                            modifiers,
                            ..
                        } if !modifiers.any() => {
                            any_plain_tab = true;
                            if !*repeat {
                                fresh_plain_tab = true;
                            }
                            false
                        }
                        _ => true,
                    });
                });
                if any_plain_tab {
                    ctx.memory_mut(|m| {
                        m.move_focus(egui::FocusDirection::None);
                        if let Some(focused) = m.focused() {
                            m.surrender_focus(focused);
                        }
                    });
                    if fresh_plain_tab {
                        self.toggle_zen_panels();
                    }
                }
            }
        }

        if ctx.egui_wants_keyboard_input() {
            translate_text_clipboard_shortcuts(&ctx);
        }

        let popup_open = ctx.any_popup_open() || egui::Popup::is_any_open(&ctx);
        let shortcuts_blocked =
            self.modal.is_some() || busy || popup_open || ctx.egui_wants_keyboard_input();
        if !shortcuts_blocked {
            self.handle_shortcuts(&ctx);
        }
        let (maximized, hover_pos, primary_pressed) = ctx.input(|i| {
            (
                i.viewport().maximized.unwrap_or(false),
                i.pointer.hover_pos(),
                i.pointer.primary_pressed(),
            )
        });
        let content_rect = ctx.content_rect();
        self.handle_csd_resize(
            &ctx,
            self.modal.is_some() || busy,
            maximized,
            content_rect,
            hover_pos,
            primary_pressed,
        );

        let theme = self.theme;
        let mut actions = Vec::new();

        egui::Panel::top("tab_strip")
            .exact_size(TOP_BAR_HEIGHT)
            .frame(widgets::panel_frame(
                &theme,
                egui::Margin::symmetric(8, 5),
            ))
            .show(ui, |ui| {
                top_bar::show_tab_strip(
                    ui,
                    &self.state,
                    &mut self.atlas,
                    &theme,
                    top_bar::TopBarMenuFlags {
                        has_closed_tabs: !self.closed_tabs.is_empty(),
                        sidebar_open: self.sidebar_open,
                        layers_open: self.layers_open,
                    },
                    &mut actions,
                );
            });

        if self.sidebar_open {
            let left_w = self.state.left_sidebar_width.clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W);
            let resp = egui::Panel::left("sidebar")
                .resizable(false)
                .exact_size(left_w)
                .frame(widgets::panel_frame(&theme, egui::Margin::same(8)))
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
            if self.modal.is_none() && !busy {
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
                .frame(widgets::panel_frame(&theme, egui::Margin::same(8)))
                .show(ui, |ui| {
                    layers_action = self.layers_panel.show_layers_panel(
                        ui,
                        &mut self.state,
                        &mut self.atlas,
                        &theme,
                    );
                });
            if self.modal.is_none() && !busy {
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
            .frame(widgets::panel_frame(&theme, egui::Margin::same(8)))
            .show(ui, |ui| {
                widgets::workspace_card_frame(&theme).show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    let card = ui.max_rect();
                    let tools_h = WORKSPACE_TOOLBAR_HEIGHT;
                    let options_h = OPTIONS_BAR_HEIGHT;
                    let hud_h = STATUS_HUD_HEIGHT;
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
                            self.modal.is_some() || busy,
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
                                top_bar::show_status_hud(
                                    ui,
                                    &self.state,
                                    &self.io,
                                    &theme,
                                    self.cursor_doc_pos,
                                );
                            });
                        },
                    );

                    self.toast.show_ui(ui.ctx(), &theme, canvas_rect);
                });
            });

        for action in actions {
            self.handle_top_bar_action(&ctx, action);
        }

        if !busy {
            if let Some(modal) = self.modal.as_mut() {
                let prev_comparing = self.live_filter_comparing;
                let right_inset = if self.layers_open {
                    self.state.right_sidebar_width.clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W) + 16.0
                } else {
                    0.0
                };
                let outcome = dialogs::show_modal_dialog_with_options(
                    &ctx,
                    modal,
                    &mut self.state,
                    &mut self.atlas,
                    &theme,
                    right_inset,
                    &mut self.live_filter_comparing,
                );
                if self.live_filter_comparing != prev_comparing {
                    self.apply_live_filter_compare_state();
                }
                self.handle_dialog_outcome(&ctx, outcome);
            } else {
                self.live_filter_comparing = false;
            }
        }
        if !busy
            && !self.has_blocking_modal()
            && ctx.input(|i| !i.raw.hovered_files.is_empty())
        {
            paint_drop_files_overlay(
                &ctx,
                &theme,
                self.canvas.last_viewport_rect,
                "Drop image to open",
            );
        }
        if let Some(pending) = self.pending_transform.as_ref() {
            paint_busy_overlay(&ctx, "transform_busy_overlay", pending.kind.label());
        }
        if let Some(load) = self.recovery_load.as_ref() {
            let label = format!("Recovering tabs… {}/{}", load.loaded, load.total);
            paint_busy_overlay(&ctx, "recovery_busy_overlay", &label);
            ctx.request_repaint_after(Duration::from_millis(50));
        }

        self.sync_window_title(&ctx);
        paint_csd_border(&ctx, &theme, content_rect, maximized);

    }

    fn handle_csd_resize(
        &self,
        ctx: &egui::Context,
        modal_open: bool,
        maximized: bool,
        rect: egui::Rect,
        hover_pos: Option<egui::Pos2>,
        primary_pressed: bool,
    ) {
        let blocked = modal_open
            || self.state.brush_stroke_in_progress
            || self.state.active_drag_tool.is_some()
            || canvas::CanvasViewState::has_active_draft(&self.state);
        wooly_ui::chrome::handle_csd_resize(
            ctx,
            blocked,
            maximized,
            rect,
            hover_pos,
            primary_pressed,
        );
    }

    fn open_pending_paths(&mut self, ctx: &egui::Context) {
        if self.pending_open_paths.is_empty() || self.is_busy() || self.has_blocking_modal() {
            return;
        }
        let paths = std::mem::take(&mut self.pending_open_paths);
        for path in paths {
            self.open_path_or_focus_existing(ctx, path);
        }
    }

    fn find_open_tab_by_exact_path(&self, path: &std::path::Path) -> Option<u64> {
        self.state.tabs.iter().find_map(|slot| {
            let tab_path = match slot.inactive.as_ref() {
                Some(d) => d.doc.path.as_deref(),
                None => self.state.doc.path.as_deref(),
            };
            (tab_path == Some(path)).then_some(slot.id)
        })
    }

    fn open_path_or_focus_existing(&mut self, ctx: &egui::Context, path: PathBuf) {
        if let Some(existing) = self.find_open_tab_by_exact_path(&path) {
            self.cancel_live_filter();
            self.layers_panel.flush_pending_edits(&mut self.state);
            self.switch_to_tab(existing);
            return;
        }
        self.io.spawn_load_file(ctx.clone(), path);
    }

    fn switch_to_tab(&mut self, id: u64) {
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if self.state.switch_to_tab(id) {
            self.canvas.invalidate_textures();
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input_mut(|i| std::mem::take(&mut i.raw.dropped_files));
        if self.is_busy() || self.has_blocking_modal() {
            return;
        }
        for file in dropped {
            let path = egui::DroppedFile::path(file.as_ref()).to_path_buf();
            if path.as_os_str().is_empty() {
                continue;
            }
            self.open_path_or_focus_existing(ctx, path);
        }
    }

    fn handle_window_close(&mut self, ctx: &egui::Context) {
        if self.allow_close {
            return;
        }
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        if self.recovery_load.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.show_toast("Recovering tabs…");
            return;
        }
        if self.pending_transform.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.show_toast("Transform in progress…");
            return;
        }
        if self.is_update_downloading() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.show_toast("Update download in progress.");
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
        self.allow_close = true;
    }

    #[cfg(not(test))]
    fn tick_autosave(&mut self, ctx: &egui::Context) {
        if !self.pending_recovery.is_empty() || self.recovery_load.is_some() {
            return;
        }
        let interval = Duration::from_secs(AUTOSAVE_SECS);
        let elapsed = self.last_autosave_check.elapsed();
        if elapsed < interval {
            if !self.autosave_repaint_scheduled
                && self
                    .state
                    .tabs
                    .iter()
                    .any(|slot| tab_slot_needs_save_prompt(&self.state, slot))
            {
                ctx.request_repaint_after(interval.saturating_sub(elapsed));
                self.autosave_repaint_scheduled = true;
            }
            return;
        }
        self.last_autosave_check = Instant::now();
        self.autosave_repaint_scheduled = false;
        let dir = self.recovery_dir.clone();
        let mut still_dirty = false;
        for slot in &self.state.tabs {
            let (modified, floating, rev) = match slot.inactive.as_ref() {
                Some(d) => (d.modified, d.floating.is_some(), d.save_revision),
                None => (
                    self.state.modified,
                    self.state.floating.is_some(),
                    self.state.save_revision,
                ),
            };
            if !modified && !floating {
                continue;
            }
            still_dirty = true;
            let tab_id = slot.id;
            if self.state.autosaved_revisions.get(&tab_id) == Some(&rev) {
                continue;
            }
            let Some((doc, floating)) = io::tab_doc_snapshot_for_io(&self.state, tab_id) else {
                continue;
            };
            let title = self.state.tab_display_base_name(tab_id);
            self.io.spawn_recovery_write(
                ctx.clone(),
                dir.clone(),
                tab_id,
                rev,
                doc,
                floating,
                title,
            );
        }
        if still_dirty {
            ctx.request_repaint_after(Duration::from_secs(AUTOSAVE_SECS));
            self.autosave_repaint_scheduled = true;
        }
    }

    fn cancel_live_filter(&mut self) {
        self.live_filter_comparing = false;
        self.live_filter_generation = self.live_filter_generation.wrapping_add(1);
        self.live_filter_session = self.live_filter_session.wrapping_add(1);
        self.pending_live_filter = None;
        self.live_filter_preview_spec = None;
        self.live_filter_preview_bounds = None;
        self.live_filter_preview_applied = false;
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
        if matches!(action, LayersAction::None) || self.is_busy() {
            return;
        }
        self.cancel_live_filter();
        self.dispatch_layers_action(action);
    }

    fn dispatch_layers_action(&mut self, action: LayersAction) {
        match action {
            LayersAction::None => {}
            LayersAction::CommitFloatingFirst(next) => {
                if self.commit_floating_or_warn() {
                    self.dispatch_layers_action(*next);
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
                    self.state.merge_down_undoable(idx);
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
                if self.commit_floating_or_warn() && !self.layer_locked_warn(idx) {
                    self.state.clear_layer_undoable(idx);
                }
            }
            LayersAction::MergeVisible => {
                if self.commit_floating_or_warn() {
                    self.state.merge_visible_undoable();
                }
            }
            LayersAction::FlattenImage => {
                if self.commit_floating_or_warn() {
                    self.state.flatten_visible_undoable();
                }
            }
            LayersAction::FlipLayerX(idx) => {
                self.run_layer_transform(idx, |s, i| s.flip_layer_x_undoable(i))
            }
            LayersAction::FlipLayerY(idx) => {
                self.run_layer_transform(idx, |s, i| s.flip_layer_y_undoable(i))
            }
            LayersAction::RotateLayerCw(idx) => {
                self.run_layer_transform(idx, |s, i| s.rotate_layer_90_cw_undoable(i))
            }
            LayersAction::RotateLayerCcw(idx) => {
                self.run_layer_transform(idx, |s, i| s.rotate_layer_90_ccw_undoable(i))
            }
            LayersAction::RotateLayer180(idx) => {
                self.run_layer_transform(idx, |s, i| s.rotate_layer_180_undoable(i))
            }
        }
    }

    fn layer_locked_warn(&mut self, idx: usize) -> bool {
        if self.state.doc.layers.get(idx).is_some_and(|l| l.locked) {
            self.show_toast("Layer is locked");
            true
        } else {
            false
        }
    }

    fn run_layer_transform(&mut self, idx: usize, op: impl FnOnce(&mut AppState, usize) -> bool) {
        if !self.commit_floating_or_warn() || self.layer_locked_warn(idx) {
            return;
        }
        op(&mut self.state, idx);
    }

    fn dirty_tab_ids(&self) -> Vec<u64> {
        self.state
            .tabs
            .iter()
            .filter(|slot| tab_slot_needs_save_prompt(&self.state, slot))
            .map(|slot| slot.id)
            .collect()
    }

    fn poll_io(&mut self, ctx: &egui::Context) {
        let events = self.io.poll_events();
        for event in events {
            match event {
                IoEvent::OpenPicked(paths) => {
                    for path in paths {
                        self.open_path_or_focus_existing(ctx, path);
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
                            self.io.remove_recovery_entry(&self.recovery_dir, tab_id);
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
                                self.finish_saved_close(ctx, tab_id, quit_after, !unchanged);
                            }
                        } else if quit_after {
                            self.try_quit(ctx);
                        } else if self.unsaved_queue.first() == Some(&tab_id)
                            && !self.state.tab_needs_save_prompt(tab_id)
                        {
                            self.finish_saved_close(ctx, tab_id, false, !unchanged);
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
                        self.pending_clean_close.clear();
                        self.replace_modal(ModalDialog::Alert {
                            title: "Could not save".into(),
                            message: err,
                        });
                    }
                },
                IoEvent::PaletteImportPicked { path, bytes } => {
                    match bytes.and_then(|raw| parse_palette_bytes(&raw)) {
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
                    }
                }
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
                    } else {
                        self.spawn_export_for_tab(ctx, tab_id, path, jpeg_quality);
                    }
                }
                IoEvent::DocumentExported { path, result } => {
                    self.finish_export_event(
                        &path,
                        result,
                        "Exported",
                        "image",
                        "Could not export image",
                    );
                }
                IoEvent::RecoverySaved { tab_id, revision } => {
                    self.record_recovery_saved(tab_id, revision);
                }
                IoEvent::RecoveredDocLoaded { seq, entry, doc } => {
                    self.handle_recovered_doc(seq, entry, doc);
                }
                IoEvent::RecoverTabsDone { seq } => {
                    self.finish_recover_tabs(ctx, seq);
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
                IoEvent::PaletteExportDone { path, result } => {
                    self.finish_export_event(
                        &path,
                        result,
                        "Palette exported",
                        "palette",
                        "Could not export palette",
                    );
                }
                IoEvent::UpdateCheckDone { result, silent } => {
                    if silent {
                        if self.modal.is_none() {
                            match result {
                                Ok(UpdateCheckResult::UpdateAvailable(info)) => {
                                    self.replace_modal(ModalDialog::Update(
                                        UpdateDialogState::Available(info),
                                    ));
                                }
                                Ok(UpdateCheckResult::ManualUpdateAvailable {
                                    version,
                                    tag_name,
                                    release_page_url,
                                }) => {
                                    self.replace_modal(ModalDialog::Update(
                                        UpdateDialogState::ManualAvailable {
                                            version: version.to_string(),
                                            tag_name,
                                            release_page_url,
                                        },
                                    ));
                                }
                                _ => {}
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
                            Ok(UpdateCheckResult::ManualUpdateAvailable {
                                version,
                                tag_name,
                                release_page_url,
                            }) => UpdateDialogState::ManualAvailable {
                                version: version.to_string(),
                                tag_name,
                                release_page_url,
                            },
                            Ok(_) => UpdateDialogState::Error(
                                "Unsupported update status from updater.".into(),
                            ),
                            Err(err) => UpdateDialogState::Error(err),
                        };
                        self.replace_modal(ModalDialog::Update(next));
                    }
                }
                IoEvent::TransformDone { id, doc } => {
                    self.finish_transform(id, doc);
                }
                IoEvent::UpdateApplyDone(result) => match result {
                    Ok(UpdateApplyResult::ReadyToRelaunch { exe, args }) => {
                        if let Err(err) = updater::spawn_relaunch_helper(&exe, &args) {
                            self.show_update_error(format!("{err:#}"));
                        } else {
                            self.modal = None;
                            self.pending_relaunch = true;
                            self.try_quit(ctx);
                        }
                    }
                    Ok(UpdateApplyResult::ExitForWindowsReplace) => {
                        self.modal = None;
                        self.pending_relaunch = true;
                        self.try_quit(ctx);
                    }
                    Ok(_) => {
                        self.show_update_error(
                            "Unsupported update apply outcome from updater.".into(),
                        );
                    }
                    Err(err) => self.show_update_error(err),
                },
            }
        }
        if self.pending_quit
            && !self.io.has_in_flight_saves()
            && self.modal.is_none()
            && self.unsaved_queue.is_empty()
        {
            self.try_quit(ctx);
        }
        if self.recent_dirty && self.io.pending_load_count() == 0 {
            settings::persist(&self.state);
            self.recent_dirty = false;
        }
    }

    fn record_recovery_saved(&mut self, tab_id: u64, revision: u64) {
        if self.state.tabs.iter().any(|slot| slot.id == tab_id) {
            self.state.autosaved_revisions.insert(tab_id, revision);
        }
    }

    fn handle_recovered_doc(&mut self, seq: u64, entry: RecoveryEntry, doc: Option<Document>) {
        let Some(load) = self.recovery_load.as_mut() else {
            return;
        };
        if load.seq != seq {
            return;
        }
        load.loaded += 1;
        match doc {
            Some(doc) => {
                if self.state.can_reuse_active_pristine_tab() {
                    self.state.replace_active_tab_document(doc, true, false);
                } else {
                    self.state.add_tab(doc, true, false, true);
                }
                self.canvas.invalidate_textures();
            }
            None => load.failed.push(entry),
        }
    }

    fn finish_recover_tabs(&mut self, ctx: &egui::Context, seq: u64) {
        let Some(load) = self.recovery_load.take() else {
            return;
        };
        if load.seq != seq {
            self.recovery_load = Some(load);
            return;
        }
        if load.failed.is_empty() {
            self.io.clear_recovery_dir(&load.dir);
            if self.pending_relaunch {
                self.try_quit(ctx);
            }
        } else {
            self.pending_recovery = load.failed;
            self.replace_modal(ModalDialog::Alert {
                title: "Could not recover tabs".into(),
                message: "Some recovered documents could not be decoded. The recovery files were kept.".into(),
            });
        }
        ctx.request_repaint();
    }

    fn poll_pending_paste(&mut self) {
        let Some(pending) = self.pending_paste.as_ref() else {
            return;
        };
        let received = pending.rx.try_recv();
        let as_new_layer = pending.as_new_layer;
        match received {
            Ok((fallback, result)) => {
                self.pending_paste = None;
                if self.state.clipboard.is_none() {
                    self.state.clipboard = fallback;
                }
                let Some((w, h, premul)) = result else {
                    self.show_toast("Clipboard has no image");
                    return;
                };
                if as_new_layer {
                    self.finish_paste_as_new_layer(w, h, premul);
                } else {
                    self.finish_paste(w, h, premul);
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                let fallback = self.pending_paste.take().and_then(|p| p.fallback);
                if self.state.clipboard.is_none() {
                    self.state.clipboard = fallback;
                }
            }
        }
    }

    fn adopt_loaded_document(&mut self, doc: Document) {
        self.cancel_live_filter();
        self.layers_panel.flush_pending_edits(&mut self.state);
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if let Some(path) = doc.path.as_deref() {
            let existing = self
                .find_open_tab_by_exact_path(path)
                .or_else(|| self.state.find_tab_by_path(path));
            if let Some(existing) = existing {
                self.switch_to_tab(existing);
                return;
            }
        }
        if self.state.can_reuse_active_pristine_tab() {
            self.state.replace_active_tab_document(doc, false, false);
        } else {
            self.state.add_tab(doc, false, false, true);
        }
        self.canvas.invalidate_textures();
    }

    fn should_warn_flatten_save(&self, tab_id: u64, path: &std::path::Path) -> bool {
        let is_multi_layer = self
            .state
            .tab_doc(tab_id)
            .is_some_and(|d| d.layers.len() > 1);
        let preserves_layers = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("ora") || e.eq_ignore_ascii_case("psd"));
        is_multi_layer && !preserves_layers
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

    fn spawn_export_for_tab(
        &mut self,
        ctx: &egui::Context,
        tab_id: u64,
        path: PathBuf,
        jpeg_quality: u8,
    ) {
        if let Some((doc, floating)) = io::tab_doc_snapshot_for_io(&self.state, tab_id) {
            self.io
                .spawn_export_document(ctx.clone(), doc, floating, path, jpeg_quality);
        }
    }

    fn finish_export_event(
        &mut self,
        path: &std::path::Path,
        result: Result<(), String>,
        verb: &str,
        fallback_name: &str,
        error_title: &str,
    ) {
        match result {
            Ok(()) => {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(fallback_name);
                self.show_toast(format!("{verb} ({name})"));
            }
            Err(err) => {
                self.pending_quit = false;
                self.replace_modal(ModalDialog::Alert {
                    title: error_title.into(),
                    message: err,
                });
            }
        }
    }

    fn show_update_error(&mut self, message: String) {
        self.replace_modal(ModalDialog::Update(UpdateDialogState::Error(message)));
    }

    fn begin_update_download(&mut self, ctx: &egui::Context, info: crate::updater::UpdateInfo) {
        self.replace_modal(ModalDialog::Update(UpdateDialogState::Downloading {
            version: info.version.to_string(),
        }));
        self.io.spawn_download_and_apply_update(ctx.clone(), info);
    }

    fn finish_saved_close(
        &mut self,
        ctx: &egui::Context,
        tab_id: u64,
        quit_after: bool,
        remove_recovery: bool,
    ) {
        self.close_tab_now_inner(tab_id, remove_recovery);
        self.unsaved_queue.retain(|&id| id != tab_id);
        if quit_after || self.unsaved_quit_after {
            self.try_quit(ctx);
        } else {
            self.continue_unsaved_queue(ctx);
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let shortcuts_blocked = self.state.brush_stroke_in_progress
            || self.state.floating_drag.is_some()
            || !self.state.lasso_points.is_empty()
            || self.state.shape_drag_preview.is_some();
        if shortcuts_blocked {
            return;
        }
        let (shift, alt, command_or_ctrl, has_key_or_text) = ctx.input(|i| {
            (
                i.modifiers.shift,
                i.modifiers.alt,
                i.modifiers.command || i.modifiers.ctrl,
                i.events.iter().any(|e| {
                    matches!(
                        e,
                        egui::Event::Key { pressed: true, .. }
                            | egui::Event::Text(_)
                            | egui::Event::Cut
                            | egui::Event::Copy
                            | egui::Event::Paste(_)
                            | egui::Event::PasteImage(_)
                    )
                }),
            )
        });
        if !has_key_or_text {
            return;
        }

        let consume = |key: egui::Key, modifiers: egui::Modifiers| {
            consume_key_logical_or_physical(ctx, modifiers, key)
        };

        if canvas::CanvasViewState::has_active_draft(&self.state) {
            if consume(egui::Key::Enter, egui::Modifiers::NONE) {
                self.commit_active_draft();
            } else if consume(egui::Key::Escape, egui::Modifiers::NONE) {
                self.cancel_active_draft();
            }
            return;
        }

        if consume(egui::Key::N, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT) {
            self.handle_top_bar_action(ctx, TopBarAction::LayerAdd);
        } else if consume(egui::Key::N, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::NewTab);
        }
        if consume(egui::Key::J, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::LayerDuplicate);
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
        if consume(egui::Key::Comma, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::Settings);
        }
        if consume(egui::Key::Z, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT)
            || consume(egui::Key::Y, egui::Modifiers::COMMAND)
        {
            self.handle_top_bar_action(ctx, TopBarAction::Redo);
        } else if consume(egui::Key::Z, egui::Modifiers::COMMAND) {
            self.handle_top_bar_action(ctx, TopBarAction::Undo);
        }
        if consume_event(ctx, |e| matches!(e, egui::Event::Cut))
            || (consume(egui::Key::X, egui::Modifiers::COMMAND) && !shift)
        {
            self.handle_top_bar_action(ctx, TopBarAction::Cut);
        }
        if consume(egui::Key::C, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT) {
            self.handle_top_bar_action(ctx, TopBarAction::CopyMerged);
        } else if consume_event(ctx, |e| matches!(e, egui::Event::Copy))
            || consume(egui::Key::C, egui::Modifiers::COMMAND)
        {
            self.handle_top_bar_action(ctx, TopBarAction::Copy);
        }
        if consume(egui::Key::V, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT) {
            self.handle_top_bar_action(ctx, TopBarAction::PasteAsNewLayer);
        } else if let Some(image) = consume_paste_image_event(ctx) {
            if let Some((w, h, premul)) = color_image_to_premul(&image) {
                self.finish_paste(w, h, premul);
            } else {
                self.handle_top_bar_action(ctx, TopBarAction::Paste);
            }
        } else if consume_event(ctx, |e| matches!(e, egui::Event::Paste(_)))
            || consume(egui::Key::V, egui::Modifiers::COMMAND)
        {
            self.handle_top_bar_action(ctx, TopBarAction::Paste);
        }
        if consume(egui::Key::I, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT) {
            self.handle_top_bar_action(ctx, TopBarAction::InvertSelection);
        } else if consume(egui::Key::I, egui::Modifiers::COMMAND) {
            self.handle_top_bar_action(ctx, TopBarAction::FilterInvert);
        }
        if consume(egui::Key::L, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::FilterLevels);
        }
        if consume(egui::Key::M, egui::Modifiers::COMMAND) && !shift {
            self.handle_top_bar_action(ctx, TopBarAction::FilterCurves);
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
        if consume(egui::Key::Enter, egui::Modifiers::NONE)
            && self.state.floating.is_some()
            && !canvas::CanvasViewState::commit_floating(&mut self.state)
            && self.state.active_layer_locked()
        {
            self.show_toast("Layer is locked");
        }
        if consume(egui::Key::Escape, egui::Modifiers::NONE)
            && !canvas::CanvasViewState::cancel_floating(&mut self.state)
        {
            canvas::CanvasViewState::deselect(&mut self.state);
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
                        ctx.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
                        canvas::CanvasViewState::nudge_floating(&mut self.state, vx * 10.0, vy * 10.0);
                    } else if consume(key, egui::Modifiers::NONE) {
                        ctx.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
                        canvas::CanvasViewState::nudge_floating(&mut self.state, vx, vy);
                    }
                }
            }
            if consume(egui::Key::Quote, egui::Modifiers::NONE) && !shift {
                self.handle_top_bar_action(ctx, TopBarAction::TogglePixelGrid);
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

    fn commit_active_draft(&mut self) {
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

    fn cancel_active_draft(&mut self) {
        if !canvas::CanvasViewState::cancel_text_draft(&mut self.state)
            && !canvas::CanvasViewState::cancel_curve_draft(&mut self.state)
            && !canvas::CanvasViewState::cancel_polygon_draft(&mut self.state)
            && !canvas::CanvasViewState::cancel_crop_draft(&mut self.state)
        {
            canvas::CanvasViewState::cancel_floating(&mut self.state);
        }
    }

    fn handle_tool_keybinds(&mut self, ctx: &egui::Context) -> bool {
        let mut matched: Option<ToolKind> = None;
        let binds = &self.state.tool_keybinds;
        ctx.input_mut(|i| {
            for &(tool, bound) in binds {
                let Some(ch) = bound else {
                    continue;
                };
                let key_matched = char_to_egui_key(ch)
                    .is_some_and(|key| i.consume_key(egui::Modifiers::NONE, key));
                let mut text_matched = false;
                i.events.retain(|e| match e {
                    egui::Event::Text(t)
                        if t.chars()
                            .next()
                            .is_some_and(|c| c.eq_ignore_ascii_case(&ch)) =>
                    {
                        text_matched = true;
                        false
                    }
                    _ => true,
                });
                if key_matched || text_matched {
                    matched = Some(tool);
                    break;
                }
            }
        });
        if let Some(tool) = matched {
            canvas::CanvasViewState::switch_tool(&mut self.state, tool);
            true
        } else {
            false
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
        self.cancel_live_filter();
        self.layers_panel.flush_pending_edits(&mut self.state);
        let idx = self.state.active_tab_index() as i32;
        let next = (idx + delta).rem_euclid(ids.len() as i32) as usize;
        self.switch_to_tab(ids[next]);
    }

    fn mutate_floating(&mut self, f: impl FnOnce(&mut FloatingSelection)) {
        if let Some(floating) = self.state.floating.as_mut() {
            f(floating);
            self.state.modified = true;
            self.state.bump_floating_revision();
        }
    }

    fn handle_top_bar_action(&mut self, ctx: &egui::Context, action: TopBarAction) {
        if self.is_busy() {
            return;
        }
        if self.state.live_filter_backup.is_some()
            && self
                .modal
                .as_ref()
                .is_some_and(dialogs::is_live_filter_modal)
        {
            self.cancel_live_filter();
        }
        if matches!(
            &action,
            TopBarAction::CommitActiveDraft
                | TopBarAction::CancelActiveDraft
                | TopBarAction::SwitchTool(_)
                | TopBarAction::SelectTab(_)
        ) {
            canvas::finish_active_drag_only(&mut self.state);
        } else {
            canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        }
        match action {
            TopBarAction::NewTab => self.open_new_document_dialog(),
            TopBarAction::QuickNewTab => {
                self.create_new_document(
                    self.state.last_new_doc_width,
                    self.state.last_new_doc_height,
                    CanvasFillMode::from_u8(self.state.last_new_doc_fill),
                );
            }
            TopBarAction::Open => {
                self.io
                    .spawn_open_dialog(ctx.clone(), initial_dialog_dir(&self.state));
            }
            TopBarAction::OpenRecent(path) => {
                self.open_path_or_focus_existing(ctx, path);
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
                if !canvas::CanvasViewState::invert_selection(&mut self.state) {
                    self.show_toast("Layer is locked");
                }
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
                self.handle_layers_action(LayersAction::AddLayer);
            }
            TopBarAction::LayerDuplicate => {
                self.handle_layers_action(LayersAction::DuplicateActive);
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
                    self.handle_layers_action(LayersAction::RequestDeleteLayer {
                        tab_id: self.state.active_tab_id,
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
                let idx = self.state.doc.active_layer;
                self.handle_layers_action(LayersAction::MergeDownAt(idx));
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
            TopBarAction::FilterLevels => {
                let hist = self.active_layer_histogram();
                self.open_live_filter(ModalDialog::Levels {
                    channel: crate::document::filters::ToneChannel::Rgb,
                    params: crate::document::filters::LevelsParams::default(),
                    last_applied: crate::document::filters::LevelsParams::default(),
                    histogram: hist,
                });
            }
            TopBarAction::FilterCurves => {
                let hist = self.active_layer_histogram();
                self.open_live_filter(ModalDialog::Curves {
                    channel: crate::document::filters::ToneChannel::Rgb,
                    params: crate::document::filters::CurvesParams::default(),
                    last_applied: crate::document::filters::CurvesParams::default(),
                    histogram: hist,
                    active_point: None,
                });
            }
            TopBarAction::TogglePixelGrid => {
                self.state.show_pixel_grid = !self.state.show_pixel_grid;
                settings::persist(&self.state);
            }
            TopBarAction::ZoomIn => {
                if self.canvas.last_viewport_rect.is_positive() {
                    canvas::CanvasViewState::zoom_step_clean(
                        &mut self.state,
                        self.canvas.last_viewport_rect,
                        true,
                    );
                }
            }
            TopBarAction::ZoomOut => {
                if self.canvas.last_viewport_rect.is_positive() {
                    canvas::CanvasViewState::zoom_step_clean(
                        &mut self.state,
                        self.canvas.last_viewport_rect,
                        false,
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
            TopBarAction::ExportPalette => {
                self.export_palette(ctx, self.state.palette_book.active);
            }
            TopBarAction::Settings => {
                self.replace_modal(ModalDialog::Settings);
            }
            TopBarAction::Keybinds => {
                self.replace_modal(ModalDialog::Keybinds {
                    draft: self.state.tool_keybinds.clone(),
                    capturing: None,
                    error: None,
                });
            }
            TopBarAction::About => {
                self.replace_modal(ModalDialog::About);
            }
            TopBarAction::SelectTab(id) => self.switch_to_tab(id),
            TopBarAction::ReorderTab { from, to } => {
                let _ = self.state.move_tab(from, to);
            }
            TopBarAction::SwitchTool(tool) => {
                canvas::CanvasViewState::switch_tool(&mut self.state, tool);
            }
            TopBarAction::CommitActiveDraft => self.commit_active_draft(),
            TopBarAction::CancelActiveDraft => self.cancel_active_draft(),
            TopBarAction::FloatFlipH => self.mutate_floating(|f| f.flip_h = !f.flip_h),
            TopBarAction::FloatFlipV => self.mutate_floating(|f| f.flip_v = !f.flip_v),
            TopBarAction::FloatRotateCw => {
                self.mutate_floating(|f| f.angle_deg = (f.angle_deg + 90.0).rem_euclid(360.0));
            }
            TopBarAction::FloatRotateCcw => {
                self.mutate_floating(|f| f.angle_deg = (f.angle_deg - 90.0).rem_euclid(360.0));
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
        if x0 == 0 && y0 == 0 && w == self.state.doc.width && h == self.state.doc.height {
            return;
        }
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

    fn active_layer_histogram(&self) -> std::sync::Arc<crate::document::filters::Histogram> {
        let hist = self
            .state
            .doc
            .layers
            .get(self.state.doc.active_layer)
            .map(|layer| {
                crate::document::filters::compute_histogram(
                    &layer.pixels,
                    self.state.selection.as_ref(),
                )
            })
            .unwrap_or_default();
        std::sync::Arc::new(hist)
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
            preview: None,
        });
        self.modal = Some(modal);
    }

    fn preview_live_filter(
        &mut self,
        ctx: &egui::Context,
        spec: LiveFilterSpec,
        f: impl FnOnce(&LayerPixels, &mut LayerPixels, bool, Option<&Selection>) -> Option<DirtyRect>
            + Send
            + 'static,
    ) {
        if self.state.live_filter_backup.is_none() {
            return;
        }
        self.live_filter_generation = self.live_filter_generation.wrapping_add(1);
        let generation = self.live_filter_generation;
        let due = Instant::now() + self.live_filter_debounce;
        self.pending_live_filter = Some(PendingLiveFilter {
            generation,
            spec,
            f: Box::new(f),
            due,
        });
        if self.live_filter_debounce.is_zero() {
            self.submit_pending_live_filter(ctx);
        } else {
            ctx.request_repaint_after(self.live_filter_debounce);
        }
    }

    fn submit_pending_live_filter(&mut self, ctx: &egui::Context) {
        if self.live_filter_in_flight.is_some() {
            return;
        }
        let Some(pending) = self.pending_live_filter.take() else {
            return;
        };
        if pending.generation != self.live_filter_generation {
            return;
        }
        let Some(backup) = self.state.live_filter_backup.as_mut() else {
            return;
        };
        let idx = backup.layer_index;
        let Some(layer) = self.state.doc.layers.get(idx) else {
            return;
        };
        let alpha_lock = layer.alpha_lock;
        let clip = self.state.selection.clone();
        let dst = match backup.preview.take() {
            Some(preview) => preview,
            None => {
                let mut preview = backup.before.clone();
                preview.detach_directory();
                preview
            }
        };
        let src = backup.before.clone();
        if let Some(layer) = self.state.doc.layers.get_mut(idx) {
            // Drop the layer's reference to the previous preview directory so the
            // worker owns the preview tiles uniquely while it writes into them.
            layer.pixels = backup.before.clone();
        }
        let job = LiveFilterJob {
            ctx: ctx.clone(),
            session: self.live_filter_session,
            generation: pending.generation,
            spec: pending.spec,
            src,
            dst,
            alpha_lock,
            clip,
            f: pending.f,
        };
        if self.live_filter_worker.is_none() {
            self.live_filter_worker = Some(LiveFilterWorker::spawn());
        }
        let submitted = self
            .live_filter_worker
            .as_ref()
            .is_some_and(|worker| worker.submit(job));
        if submitted {
            self.live_filter_in_flight = Some(pending.generation);
        } else {
            self.live_filter_worker = None;
        }
    }

    fn poll_live_filter_preview(&mut self, ctx: &egui::Context) {
        if self.state.live_filter_backup.is_none() {
            self.pending_live_filter = None;
            self.live_filter_preview_spec = None;
            self.live_filter_preview_bounds = None;
            self.live_filter_preview_applied = false;
        }
        let mut results = Vec::new();
        let mut disconnected = false;
        if let Some(worker) = self.live_filter_worker.as_ref() {
            loop {
                match worker.results.try_recv() {
                    Ok(result) => results.push(result),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.live_filter_worker = None;
            self.live_filter_in_flight = None;
        }
        for result in results {
            if self.live_filter_in_flight == Some(result.generation) {
                self.live_filter_in_flight = None;
            }
            self.handle_live_filter_result(result);
        }
        let pending = self
            .pending_live_filter
            .as_ref()
            .map(|pending| (pending.generation, pending.due));
        if let Some((generation, due)) = pending {
            if generation != self.live_filter_generation {
                self.pending_live_filter = None;
            } else if self.live_filter_in_flight.is_none() {
                let now = Instant::now();
                if now >= due {
                    self.submit_pending_live_filter(ctx);
                } else {
                    ctx.request_repaint_after(due - now);
                }
            }
        }
    }

    fn handle_live_filter_result(&mut self, result: LiveFilterResult) {
        let current = result.session == self.live_filter_session
            && result.generation == self.live_filter_generation
            && self.state.live_filter_backup.is_some();
        if !current {
            if result.session == self.live_filter_session {
                if let Some(backup) = self.state.live_filter_backup.as_mut() {
                    if backup.preview.is_none()
                        && result.dst.width() == backup.before.width()
                        && result.dst.height() == backup.before.height()
                    {
                        backup.preview = Some(result.dst);
                    }
                }
            }
            return;
        }
        let prev_bounds = self.live_filter_preview_bounds;
        let (idx, bounds) = {
            let Some(backup) = self.state.live_filter_backup.as_mut() else {
                return;
            };
            let idx = backup.layer_index;
            let Some(layer) = self.state.doc.layers.get_mut(idx) else {
                return;
            };
            backup.preview = Some(result.dst);
            if !self.live_filter_comparing {
                let preview = backup.preview.as_ref().expect("preview stored");
                layer.pixels = preview.clone();
            }
            (idx, result.bounds)
        };
        self.state.modified = true;
        self.live_filter_preview_spec = Some(result.spec);
        self.live_filter_preview_applied = true;
        self.live_filter_preview_bounds = bounds;
        let union = crate::tools::union_dirty(prev_bounds, bounds);
        if let Some(union) = union {
            self.state.bump_layer_pixels_bounds(idx, union);
            self.state.add_stroke_dirty_rect(Some(union));
        }
    }

    fn commit_live_filter(
        &mut self,
        spec: LiveFilterSpec,
        f: impl FnOnce(&LayerPixels, &mut LayerPixels, bool, Option<&Selection>) -> Option<DirtyRect>,
    ) {
        self.modal = None;
        self.live_filter_comparing = false;
        self.live_filter_generation = self.live_filter_generation.wrapping_add(1);
        self.live_filter_session = self.live_filter_session.wrapping_add(1);
        self.pending_live_filter = None;
        let reuse = self.live_filter_preview_applied
            && self.live_filter_preview_spec == Some(spec);
        self.live_filter_preview_spec = None;
        self.live_filter_preview_bounds = None;
        self.live_filter_preview_applied = false;
        let Some(mut backup) = self.state.live_filter_backup.take() else {
            return;
        };
        let idx = backup.layer_index;
        let clip = self.state.selection.as_ref();
        let alpha_lock = self
            .state
            .doc
            .layers
            .get(idx)
            .is_some_and(|layer| layer.alpha_lock);
        if let Some(layer) = self.state.doc.layers.get_mut(idx) {
            layer.pixels = backup.before.clone();
        }
        if !reuse || backup.preview.is_none() {
            if backup.preview.is_none() {
                let mut preview = backup.before.clone();
                preview.detach_directory();
                backup.preview = Some(preview);
            } else if let Some(preview) = backup.preview.as_mut() {
                preview.share_tiles_from(&backup.before);
            }
            let preview = backup.preview.as_mut().expect("preview initialized");
            let _ = f(&backup.before, preview, alpha_lock, clip);
        }
        let Some(mut preview) = backup.preview else {
            self.state.modified = backup.was_modified;
            self.state.bump_layer_pixels(idx);
            return;
        };
        let committed = self
            .state
            .history
            .commit_pixels(idx, &backup.before, &mut preview);
        if let Some(bounds) = committed {
            if let Some(layer) = self.state.doc.layers.get_mut(idx) {
                layer.pixels = preview;
            }
            self.state.finish_history_mutation();
            self.state.bump_layer_pixels_bounds(idx, bounds);
            self.state.add_stroke_dirty_rect(Some(bounds));
        } else {
            self.state.modified = backup.was_modified;
            self.state.bump_layer_pixels(idx);
        }
    }

    fn apply_live_filter_compare_state(&mut self) {
        let Some(backup) = self.state.live_filter_backup.as_ref() else {
            return;
        };
        let idx = backup.layer_index;
        let pixels = if self.live_filter_comparing {
            backup.before.clone()
        } else if let Some(preview) = backup.preview.as_ref() {
            preview.clone()
        } else {
            backup.before.clone()
        };
        if let Some(layer) = self.state.doc.layers.get_mut(idx) {
            layer.pixels = pixels;
            self.state.bump_layer_pixels(idx);
        }
    }

    fn toggle_zen_panels(&mut self) {
        if self.sidebar_open || self.layers_open {
            self.zen_restore = Some((self.sidebar_open, self.layers_open));
            self.sidebar_open = false;
            self.layers_open = false;
        } else {
            let (left, right) = self.zen_restore.take().unwrap_or((true, true));
            self.sidebar_open = left;
            self.layers_open = right;
        }
    }

    fn open_new_document_dialog(&mut self) {
        self.replace_modal(ModalDialog::NewDocument {
            width: self.state.last_new_doc_width as i32,
            height: self.state.last_new_doc_height as i32,
            fill: CanvasFillMode::from_u8(self.state.last_new_doc_fill),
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
        self.restore_history_action(false);
    }

    fn redo(&mut self) {
        self.restore_history_action(true);
    }

    fn restore_history_action(&mut self, redo: bool) {
        self.cancel_live_filter();
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        if redo {
            if self.state.floating.is_some() {
                if !self.state.history.can_redo() {
                    return;
                }
                canvas::CanvasViewState::cancel_floating(&mut self.state);
            }
            self.state.redo_restore();
        } else {
            if canvas::CanvasViewState::cancel_floating(&mut self.state) {
                return;
            }
            self.state.undo_restore();
        }
    }

    fn copy(&mut self) {
        if let Some((w, h, data)) = self.copy_source_premul() {
            copy_premul_to_clipboard(w, h, data, &mut self.state.clipboard);
            self.show_toast("Copied");
        }
    }

    fn copy_merged(&mut self) {
        let (merged, width, height) = if self.state.floating.is_some() {
            let Some(doc) =
                clone_tab_doc_with_floating_committed(&self.state, self.state.active_tab_id)
            else {
                return;
            };
            let merged = doc.composite();
            (merged, doc.width, doc.height)
        } else {
            (
                self.state.doc.composite(),
                self.state.doc.width,
                self.state.doc.height,
            )
        };
        if let Some((w, h, data)) =
            copy_from_flat_and_selection(merged, width, height, &self.state.selection)
        {
            copy_premul_to_clipboard(w, h, data, &mut self.state.clipboard);
            self.show_toast("Copied merged");
        }
    }

    fn cut(&mut self) {
        if self.state.active_layer_locked() && self.state.floating.is_none() {
            self.show_toast("Layer is locked");
            return;
        }
        self.copy();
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
        let pending_fallback = fallback.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_ctx = ctx.clone();
        std::thread::spawn(move || run_paste_worker(fallback, tx, worker_ctx));
        self.pending_paste = Some(PendingPaste {
            as_new_layer,
            rx,
            fallback: pending_fallback,
        });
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
        let (x, y) = self.paste_origin(w, h);
        if self
            .state
            .paste_as_new_layer_undoable(w, h, &premul, x as i32, y as i32)
            .is_some()
        {
            self.canvas.invalidate_textures();
            self.show_toast("Pasted as new layer");
        }
    }

    fn viewport_center_doc(&self) -> (f64, f64) {
        let viewport = self.canvas.last_viewport_rect;
        if viewport.is_positive() {
            self.state
                .widget_to_doc(viewport.width() as f64 * 0.5, viewport.height() as f64 * 0.5)
        } else {
            (
                self.state.doc.width as f64 * 0.5,
                self.state.doc.height as f64 * 0.5,
            )
        }
    }

    fn paste_origin(&self, w: i32, h: i32) -> (f64, f64) {
        let (cx, cy) = self.viewport_center_doc();
        (
            (cx - w as f64 * 0.5).round(),
            (cy - h as f64 * 0.5).round(),
        )
    }

    fn place_pasted_float(&mut self, w: i32, h: i32, premul: Vec<u8>) {
        if !self.commit_floating_or_warn() {
            return;
        }
        let was_clean = !self.state.modified;
        canvas::CanvasViewState::switch_tool(&mut self.state, ToolKind::Move);
        let (x, y) = self.paste_origin(w, h);
        let mut f = FloatingSelection::new_pasted(w, h, premul, x, y);
        f.was_clean_before_paste = was_clean;
        self.state.floating = Some(f);
        self.state.modified = true;
        self.state.bump_floating_revision();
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
        let (clean, dirty) = split_close_candidates(
            &self.state,
            self.state.tabs.iter().filter(|slot| slot.id != keep),
        );
        if !dirty.is_empty() {
            self.begin_unsaved_queue_with_clean(dirty, clean, false);
            return;
        }
        self.close_tabs_now(&clean);
    }

    fn request_close_tabs_to_right(&mut self, anchor: u64) {
        let Some(pos) = self.state.tabs.iter().position(|slot| slot.id == anchor) else {
            return;
        };
        if pos + 1 >= self.state.tabs.len() {
            return;
        }
        let (clean, dirty) = split_close_candidates(
            &self.state,
            self.state.tabs.iter().skip(pos + 1),
        );
        if !dirty.is_empty() {
            self.begin_unsaved_queue_with_clean(dirty, clean, false);
            return;
        }
        self.close_tabs_now(&clean);
    }

    fn record_closed_tab(&mut self, tab_id: u64) {
        let Some(slot) = self.state.tabs.iter().find(|t| t.id == tab_id) else {
            return;
        };
        let modified = tab_slot_needs_save_prompt(&self.state, slot);
        let has_path = match slot.inactive.as_ref() {
            Some(d) => d.doc.path.is_some(),
            None => self.state.doc.path.is_some(),
        };
        if slot.pristine_initial && !has_path && !modified {
            return;
        }
        let (zoom, pan_x, pan_y) = match slot.inactive.as_ref() {
            Some(d) => (d.zoom, d.pan_x, d.pan_y),
            None => (self.state.zoom, self.state.pan_x, self.state.pan_y),
        };
        let Some(doc) = clone_tab_doc_with_floating_committed(&self.state, tab_id) else {
            return;
        };
        let bytes = doc
            .layers
            .iter()
            .map(|l| l.pixels.heap_bytes().saturating_add(l.name.capacity()))
            .fold(0usize, usize::saturating_add);
        self.closed_tabs.push_back(ClosedTab {
            doc,
            modified,
            zoom,
            pan_x,
            pan_y,
            bytes,
        });
        while self.closed_tabs.len() > MAX_CLOSED_TABS {
            self.closed_tabs.pop_front();
        }
        let mut total_bytes: usize = self
            .closed_tabs
            .iter()
            .map(|c| c.bytes)
            .fold(0usize, usize::saturating_add);
        while total_bytes > MAX_CLOSED_TAB_BYTES && self.closed_tabs.len() > 1 {
            let Some(evicted) = self.closed_tabs.pop_front() else {
                break;
            };
            total_bytes = total_bytes.saturating_sub(evicted.bytes);
        }
    }

    fn reopen_closed_tab(&mut self) {
        let Some(closed) = self.closed_tabs.pop_back() else {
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
        self.close_tabs_now(&[tab_id]);
    }

    fn close_tabs_now(&mut self, tab_ids: &[u64]) {
        for &tab_id in tab_ids {
            self.close_tab_now_inner(tab_id, false);
        }
        if !tab_ids.is_empty() {
            self.io.remove_recovery_entries(&self.recovery_dir, tab_ids);
        }
    }

    fn close_tab_now_inner(&mut self, tab_id: u64, remove_recovery: bool) {
        self.cancel_live_filter();
        self.layers_panel.flush_pending_edits(&mut self.state);
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        self.record_closed_tab(tab_id);
        self.state.autosaved_revisions.remove(&tab_id);
        if remove_recovery {
            self.io.remove_recovery_entry(&self.recovery_dir, tab_id);
        }
        let was_active = tab_id == self.state.active_tab_id;
        if self.state.tab_count() <= 1 {
            if was_active {
                self.state.reset_active_tab_to_pristine_untitled();
                self.canvas.invalidate_textures();
            }
            return;
        }
        if self.state.close_tab(tab_id, None).is_some() && was_active {
            self.canvas.invalidate_textures();
        }
    }

    fn duplicate_tab(&mut self, tab_id: u64) {
        let Some(mut doc) = clone_tab_doc_with_floating_committed(&self.state, tab_id) else {
            return;
        };
        doc.path = None;
        self.layers_panel.flush_pending_edits(&mut self.state);
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        self.state.add_tab_after(tab_id, doc, true, false, true);
        self.canvas.invalidate_textures();
    }

    fn request_quit(&mut self, ctx: &egui::Context) {
        if self.is_busy() {
            return;
        }
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        self.cancel_live_filter();
        if self.quit_blocked_checks() {
            return;
        }
        self.finish_quit(ctx);
    }

    fn try_quit(&mut self, ctx: &egui::Context) {
        if self.is_busy() {
            return;
        }
        self.pending_quit = false;
        self.cancel_live_filter();
        if self.quit_blocked_checks() {
            return;
        }
        if let Some(info) = self.pending_update.take() {
            self.begin_update_download(ctx, info);
            return;
        }
        self.finish_quit(ctx);
    }

    fn quit_blocked_checks(&mut self) -> bool {
        if self.recovery_load.is_some() {
            self.show_toast("Recovering tabs…");
            return true;
        }
        if self.is_update_downloading() {
            self.show_toast("Update download in progress.");
            return true;
        }
        if !self.pending_recovery.is_empty() {
            self.show_crash_recovery_modal();
            return true;
        }
        if self.io.has_in_flight_saves() {
            self.pending_quit = true;
            self.show_toast("Waiting for save to finish…");
            return true;
        }
        let dirty = self.dirty_tab_ids();
        if !dirty.is_empty() {
            self.begin_unsaved_queue(dirty, true);
            return true;
        }
        false
    }

    fn finish_quit(&mut self, ctx: &egui::Context) {
        self.allow_close = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn continue_unsaved_queue(&mut self, ctx: &egui::Context) {
        if self.unsaved_queue.is_empty() {
            self.modal = None;
            if !self.io.has_in_flight_saves() {
                self.flush_pending_clean_close();
            }
            if self.unsaved_quit_after {
                self.try_quit(ctx);
            }
            return;
        }
        self.show_unsaved_modal();
    }

    fn handle_dialog_outcome(&mut self, ctx: &egui::Context, outcome: DialogOutcome) {
        if self.is_busy() {
            return;
        }
        match outcome {
            DialogOutcome::KeepOpen => {}
            DialogOutcome::Closed => {
                if matches!(self.modal, Some(ModalDialog::ManagePalettes { .. })) {
                    settings::persist(&self.state);
                }
                if matches!(
                    self.modal,
                    Some(
                        ModalDialog::UnsavedChanges { .. }
                            | ModalDialog::OverwriteConfirm {
                                pending: PendingOverwrite::Save { close_after: true, .. },
                                ..
                            }
                            | ModalDialog::FlattenSaveWarning {
                                close_after: true,
                                ..
                            }
                    )
                ) {
                    self.pending_update = None;
                    self.pending_relaunch = false;
                    self.unsaved_queue.clear();
                    self.pending_clean_close.clear();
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
                self.state.last_new_doc_width = width;
                self.state.last_new_doc_height = height;
                self.state.last_new_doc_fill = fill.to_u8();
                settings::persist(&self.state);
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
                let nw = width.max(1);
                let nh = height.max(1);
                if (nw, nh) == (self.state.doc.width, self.state.doc.height) {
                    return;
                }
                let bg = self.state.bg;
                let before = self.state.doc.clone();
                self.start_transform(
                    ctx,
                    before,
                    io::TransformOp::ResizeCanvas {
                        width: nw,
                        height: nh,
                        anchor,
                        fill,
                        bg,
                    },
                    PendingTransformKind::ResizeCanvas {
                        clear_selection: true,
                        needs_fit: true,
                    },
                    None,
                );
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
                self.continue_unsaved_queue(ctx);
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
                    if (new_w, new_h) != (self.state.doc.width, self.state.doc.height) {
                        let bg = self.state.bg;
                        let before = self.state.doc.clone();
                        self.start_transform(
                            ctx,
                            before,
                            io::TransformOp::ResizeCanvas {
                                width: new_w,
                                height: new_h,
                                anchor: ResizeAnchor::TopLeft,
                                fill: CanvasFillMode::Transparent,
                                bg,
                            },
                            PendingTransformKind::OversizePasteExpand,
                            Some((w, h, premul_data)),
                        );
                        return;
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
                if !self.pending_recovery.is_empty() {
                    self.show_toast("Resolve crash recovery before updating.");
                    self.show_crash_recovery_modal();
                    return;
                }
                if self.recovery_load.is_some() {
                    self.show_toast("Recovering tabs…");
                    return;
                }
                let dirty = self.dirty_tab_ids();
                if !dirty.is_empty() {
                    self.pending_update = Some(info);
                    self.begin_unsaved_queue(dirty, true);
                } else if self.io.has_in_flight_saves() {
                    self.pending_update = Some(info);
                    self.modal = None;
                    self.show_toast("Waiting for save to finish…");
                } else {
                    self.begin_update_download(ctx, info);
                }
            }
            DialogOutcome::OpenUrl(url) => {
                open_https_url(&url);
            }
            DialogOutcome::ScaleImage {
                width,
                height,
                filter,
            } => {
                self.modal = None;
                let max_dim = crate::document::MAX_CANVAS_DIMENSION;
                let nw = width.clamp(1, max_dim);
                let nh = height.clamp(1, max_dim);
                if (nw, nh) == (self.state.doc.width, self.state.doc.height) {
                    return;
                }
                let before = self.state.doc.clone();
                self.start_transform(
                    ctx,
                    before,
                    io::TransformOp::ScaleImage {
                        width: nw,
                        height: nh,
                        filter,
                    },
                    PendingTransformKind::ScaleImage,
                    None,
                );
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
                self.pending_clean_close.clear();
                self.spawn_export_for_tab(ctx, tab_id, path, 92);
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
                self.preview_live_filter(
                    ctx,
                    LiveFilterSpec::BrightnessContrast {
                        brightness,
                        contrast,
                    },
                    move |src, dst, _alpha_lock, clip| {
                        crate::document::filters::adjust_brightness_contrast_from(
                            src, dst, brightness, contrast, clip,
                        )
                    },
                );
            }
            DialogOutcome::ApplyBrightnessContrast {
                brightness,
                contrast,
            } => {
                self.commit_live_filter(
                    LiveFilterSpec::BrightnessContrast {
                        brightness,
                        contrast,
                    },
                    |src, dst, _alpha_lock, clip| {
                        crate::document::filters::adjust_brightness_contrast_from(
                            src, dst, brightness, contrast, clip,
                        )
                    },
                );
            }
            DialogOutcome::PreviewHueSaturation {
                hue,
                saturation,
                lightness,
            } => {
                self.preview_live_filter(
                    ctx,
                    LiveFilterSpec::HueSaturation {
                        hue,
                        saturation,
                        lightness,
                    },
                    move |src, dst, _alpha_lock, clip| {
                        crate::document::filters::adjust_hsl_from(
                            src, dst, hue, saturation, lightness, clip,
                        )
                    },
                );
            }
            DialogOutcome::ApplyHueSaturation {
                hue,
                saturation,
                lightness,
            } => {
                self.commit_live_filter(
                    LiveFilterSpec::HueSaturation {
                        hue,
                        saturation,
                        lightness,
                    },
                    |src, dst, _alpha_lock, clip| {
                        crate::document::filters::adjust_hsl_from(
                            src, dst, hue, saturation, lightness, clip,
                        )
                    },
                );
            }
            DialogOutcome::PreviewGaussianBlur { radius } => {
                self.preview_live_filter(
                    ctx,
                    LiveFilterSpec::GaussianBlur { radius },
                    move |src, dst, alpha_lock, clip| {
                        crate::document::filters::gaussian_blur_from(
                            src, dst, alpha_lock, radius, clip,
                        )
                    },
                );
            }
            DialogOutcome::ApplyGaussianBlur { radius } => {
                self.commit_live_filter(
                    LiveFilterSpec::GaussianBlur { radius },
                    |src, dst, alpha_lock, clip| {
                        crate::document::filters::gaussian_blur_from(
                            src, dst, alpha_lock, radius, clip,
                        )
                    },
                );
            }
            DialogOutcome::PreviewLevels(params) => {
                self.preview_live_filter(
                    ctx,
                    LiveFilterSpec::Levels(params),
                    move |src, dst, _alpha_lock, clip| {
                        crate::document::filters::adjust_levels_from(src, dst, &params, clip)
                    },
                );
            }
            DialogOutcome::ApplyLevels(params) => {
                self.commit_live_filter(
                    LiveFilterSpec::Levels(params),
                    |src, dst, _alpha_lock, clip| {
                        crate::document::filters::adjust_levels_from(src, dst, &params, clip)
                    },
                );
            }
            DialogOutcome::PreviewCurves(params) => {
                let luts = params.combined_luts();
                self.preview_live_filter(
                    ctx,
                    LiveFilterSpec::Curves(luts),
                    move |src, dst, _alpha_lock, clip| {
                        crate::document::filters::adjust_curves_from(src, dst, &params, clip)
                    },
                );
            }
            DialogOutcome::ApplyCurves(params) => {
                let luts = params.combined_luts();
                self.commit_live_filter(
                    LiveFilterSpec::Curves(luts),
                    |src, dst, _alpha_lock, clip| {
                        crate::document::filters::adjust_curves_from(src, dst, &params, clip)
                    },
                );
            }
            DialogOutcome::CancelLiveFilter => {
                self.cancel_live_filter();
            }
            DialogOutcome::RecoverTabs => {
                self.modal = None;
                let recovered = std::mem::take(&mut self.pending_recovery);
                let dir = self.recovery_dir.clone();
                self.recovery_load_seq = self.recovery_load_seq.wrapping_add(1);
                let seq = self.recovery_load_seq;
                self.recovery_load = Some(RecoveryLoadState {
                    seq,
                    total: recovered.len(),
                    loaded: 0,
                    failed: Vec::new(),
                    dir: dir.clone(),
                });
                self.io.spawn_recover_tabs(ctx.clone(), seq, dir, recovered);
                ctx.request_repaint();
            }
            DialogOutcome::DiscardRecovery => {
                self.modal = None;
                self.pending_recovery.clear();
                self.io.clear_recovery_dir(&self.recovery_dir);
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
                        self.spawn_export_for_tab(ctx, tab_id, path, jpeg_quality);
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
            DialogOutcome::SettingsUpdated {
                changes,
                close,
                check_for_updates,
            } => {
                let mut persist = false;
                let mut repaint = false;
                if let Some(theme) = changes.theme {
                    self.set_color_theme(ctx, theme);
                }
                if let Some(enabled) = changes.gpu_compositing {
                    self.state.gpu_compositing_override = None;
                    self.state.gpu_compositing = enabled;
                    persist = true;
                    repaint = true;
                }
                if let Some(enabled) = changes.pressure_size {
                    self.state.pressure_size = enabled;
                    persist = true;
                }
                if let Some(enabled) = changes.pressure_opacity {
                    self.state.pressure_opacity = enabled;
                    persist = true;
                }
                if let Some(enabled) = changes.check_updates_on_launch {
                    self.state.check_updates_on_launch = enabled;
                    persist = true;
                }
                if persist {
                    settings::persist(&self.state);
                }
                if repaint {
                    ctx.request_repaint();
                }
                if check_for_updates {
                    self.replace_modal(ModalDialog::Update(UpdateDialogState::Checking));
                    self.io.spawn_check_updates(ctx.clone(), false);
                } else if close {
                    self.modal = None;
                    if !self.pending_recovery.is_empty() {
                        self.show_crash_recovery_modal();
                    }
                }
            }
        }
    }

    fn start_transform(
        &mut self,
        ctx: &egui::Context,
        before: Document,
        op: io::TransformOp,
        kind: PendingTransformKind,
        paste: Option<(i32, i32, Vec<u8>)>,
    ) {
        self.transform_seq = self.transform_seq.wrapping_add(1);
        let id = self.transform_seq;
        let tab_id = self.state.active_tab_id;
        let start_revision = self.state.document_visual_revision;
        self.pending_transform = Some(PendingTransform {
            id,
            tab_id,
            start_revision,
            before: before.clone(),
            kind,
            paste,
        });
        self.io.spawn_document_transform(ctx.clone(), id, before, op);
        ctx.request_repaint();
    }

    fn finish_transform(&mut self, id: u64, doc: Document) {
        let Some(pending) = self.pending_transform.take() else {
            return;
        };
        if pending.id != id {
            self.pending_transform = Some(pending);
            return;
        }
        if self.state.active_tab_id != pending.tab_id
            || self.state.document_visual_revision != pending.start_revision
        {
            return;
        }
        let changed = (doc.width, doc.height) != (pending.before.width, pending.before.height);
        match pending.kind {
            PendingTransformKind::ScaleImage => {
                if !changed {
                    return;
                }
                self.state
                    .apply_document_snapshot(pending.before, doc, true);
                self.state.active_tab_needs_fit = true;
                self.canvas.invalidate_textures();
            }
            PendingTransformKind::ResizeCanvas {
                clear_selection,
                needs_fit,
            } => {
                if !changed {
                    return;
                }
                self.state
                    .apply_document_snapshot(pending.before, doc, clear_selection);
                if needs_fit {
                    self.state.active_tab_needs_fit = true;
                }
                self.canvas.invalidate_textures();
            }
            PendingTransformKind::OversizePasteExpand => {
                if changed {
                    self.state
                        .apply_document_snapshot(pending.before, doc, false);
                    self.canvas.invalidate_textures();
                }
                if let Some((w, h, premul_data)) = pending.paste {
                    self.place_pasted_float(w, h, premul_data);
                }
            }
        }
    }

    fn create_new_document(&mut self, width: u32, height: u32, fill: CanvasFillMode) {
        canvas::CanvasViewState::cancel_or_finish_active_drag(&mut self.state);
        let mut doc = Document::new(width.max(1), height.max(1));
        if fill != CanvasFillMode::White {
            apply_canvas_fill(&mut doc, fill, self.state.bg);
        }
        if self.state.can_reuse_active_pristine_tab() {
            self.state.replace_active_tab_document(doc, false, false);
        } else {
            self.state.add_tab(doc, false, false, true);
        }
        self.canvas.invalidate_textures();
    }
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

fn copy_from_flat_and_selection(
    pixels: Vec<u8>,
    doc_w: u32,
    doc_h: u32,
    selection: &Option<Selection>,
) -> Option<(i32, i32, Vec<u8>)> {
    match selection {
        None => Some((doc_w as i32, doc_h as i32, pixels)),
        Some(Selection::Rect(x, y, w, h)) => Some((
            *w,
            *h,
            copy_flat_rect(&pixels, doc_w, doc_h, *x, *y, *w, *h),
        )),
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
                copy_flat_region(
                    &pixels, doc_w, doc_h, mask, x, y, w, h, *seed_color,
                ),
            ))
        }
    }
}

fn copy_flat_rect(
    pixels: &[u8],
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    rw: i32,
    rh: i32,
) -> Vec<u8> {
    let mut out = vec![0u8; (rw.max(0) * rh.max(0) * 4) as usize];
    if rw <= 0 || rh <= 0 {
        return out;
    }
    let lw = width as i32;
    let lh = height as i32;
    let col_start = (-x).max(0);
    let col_end = (lw - x).min(rw);
    let row_start = (-y).max(0);
    let row_end = (lh - y).min(rh);
    if col_end <= col_start || row_end <= row_start {
        return out;
    }
    let span_bytes = ((col_end - col_start) * 4) as usize;
    let stride = width as usize * 4;
    for row in row_start..row_end {
        let start = (y + row) as usize * stride + (x + col_start) as usize * 4;
        let oi = ((row * rw + col_start) * 4) as usize;
        out[oi..oi + span_bytes].copy_from_slice(&pixels[start..start + span_bytes]);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn copy_flat_region(
    pixels: &[u8],
    width: u32,
    height: u32,
    mask: &crate::selection::RegionMask,
    bx: i32,
    by: i32,
    bw: i32,
    bh: i32,
    seed_color: Option<[u8; 4]>,
) -> Vec<u8> {
    let mut out = vec![0u8; bw.max(0) as usize * bh.max(0) as usize * 4];
    if bw <= 0 || bh <= 0 {
        return out;
    }
    let x0 = bx.max(0);
    let y0 = by.max(0);
    let x1 = (bx + bw).min(width as i32);
    let y1 = (by + bh).min(height as i32);
    if x1 <= x0 || y1 <= y0 {
        return out;
    }
    let stride = width as usize * 4;
    let bw_usize = bw as usize;
    for sy in y0..y1 {
        for (a, b, _) in mask.spans(sy as usize, x0 as usize, x1 as usize) {
            let src = sy as usize * stride + a * 4;
            let dst = ((sy - by) as usize * bw_usize + (a as i32 - bx) as usize) * 4;
            let len = (b - a) * 4;
            out[dst..dst + len].copy_from_slice(&pixels[src..src + len]);
        }
    }
    let Some(start) = seed_color.filter(|s| s[3] == 255) else {
        return out;
    };
    for sy in y0..y1 {
        for (a, b, value) in mask.spans(sy as usize, x0 as usize, x1 as usize) {
            if value != 2 {
                continue;
            }
            for sx in a..b {
                if let Some((_, t)) = estimate_opaque_boundary_coverage_flat(
                    pixels,
                    width as usize,
                    height as usize,
                    |nx, ny| mask.get(nx, ny) == 1,
                    sx,
                    sy as usize,
                    start,
                ) {
                    let alpha = ((1.0 - t) * 255.0).round().clamp(0.0, 255.0) as u8;
                    let px = premul_pixel(start[0], start[1], start[2], alpha);
                    let oi =
                        ((sy - by) as usize * bw_usize + (sx as i32 - bx) as usize) * 4;
                    out[oi..oi + 4].copy_from_slice(&px);
                }
            }
        }
    }
    out
}

fn read_flat_pixel(pixels: &[u8], idx: usize) -> [u8; 4] {
    pixels[idx * 4..idx * 4 + 4].try_into().unwrap()
}

fn estimate_opaque_boundary_coverage_flat(
    pixels: &[u8],
    w: usize,
    h: usize,
    is_core: impl Fn(usize, usize) -> bool,
    x: usize,
    y: usize,
    start: [u8; 4],
) -> Option<([u8; 4], f32)> {
    let orig = read_flat_pixel(pixels, y * w + x);
    if orig[3] != 255 {
        return None;
    }
    let x0 = x.saturating_sub(2);
    let y0 = y.saturating_sub(2);
    let x1 = (x + 2).min(w - 1);
    let y1 = (y + 2).min(h - 1);
    let mut best_l = orig;
    let mut best_dist2: i32 = -1;
    for ny in y0..=y1 {
        for nx in x0..=x1 {
            let px = read_flat_pixel(pixels, ny * w + nx);
            if px[3] != 255 || is_core(nx, ny) {
                continue;
            }
            let dr = px[0] as i32 - start[0] as i32;
            let dg = px[1] as i32 - start[1] as i32;
            let db = px[2] as i32 - start[2] as i32;
            let d2 = dr * dr + dg * dg + db * db;
            if d2 > best_dist2 {
                best_dist2 = d2;
                best_l = px;
            }
        }
    }
    if best_dist2 < 16 * 16 {
        return None;
    }
    let dr = best_l[0] as f32 - start[0] as f32;
    let dg = best_l[1] as f32 - start[1] as f32;
    let db = best_l[2] as f32 - start[2] as f32;
    let vr = orig[0] as f32 - start[0] as f32;
    let vg = orig[1] as f32 - start[1] as f32;
    let vb = orig[2] as f32 - start[2] as f32;
    let denom = dr * dr + dg * dg + db * db;
    if denom < 1.0 {
        return None;
    }
    let t = ((vr * dr + vg * dg + vb * db) / denom).clamp(0.0, 1.0);
    if t >= 0.98 {
        return None;
    }
    let pr = start[0] as f32 + t * dr;
    let pg = start[1] as f32 + t * dg;
    let pb = start[2] as f32 + t * db;
    let residual = (orig[0] as f32 - pr)
        .abs()
        .max((orig[1] as f32 - pg).abs())
        .max((orig[2] as f32 - pb).abs());
    if residual > 24.0 {
        return None;
    }
    Some((best_l, t))
}

fn premul_pixel(r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
    if a == 255 {
        return [r, g, b, 255];
    }
    if a == 0 {
        return [0, 0, 0, 0];
    }
    let a32 = a as u32;
    [
        crate::document::composite::div255(r as u32 * a32) as u8,
        crate::document::composite::div255(g as u32 * a32) as u8,
        crate::document::composite::div255(b as u32 * a32) as u8,
        a,
    ]
}

fn apply_canvas_fill(doc: &mut Document, fill: CanvasFillMode, bg: [u8; 4]) {
    let px = match fill {
        CanvasFillMode::White => [255, 255, 255, 255],
        CanvasFillMode::Transparent => [0, 0, 0, 0],
        CanvasFillMode::BgColor => premul_pixel(bg[0], bg[1], bg[2], bg[3]),
    };
    if let Some(layer) = doc.layers.get_mut(0) {
        layer.pixels.fill_color(px);
    }
}

fn tab_slot_needs_save_prompt(state: &AppState, slot: &crate::state::TabSlot) -> bool {
    match slot.inactive.as_ref() {
        Some(d) => d.modified || d.floating.is_some(),
        None => state.modified || state.floating.is_some(),
    }
}

fn split_close_candidates<'a>(
    state: &AppState,
    candidates: impl Iterator<Item = &'a crate::state::TabSlot>,
) -> (Vec<u64>, Vec<u64>) {
    let mut to_close = Vec::new();
    let mut dirty = Vec::new();
    for slot in candidates {
        if tab_slot_needs_save_prompt(state, slot) {
            dirty.push(slot.id);
        } else {
            to_close.push(slot.id);
        }
    }
    (to_close, dirty)
}

fn consume_event(ctx: &egui::Context, pred: impl Fn(&egui::Event) -> bool) -> bool {
    ctx.input_mut(|i| {
        if let Some(idx) = i.events.iter().position(&pred) {
            i.events.remove(idx);
            true
        } else {
            false
        }
    })
}

fn consume_paste_image_event(ctx: &egui::Context) -> Option<std::sync::Arc<egui::ColorImage>> {
    ctx.input_mut(|i| {
        let idx = i
            .events
            .iter()
            .position(|e| matches!(e, egui::Event::PasteImage(_)))?;
        match i.events.remove(idx) {
            egui::Event::PasteImage(img) => Some(img),
            _ => None,
        }
    })
}

/// Because `NativeOptions::clipboard_shortcuts` is disabled so canvas copy/cut/paste
/// can handle images directly, forward Ctrl/Cmd+X/C/V to focused `egui::TextEdit` widgets.
fn translate_text_clipboard_shortcuts(ctx: &egui::Context) {
    wooly_ui::chrome::translate_text_clipboard_shortcuts(ctx, read_text_from_clipboard);
}

fn consume_key_logical_or_physical(
    ctx: &egui::Context,
    modifiers: egui::Modifiers,
    target: egui::Key,
) -> bool {
    ctx.input_mut(|i| i.consume_key(modifiers, target))
}

fn char_to_egui_key(ch: char) -> Option<egui::Key> {
    if !ch.is_ascii_alphanumeric() {
        return None;
    }
    let mut buf = [0u8; 4];
    egui::Key::from_name(ch.encode_utf8(&mut buf))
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

#[cfg(test)]
fn test_recovery_dir() -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "wooly-paint-test-recovery-{}-{n}",
        std::process::id()
    ))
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
            self.io.clear_recovery_dir(&self.recovery_dir);
        }
        self.io.flush_recovery_maintenance();
        settings::persist(&self.state);
        settings::flush();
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
    use std::sync::Arc;

    // Serializes harness/render tests: parallel wgpu/Vulkan visual tests can SIGSEGV.
    static VISUAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // Serializes tests that read/write the process-wide OS clipboard worker.
    static CLIPBOARD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_visual_tests() -> std::sync::MutexGuard<'static, ()> {
        VISUAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_clipboard_tests() -> std::sync::MutexGuard<'static, ()> {
        CLIPBOARD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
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

    fn visual_screenshots_enabled() -> bool {
        std::env::var_os("WOOLY_VISUAL_SCREENSHOTS").is_some()
    }

    fn save_png(image: &image::RgbaImage, name: &str) {
        if !visual_screenshots_enabled() {
            return;
        }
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
    fn qa_panel_no_drift() {
        let _guard = lock_visual_tests();
        run_panel_drift(egui::vec2(1280.0, 800.0), 40);
        run_panel_drift(egui::vec2(900.0, 600.0), 20);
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
            let _clipboard = lock_clipboard_tests();
            let app = harness.state_mut();
            app.state.selection = Some(crate::selection::Selection::Rect(20, 20, 8, 8));
            app.copy();
            let clipboard = app.state.clipboard.clone().expect("copy stashed clipboard");
            let (w, h, data) = (clipboard.0, clipboard.1, clipboard.2.clone());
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
        use egui_kittest::kittest::Queryable;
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
        // Open File so the submenu can overlap the canvas.
        pointer_click(&mut harness, egui::pos2(42.0, 56.0));
        harness.run_steps(2);
        let recent = harness.get_by_label("Recent Files").rect();
        pointer_click(&mut harness, recent.center());
        harness.run_steps(2);
        assert!(
            harness.query_by_label("No recent files").is_some(),
            "clicking Recent Files must open its nested submenu"
        );
        assert_eq!(
            harness.state().state.document_visual_revision,
            revision,
            "menu click must not paint the canvas"
        );
        assert_eq!(harness.state().state.doc.layers[0].pixels, before);
        assert!(!harness.state().state.brush_stroke_in_progress);

        // Close the menu, reopen File, and click a harmless disabled item that
        // overlaps the canvas.
        pointer_click(&mut harness, egui::pos2(22.0, 19.0));
        harness.run_steps(2);
        pointer_click(&mut harness, egui::pos2(22.0, 19.0));
        harness.run_steps(2);
        pointer_click(&mut harness, egui::pos2(42.0, 56.0));
        harness.run_steps(2);
        let canvas = harness.state().canvas.last_viewport_rect;
        let reopen = harness.get_by_label_contains("Reopen Closed Tab").rect();
        assert!(
            canvas.contains(reopen.center()),
            "Reopen Closed Tab item {reopen:?} must overlap the canvas {canvas:?}"
        );
        pointer_click(&mut harness, reopen.center());
        harness.run_steps(2);
        assert!(
            harness.query_by_label("Recent Files").is_none(),
            "clicking the menu item must close the File submenu"
        );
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
        if !visual_screenshots_enabled() {
            return;
        }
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
        wait_transform_idle(&mut app, &ctx);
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
        wait_transform_idle(&mut app, &ctx);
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
        wait_live_filter_idle(&mut app, &ctx);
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
        wait_live_filter_idle(&mut app, &ctx);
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
        wait_live_filter_idle(&mut app, &ctx);
        app.handle_dialog_outcome(&ctx, DialogOutcome::CancelLiveFilter);
        assert_eq!(app.state.doc.layers[0].pixel_premul(8, 8), applied_px);

        // Locked layer blocks filters and layer transforms and shows a toast.
        app.state.doc.layers[0].locked = true;
        app.handle_top_bar_action(&ctx, TopBarAction::FilterInvert);
        assert_eq!(app.active_toast(), Some("Layer is locked"));
        assert_eq!(app.state.doc.layers[0].pixel_premul(8, 8), applied_px);
        app.toast.clear();
        app.handle_layers_action(LayersAction::FlipLayerX(0));
        assert_eq!(app.active_toast(), Some("Layer is locked"));
    }

    #[test]
    fn qa_copy_merged_paste_new_layer_and_flatten_warning() {
        let _clipboard = lock_clipboard_tests();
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
            app.poll_pending_paste();
        }
        assert!(app.pending_paste.is_none(), "async paste should complete");
        assert_eq!(app.state.doc.layers.len(), before_layers + 1);
        assert_eq!(app.state.doc.layers[2].pixel_premul(1, 1), [0, 0, 255, 255]);
        assert_eq!(app.state.doc.layers[2].pixel_premul(10, 10), [255, 0, 0, 255]);
        app.undo();
        assert_eq!(app.state.doc.layers.len(), before_layers);

        // Flatten warning triggers on SavePathPicked with non-layered format, not .ora or .psd.
        let tab_id = app.state.active_tab_id;
        app.state.doc.layers[1].name = "Top".into();
        let png_path = PathBuf::from("/tmp/wooly_test_flat.png");
        let ora_path = PathBuf::from("/tmp/wooly_test_flat.ora");
        let psd_path = PathBuf::from("/tmp/wooly_test_flat.psd");
        assert!(app.should_warn_flatten_save(tab_id, &png_path));
        assert!(!app.should_warn_flatten_save(tab_id, &ora_path));
        assert!(!app.should_warn_flatten_save(tab_id, &psd_path));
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
            version: updater::Version::new(9, 9, 9),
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
        wait_live_filter_idle(&mut app, &ctx);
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
        wait_live_filter_idle(&mut app, &ctx);
        app.adopt_loaded_document(Document::new(16, 16));
        assert!(app.state.live_filter_backup.is_none());
        assert!(app.modal.is_none());
        assert!(app.state.switch_to_tab(old_tab));
        assert_eq!(app.state.doc.layers[0].pixel_premul(8, 8), orig);
        assert!(!app.state.modified);
    }

    #[test]
    fn closed_tab_reopen_preserves_modified_and_floating() {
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
        let _clipboard = lock_clipboard_tests();
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.clipboard = Some(Arc::new((2, 2, [255, 0, 0, 255].repeat(4))));
        let mut app = WoolyApp::new_for_test(state);
        app.paste(&ctx);
        assert!(app.pending_paste.is_some());
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.pending_paste.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            app.poll_pending_paste();
        }
        assert!(app.pending_paste.is_none());

        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((None, Some((2, 2, [255, 0, 0, 255].repeat(4)))))
            .unwrap();
        app.pending_paste = Some(PendingPaste {
            as_new_layer: false,
            rx,
            fallback: None,
        });
        app.poll_pending_paste();
        assert!(app.state.floating.is_some());

        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((None, Some((16, 16, vec![255u8; 16 * 16 * 4])))).unwrap();
        app.pending_paste = Some(PendingPaste {
            as_new_layer: false,
            rx,
            fallback: None,
        });
        app.poll_pending_paste();
        assert!(matches!(app.modal, Some(ModalDialog::OversizePaste { .. })));
    }

    #[test]
    fn spawn_paste_shares_clipboard_fallback_without_copying() {
        let _clipboard = lock_clipboard_tests();
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let fallback = Arc::new((2, 2, [255, 0, 0, 255].repeat(4)));
        state.clipboard = Some(Arc::clone(&fallback));
        let mut app = WoolyApp::new_for_test(state);
        app.paste(&ctx);
        let pending = app.pending_paste.as_ref().expect("pending paste");
        assert!(Arc::ptr_eq(pending.fallback.as_ref().unwrap(), &fallback));
        assert!(app.state.clipboard.is_none());
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.pending_paste.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            app.poll_pending_paste();
        }
        assert!(app.pending_paste.is_none());
        assert!(Arc::ptr_eq(app.state.clipboard.as_ref().unwrap(), &fallback));
        assert!(app.state.floating.is_some());
    }

    #[test]
    fn paste_worker_requests_repaint_after_sending_result() {
        let ctx = egui::Context::default();
        for _ in 0..3 {
            let mut out = ctx.run_pass(egui::RawInput::default(), |_| {});
            out.textures_delta.clear();
        }
        assert!(!ctx.has_requested_repaint());
        let fallback = Some(Arc::new((1, 1, vec![9, 9, 9, 255])));
        let (tx, rx) = std::sync::mpsc::channel();
        run_paste_worker(fallback.clone(), tx, ctx.clone());
        let (returned, result) = rx.recv().unwrap();
        assert!(Arc::ptr_eq(
            returned.as_ref().unwrap(),
            fallback.as_ref().unwrap()
        ));
        assert_eq!(result.unwrap().2, vec![9, 9, 9, 255]);
        assert!(
            ctx.has_requested_repaint(),
            "paste worker must wake the UI after sending the result"
        );
    }

    #[test]
    fn unsaved_queue_discard_advances_and_cancel_clears_queue() {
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
        assert!(allowed_external_url("https://example.com/release"));
        assert!(!allowed_external_url("http://example.com"));
        assert!(!allowed_external_url("file:///tmp/x"));
        assert!(!allowed_external_url("https://"));
        open_https_url("file:///tmp/x");
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn windows_update_failure_log_is_none_off_windows() {
        assert!(updater::take_windows_update_failure_log().is_none());
    }


    fn run_ui_frame(ctx: &egui::Context, app: &mut WoolyApp) {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            max_texture_side: Some(16384),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| app.show(ui));
        out.textures_delta.clear();
    }

    fn wait_live_filter_idle(app: &mut WoolyApp, ctx: &egui::Context) {
        let start = Instant::now();
        loop {
            app.poll_live_filter_preview(ctx);
            if app.pending_live_filter.is_none() && app.live_filter_in_flight.is_none() {
                app.poll_live_filter_preview(ctx);
                if app.pending_live_filter.is_none() && app.live_filter_in_flight.is_none() {
                    return;
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "live filter preview timed out"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn wait_transform_idle(app: &mut WoolyApp, ctx: &egui::Context) {
        let start = Instant::now();
        loop {
            app.poll_io(ctx);
            if app.pending_transform.is_none() {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "document transform timed out"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn press_key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn collect_shape_texts(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(text) => out.push(text.galley.job.text.clone()),
            egui::epaint::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_shape_texts(shape, out);
                }
            }
            _ => {}
        }
    }

    fn output_texts(out: &egui::FullOutput) -> Vec<String> {
        let mut texts = Vec::new();
        for clipped in &out.shapes {
            collect_shape_texts(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn live_filter_preview_tracks_bounds_and_commit_reuses_preview() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.doc.layers[0].pixels.fill_color([100, 110, 120, 255]);
        state.selection = Some(Selection::Rect(4, 4, 8, 8));
        let before = state.doc.layers[0].pixels.clone();
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::FilterBrightnessContrast);
        assert!(app.state.live_filter_backup.is_some());

        let rev0 = app.state.document_visual_revision;
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::PreviewBrightnessContrast {
                brightness: 20.0,
                contrast: 0.0,
            },
        );
        wait_live_filter_idle(&mut app, &ctx);
        assert_eq!(
            app.state.change_since(rev0),
            crate::state::VisualChange::Pixels {
                layer: 0,
                bounds: (4, 4, 8, 8)
            }
        );
        assert_eq!(app.state.stroke_dirty_rect, Some((4, 4, 8, 8)));
        assert!(app.state.modified);
        assert_eq!(
            app.live_filter_preview_bounds,
            Some((4, 4, 8, 8))
        );
        assert!(app.live_filter_preview_applied);
        let after_preview = app.state.doc.layers[0].pixels.clone();

        app.state.take_stroke_dirty_rect();
        let rev1 = app.state.document_visual_revision;
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::PreviewBrightnessContrast {
                brightness: 40.0,
                contrast: 0.0,
            },
        );
        wait_live_filter_idle(&mut app, &ctx);
        assert_eq!(
            app.state.change_since(rev1),
            crate::state::VisualChange::Pixels {
                layer: 0,
                bounds: (4, 4, 8, 8)
            }
        );
        assert_eq!(app.state.stroke_dirty_rect, Some((4, 4, 8, 8)));

        let mut reference = crate::document::Layer::new(32, 32, "ref");
        reference.pixels = before.clone();
        crate::document::filters::adjust_brightness_contrast(
            &mut reference,
            40.0,
            0.0,
            Some(&Selection::Rect(4, 4, 8, 8)),
        );
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::ApplyBrightnessContrast {
                brightness: 40.0,
                contrast: 0.0,
            },
        );
        assert_eq!(app.state.doc.layers[0].pixels, reference.pixels);
        assert_ne!(app.state.doc.layers[0].pixels, after_preview);
        assert!(app.state.live_filter_backup.is_none());
        assert!(app.modal.is_none());
        assert!(!app.live_filter_preview_applied);
        assert!(app.live_filter_preview_spec.is_none());
        assert!(app.state.history.can_undo());
        assert_eq!(
            app.state.change_since(app.state.document_visual_revision - 1),
            crate::state::VisualChange::Pixels {
                layer: 0,
                bounds: (0, 0, 32, 32)
            }
        );
        assert_eq!(app.state.stroke_dirty_rect, Some((0, 0, 32, 32)));
    }

    #[test]
    fn live_filter_commit_reuses_preview_without_rerunning_filter() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].pixels.fill_color([80, 100, 120, 255]);
        let before = state.doc.layers[0].pixels.clone();
        let mut app = WoolyApp::new_for_test(state);
        app.open_live_filter(ModalDialog::BrightnessContrast {
            brightness: 0.0,
            contrast: 0.0,
            last_applied: (0.0, 0.0),
        });
        let spec = LiveFilterSpec::BrightnessContrast {
            brightness: 25.0,
            contrast: 10.0,
        };
        app.preview_live_filter(&ctx, spec, |src, dst, _alpha_lock, clip| {
            crate::document::filters::adjust_brightness_contrast_from(
                src, dst, 25.0, 10.0, clip,
            )
        });
        wait_live_filter_idle(&mut app, &ctx);
        let mut reference = crate::document::Layer::new(16, 16, "ref");
        reference.pixels = before;
        crate::document::filters::adjust_brightness_contrast(&mut reference, 25.0, 10.0, None);
        assert_eq!(app.state.doc.layers[0].pixels, reference.pixels);
        app.commit_live_filter(spec, |_, _, _, _| {
            panic!("commit must reuse the previewed pixels")
        });
        assert_eq!(app.state.doc.layers[0].pixels, reference.pixels);
        assert!(app.state.history.can_undo());
    }

    #[test]
    fn live_filter_preview_cancel_restores_pixels_and_state() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].pixels.fill_color([80, 100, 120, 255]);
        let before = state.doc.layers[0].pixels.clone();
        let mut app = WoolyApp::new_for_test(state);
        app.open_live_filter(ModalDialog::BrightnessContrast {
            brightness: 0.0,
            contrast: 0.0,
            last_applied: (0.0, 0.0),
        });
        app.preview_live_filter(
            &ctx,
            LiveFilterSpec::BrightnessContrast {
                brightness: 30.0,
                contrast: 0.0,
            },
            |src, dst, _alpha_lock, clip| {
                crate::document::filters::adjust_brightness_contrast_from(
                    src, dst, 30.0, 0.0, clip,
                )
            },
        );
        wait_live_filter_idle(&mut app, &ctx);
        assert_ne!(app.state.doc.layers[0].pixels, before);
        assert!(app.state.modified);
        app.cancel_live_filter();
        assert_eq!(app.state.doc.layers[0].pixels, before);
        assert!(!app.state.modified);
        assert!(app.state.live_filter_backup.is_none());
        assert!(!app.live_filter_preview_applied);
        assert!(app.live_filter_preview_bounds.is_none());
        assert!(!app.state.history.can_undo());
    }

    #[test]
    fn live_filter_commit_without_preview_or_mismatched_spec_runs_filter() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].pixels.fill_color([80, 100, 120, 255]);
        let before = state.doc.layers[0].pixels.clone();
        let mut app = WoolyApp::new_for_test(state);
        app.open_live_filter(ModalDialog::BrightnessContrast {
            brightness: 0.0,
            contrast: 0.0,
            last_applied: (0.0, 0.0),
        });
        let mut calls = 0;
        let spec = LiveFilterSpec::BrightnessContrast {
            brightness: 15.0,
            contrast: 0.0,
        };
        app.commit_live_filter(spec, |src, dst, _alpha_lock, clip| {
            calls += 1;
            crate::document::filters::adjust_brightness_contrast_from(
                src, dst, 15.0, 0.0, clip,
            )
        });
        assert_eq!(calls, 1);
        let mut reference = crate::document::Layer::new(16, 16, "ref");
        reference.pixels = before.clone();
        crate::document::filters::adjust_brightness_contrast(&mut reference, 15.0, 0.0, None);
        assert_eq!(app.state.doc.layers[0].pixels, reference.pixels);

        app.cancel_live_filter();
        app.state.doc.layers[0].pixels = before.clone();
        app.open_live_filter(ModalDialog::BrightnessContrast {
            brightness: 0.0,
            contrast: 0.0,
            last_applied: (0.0, 0.0),
        });
        app.preview_live_filter(
            &ctx,
            LiveFilterSpec::BrightnessContrast {
                brightness: 10.0,
                contrast: 0.0,
            },
            |src, dst, _alpha_lock, clip| {
                crate::document::filters::adjust_brightness_contrast_from(
                    src, dst, 10.0, 0.0, clip,
                )
            },
        );
        wait_live_filter_idle(&mut app, &ctx);
        let mut calls = 0;
        app.commit_live_filter(
            LiveFilterSpec::BrightnessContrast {
                brightness: 20.0,
                contrast: 0.0,
            },
            |src, dst, _alpha_lock, clip| {
                calls += 1;
                crate::document::filters::adjust_brightness_contrast_from(
                    src, dst, 20.0, 0.0, clip,
                )
            },
        );
        assert_eq!(calls, 1);
        let mut reference = crate::document::Layer::new(16, 16, "ref");
        reference.pixels = before;
        crate::document::filters::adjust_brightness_contrast(&mut reference, 20.0, 0.0, None);
        assert_eq!(app.state.doc.layers[0].pixels, reference.pixels);
    }

    #[test]
    fn live_filter_open_locked_layer_warns_without_backup() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.layers[0].locked = true;
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::FilterBrightnessContrast);
        assert!(app.modal.is_none());
        assert!(app.state.live_filter_backup.is_none());
        assert_eq!(app.active_toast(), Some("Layer is locked"));
    }

    #[test]
    fn live_filter_preview_unions_bounds_and_skips_bump_when_none() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].pixels.fill_color([50, 60, 70, 255]);
        let mut app = WoolyApp::new_for_test(state);
        app.open_live_filter(ModalDialog::BrightnessContrast {
            brightness: 0.0,
            contrast: 0.0,
            last_applied: (0.0, 0.0),
        });
        let spec = LiveFilterSpec::BrightnessContrast {
            brightness: 1.0,
            contrast: 0.0,
        };
        app.preview_live_filter(&ctx, spec, |_, _, _, _| Some((0, 0, 4, 4)));
        wait_live_filter_idle(&mut app, &ctx);
        assert_eq!(app.state.stroke_dirty_rect, Some((0, 0, 4, 4)));
        app.state.take_stroke_dirty_rect();
        let rev = app.state.document_visual_revision;
        app.preview_live_filter(&ctx, spec, |_, _, _, _| Some((10, 10, 4, 4)));
        wait_live_filter_idle(&mut app, &ctx);
        assert_eq!(
            app.state.change_since(rev),
            crate::state::VisualChange::Pixels {
                layer: 0,
                bounds: (0, 0, 14, 14)
            }
        );
        assert_eq!(app.state.stroke_dirty_rect, Some((0, 0, 14, 14)));
        app.state.take_stroke_dirty_rect();

        let rev = app.state.document_visual_revision;
        app.preview_live_filter(&ctx, spec, |_, _, _, _| None);
        wait_live_filter_idle(&mut app, &ctx);
        assert_eq!(
            app.state.change_since(rev),
            crate::state::VisualChange::Pixels {
                layer: 0,
                bounds: (10, 10, 4, 4)
            }
        );
        app.state.take_stroke_dirty_rect();
        let rev = app.state.document_visual_revision;
        app.preview_live_filter(&ctx, spec, |_, _, _, _| None);
        wait_live_filter_idle(&mut app, &ctx);
        assert_eq!(app.state.document_visual_revision, rev);
        assert!(app.state.stroke_dirty_rect.is_none());
        assert!(app.state.modified);
    }

    #[test]
    fn live_filter_preview_reuses_owned_buffer_and_matches_commit_and_cancel() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(131, 69);
        let len = state.doc.layers[0].pixels.len();
        let mut raw = vec![0u8; len];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(5);
        }
        state.doc.layers[0].pixels.copy_from_slice(&raw);
        state.selection = Some(Selection::Rect(13, 9, 71, 43));
        let before = state.doc.layers[0].pixels.clone();
        let mut app = WoolyApp::new_for_test(state);
        app.open_live_filter(ModalDialog::BrightnessContrast {
            brightness: 0.0,
            contrast: 0.0,
            last_applied: (0.0, 0.0),
        });
        assert!(app
            .state
            .live_filter_backup
            .as_ref()
            .unwrap()
            .preview
            .is_none());
        let spec = LiveFilterSpec::BrightnessContrast {
            brightness: 20.0,
            contrast: 10.0,
        };
        app.preview_live_filter(&ctx, spec, |src, dst, _alpha_lock, clip| {
            crate::document::filters::adjust_brightness_contrast_from(
                src, dst, 20.0, 10.0, clip,
            )
        });
        wait_live_filter_idle(&mut app, &ctx);
        let preview_ptrs = {
            let backup = app.state.live_filter_backup.as_ref().unwrap();
            let preview = backup.preview.as_ref().unwrap();
            assert!(!preview.same_tile(&backup.before, 0));
            preview.tile_ptrs()
        };
        let mut reference = crate::document::Layer::new(131, 69, "ref");
        reference.pixels = before.clone();
        crate::document::filters::adjust_brightness_contrast(
            &mut reference,
            20.0,
            10.0,
            Some(&Selection::Rect(13, 9, 71, 43)),
        );
        assert_eq!(app.state.doc.layers[0].pixels, reference.pixels);
        assert_eq!(
            &app.state.doc.layers[0].pixels,
            app.state
                .live_filter_backup
                .as_ref()
                .unwrap()
                .preview
                .as_ref()
                .unwrap()
        );

        let spec2 = LiveFilterSpec::BrightnessContrast {
            brightness: 35.0,
            contrast: 0.0,
        };
        app.preview_live_filter(&ctx, spec2, |src, dst, _alpha_lock, clip| {
            crate::document::filters::adjust_brightness_contrast_from(
                src, dst, 35.0, 0.0, clip,
            )
        });
        wait_live_filter_idle(&mut app, &ctx);
        assert_eq!(
            app.state
                .live_filter_backup
                .as_ref()
                .unwrap()
                .preview
                .as_ref()
                .unwrap()
                .tile_ptrs(),
            preview_ptrs,
            "preview ticks must overwrite preview tiles in place"
        );
        let mut reference2 = crate::document::Layer::new(131, 69, "ref");
        reference2.pixels = before.clone();
        crate::document::filters::adjust_brightness_contrast(
            &mut reference2,
            35.0,
            0.0,
            Some(&Selection::Rect(13, 9, 71, 43)),
        );
        assert_eq!(app.state.doc.layers[0].pixels, reference2.pixels);

        let spec0 = LiveFilterSpec::BrightnessContrast {
            brightness: 0.0,
            contrast: 0.0,
        };
        app.preview_live_filter(&ctx, spec0, |src, dst, _alpha_lock, clip| {
            crate::document::filters::adjust_brightness_contrast_from(
                src, dst, 0.0, 0.0, clip,
            )
        });
        wait_live_filter_idle(&mut app, &ctx);
        assert_eq!(app.state.doc.layers[0].pixels, before);

        app.preview_live_filter(&ctx, spec2, |src, dst, _alpha_lock, clip| {
            crate::document::filters::adjust_brightness_contrast_from(
                src, dst, 35.0, 0.0, clip,
            )
        });
        wait_live_filter_idle(&mut app, &ctx);
        app.commit_live_filter(spec2, |_, _, _, _| {
            panic!("commit must reuse the previewed pixels")
        });
        assert_eq!(app.state.doc.layers[0].pixels, reference2.pixels);
        assert!(app.state.history.can_undo());
        assert!(app.state.live_filter_backup.is_none());
        assert!(app.state.undo());
        assert_eq!(app.state.doc.layers[0].pixels, before);

        app.state.doc.layers[0].pixels = before.clone();
        app.state.modified = false;
        app.open_live_filter(ModalDialog::GaussianBlur {
            radius: 0.0,
            last_applied: 0.0,
        });
        let blur_spec = LiveFilterSpec::GaussianBlur { radius: 2.0 };
        app.preview_live_filter(&ctx, blur_spec, |src, dst, alpha_lock, clip| {
            crate::document::filters::gaussian_blur_from(src, dst, alpha_lock, 2.0, clip)
        });
        wait_live_filter_idle(&mut app, &ctx);
        assert_ne!(app.state.doc.layers[0].pixels, before);
        app.cancel_live_filter();
        assert_eq!(app.state.doc.layers[0].pixels, before);
        assert!(!app.state.modified);
        assert!(app.state.live_filter_backup.is_none());
    }

    #[test]
    fn live_filter_preview_stale_result_is_discarded() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].pixels.fill_color([80, 100, 120, 255]);
        let before = state.doc.layers[0].pixels.clone();
        let mut app = WoolyApp::new_for_test(state);
        app.open_live_filter(ModalDialog::BrightnessContrast {
            brightness: 0.0,
            contrast: 0.0,
            last_applied: (0.0, 0.0),
        });
        let (started_a_tx, started_a_rx) = std::sync::mpsc::channel();
        let (release_a_tx, release_a_rx) = std::sync::mpsc::channel::<()>();
        let spec_a = LiveFilterSpec::BrightnessContrast {
            brightness: 10.0,
            contrast: 0.0,
        };
        app.preview_live_filter(&ctx, spec_a, move |src, dst, _alpha_lock, clip| {
            let _ = started_a_tx.send(());
            let _ = release_a_rx.recv();
            crate::document::filters::adjust_brightness_contrast_from(src, dst, 10.0, 0.0, clip)
        });
        started_a_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker started tick A");
        let (started_b_tx, started_b_rx) = std::sync::mpsc::channel();
        let (release_b_tx, release_b_rx) = std::sync::mpsc::channel::<()>();
        let spec_b = LiveFilterSpec::BrightnessContrast {
            brightness: 40.0,
            contrast: 0.0,
        };
        app.preview_live_filter(&ctx, spec_b, move |src, dst, _alpha_lock, clip| {
            let _ = started_b_tx.send(());
            let _ = release_b_rx.recv();
            crate::document::filters::adjust_brightness_contrast_from(src, dst, 40.0, 0.0, clip)
        });
        release_a_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.poll_live_filter_preview(&ctx);
            if started_b_rx.try_recv().is_ok() {
                break;
            }
            assert!(Instant::now() < deadline, "worker did not start tick B");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            app.state.doc.layers[0].pixels, before,
            "stale tick A must not be applied"
        );
        assert!(!app.live_filter_preview_applied);
        release_b_tx.send(()).unwrap();
        wait_live_filter_idle(&mut app, &ctx);
        let mut reference = crate::document::Layer::new(16, 16, "ref");
        reference.pixels = before;
        crate::document::filters::adjust_brightness_contrast(&mut reference, 40.0, 0.0, None);
        assert_eq!(app.state.doc.layers[0].pixels, reference.pixels);
        assert_eq!(app.live_filter_preview_spec, Some(spec_b));
        assert!(app.live_filter_preview_applied);
    }

    #[test]
    fn live_filter_commit_after_in_flight_tick_discards_stale_result() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].pixels.fill_color([80, 100, 120, 255]);
        let before = state.doc.layers[0].pixels.clone();
        let mut app = WoolyApp::new_for_test(state);
        app.open_live_filter(ModalDialog::BrightnessContrast {
            brightness: 0.0,
            contrast: 0.0,
            last_applied: (0.0, 0.0),
        });
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let spec_a = LiveFilterSpec::BrightnessContrast {
            brightness: 10.0,
            contrast: 0.0,
        };
        app.preview_live_filter(&ctx, spec_a, move |src, dst, _alpha_lock, clip| {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            crate::document::filters::adjust_brightness_contrast_from(src, dst, 10.0, 0.0, clip)
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker started tick A");
        let commit_spec = LiveFilterSpec::BrightnessContrast {
            brightness: 25.0,
            contrast: 0.0,
        };
        app.commit_live_filter(commit_spec, |src, dst, _alpha_lock, clip| {
            crate::document::filters::adjust_brightness_contrast_from(src, dst, 25.0, 0.0, clip)
        });
        let mut reference = crate::document::Layer::new(16, 16, "ref");
        reference.pixels = before.clone();
        crate::document::filters::adjust_brightness_contrast(&mut reference, 25.0, 0.0, None);
        assert_eq!(app.state.doc.layers[0].pixels, reference.pixels);
        assert!(app.state.live_filter_backup.is_none());
        assert!(app.state.history.can_undo());
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.poll_live_filter_preview(&ctx);
            if app.live_filter_in_flight.is_none() {
                break;
            }
            assert!(Instant::now() < deadline, "stale worker result did not drain");
            std::thread::sleep(Duration::from_millis(1));
        }
        app.poll_live_filter_preview(&ctx);
        assert_eq!(
            app.state.doc.layers[0].pixels, reference.pixels,
            "stale in-flight tick must not overwrite the commit"
        );
        assert!(app.state.live_filter_backup.is_none());
        assert!(app.state.undo());
        assert_eq!(app.state.doc.layers[0].pixels, before);
    }

    #[test]
    fn live_filter_cancel_while_tick_in_flight_restores_before() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].pixels.fill_color([80, 100, 120, 255]);
        let before = state.doc.layers[0].pixels.clone();
        let mut app = WoolyApp::new_for_test(state);
        app.open_live_filter(ModalDialog::BrightnessContrast {
            brightness: 0.0,
            contrast: 0.0,
            last_applied: (0.0, 0.0),
        });
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let spec = LiveFilterSpec::BrightnessContrast {
            brightness: 30.0,
            contrast: 0.0,
        };
        app.preview_live_filter(&ctx, spec, move |src, dst, _alpha_lock, clip| {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            crate::document::filters::adjust_brightness_contrast_from(src, dst, 30.0, 0.0, clip)
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker started tick");
        app.cancel_live_filter();
        assert_eq!(app.state.doc.layers[0].pixels, before);
        assert!(!app.state.modified);
        assert!(app.state.live_filter_backup.is_none());
        assert!(app.modal.is_none());
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.poll_live_filter_preview(&ctx);
            if app.live_filter_in_flight.is_none() {
                break;
            }
            assert!(Instant::now() < deadline, "cancelled worker result did not drain");
            std::thread::sleep(Duration::from_millis(1));
        }
        app.poll_live_filter_preview(&ctx);
        assert_eq!(app.state.doc.layers[0].pixels, before);
        assert!(!app.state.modified);
        assert!(!app.state.history.can_undo());
        assert!(app.state.stroke_dirty_rect.is_none());
    }

    #[test]
    fn live_filter_preview_debounce_coalesces_to_latest() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].pixels.fill_color([80, 100, 120, 255]);
        let before = state.doc.layers[0].pixels.clone();
        let mut app = WoolyApp::new_for_test(state);
        app.live_filter_debounce = Duration::from_millis(40);
        app.open_live_filter(ModalDialog::BrightnessContrast {
            brightness: 0.0,
            contrast: 0.0,
            last_applied: (0.0, 0.0),
        });
        let calls_a = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_a_worker = Arc::clone(&calls_a);
        let calls_b_worker = Arc::clone(&calls_b);
        let spec_a = LiveFilterSpec::BrightnessContrast {
            brightness: 10.0,
            contrast: 0.0,
        };
        let spec_b = LiveFilterSpec::BrightnessContrast {
            brightness: 40.0,
            contrast: 0.0,
        };
        app.preview_live_filter(&ctx, spec_a, move |src, dst, _alpha_lock, clip| {
            calls_a_worker.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::document::filters::adjust_brightness_contrast_from(src, dst, 10.0, 0.0, clip)
        });
        app.preview_live_filter(&ctx, spec_b, move |src, dst, _alpha_lock, clip| {
            calls_b_worker.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::document::filters::adjust_brightness_contrast_from(src, dst, 40.0, 0.0, clip)
        });
        app.poll_live_filter_preview(&ctx);
        assert_eq!(calls_a.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(calls_b.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(app.live_filter_in_flight.is_none());
        std::thread::sleep(Duration::from_millis(60));
        wait_live_filter_idle(&mut app, &ctx);
        assert_eq!(calls_a.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(calls_b.load(std::sync::atomic::Ordering::SeqCst), 1);
        let mut reference = crate::document::Layer::new(16, 16, "ref");
        reference.pixels = before;
        crate::document::filters::adjust_brightness_contrast(&mut reference, 40.0, 0.0, None);
        assert_eq!(app.state.doc.layers[0].pixels, reference.pixels);
        assert_eq!(app.live_filter_preview_spec, Some(spec_b));
    }

    #[test]
    fn live_filter_hue_and_blur_preview_commit_match_reference() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(64, 64);
        let len = state.doc.layers[0].pixels.len();
        let mut raw = vec![0u8; len];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(17).wrapping_add(3);
        }
        state.doc.layers[0].pixels.copy_from_slice(&raw);
        state.selection = Some(Selection::Rect(8, 8, 32, 32));
        let before = state.doc.layers[0].pixels.clone();
        let mut app = WoolyApp::new_for_test(state);

        app.handle_top_bar_action(&ctx, TopBarAction::FilterHueSaturation);
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::PreviewHueSaturation {
                hue: 30.0,
                saturation: 10.0,
                lightness: -5.0,
            },
        );
        wait_live_filter_idle(&mut app, &ctx);
        let mut reference = crate::document::Layer::new(64, 64, "ref");
        reference.pixels = before.clone();
        crate::document::filters::adjust_hsl(
            &mut reference,
            30.0,
            10.0,
            -5.0,
            Some(&Selection::Rect(8, 8, 32, 32)),
        );
        assert_eq!(app.state.doc.layers[0].pixels, reference.pixels);
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::ApplyHueSaturation {
                hue: 30.0,
                saturation: 10.0,
                lightness: -5.0,
            },
        );
        assert_eq!(app.state.doc.layers[0].pixels, reference.pixels);
        assert!(app.state.history.can_undo());
        assert!(app.state.undo());
        assert_eq!(app.state.doc.layers[0].pixels, before);

        app.handle_top_bar_action(&ctx, TopBarAction::FilterGaussianBlur);
        app.handle_dialog_outcome(&ctx, DialogOutcome::PreviewGaussianBlur { radius: 2.0 });
        wait_live_filter_idle(&mut app, &ctx);
        let mut reference = crate::document::Layer::new(64, 64, "ref");
        reference.pixels = before.clone();
        crate::document::filters::gaussian_blur(
            &mut reference,
            2.0,
            Some(&Selection::Rect(8, 8, 32, 32)),
        );
        assert_eq!(app.state.doc.layers[0].pixels, reference.pixels);
        app.handle_dialog_outcome(&ctx, DialogOutcome::ApplyGaussianBlur { radius: 2.0 });
        assert_eq!(app.state.doc.layers[0].pixels, reference.pixels);
        assert!(app.state.history.can_undo());
        assert!(app.state.undo());
        assert_eq!(app.state.doc.layers[0].pixels, before);
    }

    #[test]
    fn commit_floating_for_tab_trims_global_history() {
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let mut heavy = Document::new(1024, 1024);
        let len = heavy.layers[0].pixels.len();
        heavy.layers[0].pixels.edit(0..len, |_, dst| {
            for (i, b) in dst.iter_mut().enumerate() {
                *b = (i as u8).wrapping_mul(31).wrapping_add(1);
            }
        });
        let layer = heavy.layers[0].clone();
        for _ in 1..140 {
            heavy.layers.push(layer.clone());
        }
        let heavy_id = state.add_tab(heavy, false, false, false);
        let snapshot_bytes = {
            let slot = state.tabs.iter_mut().find(|t| t.id == heavy_id).unwrap();
            let d = slot.inactive.as_mut().unwrap();
            let snapshot = d.doc.clone();
            d.history.push_document_snapshot(&snapshot);
            d.floating = Some(FloatingSelection::new_pasted(
                2,
                2,
                [255, 0, 0, 255].repeat(4),
                0.0,
                0.0,
            ));
            d.history.retained_bytes()
        };
        assert!(
            snapshot_bytes > 512 * 1024 * 1024,
            "snapshot bytes {snapshot_bytes}"
        );
        let mut app = WoolyApp::new_for_test(state);
        assert!(app.commit_floating_for_tab(heavy_id));
        let retained = app
            .state
            .tabs
            .iter()
            .find(|t| t.id == heavy_id)
            .unwrap()
            .inactive
            .as_ref()
            .unwrap()
            .history
            .retained_bytes();
        assert!(
            retained < 1024 * 1024,
            "global history trim should evict the oversized snapshot, retained {retained}"
        );
    }

    #[test]
    fn shortcuts_draft_enter_commits_escape_cancels_and_blocks_others() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.text_draft = Some(crate::state::TextDraft {
            x: 2.0,
            y: 2.0,
            text: "Hi".into(),
            color: [255, 0, 0, 255],
            focus_requested: false,
            dragging: None,
        });
        let mut app = WoolyApp::new_for_test(state);
        let mut raw = egui::RawInput::default();
        raw.events.push(press_key(egui::Key::Enter, egui::Modifiers::NONE));
        let mut out = ctx.run_ui(raw, |_| app.handle_shortcuts(&ctx));
        out.textures_delta.clear();
        assert!(app.state.text_draft.is_none());
        assert!(app.state.history.can_undo());
        assert!(app.state.doc.layers[0].pixels != crate::document::Layer::new(32, 32, "blank").pixels);

        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        let blank = state.doc.layers[0].pixels.clone();
        state.text_draft = Some(crate::state::TextDraft {
            x: 2.0,
            y: 2.0,
            text: "Hi".into(),
            color: [255, 255, 255, 255],
            focus_requested: false,
            dragging: None,
        });
        let mut app = WoolyApp::new_for_test(state);
        let mut raw = egui::RawInput::default();
        raw.events.push(press_key(egui::Key::Escape, egui::Modifiers::NONE));
        let mut out = ctx.run_ui(raw, |_| app.handle_shortcuts(&ctx));
        out.textures_delta.clear();
        assert!(app.state.text_draft.is_none());
        assert_eq!(app.state.doc.layers[0].pixels, blank);
        assert!(!app.state.history.can_undo());

        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.begin_stroke_undo();
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        assert!(state.commit_stroke_undo());
        state.text_draft = Some(crate::state::TextDraft {
            x: 2.0,
            y: 2.0,
            text: "Hi".into(),
            color: [255, 255, 255, 255],
            focus_requested: false,
            dragging: None,
        });
        let mut app = WoolyApp::new_for_test(state);
        let mut raw = egui::RawInput::default();
        raw.events.push(press_key(
            egui::Key::Z,
            egui::Modifiers::COMMAND,
        ));
        let mut out = ctx.run_ui(raw, |_| app.handle_shortcuts(&ctx));
        out.textures_delta.clear();
        assert_eq!(app.state.doc.layers[0].pixel_premul(0, 0), [1, 2, 3, 255]);
        assert!(app.state.text_draft.is_some());
    }

    #[test]
    fn shortcuts_no_key_events_early_out_and_curve_enter_commits() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.selection = Some(Selection::Rect(0, 0, 4, 4));
        let mut app = WoolyApp::new_for_test(state);
        let mut raw = egui::RawInput::default();
        raw.events
            .push(egui::Event::PointerMoved(egui::pos2(5.0, 5.0)));
        let mut out = ctx.run_ui(raw, |_| app.handle_shortcuts(&ctx));
        out.textures_delta.clear();
        assert!(matches!(
            app.state.selection,
            Some(Selection::Rect(0, 0, 4, 4))
        ));

        let mut state = AppState::new();
        state.doc = Document::new(24, 24);
        state.curve_draft = Some(crate::state::CurveDraft {
            start: (2.0, 2.0),
            end: (20.0, 20.0),
            control: (10.0, 2.0),
            stage: crate::state::CurveStage::AdjustingControl,
            dragging_control: false,
            color: [255, 0, 0, 255],
        });
        let mut app = WoolyApp::new_for_test(state);
        let mut raw = egui::RawInput::default();
        raw.events.push(press_key(egui::Key::Enter, egui::Modifiers::NONE));
        let mut out = ctx.run_ui(raw, |_| app.handle_shortcuts(&ctx));
        out.textures_delta.clear();
        assert!(app.state.curve_draft.is_none());
        assert!(app.state.history.can_undo());
    }

    #[test]
    fn char_to_egui_key_maps_alphanumeric_only() {
        assert_eq!(char_to_egui_key('a'), Some(egui::Key::A));
        assert_eq!(char_to_egui_key('Z'), Some(egui::Key::Z));
        assert_eq!(char_to_egui_key('0'), Some(egui::Key::Num0));
        assert_eq!(char_to_egui_key('9'), Some(egui::Key::Num9));
        assert_eq!(char_to_egui_key('-'), None);
        assert_eq!(char_to_egui_key('['), None);
        assert_eq!(char_to_egui_key('é'), None);
    }

    #[test]
    fn tool_keybind_switches_on_uppercase_text_event_and_keeps_unrelated_text() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.tool_keybinds = vec![(ToolKind::Eraser, Some('e')), (ToolKind::Fill, Some('g'))];
        let mut app = WoolyApp::new_for_test(state);
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Text("E".into()));
        raw.events.push(egui::Event::Text("q".into()));
        let mut texts = Vec::new();
        let mut out = ctx.run_ui(raw, |_| {
            app.handle_shortcuts(&ctx);
            texts = ctx.input(|i| {
                i.events
                    .iter()
                    .filter_map(|e| match e {
                        egui::Event::Text(t) => Some(t.clone()),
                        _ => None,
                    })
                    .collect()
            });
        });
        out.textures_delta.clear();
        assert_eq!(app.state.tool, ToolKind::Eraser);
        assert_eq!(texts, vec!["q".to_string()]);
    }

    #[test]
    fn paste_disconnected_channel_clears_pending_and_restores_fallback() {
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let mut app = WoolyApp::new_for_test(state);
        let (tx, rx) = std::sync::mpsc::channel::<(ClipboardFallback, PastePayload)>();
        app.pending_paste = Some(PendingPaste {
            as_new_layer: false,
            rx,
            fallback: None,
        });
        app.poll_pending_paste();
        assert!(app.pending_paste.is_some());
        drop(tx);
        app.poll_pending_paste();
        assert!(app.pending_paste.is_none());

        let fallback = Some(Arc::new((1, 1, vec![9, 9, 9, 255])));
        app.state.clipboard = None;
        let (tx, rx) = std::sync::mpsc::channel::<(ClipboardFallback, PastePayload)>();
        app.pending_paste = Some(PendingPaste {
            as_new_layer: false,
            rx,
            fallback: fallback.clone(),
        });
        drop(tx);
        app.poll_pending_paste();
        assert!(app.pending_paste.is_none());
        assert!(Arc::ptr_eq(
            app.state.clipboard.as_ref().unwrap(),
            fallback.as_ref().unwrap()
        ));

        let sentinel = Some(Arc::new((1, 1, vec![9, 9, 9, 255])));
        app.state.clipboard = None;
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((sentinel.clone(), Some((2, 2, vec![255; 16])))).unwrap();
        app.pending_paste = Some(PendingPaste {
            as_new_layer: false,
            rx,
            fallback: None,
        });
        app.poll_pending_paste();
        assert!(app.pending_paste.is_none());
        assert!(Arc::ptr_eq(
            app.state.clipboard.as_ref().unwrap(),
            sentinel.as_ref().unwrap()
        ));
        assert!(app.state.floating.is_some());
    }

    #[test]
    fn copy_merged_flat_path_matches_layer_path_including_seed_color_boundary() {
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].pixels.fill_color([200, 100, 50, 255]);
        for (x, y, px) in [
            (5u32, 5u32, [20u8, 20, 20, 255]),
            (6, 5, [110, 60, 35, 255]),
            (7, 5, [20, 20, 20, 255]),
        ] {
            let i = state.doc.layers[0].idx(x, y);
            state.doc.layers[0].pixels[i..i + 4].copy_from_slice(&px);
        }
        let mut region = crate::selection::RegionMask::new(16, 16);
        region.insert(5, 5, 6, 1);
        region.insert(5, 6, 7, 2);
        let selections = [
            None,
            Some(Selection::Rect(2, 3, 5, 4)),
            Some(Selection::Rect(-2, -1, 6, 6)),
            Some(Selection::Rect(14, 14, 5, 5)),
            Some(Selection::Region {
                width: 16,
                height: 16,
                mask: std::sync::Arc::new(region),
                tight_bbox: None,
                outline_segments: std::sync::Arc::new(Vec::new()),
                seed_color: Some([200, 100, 50, 255]),
            }),
        ];
        let merged = state.doc.composite();
        let mut temp = crate::document::Layer::new(16, 16, "Merged");
        temp.pixels.copy_from_slice(&merged);
        for (index, selection) in selections.iter().enumerate() {
            let flat = copy_from_flat_and_selection(merged.clone(), 16, 16, selection);
            let layer = copy_from_layer_and_selection(&temp, selection, 16, 16);
            assert_eq!(flat, layer, "selection index {index}");
            if let Some(Selection::Region { .. }) = selection {
                let (_, _, data) = flat.expect("region copy");
                let boundary = &data[4..8];
                assert_eq!(boundary, &[100, 50, 25, 128]);
            }
        }
    }

    #[test]
    fn copy_merged_action_uses_flat_composite_for_selections_and_floating() {
        let _clip = lock_clipboard_tests();
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.layers[0].pixels.fill_color([10, 20, 30, 255]);
        state.doc.add_layer();
        state.doc.layers[1].pixels.fill_color([40, 50, 60, 255]);
        state.selection = Some(Selection::Rect(2, 2, 3, 3));
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::CopyMerged);
        assert_eq!(app.active_toast(), Some("Copied merged"));
        let clipboard = app.state.clipboard.as_ref().expect("clipboard");
        let (w, h, data) = (clipboard.0, clipboard.1, clipboard.2.clone());
        assert_eq!((w, h), (3, 3));
        let mut expected = crate::document::Layer::new(8, 8, "m");
        expected.pixels.copy_from_slice(&app.state.doc.composite());
        assert_eq!(
            data,
            copy_rect(&expected, 2, 2, 3, 3)
        );

        app.state.selection = None;
        app.handle_top_bar_action(&ctx, TopBarAction::CopyMerged);
        let clipboard = app.state.clipboard.as_ref().expect("clipboard");
        let (w, h, data) = (clipboard.0, clipboard.1, clipboard.2.clone());
        assert_eq!((w, h), (8, 8));
        assert_eq!(data, app.state.doc.composite());

        let mut float_state = AppState::new();
        float_state.doc = Document::new(8, 8);
        float_state.doc.layers[0].pixels.fill_color([10, 20, 30, 255]);
        float_state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            [255, 0, 0, 255].repeat(4),
            1.0,
            1.0,
        ));
        float_state.selection = None;
        let mut app = WoolyApp::new_for_test(float_state);
        let expected = clone_tab_doc_with_floating_committed(&app.state, app.state.active_tab_id)
            .unwrap()
            .composite();
        app.handle_top_bar_action(&ctx, TopBarAction::CopyMerged);
        let clipboard = app.state.clipboard.as_ref().expect("clipboard");
        let (w, h, data) = (clipboard.0, clipboard.1, clipboard.2.clone());
        assert_eq!((w, h), (8, 8));
        assert_eq!(data, expected);
    }

    #[test]
    fn undo_redo_and_merge_flatten_keep_canvas_texture() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.doc.layers[0].pixels.fill_color([90, 40, 20, 255]);
        state.doc.add_layer();
        state.doc.layers[1].pixels.fill_color([20, 90, 40, 255]);
        state.doc.layers[1].opacity = 0.5;
        state.doc.active_layer = 1;
        state.bump_stack_revision();
        let mut app = WoolyApp::new_for_test(state);
        run_ui_frame(&ctx, &mut app);
        run_ui_frame(&ctx, &mut app);
        assert!(app.canvas.canvas_texture.is_some());
        assert_ne!(app.canvas.uploaded_revision, u64::MAX);
        assert_eq!(app.canvas.uploaded_revision, app.state.document_visual_revision);

        app.handle_top_bar_action(&ctx, TopBarAction::LayerAdd);
        run_ui_frame(&ctx, &mut app);
        let uploaded = app.canvas.uploaded_revision;
        assert_eq!(app.state.doc.layers.len(), 3);
        app.undo();
        assert_eq!(app.state.doc.layers.len(), 2);
        assert!(app.canvas.canvas_texture.is_some());
        assert_eq!(app.canvas.uploaded_revision, uploaded);
        run_ui_frame(&ctx, &mut app);
        assert_eq!(app.canvas.uploaded_revision, app.state.document_visual_revision);
        assert_ne!(app.canvas.uploaded_revision, uploaded);

        let uploaded = app.canvas.uploaded_revision;
        app.handle_top_bar_action(&ctx, TopBarAction::LayerMergeVisible);
        assert!(app.canvas.canvas_texture.is_some());
        assert_eq!(app.canvas.uploaded_revision, uploaded);
        assert_eq!(app.state.doc.layers.len(), 1);
        run_ui_frame(&ctx, &mut app);
        assert_eq!(app.canvas.uploaded_revision, app.state.document_visual_revision);

        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.doc.layers[0].pixels.fill_color([90, 40, 20, 255]);
        state.doc.add_layer();
        state.doc.layers[1].pixels.fill_color([20, 90, 40, 255]);
        state.doc.add_layer();
        state.doc.layers[2].pixels.fill_color([20, 40, 90, 255]);
        state.bump_stack_revision();
        let mut app = WoolyApp::new_for_test(state);
        run_ui_frame(&ctx, &mut app);
        let uploaded = app.canvas.uploaded_revision;
        app.handle_layers_action(LayersAction::MergeDownAt(2));
        assert_eq!(app.state.doc.layers.len(), 2);
        assert!(app.canvas.canvas_texture.is_some());
        assert_eq!(app.canvas.uploaded_revision, uploaded);
        let uploaded = app.canvas.uploaded_revision;
        app.handle_top_bar_action(&ctx, TopBarAction::LayerFlatten);
        assert_eq!(app.state.doc.layers.len(), 1);
        assert!(app.canvas.canvas_texture.is_some());
        assert_eq!(app.canvas.uploaded_revision, uploaded);
        run_ui_frame(&ctx, &mut app);
        assert_eq!(app.canvas.uploaded_revision, app.state.document_visual_revision);
    }

    #[test]
    fn place_pasted_float_bumps_floating_revision_only() {
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let mut app = WoolyApp::new_for_test(state);
        app.canvas.uploaded_revision = 7;
        let visual = app.state.document_visual_revision;
        let save = app.state.save_revision;
        app.place_pasted_float(2, 2, vec![255; 16]);
        assert!(app.state.floating.is_some());
        assert_eq!(app.state.tool, ToolKind::Move);
        assert!(app.state.modified);
        assert_eq!(app.state.document_visual_revision, visual);
        assert_eq!(app.state.save_revision, save + 1);
        assert_eq!(app.canvas.uploaded_revision, 7);
    }

    #[test]
    fn cut_locked_layer_skips_copy_and_keeps_clipboard() {
        let _clip = lock_clipboard_tests();
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.layers[0].pixels.fill_color([10, 20, 30, 255]);
        state.doc.layers[0].locked = true;
        state.selection = Some(Selection::Rect(0, 0, 4, 4));
        state.clipboard = Some(Arc::new((1, 1, vec![9, 9, 9, 255])));
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::Cut);
        assert_eq!(
            app.state.clipboard,
            Some(Arc::new((1, 1, vec![9, 9, 9, 255])))
        );
        assert!(matches!(
            app.state.selection,
            Some(Selection::Rect(0, 0, 4, 4))
        ));
        assert_eq!(app.state.doc.layers[0].pixel_premul(0, 0), [10, 20, 30, 255]);
        assert_eq!(app.active_toast(), Some("Layer is locked"));

        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.layers[0].pixels.fill_color([10, 20, 30, 255]);
        state.selection = Some(Selection::Rect(0, 0, 4, 4));
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::Cut);
        let clipboard = app.state.clipboard.as_ref().expect("clipboard");
        let (w, h, data) = (clipboard.0, clipboard.1, clipboard.2.clone());
        assert_eq!((w, h), (4, 4));
        assert_eq!(data, [10, 20, 30, 255].repeat(16));
        assert_eq!(app.state.doc.layers[0].pixel_premul(0, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn crop_to_selection_full_canvas_is_noop() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.selection = Some(Selection::Rect(0, 0, 16, 16));
        let mut app = WoolyApp::new_for_test(state);
        app.state.active_tab_needs_fit = false;
        app.canvas.uploaded_revision = 5;
        app.handle_top_bar_action(&ctx, TopBarAction::CropToSelection);
        assert!(!app.state.history.can_undo());
        assert_eq!((app.state.doc.width, app.state.doc.height), (16, 16));
        assert_eq!(app.canvas.uploaded_revision, 5);
        assert!(!app.state.active_tab_needs_fit);

        app.state.selection = Some(Selection::Rect(2, 2, 8, 8));
        app.handle_top_bar_action(&ctx, TopBarAction::CropToSelection);
        assert_eq!((app.state.doc.width, app.state.doc.height), (8, 8));
        assert!(app.state.history.can_undo());
        assert!(app.state.active_tab_needs_fit);
        assert_eq!(app.canvas.uploaded_revision, u64::MAX);
    }

    #[test]
    fn create_new_document_fills_with_expected_premul_pixels() {
        let mut app = WoolyApp::new_for_test(AppState::new());
        app.create_new_document(4, 4, CanvasFillMode::White);
        assert_eq!(app.state.doc.layers[0].pixel_premul(0, 0), [255, 255, 255, 255]);
        app.create_new_document(4, 4, CanvasFillMode::Transparent);
        assert_eq!(app.state.doc.layers[0].pixel_premul(0, 0), [0, 0, 0, 0]);
        app.state.bg = [100, 150, 200, 128];
        app.create_new_document(4, 4, CanvasFillMode::BgColor);
        assert_eq!(app.state.doc.layers[0].pixel_premul(0, 0), [50, 75, 100, 128]);
        assert_eq!(app.state.doc.layers[0].pixel_premul(3, 3), [50, 75, 100, 128]);
    }

    #[test]
    fn closed_tab_budget_uses_heap_bytes_and_skips_pristine_tabs() {
        let state = AppState::new();
        let mut app = WoolyApp::new_for_test(state);
        let active = app.state.active_tab_id;
        app.record_closed_tab(active);
        assert!(app.closed_tabs.is_empty());

        let mut ids = Vec::new();
        for _ in 0..3 {
            let id = app.state.add_tab(Document::new(4096, 4096), false, false, false);
            ids.push(id);
        }
        for id in ids {
            app.record_closed_tab(id);
        }
        assert_eq!(app.closed_tabs.len(), 3);
        for closed in &app.closed_tabs {
            assert!(closed.bytes < 1024 * 1024, "bytes {}", closed.bytes);
        }

        app.closed_tabs.clear();
        let mut painted = Vec::new();
        for _ in 0..3 {
            let mut doc = Document::new(4096, 4096);
            let pixels = &mut doc.layers[0].pixels;
            for tile in 0..pixels.tile_count() {
                pixels.tile_mut(tile)[0] = (tile % 251) as u8;
            }
            let id = app.state.add_tab(doc, false, false, false);
            painted.push(id);
        }
        for id in painted {
            app.record_closed_tab(id);
        }
        assert_eq!(app.closed_tabs.len(), 1);
        assert!(app.closed_tabs[0].bytes > 32 * 1024 * 1024);
    }

    #[test]
    fn recovery_saved_ignores_closed_tab_ids() {
        let mut app = WoolyApp::new_for_test(AppState::new());
        let active = app.state.active_tab_id;
        app.record_recovery_saved(active, 3);
        assert_eq!(app.state.autosaved_revisions.get(&active), Some(&3));
        app.record_recovery_saved(999_999, 7);
        assert!(!app.state.autosaved_revisions.contains_key(&999_999));
    }

    #[test]
    fn open_path_or_focus_existing_and_adopt_switch_without_loading() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let path = PathBuf::from("/nonexistent/wooly-b1-test.png");
        let other = state.add_tab(Document::new(12, 12), false, false, false);
        state
            .tabs
            .iter_mut()
            .find(|slot| slot.id == other)
            .unwrap()
            .inactive
            .as_mut()
            .unwrap()
            .doc
            .path = Some(path.clone());
        let mut app = WoolyApp::new_for_test(state);
        app.open_path_or_focus_existing(&ctx, path.clone());
        assert_eq!(app.state.active_tab_id, other);
        assert_eq!(app.io.pending_load_count(), 0);

        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let path2 = PathBuf::from("/nonexistent/wooly-b1-adopt.png");
        let other2 = state.add_tab(Document::new(12, 12), false, false, false);
        state
            .tabs
            .iter_mut()
            .find(|slot| slot.id == other2)
            .unwrap()
            .inactive
            .as_mut()
            .unwrap()
            .doc
            .path = Some(path2.clone());
        let mut app = WoolyApp::new_for_test(state);
        let tabs_before = app.state.tabs.len();
        let mut loaded = Document::new(12, 12);
        loaded.path = Some(path2);
        app.adopt_loaded_document(loaded);
        assert_eq!(app.state.active_tab_id, other2);
        assert_eq!(app.state.tabs.len(), tabs_before);
    }

    #[test]
    fn csd_resize_emits_begin_resize_only_on_window_edges() {
        let ctx = egui::Context::default();
        let app = WoolyApp::new_for_test(AppState::new());
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let run = |pos: Option<egui::Pos2>, modal: bool, max: bool| {
            let raw = egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |_| {
                app.handle_csd_resize(&ctx, modal, max, rect, pos, true);
            });
            out.textures_delta.clear();
            out.viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.commands.clone())
                .unwrap_or_default()
        };
        let commands = run(Some(egui::pos2(0.0, 300.0)), false, false);
        assert!(commands.iter().any(|cmd| matches!(
            cmd,
            egui::ViewportCommand::BeginResize(egui::ResizeDirection::West)
        )));
        let commands = run(Some(egui::pos2(800.0, 600.0)), false, false);
        assert!(commands.iter().any(|cmd| matches!(
            cmd,
            egui::ViewportCommand::BeginResize(egui::ResizeDirection::SouthEast)
        )));
        assert!(run(Some(egui::pos2(400.0, 300.0)), false, false).is_empty());
        assert!(run(Some(egui::pos2(0.0, 300.0)), true, false).is_empty());
        assert!(run(Some(egui::pos2(0.0, 300.0)), false, true).is_empty());
    }

    #[test]
    fn hud_and_toast_reuse_cached_text_without_per_label_allocations() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut state = AppState::new();
        state.doc = Document::new(64, 48);
        state.doc.layers[0].name = "Paint".into();
        state.doc.layers[0].locked = true;
        state.doc.layers[0].alpha_lock = true;
        state.selection = Some(Selection::Rect(1, 2, 3, 4));
        let io = IoManager::new();
        let theme = ThemeColors::dark();
        let run_hud = |cursor: Option<(f64, f64)>| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 100.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                top_bar::show_status_hud(ui, &state, &io, &theme, cursor);
            });
            out.textures_delta.clear();
            out
        };
        let out = run_hud(Some((10.5, 20.25)));
        let texts = output_texts(&out);
        for expected in [
            "64 × 48 px",
            "3 × 4",
            "Paint",
            "[Locked]",
            "[α]",
            "(10, 20)",
        ] {
            assert!(
                texts.iter().any(|t| t == expected),
                "missing {expected} in {texts:?}"
            );
        }
        let ((), empty_allocs, empty_bytes) = measure_allocs(|| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 100.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |_| {});
            out.textures_delta.clear();
        });
        let doc_cache_id = egui::Id::unique(("hud_doc", theme.dark));
        let cached_before = ctx
            .data(|d| {
                d.get_temp::<(u64, (u32, u32), std::sync::Arc<egui::Galley>)>(doc_cache_id)
            })
            .map(|(_, _, galley)| galley)
            .expect("doc galley cached");
        let ((), allocs, bytes) = measure_allocs(|| {
            let _ = run_hud(Some((10.5, 20.25)));
        });
        let cached_after = ctx
            .data(|d| {
                d.get_temp::<(u64, (u32, u32), std::sync::Arc<egui::Galley>)>(doc_cache_id)
            })
            .map(|(_, _, galley)| galley)
            .expect("doc galley cached");
        assert!(
            std::sync::Arc::ptr_eq(&cached_before, &cached_after),
            "HUD text galley was rebuilt on a steady frame"
        );
        assert!(
            allocs <= empty_allocs + 8,
            "HUD steady frame allocated {allocs} vs empty frame {empty_allocs} ({bytes} vs {empty_bytes} bytes)"
        );
        assert!(
            bytes <= empty_bytes + 4096,
            "HUD steady frame allocated {bytes} bytes vs empty frame {empty_bytes}"
        );

        let mut app = WoolyApp::new_for_test(AppState::new());
        assert!(!app.toast.is_active());
        assert_eq!(app.active_toast(), None);
        app.show_toast("Saved");
        assert!(app.toast.is_active());
        assert_eq!(app.active_toast(), Some("Saved"));
        app.toast.clear();
        assert!(!app.toast.is_active());
        assert_eq!(app.active_toast(), None);
        app.show_toast(format!("Exported ({})", "x.png"));
        assert!(app.toast.is_active());
        assert_eq!(app.active_toast(), Some("Exported (x.png)"));
    }

    #[test]
    fn lazy_widget_tooltips_only_format_when_hovered() {
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|s| s.interaction.tooltip_delay = 0.0);
        let mut calls = 0usize;
        let mut rect = egui::Rect::NOTHING;
        let run = |pos: Option<egui::Pos2>, time: f64, calls: &mut usize, rect: &mut egui::Rect| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(300.0, 100.0),
                )),
                time: Some(time),
                events: pos.into_iter().map(egui::Event::PointerMoved).collect(),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                let resp = ui.allocate_rect(
                    egui::Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(80.0, 30.0)),
                    egui::Sense::click(),
                );
                *rect = resp.rect;
                let _ = widgets::hover_tooltip_lazy(resp, || {
                    *calls += 1;
                    "Lazy tip".to_owned()
                });
            });
            out.textures_delta.clear();
            out
        };
        let _ = run(Some(egui::pos2(250.0, 80.0)), 0.0, &mut calls, &mut rect);
        assert_eq!(calls, 0);
        let center = rect.center();
        let mut saw_tip = false;
        for step in 0..8 {
            let out = run(Some(center), 1.0 + step as f64 * 0.1, &mut calls, &mut rect);
            if calls > 0 && output_texts(&out).iter().any(|t| t == "Lazy tip") {
                saw_tip = true;
                break;
            }
        }
        assert!(calls > 0, "lazy tooltip closure never ran on hover");
        assert!(saw_tip, "lazy tooltip text never painted");
    }

    #[test]
    fn tab_pill_lazy_tooltip_and_static_tooltip_accessibility() {
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|s| s.interaction.tooltip_delay = 0.0);
        let theme = ThemeColors::dark();
        let mut atlas = IconAtlas::new();
        let mut calls = 0usize;
        let mut rect = egui::Rect::NOTHING;
        let mut run = |pos: Option<egui::Pos2>, time: f64, calls: &mut usize, rect: &mut egui::Rect| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 80.0),
                )),
                time: Some(time),
                events: pos.into_iter().map(egui::Event::PointerMoved).collect(),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                let (resp, _) = widgets::tab_pill_with_tooltip(
                    ui,
                    &mut atlas,
                    &theme,
                    String::from("Tab A"),
                    || {
                        *calls += 1;
                        "Tab tip".to_owned()
                    },
                    false,
                    false,
                );
                *rect = resp.rect;
            });
            out.textures_delta.clear();
            out
        };
        let _ = run(Some(egui::pos2(350.0, 60.0)), 0.0, &mut calls, &mut rect);
        assert_eq!(calls, 0);
        let center = rect.center();
        let mut saw_tip = false;
        for step in 0..8 {
            let out = run(Some(center), 1.0 + step as f64 * 0.1, &mut calls, &mut rect);
            if calls > 0 && output_texts(&out).iter().any(|t| t == "Tab tip") {
                saw_tip = true;
                break;
            }
        }
        assert!(calls > 0);
        assert!(saw_tip, "tab tooltip text never painted");

        let a11y_ctx = egui::Context::default();
        a11y_ctx.enable_accesskit();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(200.0, 80.0),
            )),
            ..Default::default()
        };
        let mut out = a11y_ctx.run_ui(raw, |ui| {
            let resp = ui.button("Go");
            let _ = widgets::hover_tooltip(resp, "Static tip");
        });
        out.textures_delta.clear();
        let update = out
            .platform_output
            .accesskit_update
            .expect("accesskit update");
        let mut found = false;
        for (_, node) in &update.nodes {
            let label = node.label().unwrap_or("");
            let description = node.description().unwrap_or("");
            if label == "Go" && description == "Static tip" {
                found = true;
            }
        }
        assert!(found, "button node missing tooltip description");
    }

    #[test]
    fn segmented_control_click_updates_selection() {
        let ctx = egui::Context::default();
        let theme = ThemeColors::dark();
        let mut selected = 0usize;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 80.0),
            )),
            ..Default::default()
        };
        let mut click = None;
        let mut control_rect = egui::Rect::NOTHING;
        let mut out = ctx.run_ui(raw, |ui| {
            let resp = widgets::segmented_control(ui, &theme, &["One", "Two", "Three"], &mut selected);
            control_rect = resp.rect;
            if resp.changed() {
                click = Some(selected);
            }
        });
        out.textures_delta.clear();
        assert_eq!(click, None);
        // Click the middle segment.
        let click_pos = control_rect.center();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 80.0),
            )),
            time: Some(1.0),
            events: vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            let resp = widgets::segmented_control(ui, &theme, &["One", "Two", "Three"], &mut selected);
            if resp.changed() {
                click = Some(selected);
            }
        });
        out.textures_delta.clear();
        assert_eq!(selected, 1);
        assert_eq!(click, Some(1));
    }

    #[test]
    fn top_bar_draft_commit_cancel_switch_and_select_tab() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        let blank = state.doc.layers[0].pixels.clone();
        state.text_draft = Some(crate::state::TextDraft {
            x: 2.0,
            y: 2.0,
            text: "Hi".into(),
            color: [255, 0, 0, 255],
            focus_requested: false,
            dragging: None,
        });
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::CommitActiveDraft);
        assert!(app.state.text_draft.is_none());
        assert!(app.state.history.can_undo());
        assert_ne!(app.state.doc.layers[0].pixels, blank);

        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        let blank = state.doc.layers[0].pixels.clone();
        state.text_draft = Some(crate::state::TextDraft {
            x: 2.0,
            y: 2.0,
            text: "Hi".into(),
            color: [255, 255, 255, 255],
            focus_requested: false,
            dragging: None,
        });
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::CancelActiveDraft);
        assert!(app.state.text_draft.is_none());
        assert!(!app.state.history.can_undo());
        assert_eq!(app.state.doc.layers[0].pixels, blank);

        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.curve_draft = Some(crate::state::CurveDraft {
            start: (2.0, 2.0),
            end: (20.0, 20.0),
            control: (10.0, 2.0),
            stage: crate::state::CurveStage::AdjustingControl,
            dragging_control: false,
            color: [255, 0, 0, 255],
        });
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::CommitActiveDraft);
        assert!(app.state.curve_draft.is_none());
        assert!(app.state.history.can_undo());

        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.crop_draft = Some(crate::state::CropDraft {
            x: 2,
            y: 2,
            w: 8,
            h: 8,
            drag: None,
        });
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::CommitActiveDraft);
        assert!(app.state.crop_draft.is_none());
        assert_eq!((app.state.doc.width, app.state.doc.height), (8, 8));
        assert!(app.state.history.can_undo());

        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.crop_draft = Some(crate::state::CropDraft {
            x: 2,
            y: 2,
            w: 8,
            h: 8,
            drag: None,
        });
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::CancelActiveDraft);
        assert!(app.state.crop_draft.is_none());
        assert_eq!((app.state.doc.width, app.state.doc.height), (32, 32));
        assert!(!app.state.history.can_undo());

        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.tool = ToolKind::Text;
        state.text_draft = Some(crate::state::TextDraft {
            x: 2.0,
            y: 2.0,
            text: "Switch".into(),
            color: [255, 0, 0, 255],
            focus_requested: false,
            dragging: None,
        });
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::SwitchTool(ToolKind::Brush));
        assert_eq!(app.state.tool, ToolKind::Brush);
        assert!(app.state.text_draft.is_none());
        assert!(app.state.history.can_undo());

        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.tool = ToolKind::Text;
        state.text_draft = Some(crate::state::TextDraft {
            x: 2.0,
            y: 2.0,
            text: "  ".into(),
            color: [255, 255, 255, 255],
            focus_requested: false,
            dragging: None,
        });
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::SwitchTool(ToolKind::Brush));
        assert_eq!(app.state.tool, ToolKind::Brush);
        assert!(app.state.text_draft.is_none());
        assert!(!app.state.history.can_undo());

        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        let active = state.active_tab_id;
        let other = state.add_tab(Document::new(16, 16), false, false, false);
        state.text_draft = Some(crate::state::TextDraft {
            x: 2.0,
            y: 2.0,
            text: "Hi".into(),
            color: [255, 255, 255, 255],
            focus_requested: false,
            dragging: None,
        });
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::SelectTab(other));
        assert_eq!(app.state.active_tab_id, other);
        assert!(app.state.text_draft.is_none());

        app.state.active_tab_id = other;
        app.state.text_draft = Some(crate::state::TextDraft {
            x: 2.0,
            y: 2.0,
            text: "Same".into(),
            color: [255, 255, 255, 255],
            focus_requested: false,
            dragging: None,
        });
        app.handle_top_bar_action(&ctx, TopBarAction::SelectTab(other));
        assert_eq!(app.state.active_tab_id, other);
        assert!(app.state.text_draft.is_none());
        let _ = active;
    }

    #[test]
    fn invert_selection_locked_float_warns_and_keeps_selection() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].locked = true;
        state.selection = Some(Selection::Rect(0, 0, 4, 4));
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            [255, 0, 0, 255].repeat(4),
            0.0,
            0.0,
        ));
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::InvertSelection);
        assert!(matches!(
            app.state.selection,
            Some(Selection::Rect(0, 0, 4, 4))
        ));
        assert!(app.state.floating.is_some());
        assert_eq!(app.active_toast(), Some("Layer is locked"));

        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.selection = Some(Selection::Rect(0, 0, 4, 4));
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            [255, 0, 0, 255].repeat(4),
            0.0,
            0.0,
        ));
        assert!(canvas::CanvasViewState::invert_selection(&mut state));
        assert!(state.floating.is_none());
        assert!(state.history.can_undo());
        let inverted = state.selection.clone().expect("selection after invert");
        assert!(!inverted.contains_point(0.5, 0.5));
        assert!(!inverted.contains_point(3.5, 3.5));
        assert!(inverted.contains_point(10.5, 10.5));
        let again = Selection::invert(Some(&Selection::Rect(0, 0, 4, 4)), 16, 16)
            .expect("inverted selection");
        assert!(!again.contains_point(0.5, 0.5));
        assert!(again.contains_point(10.5, 10.5));

        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        let mut app = WoolyApp::new_for_test(state);
        app.handle_top_bar_action(&ctx, TopBarAction::InvertSelection);
        assert!(app.state.selection.is_some());
    }

    #[test]
    fn scale_image_noop_skips_history_and_invalidation() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        let mut app = WoolyApp::new_for_test(state);
        app.state.active_tab_needs_fit = false;
        app.canvas.uploaded_revision = 9;
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::ScaleImage {
                width: 16,
                height: 16,
                filter: ScaleFilter::Lanczos3,
            },
        );
        assert!(!app.state.history.can_undo());
        assert_eq!((app.state.doc.width, app.state.doc.height), (16, 16));
        assert_eq!(app.canvas.uploaded_revision, 9);
        assert!(!app.state.active_tab_needs_fit);

        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::ScaleImage {
                width: 8,
                height: 8,
                filter: ScaleFilter::Lanczos3,
            },
        );
        wait_transform_idle(&mut app, &ctx);
        assert_eq!((app.state.doc.width, app.state.doc.height), (8, 8));
        assert!(app.state.history.can_undo());
        assert!(app.state.active_tab_needs_fit);
        assert_eq!(app.canvas.uploaded_revision, u64::MAX);
    }

    #[test]
    fn scale_image_async_matches_sync_and_busy_state() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        for y in 0..32u32 {
            for x in 0..32u32 {
                let i = state.doc.layers[0].idx(x, y);
                state.doc.layers[0].pixels[i..i + 4].copy_from_slice(&[
                    (x * 7) as u8,
                    (y * 5) as u8,
                    ((x ^ y) * 3) as u8,
                    255,
                ]);
            }
        }
        state.selection = Some(Selection::Rect(2, 2, 8, 8));
        let before = state.doc.clone();
        let mut app = WoolyApp::new_for_test(state);
        app.state.active_tab_needs_fit = false;
        app.canvas.uploaded_revision = 9;
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        app.io.set_transform_gate(Some(Arc::clone(&gate)));
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::ScaleImage {
                width: 16,
                height: 16,
                filter: ScaleFilter::Lanczos3,
            },
        );
        assert!(app.pending_transform.is_some());
        assert_eq!((app.state.doc.width, app.state.doc.height), (32, 32));
        assert!(!app.state.history.can_undo());
        let px_before = app.state.doc.layers[0].pixel_premul(1, 1);
        app.handle_top_bar_action(&ctx, TopBarAction::FilterInvert);
        assert_eq!(app.state.doc.layers[0].pixel_premul(1, 1), px_before);
        app.handle_layers_action(LayersAction::ClearLayer(0));
        assert_eq!(app.state.doc.layers[0].pixel_premul(1, 1), px_before);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            max_texture_side: Some(16384),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw.clone(), |ui| app.show(ui));
        out.textures_delta.clear();
        let mut out = ctx.run_ui(raw, |ui| app.show(ui));
        out.textures_delta.clear();
        assert!(app.pending_transform.is_some());
        let texts = output_texts(&out);
        assert!(
            texts.iter().any(|t| t == "Scaling image…"),
            "busy overlay should be visible: {texts:?}"
        );
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        wait_transform_idle(&mut app, &ctx);
        app.io.set_transform_gate(None);
        assert!(app.pending_transform.is_none());
        assert_eq!((app.state.doc.width, app.state.doc.height), (16, 16));
        assert!(app.state.selection.is_none());
        assert!(app.state.active_tab_needs_fit);
        assert_eq!(app.canvas.uploaded_revision, u64::MAX);
        assert!(app.state.history.can_undo());
        assert!(app.state.modified);
        let mut reference = before.clone();
        reference.scale_image(16, 16, ScaleFilter::Lanczos3);
        assert_eq!(app.state.doc.width, reference.width);
        assert_eq!(app.state.doc.height, reference.height);
        for (live, expected) in app.state.doc.layers.iter().zip(&reference.layers) {
            assert_eq!(live.pixels, expected.pixels);
            assert_eq!((live.width, live.height), (expected.width, expected.height));
        }
        assert!(app.state.undo());
        assert_eq!((app.state.doc.width, app.state.doc.height), (32, 32));
        assert_eq!(app.state.doc.layers[0].pixels, before.layers[0].pixels);
    }

    #[test]
    fn resize_canvas_async_matches_sync_and_handles_noop() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(20, 16);
        state.doc.layers[0].pixels.fill_color([10, 20, 30, 255]);
        state.selection = Some(Selection::Rect(1, 1, 4, 4));
        state.bg = [200, 100, 50, 255];
        let before = state.doc.clone();
        let mut app = WoolyApp::new_for_test(state);
        app.state.active_tab_needs_fit = false;
        app.canvas.uploaded_revision = 5;
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        app.io.set_transform_gate(Some(Arc::clone(&gate)));
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::ResizeCanvas {
                width: 30,
                height: 24,
                anchor: ResizeAnchor::Center,
                fill: CanvasFillMode::White,
            },
        );
        assert!(app.pending_transform.is_some());
        assert_eq!((app.state.doc.width, app.state.doc.height), (20, 16));
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        wait_transform_idle(&mut app, &ctx);
        assert_eq!((app.state.doc.width, app.state.doc.height), (30, 24));
        assert!(app.state.selection.is_none());
        assert!(app.state.active_tab_needs_fit);
        assert_eq!(app.canvas.uploaded_revision, u64::MAX);
        assert!(app.state.history.can_undo());
        let mut reference = before.clone();
        crate::ui::dialogs::resize_document_with_anchor(
            &mut reference,
            30,
            24,
            ResizeAnchor::Center,
            CanvasFillMode::White,
            [200, 100, 50, 255],
        );
        for (live, expected) in app.state.doc.layers.iter().zip(&reference.layers) {
            assert_eq!(live.pixels, expected.pixels);
        }
        app.state.selection = Some(Selection::Rect(2, 2, 3, 3));
        app.state.active_tab_needs_fit = false;
        app.canvas.uploaded_revision = 7;
        let undo_before = app.state.history.can_undo();
        app.io.set_transform_gate(Some(Arc::new((
            std::sync::Mutex::new(true),
            std::sync::Condvar::new(),
        ))));
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::ResizeCanvas {
                width: 30,
                height: 24,
                anchor: ResizeAnchor::Center,
                fill: CanvasFillMode::White,
            },
        );
        wait_transform_idle(&mut app, &ctx);
        app.io.set_transform_gate(None);
        assert_eq!((app.state.doc.width, app.state.doc.height), (30, 24));
        assert!(matches!(
            app.state.selection,
            Some(Selection::Rect(2, 2, 3, 3))
        ));
        assert!(!app.state.active_tab_needs_fit);
        assert_eq!(app.canvas.uploaded_revision, 7);
        assert_eq!(app.state.history.can_undo(), undo_before);
    }

    #[test]
    fn oversize_paste_expand_async_places_float_after_resize() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.layers[0].pixels.fill_color([10, 20, 30, 255]);
        state.bg = [0, 0, 0, 255];
        let before = state.doc.clone();
        let mut app = WoolyApp::new_for_test(state);
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        app.io.set_transform_gate(Some(Arc::clone(&gate)));
        let premul = [255u8, 0, 0, 255].repeat(12 * 10);
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::OversizePasteApply {
                w: 12,
                h: 10,
                premul_data: premul,
                expand_canvas: true,
            },
        );
        assert!(app.pending_transform.is_some());
        assert_eq!((app.state.doc.width, app.state.doc.height), (8, 8));
        assert!(app.state.floating.is_none());
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        wait_transform_idle(&mut app, &ctx);
        app.io.set_transform_gate(None);
        assert_eq!((app.state.doc.width, app.state.doc.height), (12, 10));
        let floating = app.state.floating.as_ref().expect("pasted float");
        assert_eq!((floating.w, floating.h), (12, 10));
        assert_eq!(floating.data.len(), 12 * 10 * 4);
        assert!(app.state.history.can_undo());
        assert_eq!(app.state.tool, ToolKind::Move);
        let mut reference = before.clone();
        crate::ui::dialogs::resize_document_with_anchor(
            &mut reference,
            12,
            10,
            ResizeAnchor::TopLeft,
            CanvasFillMode::Transparent,
            [0, 0, 0, 255],
        );
        for (live, expected) in app.state.doc.layers.iter().zip(&reference.layers) {
            assert_eq!(live.pixels, expected.pixels);
        }
    }

    #[test]
    fn transform_result_discarded_when_document_changes() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        let before = state.doc.clone();
        let mut app = WoolyApp::new_for_test(state);
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        app.io.set_transform_gate(Some(Arc::clone(&gate)));
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::ScaleImage {
                width: 8,
                height: 8,
                filter: ScaleFilter::Nearest,
            },
        );
        assert!(app.pending_transform.is_some());
        app.state.document_visual_revision = app.state.document_visual_revision.wrapping_add(1);
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        wait_transform_idle(&mut app, &ctx);
        app.io.set_transform_gate(None);
        assert!(app.pending_transform.is_none());
        assert_eq!((app.state.doc.width, app.state.doc.height), (16, 16));
        assert!(!app.state.history.can_undo());
        assert_eq!(app.state.doc.layers[0].pixels, before.layers[0].pixels);
    }

    #[test]
    fn export_snapshot_defers_floating_commit_to_worker() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.layers[0].pixels.fill_color([0, 0, 0, 255]);
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            [255, 0, 0, 255].repeat(4),
            1.0,
            1.0,
        ));
        let tab_id = state.active_tab_id;
        let (doc, floating) = io::tab_doc_snapshot_for_io(&state, tab_id).unwrap();
        assert_eq!(doc.layers[0].pixel_premul(1, 1), [0, 0, 0, 255]);
        assert!(floating.is_some());
        let mut committed = doc.clone();
        io::commit_floating_snapshot(&mut committed, floating.as_ref());
        assert_eq!(committed.layers[0].pixel_premul(1, 1), [255, 0, 0, 255]);
        let mut app = WoolyApp::new_for_test(state);
        let root =
            std::env::temp_dir().join(format!("wooly_paint_export_float_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("out.png");
        app.spawn_export_for_tab(&ctx, tab_id, path.clone(), 90);
        assert_eq!(app.state.doc.layers[0].pixel_premul(1, 1), [0, 0, 0, 255]);
        assert!(app.state.floating.is_some());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut exported = false;
        while Instant::now() < deadline {
            for event in app.io.poll_events() {
                if let IoEvent::DocumentExported { path: p, result } = event {
                    assert!(result.is_ok(), "{result:?}");
                    assert_eq!(p, path);
                    exported = true;
                }
            }
            if exported {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(exported, "export did not complete");
        let loaded = Document::load_raster_image_with_notice(&path).unwrap().0;
        assert_eq!(loaded.layers[0].pixel_premul(1, 1), [255, 0, 0, 255]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_prompt_split_and_tab_helpers_match_flags() {
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let active = state.active_tab_id;
        let dirty = state.add_tab(Document::new(8, 8), true, false, false);
        let clean = state.add_tab(Document::new(8, 8), false, false, false);
        let floating = state.add_tab(Document::new(8, 8), false, false, false);
        state
            .tabs
            .iter_mut()
            .find(|s| s.id == floating)
            .unwrap()
            .inactive
            .as_mut()
            .unwrap()
            .floating = Some(FloatingSelection::new_pasted(1, 1, vec![255; 4], 0.0, 0.0));
        let (to_close, dirty_ids) = split_close_candidates(&state, state.tabs.iter());
        assert_eq!(to_close, vec![active, clean]);
        assert_eq!(dirty_ids, vec![dirty, floating]);
        let app = WoolyApp::new_for_test(state);
        assert_eq!(app.dirty_tab_ids(), vec![dirty, floating]);
    }


    fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
        crate::ui::canvas::alloc_counter::start();
        let result = f();
        let (allocs, bytes) = crate::ui::canvas::alloc_counter::stop();
        (result, allocs, bytes)
    }

    fn bench_app_4096() -> (egui::Context, WoolyApp) {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut state = AppState::new();
        state.doc = Document::new(4096, 4096);
        state.doc.layers[0].pixels.fill_color([200, 80, 60, 255]);
        state.doc.add_layer();
        state.doc.layers[1].pixels.fill_color([60, 120, 200, 160]);
        state.doc.add_layer();
        state.doc.layers[2].pixels.fill_color([250, 220, 40, 255]);
        state.doc.add_layer();
        state.doc.layers[3].pixels.fill_color([20, 20, 20, 255]);
        state.doc.active_layer = 1;
        state.bump_stack_revision();
        (ctx, WoolyApp::new_for_test(state))
    }

    fn run_bench_frame(ctx: &egui::Context, app: &mut WoolyApp) {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            max_texture_side: Some(16384),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| app.show(ui));
        out.textures_delta.clear();
    }

    #[test]
    #[ignore = "timing benchmark; run with --ignored --nocapture bench_"]
    fn bench_live_filter_preview_4096() {
        for (label, selection) in [
            ("rect", Some(Selection::Rect(1024, 1024, 512, 512))),
            ("full", None),
        ] {
            let (ctx, mut app) = bench_app_4096();
            app.state.selection = selection;
            run_bench_frame(&ctx, &mut app);
            run_bench_frame(&ctx, &mut app);
            app.handle_top_bar_action(&ctx, TopBarAction::FilterBrightnessContrast);
            let mut preview_ms = Vec::new();
            let mut preview_allocs = Vec::new();
            let mut frame_ms = Vec::new();
            let mut frame_allocs = Vec::new();
            let mut applied_ms = Vec::new();
            for tick in 1..=6 {
                let brightness = tick as f32 * 8.0;
                let rev_before = app.state.document_visual_revision;
                let preview_start = std::time::Instant::now();
                let ((), alloc_count, alloc_bytes) = measure_allocs(|| {
                    app.handle_dialog_outcome(
                        &ctx,
                        DialogOutcome::PreviewBrightnessContrast {
                            brightness,
                            contrast: 0.0,
                        },
                    );
                });
                let ui_ms = preview_start.elapsed().as_secs_f64() * 1000.0;
                preview_ms.push(ui_ms);
                preview_allocs.push((alloc_count, alloc_bytes));
                let ((), frame_alloc_count, frame_alloc_bytes) = measure_allocs(|| {
                    let start = std::time::Instant::now();
                    run_bench_frame(&ctx, &mut app);
                    frame_ms.push(start.elapsed().as_secs_f64() * 1000.0);
                });
                frame_allocs.push((frame_alloc_count, frame_alloc_bytes));
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    app.poll_live_filter_preview(&ctx);
                    if app.pending_live_filter.is_none() && app.live_filter_in_flight.is_none() {
                        break;
                    }
                    assert!(Instant::now() < deadline, "live filter preview timed out");
                    std::thread::sleep(Duration::from_millis(1));
                }
                let total_ms = preview_start.elapsed().as_secs_f64() * 1000.0;
                applied_ms.push(total_ms);
                let change = app.state.change_since(rev_before);
                println!(
                    "BENCH[{label}] tick {tick}: ui_call={ui_ms:.2}ms ui_allocs={} ui_mb={:.1} frame={:.2}ms frame_allocs={} frame_mb={:.1} applied={total_ms:.2}ms change={change:?} dirty={:?}",
                    alloc_count,
                    alloc_bytes as f64 / (1024.0 * 1024.0),
                    frame_ms.last().unwrap(),
                    frame_alloc_count,
                    frame_alloc_bytes as f64 / (1024.0 * 1024.0),
                    app.state.stroke_dirty_rect,
                );
            }
            let apply_start = std::time::Instant::now();
            let ((), apply_allocs, apply_bytes) = measure_allocs(|| {
                app.handle_dialog_outcome(
                    &ctx,
                    DialogOutcome::ApplyBrightnessContrast {
                        brightness: 48.0,
                        contrast: 0.0,
                    },
                );
            });
            let apply_ms = apply_start.elapsed().as_secs_f64() * 1000.0;
            run_bench_frame(&ctx, &mut app);
            preview_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
            frame_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
            applied_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let median_preview = preview_ms[preview_ms.len() / 2];
            let median_frame = frame_ms[frame_ms.len() / 2];
            let median_applied = applied_ms[applied_ms.len() / 2];
            let median_preview_alloc = preview_allocs[preview_allocs.len() / 2];
            let median_frame_alloc = frame_allocs[frame_allocs.len() / 2];
            println!(
                "BENCH[{label}] live_filter_preview_4096 median_ui_call_ms={median_preview:.2} median_ui_allocs={} median_ui_mb={:.1} median_frame_ms={median_frame:.2} median_frame_allocs={} median_applied_ms={median_applied:.2} apply_ms={apply_ms:.2} apply_allocs={apply_allocs} apply_mb={:.1}",
                median_preview_alloc.0,
                median_preview_alloc.1 as f64 / (1024.0 * 1024.0),
                median_frame_alloc.0,
                apply_bytes as f64 / (1024.0 * 1024.0),
            );
            if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
                if let Some(line) = status.lines().find(|l| l.starts_with("VmHWM:")) {
                    println!("BENCH[{label}] {line}");
                }
            }
        }
    }

    #[test]
    #[ignore = "timing benchmark; run with --ignored --nocapture bench_"]
    fn bench_transform_ui_4096() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut state = AppState::new();
        state.doc = Document::new(4096, 4096);
        let len = state.doc.layers[0].pixels.len();
        let mut raw = vec![0u8; len];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        state.doc.layers[0].pixels.copy_from_slice(&raw);
        drop(raw);
        let mut app = WoolyApp::new_for_test(state);
        run_bench_frame(&ctx, &mut app);
        let start = Instant::now();
        let ((), alloc_count, alloc_bytes) = measure_allocs(|| {
            app.handle_dialog_outcome(
                &ctx,
                DialogOutcome::ScaleImage {
                    width: 2048,
                    height: 2048,
                    filter: ScaleFilter::Lanczos3,
                },
            );
        });
        let ui_ms = start.elapsed().as_secs_f64() * 1000.0;
        let busy = app.pending_transform.is_some();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            app.poll_io(&ctx);
            if app.pending_transform.is_none() {
                break;
            }
            assert!(Instant::now() < deadline, "scale transform timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
        let total_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "BENCH transform_ui_4096 scale_lanczos3 ui_call_ms={ui_ms:.2} ui_allocs={alloc_count} ui_mb={:.1} busy={busy} total_ms={total_ms:.2} dims={}x{}",
            alloc_bytes as f64 / (1024.0 * 1024.0),
            app.state.doc.width,
            app.state.doc.height,
        );

        let mut state = AppState::new();
        state.doc = Document::new(4096, 4096);
        let len = state.doc.layers[0].pixels.len();
        let mut raw = vec![0u8; len];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(17).wrapping_add(3);
        }
        state.doc.layers[0].pixels.copy_from_slice(&raw);
        drop(raw);
        let mut app = WoolyApp::new_for_test(state);
        let start = Instant::now();
        let ((), alloc_count, alloc_bytes) = measure_allocs(|| {
            app.handle_dialog_outcome(
                &ctx,
                DialogOutcome::ResizeCanvas {
                    width: 4200,
                    height: 4200,
                    anchor: ResizeAnchor::Center,
                    fill: CanvasFillMode::Transparent,
                },
            );
        });
        let ui_ms = start.elapsed().as_secs_f64() * 1000.0;
        let busy = app.pending_transform.is_some();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            app.poll_io(&ctx);
            if app.pending_transform.is_none() {
                break;
            }
            assert!(Instant::now() < deadline, "resize transform timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
        let total_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "BENCH transform_ui_4096 resize_canvas_center ui_call_ms={ui_ms:.2} ui_allocs={alloc_count} ui_mb={:.1} busy={busy} total_ms={total_ms:.2} dims={}x{}",
            alloc_bytes as f64 / (1024.0 * 1024.0),
            app.state.doc.width,
            app.state.doc.height,
        );
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            if let Some(line) = status.lines().find(|l| l.starts_with("VmHWM:")) {
                println!("BENCH transform_ui_4096 {line}");
            }
        }
    }

    #[test]
    #[ignore = "timing benchmark; run with --ignored --nocapture bench_"]
    fn bench_export_floating_ui_4096() {
        let mut state = AppState::new();
        state.doc = Document::new(4096, 4096);
        state.doc.layers[0].pixels.fill_color([0, 0, 0, 255]);
        let fw = 2048i32;
        let fh = 2048i32;
        state.floating = Some(FloatingSelection::new_pasted(
            fw,
            fh,
            [255, 0, 0, 255].repeat((fw * fh) as usize),
            0.0,
            0.0,
        ));
        let tab_id = state.active_tab_id;
        let start = Instant::now();
        let old = clone_tab_doc_with_floating_committed(&state, tab_id).unwrap();
        let old_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(old.layers[0].pixel_premul(10, 10), [255, 0, 0, 255]);
        let start = Instant::now();
        let (mut doc, floating) = io::tab_doc_snapshot_for_io(&state, tab_id).unwrap();
        let snapshot_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(doc.layers[0].pixel_premul(10, 10), [0, 0, 0, 255]);
        assert!(floating.is_some());
        let start = Instant::now();
        io::commit_floating_snapshot(&mut doc, floating.as_ref());
        let worker_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(doc.layers[0].pixel_premul(10, 10), [255, 0, 0, 255]);
        println!(
            "BENCH export_floating_ui_4096 old_ui_commit_ms={old_ms:.2} new_ui_snapshot_ms={snapshot_ms:.2} worker_commit_ms={worker_ms:.2}"
        );
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            if let Some(line) = status.lines().find(|l| l.starts_with("VmHWM:")) {
                println!("BENCH export_floating_ui_4096 {line}");
            }
        }
    }

    #[test]
    #[ignore = "timing benchmark; run with --ignored --nocapture bench_"]
    fn bench_copy_merged_4096() {
        for (label, selection) in [
            ("none", None),
            ("rect", Some(Selection::Rect(1024, 1024, 512, 512))),
        ] {
            let (_ctx, mut app) = bench_app_4096();
            app.state.selection = selection;
            let mut ms = 0.0;
            let ((), alloc_count, alloc_bytes) = measure_allocs(|| {
                let start = std::time::Instant::now();
                app.handle_top_bar_action(&_ctx, TopBarAction::CopyMerged);
                ms = start.elapsed().as_secs_f64() * 1000.0;
            });
            println!(
                "BENCH copy_merged_4096[{label}] ms={ms:.2} allocs={alloc_count} alloc_mb={:.1} clipboard_mb={:.1}",
                alloc_bytes as f64 / (1024.0 * 1024.0),
                app.state
                    .clipboard
                    .as_ref()
                    .map(|image| image.2.len() as f64 / (1024.0 * 1024.0))
                    .unwrap_or(0.0),
            );
            app.state.clipboard = None;
        }
    }

    #[test]
    #[ignore = "timing benchmark; run with --ignored --nocapture bench_"]
    fn bench_clipboard_copy_paste_4096() {
        let _clipboard = lock_clipboard_tests();
        let (ctx, mut app) = bench_app_4096();
        app.state.selection = None;
        let start = std::time::Instant::now();
        let ((), alloc_count, alloc_bytes) = measure_allocs(|| app.copy());
        let copy_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "BENCH clipboard_copy_4096 ms={copy_ms:.2} allocs={alloc_count} alloc_mb={:.1} clipboard_mb={:.1}",
            alloc_bytes as f64 / (1024.0 * 1024.0),
            app.state
                .clipboard
                .as_ref()
                .map(|image| image.2.len() as f64 / (1024.0 * 1024.0))
                .unwrap_or(0.0),
        );

        let start = std::time::Instant::now();
        let ((), alloc_count, alloc_bytes) = measure_allocs(|| app.paste(&ctx));
        let paste_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "BENCH clipboard_paste_4096 ms={paste_ms:.2} allocs={alloc_count} alloc_mb={:.1}",
            alloc_bytes as f64 / (1024.0 * 1024.0),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.pending_paste.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
            app.poll_pending_paste();
        }
        assert!(app.pending_paste.is_none());
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            if let Some(line) = status.lines().find(|l| l.starts_with("VmHWM:")) {
                println!("BENCH clipboard_copy_paste_4096 {line}");
            }
        }
    }

    #[test]
    fn recover_tabs_decodes_async_with_loading_state_and_clears_dir() {
        let dir = test_recovery_dir();
        let _ = std::fs::remove_dir_all(&dir);
        let mut doc1 = Document::new(16, 16);
        doc1.layers[0].pixels.fill_color([200, 40, 40, 255]);
        let mut doc2 = Document::new(12, 10);
        doc2.layers[0].pixels.fill_color([40, 200, 40, 255]);
        for (tab_id, doc, title) in [(1u64, &doc1, "First"), (2, &doc2, "Second")] {
            let token = crate::recovery::recovery_token(&dir, tab_id);
            crate::recovery::write_recovery_entry_with_token(
                &dir,
                tab_id,
                doc,
                title.into(),
                token,
            )
            .unwrap();
        }
        let entries = crate::recovery::load_recovery_manifest(&dir);
        assert_eq!(entries.len(), 2);
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut app = WoolyApp::new_for_test(AppState::new());
        app.recovery_dir = dir.clone();
        app.pending_recovery = entries;
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        app.io.set_recovery_gate(Some(Arc::clone(&gate)));
        app.handle_dialog_outcome(&ctx, DialogOutcome::RecoverTabs);
        assert!(app.recovery_load.is_some());
        assert!(app.modal.is_none());
        assert!(app.pending_recovery.is_empty());
        assert!(app.is_busy());
        app.handle_top_bar_action(&ctx, TopBarAction::FilterInvert);
        assert_eq!(app.state.doc.layers[0].pixel_premul(0, 0), [255; 4]);
        app.request_quit(&ctx);
        assert!(!app.allow_close);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            max_texture_side: Some(16384),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw.clone(), |ui| app.show(ui));
        out.textures_delta.clear();
        let mut out = ctx.run_ui(raw, |ui| app.show(ui));
        out.textures_delta.clear();
        let texts = output_texts(&out);
        assert!(
            texts.iter().any(|t| t == "Recovering tabs… 0/2"),
            "loading overlay should be visible: {texts:?}"
        );
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let start = Instant::now();
        loop {
            app.poll_io(&ctx);
            if app.recovery_load.is_none() {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "recovery timed out"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        app.io.set_recovery_gate(None);
        assert_eq!(app.state.tabs.len(), 2);
        let mut colors: Vec<[u8; 4]> = app
            .state
            .tabs
            .iter()
            .map(|slot| {
                let doc = match slot.inactive.as_ref() {
                    Some(d) => &d.doc,
                    None => &app.state.doc,
                };
                doc.layers[0].pixel_premul(0, 0)
            })
            .collect();
        colors.sort_unstable();
        assert_eq!(colors, vec![[40, 200, 40, 255], [200, 40, 40, 255]]);
        assert!(app.modal.is_none());
        assert!(!app.is_busy());
        app.io.flush_recovery_maintenance();
        assert!(!dir.join("manifest.json").exists());
        assert!(!dir.exists() || std::fs::read_dir(&dir).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recover_tabs_reports_failed_entries_and_keeps_files() {
        let dir = test_recovery_dir();
        let _ = std::fs::remove_dir_all(&dir);
        let doc = Document::new(8, 8);
        for tab_id in [1u64, 2] {
            let token = crate::recovery::recovery_token(&dir, tab_id);
            crate::recovery::write_recovery_entry_with_token(
                &dir,
                tab_id,
                &doc,
                format!("Tab {tab_id}"),
                token,
            )
            .unwrap();
        }
        let entries = crate::recovery::load_recovery_manifest(&dir);
        std::fs::write(dir.join(&entries[1].file_name), b"not a zip").unwrap();
        let ctx = egui::Context::default();
        let mut app = WoolyApp::new_for_test(AppState::new());
        app.recovery_dir = dir.clone();
        app.pending_recovery = entries.clone();
        app.handle_dialog_outcome(&ctx, DialogOutcome::RecoverTabs);
        let start = Instant::now();
        loop {
            app.poll_io(&ctx);
            if app.recovery_load.is_none() {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "recovery timed out"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(app.state.tabs.len(), 1);
        assert_eq!(app.state.doc.width, 8);
        assert_eq!(app.pending_recovery.len(), 1);
        assert_eq!(app.pending_recovery[0].tab_id, entries[1].tab_id);
        match &app.modal {
            Some(ModalDialog::Alert { title, .. }) => {
                assert_eq!(title, "Could not recover tabs")
            }
            _ => panic!("expected recovery failure alert"),
        }
        assert!(dir.join("manifest.json").is_file());
        assert!(dir.join(&entries[1].file_name).is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recover_tabs_progress_and_stale_events() {
        let dir = test_recovery_dir();
        let _ = std::fs::remove_dir_all(&dir);
        let doc = Document::new(8, 8);
        for tab_id in [1u64, 2] {
            let token = crate::recovery::recovery_token(&dir, tab_id);
            crate::recovery::write_recovery_entry_with_token(
                &dir,
                tab_id,
                &doc,
                format!("Tab {tab_id}"),
                token,
            )
            .unwrap();
        }
        let entries = crate::recovery::load_recovery_manifest(&dir);
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut app = WoolyApp::new_for_test(AppState::new());
        app.recovery_dir = dir.clone();
        app.pending_recovery = entries.clone();
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        app.io.set_recovery_gate(Some(Arc::clone(&gate)));
        app.handle_dialog_outcome(&ctx, DialogOutcome::RecoverTabs);
        let seq = app.recovery_load.as_ref().unwrap().seq;
        app.io.push_test_event(IoEvent::RecoveredDocLoaded {
            seq: seq.wrapping_add(1),
            entry: entries[0].clone(),
            doc: Some(Document::new(4, 4)),
        });
        app.poll_io(&ctx);
        assert_eq!(app.recovery_load.as_ref().unwrap().loaded, 0);
        assert_eq!(app.state.tabs.len(), 1);
        let mut doc1 = Document::new(6, 6);
        doc1.layers[0].pixels.fill_color([10, 20, 30, 255]);
        app.io.push_test_event(IoEvent::RecoveredDocLoaded {
            seq,
            entry: entries[0].clone(),
            doc: Some(doc1),
        });
        app.poll_io(&ctx);
        assert_eq!(app.recovery_load.as_ref().unwrap().loaded, 1);
        assert_eq!(app.state.tabs.len(), 1);
        assert_eq!(app.state.doc.width, 6);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            max_texture_side: Some(16384),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw.clone(), |ui| app.show(ui));
        out.textures_delta.clear();
        let mut out = ctx.run_ui(raw, |ui| app.show(ui));
        out.textures_delta.clear();
        let texts = output_texts(&out);
        assert!(
            texts.iter().any(|t| t == "Recovering tabs… 1/2"),
            "progress overlay should show 1/2: {texts:?}"
        );
        app.io.push_test_event(IoEvent::RecoveredDocLoaded {
            seq,
            entry: entries[1].clone(),
            doc: None,
        });
        app.poll_io(&ctx);
        assert_eq!(app.recovery_load.as_ref().unwrap().loaded, 2);
        assert_eq!(app.recovery_load.as_ref().unwrap().failed.len(), 1);
        app.io.push_test_event(IoEvent::RecoverTabsDone { seq });
        app.poll_io(&ctx);
        assert!(app.recovery_load.is_none());
        assert_eq!(app.pending_recovery.len(), 1);
        assert_eq!(app.pending_recovery[0].tab_id, entries[1].tab_id);
        assert!(matches!(app.modal, Some(ModalDialog::Alert { .. })));
        assert!(dir.join("manifest.json").is_file());
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        std::thread::sleep(Duration::from_millis(50));
        app.poll_io(&ctx);
        app.io.set_recovery_gate(None);
        assert!(app.recovery_load.is_none());
        assert_eq!(app.state.tabs.len(), 1);
        assert_eq!(app.pending_recovery.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_tabs_now_batches_recovery_removal() {
        let dir = test_recovery_dir();
        let _ = std::fs::remove_dir_all(&dir);
        let mut state = AppState::new();
        let t1 = state.active_tab_id;
        let t2 = state.add_tab(Document::new(10, 10), false, false, false);
        let t3 = state.add_tab(Document::new(12, 12), false, false, false);
        let doc = Document::new(8, 8);
        for tab_id in [t1, t2, t3] {
            let token = crate::recovery::recovery_token(&dir, tab_id);
            crate::recovery::write_recovery_entry_with_token(
                &dir,
                tab_id,
                &doc,
                format!("Tab {tab_id}"),
                token,
            )
            .unwrap();
        }
        let stale: Vec<_> = [t1, t2, t3]
            .iter()
            .map(|&id| (id, crate::recovery::recovery_token(&dir, id)))
            .collect();
        let mut app = WoolyApp::new_for_test(state);
        app.recovery_dir = dir.clone();
        app.close_tabs_now(&[t2, t3]);
        assert_eq!(app.state.tab_ids(), vec![t1]);
        for (id, token) in &stale {
            let current = crate::recovery::recovery_token_is_current(&dir, *id, *token);
            if *id == t1 {
                assert!(current);
            } else {
                assert!(!current);
            }
        }
        app.io.flush_recovery_maintenance();
        let entries = crate::recovery::load_recovery_manifest(&dir);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].tab_id, t1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "timing benchmark; run with --ignored --nocapture bench_recover_tabs"]
    fn bench_recover_tabs_ui_4096() {
        let root = std::env::temp_dir().join(format!(
            "wooly_paint_bench_recover_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::env::set_var("XDG_CONFIG_HOME", &root);
        let dir = crate::recovery::recovery_dir();
        let mut doc = Document::new(4096, 4096);
        let len = doc.layers[0].pixels.len();
        let mut raw = vec![0u8; len];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        doc.layers[0].pixels.copy_from_slice(&raw);
        drop(raw);
        doc.add_layer();
        doc.layers[1].pixels.fill_color([40, 120, 200, 160]);
        for tab_id in [1u64, 2] {
            let token = crate::recovery::recovery_token(&dir, tab_id);
            crate::recovery::write_recovery_entry_with_token(
                &dir,
                tab_id,
                &doc,
                format!("Recovered {tab_id}"),
                token,
            )
            .unwrap();
        }
        drop(doc);
        let entries = crate::recovery::load_recovery_manifest(&dir);
        assert_eq!(entries.len(), 2);
        let ctx = egui::Context::default();
        let mut app = WoolyApp::new_for_test(AppState::new());
        app.recovery_dir = dir.clone();
        app.pending_recovery = entries;
        let start = Instant::now();
        app.handle_dialog_outcome(&ctx, DialogOutcome::RecoverTabs);
        let ui_ms = start.elapsed().as_secs_f64() * 1000.0;
        let deadline = start + Duration::from_secs(120);
        while app.state.tabs.len() < 2 && Instant::now() < deadline {
            app.poll_io(&ctx);
            std::thread::sleep(Duration::from_millis(1));
        }
        let total_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(app.state.tabs.len(), 2);
        println!("BENCH recover_tabs_ui_4096 entries=2 ui_ms={ui_ms:.2} total_ms={total_ms:.2}");
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            if let Some(line) = status.lines().find(|l| l.starts_with("VmHWM:")) {
                println!("BENCH recover_tabs_ui_4096 {line}");
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[ignore = "timing benchmark; run with --ignored --nocapture bench_recovery_remove_ui"]
    fn bench_recovery_remove_ui() {
        let base = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("wp-bench-recovery-ui-{}", std::process::id()));
        let dir = base.join("recovery");
        let _ = std::fs::remove_dir_all(&base);
        let doc = Document::new(64, 64);
        let write_entries = |dir: &std::path::Path| {
            for tab_id in 1..=8u64 {
                let token = crate::recovery::recovery_token(dir, tab_id);
                crate::recovery::write_recovery_entry_with_token(
                    dir,
                    tab_id,
                    &doc,
                    format!("Tab {tab_id}"),
                    token,
                )
                .unwrap();
            }
        };
        write_entries(&dir);
        let mut io = IoManager::new();
        let partial: Vec<u64> = (1..=4).collect();
        let t = Instant::now();
        io.remove_recovery_entries(&dir, &partial);
        let ui_ms = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        io.flush_recovery_maintenance();
        let worker_ms = t.elapsed().as_secs_f64() * 1000.0;
        let rest: Vec<u64> = (5..=8).collect();
        let t = Instant::now();
        io.remove_recovery_entries(&dir, &rest);
        let rest_ui_ms = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        io.flush_recovery_maintenance();
        let rest_worker_ms = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        io.remove_recovery_entries(&dir, &[999]);
        let noop_ui_ms = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        io.flush_recovery_maintenance();
        let noop_total_ms = t.elapsed().as_secs_f64() * 1000.0;
        write_entries(&dir);
        let t = Instant::now();
        io.clear_recovery_dir(&dir);
        let clear_ui_ms = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        io.flush_recovery_maintenance();
        let clear_total_ms = t.elapsed().as_secs_f64() * 1000.0;
        println!(
            "BENCH recovery_remove_ui partial4_ui_ms={ui_ms:.3} partial4_worker_ms={worker_ms:.3} rest4_ui_ms={rest_ui_ms:.3} rest4_worker_ms={rest_worker_ms:.3} noop_ui_ms={noop_ui_ms:.3} noop_total_ms={noop_total_ms:.3} clear_ui_ms={clear_ui_ms:.3} clear_total_ms={clear_total_ms:.3}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn paste_image_event_and_clipboard_events_work_in_shortcuts() {
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        let mut app = WoolyApp::new_for_test(state);
        let ctx = egui::Context::default();

        let img = egui::ColorImage::from_rgba_unmultiplied(
            [4, 3],
            &[255, 0, 0, 255].repeat(12),
        );
        let mut raw = egui::RawInput::default();
        raw.events
            .push(egui::Event::PasteImage(std::sync::Arc::new(img)));
        let mut out = ctx.run_ui(raw, |_| {
            app.handle_shortcuts(&ctx);
        });
        out.textures_delta.clear();
        let f = app.state.floating.as_ref().expect("floating paste");
        assert_eq!((f.w, f.h), (4, 3));
        assert_eq!(&f.data[0..4], &[255, 0, 0, 255]);

        let big = egui::ColorImage::from_rgba_unmultiplied(
            [32, 32],
            &[0, 255, 0, 255].repeat(32 * 32),
        );
        let mut raw_big = egui::RawInput::default();
        raw_big
            .events
            .push(egui::Event::PasteImage(std::sync::Arc::new(big)));
        let mut out_big = ctx.run_ui(raw_big, |_| {
            app.handle_shortcuts(&ctx);
        });
        out_big.textures_delta.clear();
        assert!(matches!(
            app.modal,
            Some(ModalDialog::OversizePaste { w: 32, h: 32, .. })
        ));
    }

    #[test]
    fn text_clipboard_shortcut_translator_emits_copy_and_cut_for_focused_widgets() {
        let ctx = egui::Context::default();
        let cmd = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key: egui::Key::C,
            physical_key: Some(egui::Key::C),
            pressed: true,
            repeat: false,
            modifiers: cmd,
        });
        raw.events.push(egui::Event::Key {
            key: egui::Key::X,
            physical_key: Some(egui::Key::X),
            pressed: true,
            repeat: false,
            modifiers: cmd,
        });
        let mut out = ctx.run_ui(raw, |_| {
            translate_text_clipboard_shortcuts(&ctx);
            ctx.input(|i| {
                assert!(i.events.iter().any(|e| matches!(e, egui::Event::Copy)));
                assert!(i.events.iter().any(|e| matches!(e, egui::Event::Cut)));
            });
        });
        out.textures_delta.clear();
    }

    #[test]
    fn switching_theme_invalidates_cached_hud_and_layers_galleys() {
        let mut state = AppState::new();
        state.doc = Document::new(800, 600);
        state.color_theme = ColorTheme::Dark;
        let mut app = WoolyApp::new_for_test(state);
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 640.0));
        let run_frame = |app: &mut WoolyApp| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| app.show(ui));
            out.textures_delta.clear();
        };

        // 1. Steady Dark frames populate HUD and layers caches.
        run_frame(&mut app);
        run_frame(&mut app);
        let dark_doc_id = egui::Id::unique(("hud_doc", true));
        let (epoch_dark_1, _, dark_galley_1) = ctx
            .data(|d| {
                d.get_temp::<(u64, (u32, u32), std::sync::Arc<egui::Galley>)>(dark_doc_id)
            })
            .expect("dark doc galley cached");

        // 2. Switch Dark -> Light (simulate mid-frame sync_theme, which used to
        //    poison the Light cache with Dark-atlas UVs).
        app.state.color_theme = ColorTheme::Light;
        app.theme_applied = false;
        run_frame(&mut app);
        run_frame(&mut app);
        let light_doc_id = egui::Id::unique(("hud_doc", false));
        let (epoch_light, _, light_galley) = ctx
            .data(|d| {
                d.get_temp::<(u64, (u32, u32), std::sync::Arc<egui::Galley>)>(light_doc_id)
            })
            .expect("light doc galley cached");
        assert!(
            epoch_light > epoch_dark_1,
            "font atlas epoch must bump after switching Dark -> Light"
        );
        let fresh_light = ctx.fonts_mut(|f| {
            f.layout_no_wrap(
                "800 × 600 px".to_owned(),
                egui::FontId::monospace(11.0),
                ThemeColors::light().text_secondary,
            )
        });
        assert_eq!(
            light_galley.rows[0].glyphs.len(),
            fresh_light.rows[0].glyphs.len()
        );
        for (cached_g, fresh_g) in light_galley.rows[0]
            .glyphs
            .iter()
            .zip(fresh_light.rows[0].glyphs.iter())
        {
            assert_eq!(
                cached_g.uv_rect, fresh_g.uv_rect,
                "cached Light galley UV rect must match rebuilt Light font atlas"
            );
        }

        // 3. Switch Light -> Dark via set_color_theme.
        app.set_color_theme(&ctx, ColorTheme::Dark);
        run_frame(&mut app);
        let (epoch_dark_2, _, dark_galley_2) = ctx
            .data(|d| {
                d.get_temp::<(u64, (u32, u32), std::sync::Arc<egui::Galley>)>(dark_doc_id)
            })
            .expect("rebuilt dark doc galley cached");
        assert!(
            epoch_dark_2 > epoch_light,
            "font atlas epoch must bump after switching Light -> Dark"
        );
        assert!(
            !std::sync::Arc::ptr_eq(&dark_galley_1, &dark_galley_2),
            "switching back to Dark must not reuse pre-reset galley"
        );
        let fresh_dark = ctx.fonts_mut(|f| {
            f.layout_no_wrap(
                "800 × 600 px".to_owned(),
                egui::FontId::monospace(11.0),
                ThemeColors::dark().text_secondary,
            )
        });
        for (cached_g, fresh_g) in dark_galley_2.rows[0]
            .glyphs
            .iter()
            .zip(fresh_dark.rows[0].glyphs.iter())
        {
            assert_eq!(
                cached_g.uv_rect, fresh_g.uv_rect,
                "rebuilt Dark galley UV rect must match rebuilt Dark font atlas"
            );
        }
    }

    #[test]
    fn ux_polish_zen_mode_shortcuts_tab_reorder_zoom_stops_and_new_doc_memory() {
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        let tab1 = state.active_tab_id;
        state.add_tab(Document::new(40, 40), false, false, true);
        let tab2 = state.active_tab_id;
        let mut app = WoolyApp::new_for_test(state);
        let ctx = egui::Context::default();
        app.canvas.last_viewport_rect =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0));

        // Tab reorder
        assert_eq!(app.state.tab_ids(), vec![tab1, tab2]);
        app.handle_top_bar_action(&ctx, TopBarAction::ReorderTab { from: tab2, to: tab1 });
        assert_eq!(app.state.tab_ids(), vec![tab2, tab1]);

        // Clean zoom stops
        app.state.zoom = 1.03;
        app.handle_top_bar_action(&ctx, TopBarAction::ZoomIn);
        assert!((app.state.zoom - 1.25).abs() < 1e-6);
        app.handle_top_bar_action(&ctx, TopBarAction::ZoomOut);
        assert!((app.state.zoom - 1.0).abs() < 1e-6);

        // Zen mode (Tab) remembers partial sidebar state
        app.sidebar_open = true;
        app.layers_open = false;
        app.toggle_zen_panels();
        assert!(!app.sidebar_open && !app.layers_open);
        app.toggle_zen_panels();
        assert!(app.sidebar_open && !app.layers_open);

        // Remember last New Document dimensions & fill mode for QuickNewTab
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::CreateNewDocument {
                width: 320,
                height: 240,
                fill: CanvasFillMode::Transparent,
            },
        );
        assert_eq!(app.state.last_new_doc_width, 320);
        assert_eq!(app.state.last_new_doc_height, 240);
        assert_eq!(app.state.last_new_doc_fill, 0);
        app.handle_top_bar_action(&ctx, TopBarAction::QuickNewTab);
        assert_eq!((app.state.doc.width, app.state.doc.height), (320, 240));
        assert_eq!(app.state.doc.layers[0].pixel_premul(0, 0)[3], 0);

        // New shortcuts: Ctrl+Shift+N (new layer), Ctrl+J (duplicate), ' (pixel grid)
        let layers_before = app.state.doc.layers.len();
        let grid_before = app.state.show_pixel_grid;
        let cmd_shift = egui::Modifiers {
            ctrl: true,
            command: true,
            shift: true,
            ..Default::default()
        };
        let cmd = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key: egui::Key::N,
            physical_key: Some(egui::Key::N),
            pressed: true,
            repeat: false,
            modifiers: cmd_shift,
        });
        raw.events.push(egui::Event::Key {
            key: egui::Key::J,
            physical_key: Some(egui::Key::J),
            pressed: true,
            repeat: false,
            modifiers: cmd,
        });
        raw.events.push(egui::Event::Key {
            key: egui::Key::Quote,
            physical_key: Some(egui::Key::Quote),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut out = ctx.run_ui(raw, |_| {
            app.handle_shortcuts(&ctx);
        });
        out.textures_delta.clear();
        assert_eq!(app.state.doc.layers.len(), layers_before + 2);
        assert_eq!(app.state.show_pixel_grid, !grid_before);
    }

    #[test]
    fn tab_key_toggles_zen_mode_reliably_across_frames_without_stealing_focus() {
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        let mut app = WoolyApp::new_for_test(state);
        let ctx = egui::Context::default();

        let run_frame = |app: &mut WoolyApp, events: Vec<egui::Event>| {
            let mut raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            };
            raw.events = events;
            let mut out = ctx.run_ui(raw, |ui| {
                app.show(ui);
            });
            out.textures_delta.clear();
        };

        let tab_event = |pressed: bool| egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: Some(egui::Key::Tab),
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };

        // Initial frame to populate widgets.
        run_frame(&mut app, vec![]);
        assert!(app.sidebar_open && app.layers_open);

        // Press Tab repeatedly across real UI frames: must toggle every time and never focus a widget.
        run_frame(&mut app, vec![tab_event(true)]);
        assert!(!app.sidebar_open && !app.layers_open, "1st Tab should hide panels");
        assert_eq!(ctx.memory(|m| m.focused()), None, "1st Tab must not leave a widget focused");

        // Key repeat Tab (pressed again while still held down) must neither flicker nor steal focus.
        run_frame(&mut app, vec![tab_event(true)]);
        assert!(!app.sidebar_open && !app.layers_open, "repeat Tab must not toggle");
        assert_eq!(ctx.memory(|m| m.focused()), None);

        // Release Tab, then press Tab again to restore panels.
        run_frame(&mut app, vec![tab_event(false)]);
        run_frame(&mut app, vec![tab_event(true)]);
        assert!(app.sidebar_open && app.layers_open, "2nd Tab should restore panels");
        assert_eq!(ctx.memory(|m| m.focused()), None, "2nd Tab must not leave a widget focused");
        run_frame(&mut app, vec![tab_event(false)]);

        // Single-key shortcuts (like ' for pixel grid) must still work immediately after Tab.
        let grid_before = app.state.show_pixel_grid;
        run_frame(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Quote,
                physical_key: Some(egui::Key::Quote),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(app.state.show_pixel_grid, !grid_before);

        // Even if a non-text widget holds focus, plain Tab should still toggle zen mode.
        let dummy_button_id = egui::Id::unique("non_text_focused_widget");
        ctx.memory_mut(|m| m.request_focus(dummy_button_id));
        run_frame(&mut app, vec![tab_event(true)]);
        assert!(!app.sidebar_open && !app.layers_open, "Tab must work when a non-text widget is focused");
        assert_eq!(ctx.memory(|m| m.focused()), None);
        run_frame(&mut app, vec![tab_event(false)]);

        // When a TextEdit is genuinely focused, Tab must NOT toggle zen mode.
        let mut buf = String::from("editing");
        let text_id = egui::Id::unique("zen_tab_text_edit");
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            },
            |ui| {
                let edit = ui.add(egui::TextEdit::singleline(&mut buf).id(text_id));
                edit.request_focus();
            },
        );
        out.textures_delta.clear();
        assert!(ctx.text_edit_focused());
        run_frame(&mut app, vec![tab_event(true)]);
        assert!(!app.sidebar_open && !app.layers_open, "Tab must not toggle while a TextEdit has focus");
    }

    #[test]
    fn qa_ux_polish_interactive_end_to_end() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        paint_sample(&mut state);
        state.brush_size = 1.0;
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);

        let set_mods = |h: &mut Harness<'_, WoolyApp>, modifiers: egui::Modifiers| {
            h.input_mut()
                .events
                .push(egui::Event::ModifiersChanged(modifiers));
        };
        let press_at =
            |h: &mut Harness<'_, WoolyApp>, pos: egui::Pos2, modifiers: egui::Modifiers| {
                h.input_mut().events.push(egui::Event::PointerMoved(pos));
                h.input_mut().events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers,
                });
            };
        let release_at =
            |h: &mut Harness<'_, WoolyApp>, pos: egui::Pos2, modifiers: egui::Modifiers| {
                h.input_mut().events.push(egui::Event::PointerMoved(pos));
                h.input_mut().events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers,
                });
            };
        let click_with_mods =
            |h: &mut Harness<'_, WoolyApp>, pos: egui::Pos2, modifiers: egui::Modifiers| {
                set_mods(h, modifiers);
                press_at(h, pos, modifiers);
                h.step();
                release_at(h, pos, modifiers);
                h.step();
            };

        let viewport = harness.state().canvas.last_viewport_rect;
        assert!(viewport.is_positive());
        let center = viewport.center();

        // 1. Space hold shows Grab cursor immediately, and drag pans with Grabbing.
        harness.hover_at(center);
        harness.key_down(egui::Key::Space);
        harness.step();
        assert_eq!(
            harness.output().platform_output.cursor_icon,
            egui::CursorIcon::Grab,
            "holding Space over canvas must show Grab cursor"
        );
        let pan_before = (harness.state().state.pan_x, harness.state().state.pan_y);
        press_at(&mut harness, center, egui::Modifiers::NONE);
        harness.step();
        harness.hover_at(center + egui::vec2(40.0, 20.0));
        harness.step();
        assert_eq!(
            harness.output().platform_output.cursor_icon,
            egui::CursorIcon::Grabbing,
            "Space+Drag must show Grabbing cursor"
        );
        release_at(
            &mut harness,
            center + egui::vec2(40.0, 20.0),
            egui::Modifiers::NONE,
        );
        harness.key_up(egui::Key::Space);
        harness.step();
        let pan_after = (harness.state().state.pan_x, harness.state().state.pan_y);
        assert!(
            (pan_after.0 - pan_before.0).abs() > 10.0,
            "Space+Drag should pan canvas"
        );

        // 2. Pinch-to-zoom (Event::Zoom) zooms smoothly toward pointer.
        let zoom_before = harness.state().state.zoom;
        harness.input_mut().events.push(egui::Event::Zoom(1.5));
        harness.hover_at(center);
        harness.step();
        assert!(
            harness.state().state.zoom > zoom_before * 1.4,
            "pinch zoom should increase zoom"
        );
        // Reset zoom to fit for predictable visual coordinates.
        let ctx_clone = harness.ctx.clone();
        harness
            .state_mut()
            .handle_top_bar_action(&ctx_clone, TopBarAction::ZoomFit);
        harness.run_steps(2);

        // 3. Ctrl+Alt+Drag resizes brush smoothly even from 1 px and renders live size badge.
        let ctrl_alt = egui::Modifiers {
            ctrl: true,
            command: true,
            alt: true,
            ..Default::default()
        };
        set_mods(&mut harness, ctrl_alt);
        press_at(&mut harness, center, ctrl_alt);
        harness.step();
        harness.hover_at(center + egui::vec2(90.0, 0.0));
        harness.step();
        assert!(
            harness.state().state.brush_size >= 4.0,
            "Ctrl+Alt+Drag right from 1px should resize smoothly, got {}",
            harness.state().state.brush_size
        );
        assert_eq!(
            harness.output().platform_output.cursor_icon,
            egui::CursorIcon::ResizeHorizontal
        );
        let resize_shot = harness.render().expect("render brush resize drag");
        assert_frame(&resize_shot);
        save_png(&resize_shot, "wooly_qa_brush_resize.png");
        release_at(&mut harness, center + egui::vec2(90.0, 0.0), ctrl_alt);
        set_mods(&mut harness, egui::Modifiers::NONE);
        harness.step();

        // 4. Alt-hold Eyedropper loupe over painted canvas + floating toast visual check.
        harness.state_mut().show_toast("Copied merged");
        set_mods(&mut harness, egui::Modifiers::ALT);
        harness.hover_at(center);
        harness.run_steps(2);
        let loupe_toast_shot = harness.render().expect("render eyedropper loupe + toast");
        assert_frame(&loupe_toast_shot);
        save_png(&loupe_toast_shot, "wooly_qa_loupe_toast.png");
        set_mods(&mut harness, egui::Modifiers::NONE);
        harness.step();

        // 5. Idle tool hints (Hand, Move, Crop).
        for tool in [ToolKind::Hand, ToolKind::Move, ToolKind::Crop] {
            harness.state_mut().state.tool = tool;
            harness.run_steps(2);
        }
        let crop_hint_shot = harness.render().expect("render crop hint");
        assert_frame(&crop_hint_shot);
        save_png(&crop_hint_shot, "wooly_qa_crop_hint.png");
        harness.state_mut().state.tool = ToolKind::Brush;

        // 6. Drag-and-drop overlay when hovering a file.
        harness.input_mut().hovered_files.push(egui::HoveredFile {
            path: Some(std::path::PathBuf::from("/tmp/sample.png")),
            mime: "image/png".to_owned(),
        });
        harness.step();
        let drop_shot = harness.render().expect("render drop overlay");
        assert_frame(&drop_shot);
        save_png(&drop_shot, "wooly_qa_drop_overlay.png");
        harness.input_mut().hovered_files.clear();
        harness.step();

        // 7. Live filter dialog positioned left of Layers panel + Original hold-to-compare.
        let ctx_clone = harness.ctx.clone();
        harness
            .state_mut()
            .handle_top_bar_action(&ctx_clone, TopBarAction::FilterBrightnessContrast);
        if let Some(ModalDialog::BrightnessContrast { brightness, .. }) =
            harness.state_mut().modal.as_mut()
        {
            *brightness = 50.0;
        }
        harness.run_steps(3);
        for _ in 0..40 {
            if harness.state().live_filter_preview_applied {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            harness.step();
        }
        assert!(harness.state().live_filter_preview_applied);
        let filter_shot = harness.render().expect("render live filter dialog");
        assert_frame(&filter_shot);
        save_png(&filter_shot, "wooly_qa_live_filter.png");

        let active_idx = harness.state().state.doc.active_layer;
        let preview_px = harness.state().state.doc.layers[active_idx].pixels.clone();
        let before_px = harness
            .state()
            .state
            .live_filter_backup
            .as_ref()
            .unwrap()
            .before
            .clone();
        assert_ne!(preview_px, before_px, "preview must differ from original");
        let orig_center = harness.get_by_label("Original").rect().center();
        press_at(&mut harness, orig_center, egui::Modifiers::NONE);
        harness.run_steps(2);
        assert!(harness.state().live_filter_comparing);
        assert_eq!(
            harness.state().state.doc.layers[active_idx].pixels, before_px,
            "holding Original must show before pixels"
        );
        release_at(&mut harness, orig_center, egui::Modifiers::NONE);
        harness.run_steps(2);
        assert!(!harness.state().live_filter_comparing);
        assert_eq!(
            harness.state().state.doc.layers[active_idx].pixels, preview_px,
            "releasing Original must restore preview pixels"
        );
        let cancel_center = harness.get_by_label("Cancel").rect().center();
        pointer_click(&mut harness, cancel_center);
        harness.run_steps(2);
        assert!(harness.state().modal.is_none());
        assert_eq!(harness.state().state.doc.layers[active_idx].pixels, before_px);

        // 8. Keybinds dialog -> "All Shortcuts" tab renders cleanly.
        let ctx_clone = harness.ctx.clone();
        harness
            .state_mut()
            .handle_top_bar_action(&ctx_clone, TopBarAction::Keybinds);
        harness.run_steps(4);
        let all_shortcuts_center = harness.get_by_label("All Shortcuts").rect().center();
        pointer_click(&mut harness, all_shortcuts_center);
        harness.run_steps(3);
        // Verify All Shortcuts content is actually rendered and visible.
        let _ = harness.get_by_label("Canvas & navigation");
        let _ = harness.get_by_label("Toggle sidebars (Zen)");
        let shortcuts_shot = harness.render().expect("render all shortcuts tab");
        assert_frame(&shortcuts_shot);
        save_png(&shortcuts_shot, "wooly_qa_all_shortcuts.png");
        let close_center = harness.get_by_label("Cancel").rect().center();
        pointer_click(&mut harness, close_center);
        harness.run_steps(2);
        assert!(harness.state().modal.is_none());

        // 9. Alt+Click layer eye solo/unsolo + fallback reveal-all when manually soloed.
        assert_eq!(harness.state().state.doc.layers.len(), 2);
        assert!(harness.state().state.doc.layers[0].visible);
        assert!(harness.state().state.doc.layers[1].visible);
        let layers_rect = panel_outer_rect(&harness, "layers");
        assert!(layers_rect.is_positive());
        let layer2_row_y = harness
            .get_all_by_label("Layer 2")
            .find(|n| layers_rect.contains(n.rect().center()))
            .expect("Layer 2 row in layers panel")
            .rect()
            .center()
            .y;
        let eye_pos = egui::pos2(layers_rect.left() + 26.0, layer2_row_y);
        click_with_mods(&mut harness, eye_pos, egui::Modifiers::ALT);
        set_mods(&mut harness, egui::Modifiers::NONE);
        harness.step();
        assert!(
            !harness.state().state.doc.layers[0].visible
                && harness.state().state.doc.layers[1].visible,
            "Alt+Click eye should solo Layer 2"
        );
        click_with_mods(&mut harness, eye_pos, egui::Modifiers::ALT);
        set_mods(&mut harness, egui::Modifiers::NONE);
        harness.step();
        assert!(
            harness.state().state.doc.layers[0].visible
                && harness.state().state.doc.layers[1].visible,
            "2nd Alt+Click eye should restore previous visibility"
        );
        // Manually solo Layer 2 (without solo_restore), then Alt+Click must reveal all layers.
        harness.state_mut().state.doc.layers[0].visible = false;
        harness.run_steps(1);
        click_with_mods(&mut harness, eye_pos, egui::Modifiers::ALT);
        set_mods(&mut harness, egui::Modifiers::NONE);
        harness.step();
        assert!(
            harness.state().state.doc.layers[0].visible
                && harness.state().state.doc.layers[1].visible,
            "Alt+Click on already-soloed layer without saved restore should reveal all layers"
        );

        // 10. Double-click empty area of Layers panel adds a new layer.
        // Note: egui_kittest defaults to step_dt=0.25s and max_double_click_delay=0.3s,
        // so send click 1 and click 2 one step (0.25s) apart.
        let empty_pos = egui::pos2(layers_rect.center().x, layers_rect.bottom() - 80.0);
        press_at(&mut harness, empty_pos, egui::Modifiers::NONE);
        release_at(&mut harness, empty_pos, egui::Modifiers::NONE);
        harness.step();
        press_at(&mut harness, empty_pos, egui::Modifiers::NONE);
        release_at(&mut harness, empty_pos, egui::Modifiers::NONE);
        harness.run_steps(2);
        assert_eq!(
            harness.state().state.doc.layers.len(),
            3,
            "double-clicking empty layers area should add a layer"
        );

        // 11. Live Dark -> Light -> Dark theme toggle renders crisply with zero corruption.
        let ctx_clone = harness.ctx.clone();
        harness
            .state_mut()
            .set_color_theme(&ctx_clone, ColorTheme::Light);
        harness.run_steps(3);
        let light_after_switch = harness.render().expect("render after Dark->Light");
        assert_frame(&light_after_switch);
        save_png(&light_after_switch, "wooly_qa_switched_light.png");
        harness
            .state_mut()
            .set_color_theme(&ctx_clone, ColorTheme::Dark);
        harness.run_steps(3);
        let dark_after_switch = harness.render().expect("render after Light->Dark");
        assert_frame(&dark_after_switch);
        save_png(&dark_after_switch, "wooly_qa_switched_dark.png");
    }

    #[test]
    fn qa_gradient_live_preview_updates_while_dragging() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        state.doc = Document::new(320, 240);
        state.doc.layers[0].pixels.fill_color([255, 255, 255, 255]);
        state.tool = ToolKind::Gradient;
        state.gradient_kind = crate::tools::GradientKind::Linear;
        state.gradient_mode = crate::tools::GradientColorMode::FgToBg;
        state.fg = [235, 65, 50, 255];
        state.bg = [40, 110, 240, 255];
        state.active_tab_needs_fit = true;

        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);

        let before_shot = harness.render().expect("render before gradient");
        let p_start = canvas_doc_to_screen(harness.state(), 40.0, 120.0);
        let p_mid = canvas_doc_to_screen(harness.state(), 160.0, 120.0);
        let p_end = canvas_doc_to_screen(harness.state(), 280.0, 120.0);
        let sample_px = canvas_doc_to_screen(harness.state(), 200.0, 60.0);

        // Press and hold LMB at p_start without dragging yet: canvas must NOT flash solid FG.
        harness.input_mut().events.push(egui::Event::PointerMoved(p_start));
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: p_start,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
        let sx = sample_px.x.round() as u32;
        let sy = sample_px.y.round() as u32;
        let px_before = before_shot.get_pixel(sx, sy).0;
        let press_shot = harness.render().expect("render gradient initial press");
        assert_eq!(
            press_shot.get_pixel(sx, sy).0,
            px_before,
            "initial gradient press before dragging must not flash the canvas solid FG"
        );

        // Now drag to p_mid while holding LMB.
        harness.hover_at(p_mid);
        harness.run_steps(2);

        // Document must still be untouched while LMB is held, yet rendered frame shows live gradient!
        assert_eq!(
            harness.state().state.doc.layers[0].pixel_premul(200, 120),
            [255, 255, 255, 255],
            "holding LMB must not commit gradient to document yet"
        );
        let mid_shot = harness.render().expect("render linear gradient mid drag");
        assert_frame(&mid_shot);
        save_png(&mid_shot, "wooly_qa_gradient_linear_a.png");
        let px_mid = mid_shot.get_pixel(sx, sy).0;
        assert_ne!(px_mid, px_before, "live gradient preview must visibly paint canvas");
        assert!(
            px_mid[2] > px_mid[0] + 100,
            "at x=200 past p_mid=160, linear gradient preview should be blue-dominant, got {px_mid:?}"
        );

        // Continue dragging to p_end while still holding LMB: x=200 should shift from pure blue toward red/purple!
        harness.hover_at(p_end);
        harness.run_steps(2);
        let end_shot = harness.render().expect("render linear gradient end drag");
        assert_frame(&end_shot);
        save_png(&end_shot, "wooly_qa_gradient_linear_b.png");
        let px_end = end_shot.get_pixel(sx, sy).0;
        assert!(
            px_end[0] > px_mid[0] + 40,
            "moving gradient endpoint must update preview live (mid={px_mid:?}, end={px_end:?})"
        );

        // Release LMB to commit gradient.
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: p_end,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(2);
        assert!(harness.state().state.shape_drag_preview.is_none());
        assert_ne!(
            harness.state().state.doc.layers[0].pixel_premul(200, 120),
            [255, 255, 255, 255],
            "releasing LMB must commit gradient"
        );

        // Radial gradient live preview check.
        harness.state_mut().state.gradient_kind = crate::tools::GradientKind::Radial;
        harness.state_mut().state.fg = [255, 220, 40, 255];
        harness.state_mut().state.bg = [20, 30, 90, 255];
        let r_center = canvas_doc_to_screen(harness.state(), 160.0, 120.0);
        let r_edge = canvas_doc_to_screen(harness.state(), 260.0, 120.0);
        harness.input_mut().events.push(egui::Event::PointerMoved(r_center));
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: r_center,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
        harness.hover_at(r_edge);
        harness.run_steps(2);
        let radial_shot = harness.render().expect("render radial gradient drag");
        assert_frame(&radial_shot);
        save_png(&radial_shot, "wooly_qa_gradient_radial.png");
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: r_edge,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(2);
    }

    #[test]
    fn qa_levels_curves_and_compact_resize_dialogs() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        paint_sample(&mut state);
        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);

        // 1. Levels dialog with histogram + Auto levels + live preview + Apply.
        let ctx_clone = harness.ctx.clone();
        harness
            .state_mut()
            .handle_top_bar_action(&ctx_clone, TopBarAction::FilterLevels);
        harness.run_steps(3);
        let auto_pos = harness.get_by_label("Auto").rect().center();
        pointer_click(&mut harness, auto_pos);
        for _ in 0..30 {
            if harness.state().live_filter_preview_applied {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            harness.step();
        }
        let levels_shot = harness.render().expect("render Levels dialog");
        assert_frame(&levels_shot);
        save_png(&levels_shot, "wooly_qa_levels.png");
        let cancel_pos = harness.get_by_label("Cancel").rect().center();
        pointer_click(&mut harness, cancel_pos);
        harness.run_steps(2);
        assert!(harness.state().modal.is_none());

        // 2. Curves dialog with histogram + S-Curve preset + live preview + Apply.
        let ctx_clone = harness.ctx.clone();
        harness
            .state_mut()
            .handle_top_bar_action(&ctx_clone, TopBarAction::FilterCurves);
        harness.run_steps(3);
        let s_curve_pos = harness.get_by_label("S-Curve").rect().center();
        pointer_click(&mut harness, s_curve_pos);
        for _ in 0..30 {
            if harness.state().live_filter_preview_applied {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            harness.step();
        }
        assert!(harness.state().live_filter_preview_applied);
        let curves_shot = harness.render().expect("render Curves dialog");
        assert_frame(&curves_shot);
        save_png(&curves_shot, "wooly_qa_curves.png");
        let apply_pos = harness.get_by_label("Apply").rect().center();
        pointer_click(&mut harness, apply_pos);
        harness.run_steps(2);
        assert!(harness.state().modal.is_none());
        assert!(harness.state().state.history.can_undo());

        // 3. Compact Resize Canvas dialog + Presets dropdown (1080p preset).
        let ctx_clone = harness.ctx.clone();
        harness
            .state_mut()
            .handle_top_bar_action(&ctx_clone, TopBarAction::ResizeCanvas);
        harness.run_steps(3);
        let resize_shot = harness.render().expect("render compact Resize Canvas");
        assert_frame(&resize_shot);
        save_png(&resize_shot, "wooly_qa_resize_compact.png");
        let presets_pos = harness.get_by_value("Presets").rect().center();
        pointer_click(&mut harness, presets_pos);
        harness.run_steps(2);
        let presets_open_shot = harness.render().expect("render Resize Canvas presets open");
        assert_frame(&presets_open_shot);
        save_png(&presets_open_shot, "wooly_qa_resize_presets_open.png");
        let p1080_pos = harness
            .get_by_label("1920 × 1080  (1080p)")
            .rect()
            .center();
        pointer_click(&mut harness, p1080_pos);
        harness.run_steps(2);
        match harness.state().modal {
            Some(ModalDialog::ResizeCanvas { width, height, .. }) => {
                assert_eq!((width, height), (1920, 1080));
            }
            _ => panic!("expected ResizeCanvas modal with 1920x1080 preset"),
        }
        let cancel_pos = harness.get_by_label("Cancel").rect().center();
        pointer_click(&mut harness, cancel_pos);
        harness.run_steps(2);

        // 4. Compact Export Image dialog with PSD option.
        let ctx_clone = harness.ctx.clone();
        harness
            .state_mut()
            .handle_top_bar_action(&ctx_clone, TopBarAction::Export);
        harness.run_steps(3);
        let psd_pos = harness.get_by_label("PSD").rect().center();
        pointer_click(&mut harness, psd_pos);
        harness.run_steps(2);
        let export_shot = harness.render().expect("render Export dialog with PSD");
        assert_frame(&export_shot);
        save_png(&export_shot, "wooly_qa_export_psd.png");
        let cancel_pos = harness.get_by_label("Cancel").rect().center();
        pointer_click(&mut harness, cancel_pos);
        harness.run_steps(2);
    }

    #[test]
    fn update_check_done_handles_manual_update_available() {
        let ctx = egui::Context::default();
        let make_manual = || UpdateCheckResult::ManualUpdateAvailable {
            version: updater::Version::new(3, 1, 0),
            tag_name: "v3.1.0".into(),
            release_page_url: "https://github.com/Ldcracknell/wooly-paint/releases/tag/v3.1.0"
                .into(),
        };

        // Silent launch check opens ManualAvailable when no modal is open.
        let mut app = WoolyApp::new_for_test(AppState::new());
        app.io.push_test_event(IoEvent::UpdateCheckDone {
            result: Ok(make_manual()),
            silent: true,
        });
        app.poll_io(&ctx);
        match &app.modal {
            Some(ModalDialog::Update(UpdateDialogState::ManualAvailable {
                version,
                tag_name,
                release_page_url,
            })) => {
                assert_eq!(version, "3.1.0");
                assert_eq!(tag_name, "v3.1.0");
                assert_eq!(
                    release_page_url,
                    "https://github.com/Ldcracknell/wooly-paint/releases/tag/v3.1.0"
                );
            }
            other => panic!("expected ManualAvailable modal, got {:?}", other.is_some()),
        }

        // Silent launch check does not clobber an already open modal.
        let mut app = WoolyApp::new_for_test(AppState::new());
        app.modal = Some(ModalDialog::Alert {
            title: "Existing".into(),
            message: "Keep me".into(),
        });
        app.io.push_test_event(IoEvent::UpdateCheckDone {
            result: Ok(make_manual()),
            silent: true,
        });
        app.poll_io(&ctx);
        assert!(matches!(app.modal, Some(ModalDialog::Alert { .. })));

        // Manual check replaces Checking modal with ManualAvailable.
        let mut app = WoolyApp::new_for_test(AppState::new());
        app.modal = Some(ModalDialog::Update(UpdateDialogState::Checking));
        app.io.push_test_event(IoEvent::UpdateCheckDone {
            result: Ok(make_manual()),
            silent: false,
        });
        app.poll_io(&ctx);
        assert!(matches!(
            app.modal,
            Some(ModalDialog::Update(UpdateDialogState::ManualAvailable { .. }))
        ));
    }

    #[test]
    fn disables_ui_zoom_with_keyboard_and_syncs_window_title() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut app = WoolyApp::new_for_test(AppState::new());
        assert!(ctx.options(|o| o.zoom_with_keyboard));

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 700.0));
        let run_frame = |app: &mut WoolyApp| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| app.show(ui),
            );
            out.textures_delta.clear();
            out.viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.commands.clone())
                .unwrap_or_default()
        };

        let cmds = run_frame(&mut app);
        assert!(!ctx.options(|o| o.zoom_with_keyboard));
        assert_eq!(app.last_window_title, "Untitled — Wooly Paint");
        assert!(cmds.iter().any(|c| matches!(
            c,
            egui::ViewportCommand::Title(t) if t == "Untitled — Wooly Paint"
        )));

        // Unchanged title does not resend ViewportCommand::Title.
        let cmds_same = run_frame(&mut app);
        assert!(!cmds_same
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::Title(_))));

        // Dirty tab prefixes bullet.
        app.state.modified = true;
        let cmds_dirty = run_frame(&mut app);
        assert_eq!(app.last_window_title, "• Untitled — Wooly Paint");
        assert!(cmds_dirty.iter().any(|c| matches!(
            c,
            egui::ViewportCommand::Title(t) if t == "• Untitled — Wooly Paint"
        )));

        // Saved path updates display name without bullet.
        let active = app.state.active_tab_id;
        app.state
            .set_tab_saved(active, Some(PathBuf::from("/tmp/art.png")));
        let cmds_saved = run_frame(&mut app);
        assert_eq!(app.last_window_title, "art.png — Wooly Paint");
        assert!(cmds_saved.iter().any(|c| matches!(
            c,
            egui::ViewportCommand::Title(t) if t == "art.png — Wooly Paint"
        )));
    }

    #[test]
    fn update_downloading_blocks_window_close_and_quit_until_finished() {
        let ctx = egui::Context::default();
        let mut app = WoolyApp::new_for_test(AppState::new());
        app.modal = Some(ModalDialog::Update(UpdateDialogState::Downloading {
            version: "9.9.9".into(),
        }));

        // OS close request is cancelled with toast.
        let mut raw = egui::RawInput::default();
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        let mut out = ctx.run_ui(raw, |_| {
            app.handle_window_close(&ctx);
        });
        out.textures_delta.clear();
        let cmds = out
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|v| v.commands.clone())
            .unwrap_or_default();
        assert!(cmds
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::CancelClose)));
        assert!(!app.allow_close);
        assert_eq!(app.active_toast(), Some("Update download in progress."));

        // Explicit quit request is also blocked.
        app.toast.clear();
        app.request_quit(&ctx);
        assert!(!app.allow_close);
        assert_eq!(app.active_toast(), Some("Update download in progress."));

        // Once the update finishes applying, relaunch quit succeeds cleanly.
        app.io.push_test_event(IoEvent::UpdateApplyDone(Ok(
            UpdateApplyResult::ExitForWindowsReplace,
        )));
        app.poll_io(&ctx);
        assert!(app.modal.is_none());
        assert!(app.allow_close);
    }

    #[test]
    fn download_update_blocked_while_pending_recovery_exists() {
        let ctx = egui::Context::default();
        let mut app = WoolyApp::new_for_test(AppState::new());
        app.pending_recovery.push(RecoveryEntry {
            tab_id: 1,
            file_name: "tab_1.ora".into(),
            original_path: None,
            title: "Recovered".into(),
            session_id: 1,
        });
        let info = crate::updater::UpdateInfo {
            version: updater::Version::new(9, 9, 9),
            tag_name: "v9.9.9".into(),
            release_page_url: "https://example.com".into(),
            download_url: "https://example.com/pkg.tar.gz".into(),
            asset_name: "pkg.tar.gz".into(),
            checksum_url: Some("https://example.com/SHA256SUMS.txt".into()),
        };

        app.handle_dialog_outcome(&ctx, DialogOutcome::DownloadUpdate(info));
        assert!(!app.is_update_downloading());
        assert!(app.pending_update.is_none());
        assert!(matches!(app.modal, Some(ModalDialog::CrashRecovery { .. })));
        assert_eq!(
            app.active_toast(),
            Some("Resolve crash recovery before updating.")
        );
    }

    #[test]
    fn close_others_and_close_tabs_to_right_preserve_clean_tabs_on_cancel_and_close_after_dirty() {
        let ctx = egui::Context::default();

        // CloseOthers: [t1 (keep), t2 (clean), t3 (dirty)]
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let t1 = state.active_tab_id;
        let t2 = state.add_tab(Document::new(8, 8), false, false, false);
        let t3 = state.add_tab(Document::new(8, 8), true, false, false);
        let mut app = WoolyApp::new_for_test(state);

        app.request_close_others(t1);
        assert_eq!(app.state.tab_ids(), vec![t1, t2, t3]);
        assert_eq!(app.pending_clean_close, vec![t2]);
        assert!(matches!(app.modal, Some(ModalDialog::UnsavedChanges { .. })));

        // Cancel preserves clean tab t2 and clears pending_clean_close.
        app.handle_dialog_outcome(&ctx, DialogOutcome::Closed);
        assert_eq!(app.state.tab_ids(), vec![t1, t2, t3]);
        assert!(app.pending_clean_close.is_empty());
        assert!(app.modal.is_none());

        // Resolving dirty tab t3 closes both t3 and deferred clean tab t2.
        app.request_close_others(t1);
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::UnsavedDiscard {
                tab_id: t3,
                remaining_queue: Vec::new(),
                quit_after: false,
            },
        );
        assert_eq!(app.state.tab_ids(), vec![t1]);
        assert!(app.pending_clean_close.is_empty());
        assert!(app.modal.is_none());

        // CloseTabsToRight: [a1 (anchor), a2 (clean), a3 (dirty), a4 (clean), a5 (dirty)]
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let a1 = state.active_tab_id;
        let a2 = state.add_tab(Document::new(8, 8), false, false, false);
        let a3 = state.add_tab(Document::new(8, 8), true, false, false);
        let a4 = state.add_tab(Document::new(8, 8), false, false, false);
        let a5 = state.add_tab(Document::new(8, 8), true, false, false);
        let mut app = WoolyApp::new_for_test(state);

        app.request_close_tabs_to_right(a1);
        assert_eq!(app.state.tab_ids(), vec![a1, a2, a3, a4, a5]);
        assert_eq!(app.pending_clean_close, vec![a2, a4]);

        // Discarding first dirty tab keeps clean tabs open until queue completes.
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::UnsavedDiscard {
                tab_id: a3,
                remaining_queue: vec![a5],
                quit_after: false,
            },
        );
        assert_eq!(app.state.tab_ids(), vec![a1, a2, a4, a5]);
        assert_eq!(app.pending_clean_close, vec![a2, a4]);

        // Cancelling second dirty tab preserves clean tabs a2 and a4.
        app.handle_dialog_outcome(&ctx, DialogOutcome::Closed);
        assert_eq!(app.state.tab_ids(), vec![a1, a2, a4, a5]);
        assert!(app.pending_clean_close.is_empty());

        // Completing the queue closes a5 and then flushes clean tabs a2 and a4.
        app.request_close_tabs_to_right(a1);
        app.handle_dialog_outcome(
            &ctx,
            DialogOutcome::UnsavedDiscard {
                tab_id: a5,
                remaining_queue: Vec::new(),
                quit_after: false,
            },
        );
        assert_eq!(app.state.tab_ids(), vec![a1]);
        assert!(app.pending_clean_close.is_empty());
    }

    #[test]
    fn duplicate_tab_inserts_adjacent_after_source_and_activates() {
        let ctx = egui::Context::default();
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        let t1 = state.active_tab_id;
        let t2 = state.add_tab(Document::new(10, 10), false, false, false);
        let t3 = state.add_tab(Document::new(12, 12), false, false, false);
        let mut app = WoolyApp::new_for_test(state);

        app.handle_top_bar_action(&ctx, TopBarAction::DuplicateTab(t1));
        let ids = app.state.tab_ids();
        assert_eq!(ids.len(), 4);
        assert_eq!(ids[0], t1);
        let dup = ids[1];
        assert_ne!(dup, t1);
        assert_eq!(ids[2], t2);
        assert_eq!(ids[3], t3);
        assert_eq!(app.state.active_tab_id, dup);
        assert!(app.state.modified);
        assert_eq!((app.state.doc.width, app.state.doc.height), (8, 8));
        app.state.assert_tab_invariants();
    }

    #[test]
    fn blocking_modal_suppresses_file_drops_overlay_and_defers_pending_paths() {
        #[derive(Debug)]
        struct TestDroppedFile(PathBuf);
        impl egui::DroppedFile for TestDroppedFile {
            fn path(&self) -> &std::path::Path {
                &self.0
            }
            fn bytes(&self) -> Result<Vec<u8>, String> {
                std::fs::read(&self.0).map_err(|e| e.to_string())
            }
        }

        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut app = WoolyApp::new_for_test(AppState::new());
        app.pending_open_paths = vec![PathBuf::from("/tmp/deferred_wooly_test.png")];
        app.modal = Some(ModalDialog::About);

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 700.0));
        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        raw.hovered_files.push(egui::HoveredFile {
            path: Some(PathBuf::from("/tmp/hovered.png")),
            mime: String::new(),
        });
        raw.dropped_files
            .push(Arc::new(TestDroppedFile(PathBuf::from("/tmp/dropped.png"))));
        let mut out = ctx.run_ui(raw, |ui| app.show(ui));
        out.textures_delta.clear();

        let texts = output_texts(&out);
        assert!(
            !texts.iter().any(|t| t == "Drop image to open"),
            "drop overlay must be suppressed behind blocking modal"
        );
        assert_eq!(
            app.pending_open_paths,
            vec![PathBuf::from("/tmp/deferred_wooly_test.png")],
            "pending open paths must be deferred while a blocking modal is open"
        );
        assert_eq!(
            app.io.pending_load_count(),
            0,
            "dropped file must be ignored while a blocking modal is open"
        );

        // Once the blocking modal closes, deferred pending paths are dispatched.
        app.modal = None;
        app.open_pending_paths(&ctx);
        assert!(app.pending_open_paths.is_empty());
    }

    #[test]
    fn top_bar_about_action_opens_about_modal() {
        let ctx = egui::Context::default();
        let mut app = WoolyApp::new_for_test(AppState::new());
        app.handle_top_bar_action(&ctx, TopBarAction::About);
        assert!(matches!(app.modal, Some(ModalDialog::About)));
    }

    #[test]
    fn settings_modal_ctrl_comma_updates_state_and_renders_screenshots() {
        let _guard = lock_visual_tests();
        let mut state = AppState::new();
        paint_sample(&mut state);
        state.gpu_compositing = false;
        state.gpu_compositing_override = Some(false);
        state.pressure_size = true;
        state.pressure_opacity = false;
        state.check_updates_on_launch = true;

        let mut harness = harness_for(WoolyApp::new_for_test(state));
        harness.run_steps(3);

        // 1. Open hamburger Menu -> Layer submenu and verify compact layout + crisp render.
        let menu_pos = harness.get_by_label("Menu").rect().center();
        pointer_click(&mut harness, menu_pos);
        harness.run_steps(2);
        let layer_pos = harness.get_by_label("Layer").rect().center();
        pointer_click(&mut harness, layer_pos);
        harness.run_steps(2);
        let layer_w = harness
            .get_by_label("New Layer Ctrl+Shift+N")
            .rect()
            .width()
            .max(harness.get_by_label("Alpha Lock").rect().width());
        assert!(
            layer_w < 260.0,
            "Layer submenu should stay compact (< 260px), got {layer_w}"
        );
        let layer_shot = harness.render().expect("render Layer menu");
        assert_frame(&layer_shot);
        save_png(&layer_shot, "paint_layer_menu.png");

        harness.hover_at(egui::pos2(640.0, 400.0));
        harness.key_press(egui::Key::Escape);
        harness.run_steps(2);
        assert!(
            !egui::Popup::is_any_open(&harness.ctx),
            "Escape should close the open hamburger menu"
        );

        // 2. Press Ctrl+, to open canonical Settings modal.
        harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Comma);
        harness.run_steps(3);
        assert!(
            matches!(harness.state().modal, Some(ModalDialog::Settings)),
            "Ctrl+, should open ModalDialog::Settings"
        );
        let settings_shot = harness.render().expect("render Settings modal");
        assert_frame(&settings_shot);
        save_png(&settings_shot, "paint_settings_modal.png");

        // 3. Toggle Appearance live (Dark -> Light -> Dark).
        let light_pos = harness.get_by_label("Light").rect().center();
        pointer_click(&mut harness, light_pos);
        harness.run_steps(2);
        assert_eq!(harness.state().state.color_theme, ColorTheme::Light);
        assert!(!harness.state().theme.dark);
        assert!(matches!(harness.state().modal, Some(ModalDialog::Settings)));

        let dark_pos = harness.get_by_label("Dark").rect().center();
        pointer_click(&mut harness, dark_pos);
        harness.run_steps(2);
        assert_eq!(harness.state().state.color_theme, ColorTheme::Dark);
        assert!(harness.state().theme.dark);

        // 4. Toggle GPU compositing, Stylus pressure Size/Opacity, and Check for updates on launch.
        let gpu_pos = harness.get_by_label("GPU compositing").rect().center();
        pointer_click(&mut harness, gpu_pos);
        assert!(harness.state().state.gpu_compositing);
        assert_eq!(harness.state().state.gpu_compositing_override, None);

        let size_pos = harness
            .get_by_label("Stylus pressure: Size")
            .rect()
            .center();
        pointer_click(&mut harness, size_pos);
        assert!(!harness.state().state.pressure_size);

        let opacity_pos = harness
            .get_by_label("Stylus pressure: Opacity")
            .rect()
            .center();
        pointer_click(&mut harness, opacity_pos);
        assert!(harness.state().state.pressure_opacity);

        let auto_upd_pos = harness
            .get_by_label("Check for updates on launch")
            .rect()
            .center();
        pointer_click(&mut harness, auto_upd_pos);
        assert!(!harness.state().state.check_updates_on_launch);
        assert!(matches!(harness.state().modal, Some(ModalDialog::Settings)));

        // 5. Clicking Check for Updates… closes Settings and starts the update check flow.
        let check_upd_pos = harness.get_by_label("Check for Updates…").rect().center();
        pointer_click(&mut harness, check_upd_pos);
        assert!(
            matches!(harness.state().modal, Some(ModalDialog::Update(_))),
            "Check for Updates… should close Settings and open the Updates modal"
        );
    }
}
