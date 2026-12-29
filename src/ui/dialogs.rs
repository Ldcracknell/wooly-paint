//! Modal dialogs for document, palette, keybind, and update flows.

use super::theme::ThemeColors;
use super::widgets::{self, segmented_control};
use crate::assets_embed::{IconAtlas, UiIcon};
use crate::document::filters::{
    curve_points_to_lut, CurvesParams, Histogram, LevelsParams, ToneChannel,
};
use crate::document::{straight_to_premul, Document, ScaleFilter};
use crate::settings::ColorTheme;
use crate::state::AppState;
use crate::tools::ToolKind;
use crate::updater::{self, UpdateInfo};
use egui::{Color32, CornerRadius, Id, Key, Sense, Stroke, Ui, Vec2};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use wooly_ui::modal::{
    body_label, enter_pressed, error_label, heading, muted_label, reset_modal_open_state,
    right_aligned_row, settings_section_heading, settings_toggle_row, show_about_body,
    show_alert_body, show_confirm_delete_body, show_crash_recovery_body, show_modal_window,
    show_overwrite_confirm_body, show_settings_body, show_shortcuts_reference_list,
    show_unsaved_changes_body, show_update_dialog_body, AboutInfo, ConfirmAction,
    CrashRecoveryAction, CrashRecoveryItem, ModalConfig, ModalMode, ModalWindowResult,
    ShortcutGroup, UnsavedChangesAction, UnsavedChangesPrompt, UpdateDialogAction,
    UpdateDialogSummary, UpdateDialogView, WIDTH_ABOUT, WIDTH_ALERT, WIDTH_CONFIRM_DELETE,
    WIDTH_CRASH_RECOVERY, WIDTH_OVERWRITE_CONFIRM, WIDTH_SETTINGS, WIDTH_SHORTCUTS,
    WIDTH_UNSAVED_CHANGES, WIDTH_UPDATE,
};
use wooly_ui::widgets::{action_button, ButtonKind};

const TOOLS: [ToolKind; 19] = ToolKind::ALL;
const TOOL_COUNT: usize = TOOLS.len();

const ABOUT_INFO: AboutInfo<'_> = AboutInfo {
    app_name: "Wooly Paint",
    version: env!("CARGO_PKG_VERSION"),
    tagline: "Native layered raster graphics editor in the Wooly Suite.",
    description: "Fast, lightweight digital painting and pixel editing with tiled premultiplied RGBA layers, live non-destructive filter previews, floating transforms, custom palettes, and native OpenRaster (.ora), PSD, PNG, JPEG, WebP, GIF, and BMP support.",
    details: &[
        ("Engine", "Rust · egui · wgpu"),
        ("Formats", ".ora · .psd · .png · .jpg · .webp · .gif · .bmp"),
    ],
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ExportFormat {
    #[default]
    Png,
    Jpeg,
    WebP,
    Bmp,
    Gif,
    Psd,
}

impl ExportFormat {
    pub const ALL: [ExportFormat; 6] = [
        Self::Png,
        Self::Jpeg,
        Self::WebP,
        Self::Bmp,
        Self::Gif,
        Self::Psd,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::WebP => "WebP",
            Self::Bmp => "BMP",
            Self::Gif => "GIF",
            Self::Psd => "PSD",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::WebP => "webp",
            Self::Bmp => "bmp",
            Self::Gif => "gif",
            Self::Psd => "psd",
        }
    }

    pub fn is_lossless(self) -> bool {
        matches!(self, Self::Png | Self::WebP | Self::Bmp | Self::Psd)
    }
}

const CANVAS_DIM_MIN: i32 = 1;
const CANVAS_DIM_MAX: i32 = crate::document::MAX_CANVAS_DIMENSION as i32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasFillMode {
    Transparent,
    White,
    BgColor,
}

impl CanvasFillMode {
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Transparent => 0,
            Self::White => 1,
            Self::BgColor => 2,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Transparent,
            2 => Self::BgColor,
            _ => Self::White,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeAnchor {
    TopLeft,
    Top,
    TopRight,
    Left,
    Center,
    Right,
    BottomLeft,
    Bottom,
    BottomRight,
}

impl ResizeAnchor {
    const GRID: [[Self; 3]; 3] = [
        [Self::TopLeft, Self::Top, Self::TopRight],
        [Self::Left, Self::Center, Self::Right],
        [Self::BottomLeft, Self::Bottom, Self::BottomRight],
    ];

    fn tooltip(self) -> &'static str {
        match self {
            Self::TopLeft => "Top left",
            Self::Top => "Top",
            Self::TopRight => "Top right",
            Self::Left => "Left",
            Self::Center => "Center",
            Self::Right => "Right",
            Self::BottomLeft => "Bottom left",
            Self::Bottom => "Bottom",
            Self::BottomRight => "Bottom right",
        }
    }

    fn align_x(self) -> i32 {
        match self {
            Self::TopLeft | Self::Left | Self::BottomLeft => 0,
            Self::Top | Self::Center | Self::Bottom => 1,
            Self::TopRight | Self::Right | Self::BottomRight => 2,
        }
    }

    fn align_y(self) -> i32 {
        match self {
            Self::TopLeft | Self::Top | Self::TopRight => 0,
            Self::Left | Self::Center | Self::Right => 1,
            Self::BottomLeft | Self::Bottom | Self::BottomRight => 2,
        }
    }
}

#[derive(Debug)]
pub enum UpdateDialogState {
    Checking,
    UpToDate {
        current_version: String,
    },
    Available(UpdateInfo),
    ManualAvailable {
        version: String,
        tag_name: String,
        release_page_url: String,
    },
    Downloading {
        version: String,
    },
    Error(String),
}

pub enum ModalDialog {
    NewDocument {
        width: i32,
        height: i32,
        fill: CanvasFillMode,
    },
    ResizeCanvas {
        width: i32,
        height: i32,
        anchor: ResizeAnchor,
        fill: CanvasFillMode,
    },
    UnsavedChanges {
        tab_queue: Vec<u64>,
        quit_after: bool,
    },
    OversizePaste {
        w: i32,
        h: i32,
        premul_data: Vec<u8>,
    },
    NewPalette {
        name: String,
        error: Option<String>,
        focus_requested: bool,
    },
    ManagePalettes {
        selected: usize,
        rename_buf: String,
        new_name_buf: String,
        error: Option<String>,
    },
    Keybinds {
        draft: Vec<(ToolKind, Option<char>)>,
        capturing: Option<ToolKind>,
        error: Option<String>,
    },
    DeleteLayerConfirm {
        owner_tab_id: u64,
        layer_idx: usize,
        layer_name: String,
    },
    Update(UpdateDialogState),
    Alert {
        title: String,
        message: String,
    },
    ScaleImage {
        width: i32,
        height: i32,
        lock_aspect: bool,
        aspect: f64,
        filter: ScaleFilter,
    },
    ExportImage {
        format: ExportFormat,
        jpeg_quality: u8,
    },
    FlattenSaveWarning {
        tab_id: u64,
        path: PathBuf,
        close_after: bool,
        quit_after: bool,
    },
    BrightnessContrast {
        brightness: f32,
        contrast: f32,
        last_applied: (f32, f32),
    },
    HueSaturation {
        hue: f32,
        saturation: f32,
        lightness: f32,
        last_applied: (f32, f32, f32),
    },
    GaussianBlur {
        radius: f32,
        last_applied: f32,
    },
    Levels {
        channel: ToneChannel,
        params: LevelsParams,
        last_applied: LevelsParams,
        histogram: Arc<Histogram>,
    },
    Curves {
        channel: ToneChannel,
        params: CurvesParams,
        last_applied: CurvesParams,
        histogram: Arc<Histogram>,
        active_point: Option<usize>,
    },
    CrashRecovery {
        entries: Vec<(u64, String, Option<PathBuf>)>,
    },
    OverwriteConfirm {
        path: PathBuf,
        pending: PendingOverwrite,
    },
    Settings,
    About,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaintSettingsChanges {
    pub theme: Option<ColorTheme>,
    pub gpu_compositing: Option<bool>,
    pub pressure_size: Option<bool>,
    pub pressure_opacity: Option<bool>,
    pub check_updates_on_launch: Option<bool>,
}

impl PaintSettingsChanges {
    pub fn is_empty(&self) -> bool {
        self.theme.is_none()
            && self.gpu_compositing.is_none()
            && self.pressure_size.is_none()
            && self.pressure_opacity.is_none()
            && self.check_updates_on_launch.is_none()
    }
}

#[derive(Debug)]
pub enum PendingOverwrite {
    Save {
        tab_id: u64,
        close_after: bool,
        quit_after: bool,
    },
    Export {
        tab_id: u64,
        jpeg_quality: u8,
    },
    Palette {
        suggested_name: String,
        colors: Vec<[u8; 4]>,
    },
}

#[derive(Debug)]
pub enum DialogOutcome {
    KeepOpen,
    Closed,
    CreateNewDocument {
        width: u32,
        height: u32,
        fill: CanvasFillMode,
    },
    ResizeCanvas {
        width: u32,
        height: u32,
        anchor: ResizeAnchor,
        fill: CanvasFillMode,
    },
    UnsavedSave {
        tab_id: u64,
        remaining_queue: Vec<u64>,
        quit_after: bool,
    },
    UnsavedDiscard {
        tab_id: u64,
        remaining_queue: Vec<u64>,
        quit_after: bool,
    },
    OversizePasteApply {
        w: i32,
        h: i32,
        premul_data: Vec<u8>,
        expand_canvas: bool,
    },
    CreatePalette(String),
    ImportPalette,
    ExportPalette(usize),
    SaveKeybinds(Vec<(ToolKind, Option<char>)>),
    ConfirmDeleteLayer {
        owner_tab_id: u64,
        layer_idx: usize,
    },
    DownloadUpdate(UpdateInfo),
    OpenUrl(String),
    ScaleImage {
        width: u32,
        height: u32,
        filter: ScaleFilter,
    },
    ExportImage {
        format: ExportFormat,
        jpeg_quality: u8,
    },
    FlattenWarningSaveOra {
        tab_id: u64,
        path: PathBuf,
        close_after: bool,
        quit_after: bool,
    },
    FlattenWarningExportCopy {
        tab_id: u64,
        path: PathBuf,
    },
    FlattenWarningFlattenAndSave {
        tab_id: u64,
        path: PathBuf,
        close_after: bool,
        quit_after: bool,
    },
    PreviewBrightnessContrast {
        brightness: f32,
        contrast: f32,
    },
    ApplyBrightnessContrast {
        brightness: f32,
        contrast: f32,
    },
    PreviewHueSaturation {
        hue: f32,
        saturation: f32,
        lightness: f32,
    },
    ApplyHueSaturation {
        hue: f32,
        saturation: f32,
        lightness: f32,
    },
    PreviewGaussianBlur {
        radius: f32,
    },
    ApplyGaussianBlur {
        radius: f32,
    },
    PreviewLevels(LevelsParams),
    ApplyLevels(LevelsParams),
    PreviewCurves(CurvesParams),
    ApplyCurves(CurvesParams),
    CancelLiveFilter,
    RecoverTabs,
    DiscardRecovery,
    ConfirmOverwrite {
        path: PathBuf,
        pending: PendingOverwrite,
    },
    SettingsUpdated {
        changes: PaintSettingsChanges,
        close: bool,
        check_for_updates: bool,
    },
}

pub(crate) fn is_live_filter_modal(modal: &ModalDialog) -> bool {
    matches!(
        modal,
        ModalDialog::BrightnessContrast { .. }
            | ModalDialog::HueSaturation { .. }
            | ModalDialog::GaussianBlur { .. }
            | ModalDialog::Levels { .. }
            | ModalDialog::Curves { .. }
    )
}

fn modal_blocks_escape(modal: &ModalDialog) -> bool {
    matches!(
        modal,
        ModalDialog::CrashRecovery { .. }
            | ModalDialog::Update(UpdateDialogState::Downloading { .. } | UpdateDialogState::Checking)
    )
}

fn modal_tracks_just_opened(modal: &ModalDialog) -> bool {
    !matches!(
        modal,
        ModalDialog::UnsavedChanges { .. }
            | ModalDialog::CrashRecovery { .. }
            | ModalDialog::OverwriteConfirm { .. }
            | ModalDialog::DeleteLayerConfirm { .. }
            | ModalDialog::FlattenSaveWarning { .. }
    )
}

fn outcome_closes_modal(outcome: &DialogOutcome) -> bool {
    !matches!(
        outcome,
        DialogOutcome::KeepOpen
            | DialogOutcome::OpenUrl(_)
            | DialogOutcome::SettingsUpdated {
                close: false,
                check_for_updates: false,
                ..
            }
            | DialogOutcome::PreviewBrightnessContrast { .. }
            | DialogOutcome::PreviewHueSaturation { .. }
            | DialogOutcome::PreviewGaussianBlur { .. }
            | DialogOutcome::PreviewLevels(_)
            | DialogOutcome::PreviewCurves(_)
    )
}

/// Draw the dimmed scrim and the active modal. Returns the user's action.
#[cfg_attr(not(test), allow(dead_code))]
pub fn show_modal_dialog(
    ctx: &egui::Context,
    modal: &mut ModalDialog,
    state: &mut AppState,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
) -> DialogOutcome {
    let mut comparing = false;
    show_modal_dialog_with_options(ctx, modal, state, atlas, theme, 0.0, &mut comparing)
}

/// Draw the active modal with an optional right inset for live-filter windows
/// (so they stay inside the canvas left of the Layers panel) and a Hold-to-Compare flag.
pub fn show_modal_dialog_with_options(
    ctx: &egui::Context,
    modal: &mut ModalDialog,
    state: &mut AppState,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
    live_filter_right_inset: f32,
    live_filter_comparing: &mut bool,
) -> DialogOutcome {
    let live_filter = is_live_filter_modal(modal);
    let capturing = matches!(
        modal,
        ModalDialog::Keybinds {
            capturing: Some(_),
            ..
        }
    );
    let min_width = match modal {
        ModalDialog::ManagePalettes { .. } => 540.0,
        ModalDialog::FlattenSaveWarning { .. } => 500.0,
        ModalDialog::Keybinds { .. } => WIDTH_SHORTCUTS,
        ModalDialog::Settings => WIDTH_SETTINGS,
        ModalDialog::OverwriteConfirm { .. } => WIDTH_OVERWRITE_CONFIRM,
        ModalDialog::OversizePaste { .. } => 380.0,
        ModalDialog::UnsavedChanges { .. } => WIDTH_UNSAVED_CHANGES,
        ModalDialog::CrashRecovery { .. } => WIDTH_CRASH_RECOVERY,
        ModalDialog::About => WIDTH_ABOUT,
        ModalDialog::Levels { .. } | ModalDialog::Curves { .. } => 340.0,
        ModalDialog::BrightnessContrast { .. }
        | ModalDialog::HueSaturation { .. }
        | ModalDialog::GaussianBlur { .. } => 332.0,
        ModalDialog::ScaleImage { .. } => 324.0,
        ModalDialog::ExportImage { .. } => 320.0,
        ModalDialog::DeleteLayerConfirm { .. } => WIDTH_CONFIRM_DELETE,
        ModalDialog::Alert { .. } => WIDTH_ALERT,
        ModalDialog::Update(_) => WIDTH_UPDATE,
        ModalDialog::ResizeCanvas { .. } => 308.0,
        ModalDialog::NewDocument { .. } => 300.0,
        ModalDialog::NewPalette { .. } => 290.0,
    };

    let mode = if live_filter {
        let screen = ctx.content_rect();
        ModalMode::Floating {
            default_pos: egui::pos2(
                (screen.right() - live_filter_right_inset - min_width - 20.0)
                    .max(screen.left() + 12.0),
                screen.top() + 124.0,
            ),
        }
    } else {
        *live_filter_comparing = false;
        ModalMode::Blocking
    };

    let config = ModalConfig {
        id: modal_window_id(modal),
        width: min_width,
        mode,
        blocks_escape: capturing || modal_blocks_escape(modal),
        track_just_opened: modal_tracks_just_opened(modal),
    };

    match show_modal_window(ctx, theme, config, |ui, just_opened| match modal {
        ModalDialog::NewDocument {
            width,
            height,
            fill,
        } => show_new_document(ui, theme, width, height, fill, just_opened),
        ModalDialog::ResizeCanvas {
            width,
            height,
            anchor,
            fill,
        } => show_resize_canvas(ui, theme, width, height, anchor, fill, just_opened),
        ModalDialog::UnsavedChanges {
            tab_queue,
            quit_after,
        } => show_unsaved_changes(ui, theme, state, tab_queue, *quit_after),
        ModalDialog::OversizePaste { w, h, premul_data } => {
            show_oversize_paste(ui, ctx, theme, state, *w, *h, premul_data, just_opened)
        }
        ModalDialog::NewPalette {
            name,
            error,
            focus_requested,
        } => show_new_palette(ui, ctx, theme, name, error, focus_requested, just_opened),
        ModalDialog::ManagePalettes {
            selected,
            rename_buf,
            new_name_buf,
            error,
        } => show_manage_palettes(
            ui,
            theme,
            state,
            selected,
            rename_buf,
            new_name_buf,
            error,
        ),
        ModalDialog::Keybinds {
            draft,
            capturing,
            error,
        } => show_keybinds(ui, ctx, theme, atlas, draft, capturing, error, just_opened),
        ModalDialog::DeleteLayerConfirm {
            owner_tab_id,
            layer_idx,
            layer_name,
        } => show_delete_layer(ui, theme, *owner_tab_id, *layer_idx, layer_name),
        ModalDialog::Update(update) => show_update_dialog(ui, theme, update, just_opened),
        ModalDialog::Alert { title, message } => {
            show_alert(ui, theme, title, message, just_opened)
        }
        ModalDialog::ScaleImage {
            width,
            height,
            lock_aspect,
            aspect,
            filter,
        } => show_scale_image(
            ui,
            theme,
            width,
            height,
            lock_aspect,
            *aspect,
            filter,
            just_opened,
        ),
        ModalDialog::ExportImage {
            format,
            jpeg_quality,
        } => show_export_image(ui, theme, format, jpeg_quality, just_opened),
        ModalDialog::FlattenSaveWarning {
            tab_id,
            path,
            close_after,
            quit_after,
        } => show_flatten_save_warning(ui, theme, *tab_id, path, *close_after, *quit_after),
        ModalDialog::BrightnessContrast {
            brightness,
            contrast,
            last_applied,
        } => show_brightness_contrast(
            ui,
            ctx,
            theme,
            brightness,
            contrast,
            last_applied,
            live_filter_comparing,
            just_opened,
        ),
        ModalDialog::HueSaturation {
            hue,
            saturation,
            lightness,
            last_applied,
        } => show_hue_saturation(
            ui,
            ctx,
            theme,
            hue,
            saturation,
            lightness,
            last_applied,
            live_filter_comparing,
            just_opened,
        ),
        ModalDialog::GaussianBlur {
            radius,
            last_applied,
        } => show_gaussian_blur(
            ui,
            ctx,
            theme,
            radius,
            last_applied,
            live_filter_comparing,
            just_opened,
        ),
        ModalDialog::Levels {
            channel,
            params,
            last_applied,
            histogram,
        } => show_levels(
            ui,
            ctx,
            theme,
            channel,
            params,
            last_applied,
            histogram,
            live_filter_comparing,
            just_opened,
        ),
        ModalDialog::Curves {
            channel,
            params,
            last_applied,
            histogram,
            active_point,
        } => show_curves(
            ui,
            ctx,
            theme,
            channel,
            params,
            last_applied,
            histogram,
            active_point,
            live_filter_comparing,
            just_opened,
        ),
        ModalDialog::CrashRecovery { entries } => show_crash_recovery(ui, theme, entries),
        ModalDialog::OverwriteConfirm { path, pending } => {
            show_overwrite_confirm(ui, theme, path, pending)
        }
        ModalDialog::Settings => show_settings(ui, theme, state, just_opened),
        ModalDialog::About => show_about(ui, theme, just_opened),
    }) {
        ModalWindowResult::Escaped => {
            if live_filter {
                DialogOutcome::CancelLiveFilter
            } else {
                DialogOutcome::Closed
            }
        }
        ModalWindowResult::Body(outcome) => {
            if outcome_closes_modal(&outcome) {
                reset_modal_open_state(ctx, config.id);
            }
            outcome
        }
    }
}

/// Resize every layer, keeping content pinned to `anchor` and filling new pixels.
pub fn resize_document_with_anchor(
    doc: &mut Document,
    new_w: u32,
    new_h: u32,
    anchor: ResizeAnchor,
    fill: CanvasFillMode,
    bg_straight: [u8; 4],
) {
    let new_w = new_w.max(1);
    let new_h = new_h.max(1);

    let old_w = doc.width;
    let old_h = doc.height;
    let dx = anchor_offset(old_w, new_w, anchor.align_x());
    let dy = anchor_offset(old_h, new_h, anchor.align_y());
    let fill_px = fill_premul(fill, bg_straight);

    doc.resize_canvas_offset(new_w, new_h, dx, dy, fill_px);
}

/// Assign `key` to `tool` in a keybind draft. Rejects reserved keys and clears duplicates.
pub fn try_assign_keybind(
    draft: &mut [(ToolKind, Option<char>)],
    tool: ToolKind,
    key: char,
) -> Result<(), String> {
    if key == '[' || key == ']' {
        return Err("`[` and `]` adjust brush size and cannot be used as tool shortcuts.".into());
    }
    if key.eq_ignore_ascii_case(&'x') || key.eq_ignore_ascii_case(&'d') {
        return Err("`x` and `d` swap/reset colors and cannot be used as tool shortcuts.".into());
    }
    if key.is_whitespace() || key.is_control() {
        return Err("Only printable, non-whitespace keys can be bound.".into());
    }
    let key = if key.is_ascii_alphabetic() {
        key.to_ascii_lowercase()
    } else {
        key
    };
    for (other, bound) in draft.iter_mut() {
        if *other != tool && *bound == Some(key) {
            *bound = None;
        }
    }
    if let Some((_, bound)) = draft.iter_mut().find(|(t, _)| *t == tool) {
        *bound = Some(key);
        Ok(())
    } else {
        Err("Unknown tool.".into())
    }
}

fn modal_window_id(modal: &ModalDialog) -> &'static str {
    match modal {
        ModalDialog::NewDocument { .. } => "New document",
        ModalDialog::ResizeCanvas { .. } => "Resize canvas",
        ModalDialog::UnsavedChanges { .. } => "Unsaved changes",
        ModalDialog::OversizePaste { .. } => "Paste image",
        ModalDialog::NewPalette { .. } => "New palette",
        ModalDialog::ManagePalettes { .. } => "Manage palettes",
        ModalDialog::Keybinds { .. } => "Keybinds",
        ModalDialog::DeleteLayerConfirm { .. } => "Delete layer",
        ModalDialog::Update(_) => "Updates",
        ModalDialog::Alert { .. } => "Alert",
        ModalDialog::ScaleImage { .. } => "Scale image",
        ModalDialog::ExportImage { .. } => "Export image",
        ModalDialog::FlattenSaveWarning { .. } => "Flatten warning",
        ModalDialog::BrightnessContrast { .. } => "Brightness / Contrast",
        ModalDialog::HueSaturation { .. } => "Hue / Saturation",
        ModalDialog::GaussianBlur { .. } => "Gaussian blur",
        ModalDialog::Levels { .. } => "Levels",
        ModalDialog::Curves { .. } => "Curves",
        ModalDialog::CrashRecovery { .. } => "Crash recovery",
        ModalDialog::OverwriteConfirm { .. } => "Replace file",
        ModalDialog::Settings => "Settings",
        ModalDialog::About => "About",
    }
}

fn confirm_cancel_row(
    ui: &mut Ui,
    theme: &ThemeColors,
    just_opened: bool,
    confirm_label: &str,
    kind: ButtonKind,
    make_outcome: impl FnOnce() -> DialogOutcome,
) -> DialogOutcome {
    match wooly_ui::modal::confirm_cancel_row(
        ui,
        theme,
        just_opened,
        confirm_label,
        kind,
        true,
    ) {
        Some(ConfirmAction::Confirm) => make_outcome(),
        Some(ConfirmAction::Cancel) => DialogOutcome::Closed,
        None => DialogOutcome::KeepOpen,
    }
}

fn clamp_dim(value: i32) -> u32 {
    value.clamp(CANVAS_DIM_MIN, CANVAS_DIM_MAX) as u32
}

fn fill_mode_index(fill: CanvasFillMode) -> usize {
    match fill {
        CanvasFillMode::Transparent => 0,
        CanvasFillMode::White => 1,
        CanvasFillMode::BgColor => 2,
    }
}

fn fill_mode_from_index(idx: usize) -> CanvasFillMode {
    match idx {
        1 => CanvasFillMode::White,
        2 => CanvasFillMode::BgColor,
        _ => CanvasFillMode::Transparent,
    }
}

fn show_fill_mode(ui: &mut Ui, theme: &ThemeColors, fill: &mut CanvasFillMode) {
    muted_label(ui, theme, "Fill");
    ui.add_space(4.0);
    let mut idx = fill_mode_index(*fill);
    segmented_control(ui, theme, &["Transparent", "White", "BG"], &mut idx);
    *fill = fill_mode_from_index(idx);
}

const CANVAS_SIZE_PRESETS: &[(&str, i32, i32)] = &[
    ("1920 × 1080  (1080p)", 1920, 1080),
    ("1280 × 720  (720p)", 1280, 720),
    ("2560 × 1440  (1440p)", 2560, 1440),
    ("3840 × 2160  (4K)", 3840, 2160),
    ("1080 × 1080  (Square)", 1080, 1080),
    ("1080 × 1920  (Portrait)", 1080, 1920),
    ("1024 × 1024", 1024, 1024),
    ("800 × 600", 800, 600),
    ("512 × 512", 512, 512),
    ("256 × 256", 256, 256),
    ("64 × 64  (Pixel Art)", 64, 64),
];

fn dim_pair_with_presets(
    ui: &mut Ui,
    theme: &ThemeColors,
    width: &mut i32,
    height: &mut i32,
) -> bool {
    let mut preset_picked = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(egui::RichText::new("W").size(12.0).color(theme.text_secondary));
        ui.add_sized(
            [62.0, 24.0],
            egui::DragValue::new(width)
                .range(CANVAS_DIM_MIN..=CANVAS_DIM_MAX)
                .speed(1.0),
        );
        ui.label(egui::RichText::new("×").size(12.0).color(theme.text_muted));
        ui.label(egui::RichText::new("H").size(12.0).color(theme.text_secondary));
        ui.add_sized(
            [62.0, 24.0],
            egui::DragValue::new(height)
                .range(CANVAS_DIM_MIN..=CANVAS_DIM_MAX)
                .speed(1.0),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            egui::ComboBox::from_id_salt("canvas_size_presets")
                .selected_text("Presets")
                .width(84.0)
                .height(270.0)
                .show_ui(ui, |ui| {
                    ui.set_min_width(175.0);
                    for &(label, w, h) in CANVAS_SIZE_PRESETS {
                        let current = *width == w && *height == h;
                        if ui.selectable_label(current, label).clicked() {
                            *width = w;
                            *height = h;
                            preset_picked = true;
                        }
                    }
                });
        });
    });
    preset_picked
}

fn show_new_document(
    ui: &mut Ui,
    theme: &ThemeColors,
    width: &mut i32,
    height: &mut i32,
    fill: &mut CanvasFillMode,
    just_opened: bool,
) -> DialogOutcome {
    heading(ui, theme, "New document");
    dim_pair_with_presets(ui, theme, width, height);
    ui.add_space(10.0);
    show_fill_mode(ui, theme, fill);
    ui.add_space(12.0);
    confirm_cancel_row(
        ui,
        theme,
        just_opened,
        "Create",
        ButtonKind::Primary,
        || DialogOutcome::CreateNewDocument {
            width: clamp_dim(*width),
            height: clamp_dim(*height),
            fill: *fill,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn show_resize_canvas(
    ui: &mut Ui,
    theme: &ThemeColors,
    width: &mut i32,
    height: &mut i32,
    anchor: &mut ResizeAnchor,
    fill: &mut CanvasFillMode,
    just_opened: bool,
) -> DialogOutcome {
    heading(ui, theme, "Resize canvas");
    dim_pair_with_presets(ui, theme, width, height);
    ui.add_space(10.0);
    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            muted_label(ui, theme, "Anchor");
            ui.add_space(4.0);
            show_anchor_grid(ui, theme, anchor);
        });
        ui.add_space(14.0);
        ui.vertical(|ui| {
            show_fill_mode(ui, theme, fill);
        });
    });
    ui.add_space(12.0);
    confirm_cancel_row(
        ui,
        theme,
        just_opened,
        "Resize",
        ButtonKind::Primary,
        || DialogOutcome::ResizeCanvas {
            width: clamp_dim(*width),
            height: clamp_dim(*height),
            anchor: *anchor,
            fill: *fill,
        },
    )
}

fn show_anchor_grid(ui: &mut Ui, theme: &ThemeColors, anchor: &mut ResizeAnchor) {
    let cell = 22.0;
    let gap = 4.0;
    let size = cell * 3.0 + gap * 2.0;
    let (grid_id, rect) = ui.allocate_space(Vec2::splat(size));
    for (row, anchors) in ResizeAnchor::GRID.iter().enumerate() {
        for (col, candidate) in anchors.iter().copied().enumerate() {
            let min = egui::pos2(
                rect.left() + col as f32 * (cell + gap),
                rect.top() + row as f32 * (cell + gap),
            );
            let cell_rect = egui::Rect::from_min_size(min, Vec2::splat(cell));
            let id = grid_id.with((row, col));
            let resp = ui.interact(cell_rect, id, Sense::click());
            if resp.clicked() {
                *anchor = candidate;
            }
            let selected = *anchor == candidate;
            let fill = if selected {
                theme.bg_active
            } else if resp.hovered() {
                theme.bg_hover
            } else {
                theme.bg_elevated
            };
            ui.painter()
                .rect_filled(cell_rect, CornerRadius::same(4), fill);
            ui.painter().rect_stroke(
                cell_rect,
                CornerRadius::same(4),
                Stroke::new(
                    1.0,
                    if selected {
                        theme.accent
                    } else {
                        theme.border_subtle
                    },
                ),
                egui::StrokeKind::Inside,
            );
            if selected {
                ui.painter()
                    .circle_filled(cell_rect.center(), 3.0, theme.accent);
            }
            resp.on_hover_text(candidate.tooltip());
        }
    }
}

fn show_unsaved_changes(
    ui: &mut Ui,
    theme: &ThemeColors,
    state: &AppState,
    tab_queue: &[u64],
    quit_after: bool,
) -> DialogOutcome {
    let Some(&tab_id) = tab_queue.first() else {
        return DialogOutcome::Closed;
    };
    let name = state.tab_display_base_name(tab_id);
    let prompt = UnsavedChangesPrompt {
        doc_name: &name,
        remaining_count: tab_queue.len(),
        quit_after,
    };
    match show_unsaved_changes_body(ui, theme, &prompt) {
        Some(UnsavedChangesAction::Save) => DialogOutcome::UnsavedSave {
            tab_id,
            remaining_queue: tab_queue[1..].to_vec(),
            quit_after,
        },
        Some(UnsavedChangesAction::DontSave) => DialogOutcome::UnsavedDiscard {
            tab_id,
            remaining_queue: tab_queue[1..].to_vec(),
            quit_after,
        },
        Some(UnsavedChangesAction::Cancel) => DialogOutcome::Closed,
        None => DialogOutcome::KeepOpen,
    }
}

#[allow(clippy::too_many_arguments)]
fn show_oversize_paste(
    ui: &mut Ui,
    ctx: &egui::Context,
    theme: &ThemeColors,
    state: &AppState,
    w: i32,
    h: i32,
    premul_data: &mut Vec<u8>,
    just_opened: bool,
) -> DialogOutcome {
    heading(ui, theme, "Image larger than canvas");
    body_label(
        ui,
        theme,
        format!(
            "The pasted image ({w}×{h}) is larger than the current canvas ({}×{}).",
            state.doc.width, state.doc.height
        ),
    );
    ui.add_space(12.0);
    let mut outcome = DialogOutcome::KeepOpen;
    let confirm = enter_pressed(ctx, just_opened);
    right_aligned_row(ui, |ui| {
        if action_button(ui, theme, "Expand Canvas", ButtonKind::Primary) || confirm {
            outcome = DialogOutcome::OversizePasteApply {
                w,
                h,
                premul_data: std::mem::take(premul_data),
                expand_canvas: true,
            };
        }
        if matches!(outcome, DialogOutcome::KeepOpen)
            && action_button(ui, theme, "Keep Canvas Size", ButtonKind::Secondary)
        {
            outcome = DialogOutcome::OversizePasteApply {
                w,
                h,
                premul_data: std::mem::take(premul_data),
                expand_canvas: false,
            };
        }
        if matches!(outcome, DialogOutcome::KeepOpen)
            && action_button(ui, theme, "Cancel", ButtonKind::Secondary)
        {
            outcome = DialogOutcome::Closed;
        }
    });
    outcome
}

fn show_new_palette(
    ui: &mut Ui,
    ctx: &egui::Context,
    theme: &ThemeColors,
    name: &mut String,
    error: &mut Option<String>,
    focus_requested: &mut bool,
    just_opened: bool,
) -> DialogOutcome {
    heading(ui, theme, "New palette");
    let edit = ui.add(
        egui::TextEdit::singleline(name)
            .desired_width(f32::INFINITY)
            .hint_text("Palette name"),
    );
    if !*focus_requested {
        edit.request_focus();
        *focus_requested = true;
    }
    if let Some(err) = error.as_deref() {
        ui.add_space(4.0);
        error_label(ui, theme, err);
    }
    ui.add_space(12.0);
    let mut outcome = DialogOutcome::KeepOpen;
    let confirm = enter_pressed(ctx, just_opened);
    right_aligned_row(ui, |ui| {
        if action_button(ui, theme, "Create", ButtonKind::Primary) || confirm {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                *error = Some("Enter a palette name.".into());
            } else {
                outcome = DialogOutcome::CreatePalette(trimmed.to_string());
            }
        }
        if matches!(outcome, DialogOutcome::KeepOpen)
            && action_button(ui, theme, "Cancel", ButtonKind::Secondary)
        {
            outcome = DialogOutcome::Closed;
        }
    });
    outcome
}

fn show_manage_palettes(
    ui: &mut Ui,
    theme: &ThemeColors,
    state: &mut AppState,
    selected: &mut usize,
    rename_buf: &mut String,
    new_name_buf: &mut String,
    error: &mut Option<String>,
) -> DialogOutcome {
    heading(ui, theme, "Manage palettes");
    debug_assert!(!state.palette_book.entries.is_empty());
    *selected = (*selected).min(state.palette_book.entries.len() - 1);

    let mut outcome = DialogOutcome::KeepOpen;
    let mut palettes_changed = false;
    ui.columns_const::<2, _>(|cols| {
        cols[0].vertical(|ui| {
            muted_label(ui, theme, "Palettes");
            ui.add_space(4.0);
            egui::ScrollArea::vertical()
                .id_salt("manage_palette_list")
                .max_height(220.0)
                .show(ui, |ui| {
                    for (i, pal) in state.palette_book.entries.iter().enumerate() {
                        let active = i == *selected;
                        let label = if active {
                            egui::RichText::new(&pal.name).color(theme.text_primary)
                        } else {
                            egui::RichText::new(&pal.name).color(theme.text_secondary)
                        };
                        if ui.selectable_label(active, label).clicked() {
                            *selected = i;
                            *rename_buf = pal.name.clone();
                            *error = None;
                        }
                    }
                });
            ui.add_space(8.0);
            ui.add(
                egui::TextEdit::singleline(new_name_buf)
                    .desired_width(f32::INFINITY)
                    .hint_text("New palette name"),
            );
            if action_button(ui, theme, "Create", ButtonKind::Secondary) {
                let trimmed = new_name_buf.trim();
                if trimmed.is_empty() {
                    *error = Some("Enter a palette name.".into());
                } else {
                    state.palette_book.push_palette(trimmed, vec![state.fg]);
                    *selected = state.palette_book.entries.len() - 1;
                    *rename_buf = state.palette_book.entries[*selected].name.clone();
                    new_name_buf.clear();
                    *error = None;
                    palettes_changed = true;
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if action_button(ui, theme, "Import…", ButtonKind::Secondary) {
                    outcome = DialogOutcome::ImportPalette;
                }
                if action_button(ui, theme, "Export…", ButtonKind::Secondary) {
                    outcome = DialogOutcome::ExportPalette(*selected);
                }
            });
        });

        cols[1].vertical(|ui| {
            muted_label(ui, theme, "Rename");
            ui.add_space(4.0);
            ui.add(
                egui::TextEdit::singleline(rename_buf)
                    .desired_width(f32::INFINITY)
                    .hint_text("Palette name"),
            );
            ui.horizontal(|ui| {
                if action_button(ui, theme, "Apply", ButtonKind::Primary) {
                    let keep = *selected;
                    if state.palette_book.rename(keep, rename_buf) {
                        *rename_buf = state.palette_book.entries[keep].name.clone();
                        *selected = keep;
                        *error = None;
                        palettes_changed = true;
                    } else {
                        *error = Some("Enter a palette name.".into());
                    }
                }
                let can_delete = *selected != 0 && state.palette_book.entries.len() > 1;
                ui.add_enabled_ui(can_delete, |ui| {
                    if action_button(ui, theme, "Delete", ButtonKind::Danger)
                        && state.palette_book.remove_at(*selected)
                    {
                        *selected = (*selected).min(state.palette_book.entries.len() - 1);
                        *rename_buf = state.palette_book.entries[*selected].name.clone();
                        *error = None;
                        palettes_changed = true;
                    }
                });
            });
            ui.add_space(8.0);
            muted_label(ui, theme, "Swatches");
            ui.add_space(4.0);
            let pal_idx = *selected;
            let colors: &[[u8; 4]] = state
                .palette_book
                .entries
                .get(pal_idx)
                .map(|p| p.colors.as_slice())
                .unwrap_or(&[]);
            let color_count = colors.len();
            let cross = (color_count > 1).then(|| {
                ui.painter().layout_no_wrap(
                    "×".to_owned(),
                    egui::FontId::proportional(10.0),
                    theme.text_primary,
                )
            });
            let mut remove_idx = None;
            egui::ScrollArea::vertical()
                .id_salt("manage_palette_swatches")
                .max_height(180.0)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for (ci, color) in colors.iter().enumerate() {
                            let (rect, _) =
                                ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
                            let fill = Color32::from_rgba_unmultiplied(
                                color[0], color[1], color[2], color[3],
                            );
                            ui.painter().rect_filled(rect, CornerRadius::same(3), fill);
                            ui.painter().rect_stroke(
                                rect,
                                CornerRadius::same(3),
                                Stroke::new(1.0, theme.border_strong),
                                egui::StrokeKind::Inside,
                            );
                            let remove_rect = egui::Rect::from_min_size(
                                egui::pos2(rect.right() - 10.0, rect.top()),
                                Vec2::splat(10.0),
                            );
                            let remove = ui.interact(
                                remove_rect,
                                ui.scope_id().with(("swatch_rm", pal_idx, ci)),
                                Sense::click(),
                            );
                            if let Some(cross) = cross.as_ref() {
                                ui.painter().galley(
                                    remove_rect.center() - cross.size() * 0.5,
                                    cross.clone(),
                                    theme.text_primary,
                                );
                                if remove.clicked() {
                                    remove_idx = Some(ci);
                                }
                            }
                        }
                    });
                });
            if let Some(ci) = remove_idx {
                if state.palette_book.remove_color_at(pal_idx, ci) {
                    palettes_changed = true;
                } else {
                    *error = Some("A palette must keep at least one color.".into());
                }
            }
        });
    });

    if palettes_changed {
        crate::settings::persist(state);
    }

    if let Some(err) = error.as_deref() {
        ui.add_space(6.0);
        error_label(ui, theme, err);
    }
    ui.add_space(12.0);
    right_aligned_row(ui, |ui| {
        if action_button(ui, theme, "Close", ButtonKind::Primary) {
            outcome = DialogOutcome::Closed;
        }
    });
    outcome
}

#[allow(clippy::too_many_arguments)]
fn show_keybinds(
    ui: &mut Ui,
    ctx: &egui::Context,
    theme: &ThemeColors,
    atlas: &mut IconAtlas,
    draft: &mut Vec<(ToolKind, Option<char>)>,
    capturing: &mut Option<ToolKind>,
    error: &mut Option<String>,
    just_opened: bool,
) -> DialogOutcome {
    heading(ui, theme, "Keybinds");
    let tab_id = Id::unique("wooly_keybinds_tab");
    let mut active_tab: usize = ui.data(|d| d.get_temp(tab_id).unwrap_or(0));
    if capturing.is_some() {
        active_tab = 0;
    }
    widgets::segmented_control_full_width(
        ui,
        theme,
        &["Tool Keybinds", "All Shortcuts"],
        &mut active_tab,
    );
    ui.data_mut(|d| d.insert_temp(tab_id, active_tab));
    ui.add_space(8.0);
    ensure_keybind_draft(draft);
    let mut bound_keys: [Option<char>; TOOL_COUNT] = [None; TOOL_COUNT];
    let mut bound_seen = [false; TOOL_COUNT];
    for &(tool, key) in draft.iter() {
        let idx = tool.dropdown_index() as usize;
        if idx < TOOL_COUNT && !bound_seen[idx] {
            bound_seen[idx] = true;
            bound_keys[idx] = key;
        }
    }

    if capturing.is_some() {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            *capturing = None;
            *error = None;
        } else if ctx.input_mut(|i| {
            i.consume_key(egui::Modifiers::NONE, Key::Backspace)
                || i.consume_key(egui::Modifiers::NONE, Key::Delete)
        }) {
            if let Some(tool) = *capturing {
                if let Some((_, bound)) = draft.iter_mut().find(|(t, _)| *t == tool) {
                    *bound = None;
                }
            }
            *capturing = None;
            *error = None;
        } else {
            capture_keybind_input(ctx, draft, capturing, error);
            swallow_capture_navigation_keys(ctx);
        }
    }

    egui::ScrollArea::vertical()
        .id_salt(if active_tab == 0 {
            "keybind_list"
        } else {
            "shortcut_reference_list"
        })
        .max_height(350.0)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if active_tab == 0 {
                for tool in TOOLS {
                    let tool_idx = tool.dropdown_index() as usize;
                    ui.horizontal(|ui| {
                        ui.add(atlas.image(
                            ui.ctx(),
                            UiIcon::Tool(tool),
                            16.0,
                            theme.text_secondary,
                        ));
                        ui.label(
                            egui::RichText::new(tool.display_name()).color(theme.text_primary),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if action_button(ui, theme, "Clear", ButtonKind::Secondary) {
                                if let Some((_, bound)) = draft.iter_mut().find(|(t, _)| *t == tool)
                                {
                                    *bound = None;
                                }
                                bound_keys[tool_idx] = None;
                                if *capturing == Some(tool) {
                                    *capturing = None;
                                }
                                *error = None;
                            }
                            let capturing_this = *capturing == Some(tool);
                            let pill: Cow<'static, str> = if capturing_this {
                                Cow::Borrowed("Press a key…")
                            } else {
                                match bound_keys[tool_idx] {
                                    Some(k) => Cow::Owned(k.to_string()),
                                    None => Cow::Borrowed("Unassigned"),
                                }
                            };
                            if action_button(
                                ui,
                                theme,
                                pill,
                                if capturing_this {
                                    ButtonKind::Primary
                                } else {
                                    ButtonKind::Secondary
                                },
                            ) {
                                *capturing = Some(tool);
                                *error = None;
                            }
                        });
                    });
                    ui.add_space(2.0);
                }
            } else {
                show_builtin_shortcuts_reference(ui, theme);
            }
        });

    if let Some(err) = error.as_deref() {
        ui.add_space(6.0);
        error_label(ui, theme, err);
    }
    ui.add_space(12.0);
    let mut outcome = DialogOutcome::KeepOpen;
    let mut reset_clicked = false;
    ui.horizontal(|ui| {
        if active_tab == 0 && action_button(ui, theme, "Reset Defaults", ButtonKind::Secondary) {
            *draft = AppState::default_tool_keybinds();
            *capturing = None;
            *error = None;
            reset_clicked = true;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if !reset_clicked
                && (action_button(ui, theme, "Save", ButtonKind::Primary)
                    || (capturing.is_none() && enter_pressed(ctx, just_opened)))
            {
                outcome = DialogOutcome::SaveKeybinds(draft.clone());
            }
            if matches!(outcome, DialogOutcome::KeepOpen)
                && action_button(ui, theme, "Cancel", ButtonKind::Secondary)
            {
                outcome = DialogOutcome::Closed;
            }
        });
    });
    outcome
}

fn show_builtin_shortcuts_reference(ui: &mut Ui, theme: &ThemeColors) {
    const GROUPS: &[ShortcutGroup<'static>] = &[
        ShortcutGroup {
            title: "File",
            items: &[
                ("New document", "Ctrl+N"),
                ("Open", "Ctrl+O"),
                ("Save / Save As", "Ctrl+S / Ctrl+Shift+S"),
                ("Export", "Ctrl+E"),
                ("Close tab", "Ctrl+W"),
                ("Reopen closed tab", "Ctrl+Shift+T"),
                ("Settings", "Ctrl+,"),
                ("Quit", "Ctrl+Q"),
            ],
        },
        ShortcutGroup {
            title: "Edit & clipboard",
            items: &[
                ("Undo / Redo", "Ctrl+Z / Ctrl+Shift+Z"),
                ("Cut / Copy / Copy merged", "Ctrl+X / Ctrl+C / Ctrl+Shift+C"),
                ("Paste / Paste as new layer", "Ctrl+V / Ctrl+Shift+V"),
                ("Delete", "Del / Backspace"),
            ],
        },
        ShortcutGroup {
            title: "Canvas & navigation",
            items: &[
                ("Pan canvas", "Space + Drag / Middle-Drag"),
                ("Zoom in / out", "Scroll / Pinch / Ctrl+±"),
                ("Fit / 100%", "Ctrl+0 / Ctrl+1"),
                ("Toggle pixel grid", "'"),
                ("Toggle sidebars (Zen)", "Tab"),
                ("Switch tabs", "Ctrl+Tab / Ctrl+Shift+Tab"),
            ],
        },
        ShortcutGroup {
            title: "Painting & colors",
            items: &[
                ("Resize brush", "[ / ] or Ctrl+Alt+Drag"),
                ("Temporary eyedropper", "Hold Alt"),
                ("Swap FG / BG", "X"),
                ("Default Black / White", "D"),
                ("Secondary color stroke", "Right-click drag"),
            ],
        },
        ShortcutGroup {
            title: "Selection & transform",
            items: &[
                ("Select all / Deselect", "Ctrl+A / Ctrl+D"),
                ("Invert selection", "Ctrl+Shift+I"),
                ("Add / Subtract / Intersect", "Shift / Alt / Shift+Alt"),
                ("Lock 1:1 / Snap 15°", "Hold Shift"),
                ("Nudge floating selection", "Arrows / Shift+Arrows"),
                ("Commit / Cancel draft", "Enter / Esc"),
            ],
        },
        ShortcutGroup {
            title: "Layers & adjustments",
            items: &[
                ("New / Duplicate layer", "Ctrl+Shift+N / Ctrl+J"),
                ("Solo / Unsolo layer", "Alt+Click Eye"),
                ("Levels / Curves", "Ctrl+L / Ctrl+M"),
                ("Invert colors", "Ctrl+I"),
            ],
        },
    ];
    show_shortcuts_reference_list(ui, theme, GROUPS);
}

fn swallow_capture_navigation_keys(ctx: &egui::Context) {
    // Swallow navigation keys while capturing so focus never jumps off the active capture.
    ctx.input_mut(|i| {
        i.events.retain(|e| {
            !matches!(
                e,
                egui::Event::Key {
                    key,
                    modifiers,
                    pressed: true,
                    ..
                } if matches!(
                    key,
                    Key::Tab
                        | Key::ArrowUp
                        | Key::ArrowDown
                        | Key::ArrowLeft
                        | Key::ArrowRight
                        | Key::Enter
                        | Key::Space
                ) && !modifiers.ctrl
                    && !modifiers.command
            )
        });
    });
}

fn ensure_keybind_draft(draft: &mut Vec<(ToolKind, Option<char>)>) {
    if draft.len() == TOOL_COUNT {
        let mut seen = 0u32;
        for &(tool, _) in draft.iter() {
            seen |= 1 << tool.dropdown_index();
        }
        if seen == (1u32 << TOOL_COUNT) - 1 {
            return;
        }
    }
    let defaults = AppState::default_tool_keybinds();
    let mut keys: [Option<char>; TOOL_COUNT] = [None; TOOL_COUNT];
    let mut present = [false; TOOL_COUNT];
    for &(tool, key) in draft.iter() {
        let idx = tool.dropdown_index() as usize;
        if idx < TOOL_COUNT && !present[idx] {
            present[idx] = true;
            keys[idx] = key;
        }
    }
    let mut next = Vec::with_capacity(TOOL_COUNT);
    for tool in TOOLS {
        let idx = tool.dropdown_index() as usize;
        let key = if present[idx] {
            keys[idx]
        } else {
            defaults
                .iter()
                .find(|(t, _)| *t == tool)
                .map(|(_, k)| *k)
                .unwrap_or(None)
        };
        next.push((tool, key));
    }
    *draft = next;
}

fn capture_keybind_input(
    ctx: &egui::Context,
    draft: &mut [(ToolKind, Option<char>)],
    capturing: &mut Option<ToolKind>,
    error: &mut Option<String>,
) {
    let Some(tool) = *capturing else {
        return;
    };
    let chosen = ctx.input(|i| {
        if i.modifiers.ctrl || i.modifiers.alt || i.modifiers.command || i.modifiers.mac_cmd {
            return None;
        }
        i.events
            .iter()
            .find_map(|e| match e {
                egui::Event::Text(t) => t.chars().next().filter(|c| c.is_ascii()),
                _ => None,
            })
            .or_else(|| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Key {
                        physical_key: Some(pk),
                        pressed: true,
                        repeat: false,
                        ..
                    } => egui_key_to_char(*pk),
                    _ => None,
                })
            })
    });
    if let Some(ch) = chosen {
        match try_assign_keybind(draft, tool, ch) {
            Ok(()) => {
                *capturing = None;
                *error = None;
            }
            Err(msg) => *error = Some(msg),
        }
    }
}

fn egui_key_to_char(key: Key) -> Option<char> {
    let name = key.name();
    let bytes = name.as_bytes();
    (bytes.len() == 1 && bytes[0].is_ascii_alphanumeric())
        .then(|| bytes[0].to_ascii_lowercase() as char)
}

fn show_delete_layer(
    ui: &mut Ui,
    theme: &ThemeColors,
    owner_tab_id: u64,
    layer_idx: usize,
    layer_name: &str,
) -> DialogOutcome {
    let message =
        format!("Delete layer \"{layer_name}\"? This cannot be undone from this dialog.");
    match show_confirm_delete_body(ui, theme, "Delete layer", message, "Delete") {
        Some(ConfirmAction::Confirm) => DialogOutcome::ConfirmDeleteLayer {
            owner_tab_id,
            layer_idx,
        },
        Some(ConfirmAction::Cancel) => DialogOutcome::Closed,
        None => DialogOutcome::KeepOpen,
    }
}

fn show_update_dialog(
    ui: &mut Ui,
    theme: &ThemeColors,
    update: &UpdateDialogState,
    just_opened: bool,
) -> DialogOutcome {
    let packaged;
    let version_str;
    let view = match update {
        UpdateDialogState::Checking => UpdateDialogView::Checking,
        UpdateDialogState::UpToDate { current_version } => {
            let ver = if current_version.is_empty() {
                packaged = updater::packaged_version().to_string();
                packaged.as_str()
            } else {
                current_version.as_str()
            };
            UpdateDialogView::UpToDate {
                current_version: ver,
            }
        }
        UpdateDialogState::Available(info) => {
            version_str = info.version.to_string();
            UpdateDialogView::Available(UpdateDialogSummary {
                version: &version_str,
                tag_name: &info.tag_name,
                release_page_url: &info.release_page_url,
            })
        }
        UpdateDialogState::ManualAvailable {
            version,
            tag_name,
            release_page_url,
        } => UpdateDialogView::ManualAvailable(UpdateDialogSummary {
            version,
            tag_name,
            release_page_url,
        }),
        UpdateDialogState::Downloading { version } => UpdateDialogView::Downloading { version },
        UpdateDialogState::Error(message) => UpdateDialogView::Error(message),
    };
    match show_update_dialog_body(ui, theme, view, just_opened) {
        Some(UpdateDialogAction::DownloadAndInstall) => match update {
            UpdateDialogState::Available(info) => DialogOutcome::DownloadUpdate(info.clone()),
            _ => DialogOutcome::KeepOpen,
        },
        Some(UpdateDialogAction::ViewRelease) => match update {
            UpdateDialogState::Available(info) => {
                DialogOutcome::OpenUrl(info.release_page_url.clone())
            }
            UpdateDialogState::ManualAvailable {
                release_page_url, ..
            } => DialogOutcome::OpenUrl(release_page_url.clone()),
            _ => DialogOutcome::KeepOpen,
        },
        Some(UpdateDialogAction::Close) => DialogOutcome::Closed,
        None => DialogOutcome::KeepOpen,
    }
}

fn show_settings(
    ui: &mut Ui,
    theme: &ThemeColors,
    state: &AppState,
    just_opened: bool,
) -> DialogOutcome {
    let mut gpu = state.gpu_compositing_enabled();
    let mut pressure_size = state.pressure_size;
    let mut pressure_opacity = state.pressure_opacity;
    let mut gpu_changed = false;
    let mut pressure_size_changed = false;
    let mut pressure_opacity_changed = false;

    let settings_outcome = show_settings_body(
        ui,
        theme,
        state.color_theme,
        state.check_updates_on_launch,
        just_opened,
        |ui, theme| {
            settings_section_heading(ui, theme, "CANVAS & INPUT");
            if settings_toggle_row(
                ui,
                theme,
                &mut gpu,
                "GPU compositing",
                Some("Hardware-accelerated layer rendering"),
            ) {
                gpu_changed = true;
            }
            if settings_toggle_row(
                ui,
                theme,
                &mut pressure_size,
                "Stylus pressure: Size",
                Some("Vary brush size with pen pressure"),
            ) {
                pressure_size_changed = true;
            }
            if settings_toggle_row(
                ui,
                theme,
                &mut pressure_opacity,
                "Stylus pressure: Opacity",
                Some("Vary brush opacity with pen pressure"),
            ) {
                pressure_opacity_changed = true;
            }
        },
    );

    let changes = PaintSettingsChanges {
        theme: settings_outcome.theme,
        gpu_compositing: gpu_changed.then_some(gpu),
        pressure_size: pressure_size_changed.then_some(pressure_size),
        pressure_opacity: pressure_opacity_changed.then_some(pressure_opacity),
        check_updates_on_launch: settings_outcome.check_updates_on_launch,
    };

    if !changes.is_empty() || settings_outcome.check_for_updates {
        DialogOutcome::SettingsUpdated {
            changes,
            close: settings_outcome.closed,
            check_for_updates: settings_outcome.check_for_updates,
        }
    } else if settings_outcome.closed {
        DialogOutcome::Closed
    } else {
        DialogOutcome::KeepOpen
    }
}

fn show_about(ui: &mut Ui, theme: &ThemeColors, just_opened: bool) -> DialogOutcome {
    if show_about_body(ui, theme, &ABOUT_INFO, just_opened) {
        DialogOutcome::Closed
    } else {
        DialogOutcome::KeepOpen
    }
}

fn show_alert(
    ui: &mut Ui,
    theme: &ThemeColors,
    title: &str,
    message: &str,
    just_opened: bool,
) -> DialogOutcome {
    if show_alert_body(ui, theme, title, message, just_opened) {
        DialogOutcome::Closed
    } else {
        DialogOutcome::KeepOpen
    }
}

fn show_overwrite_confirm(
    ui: &mut Ui,
    theme: &ThemeColors,
    path: &mut PathBuf,
    pending: &mut PendingOverwrite,
) -> DialogOutcome {
    match show_overwrite_confirm_body(ui, theme, path) {
        Some(ConfirmAction::Confirm) => DialogOutcome::ConfirmOverwrite {
            path: std::mem::take(path),
            pending: std::mem::replace(
                pending,
                PendingOverwrite::Export {
                    tab_id: 0,
                    jpeg_quality: 0,
                },
            ),
        },
        Some(ConfirmAction::Cancel) => DialogOutcome::Closed,
        None => DialogOutcome::KeepOpen,
    }
}

/// Recompute the locked dimension after `changed` is edited. `changed_is_width` selects the axis.
fn scale_dim_with_aspect(changed: i32, aspect: f64, changed_is_width: bool) -> i32 {
    let next = if changed_is_width {
        (changed as f64 / aspect).round() as i32
    } else {
        (changed as f64 * aspect).round() as i32
    };
    next.clamp(CANVAS_DIM_MIN, CANVAS_DIM_MAX)
}

fn scale_filter_index(filter: ScaleFilter) -> usize {
    filter as usize
}

fn scale_filter_from_index(idx: usize) -> ScaleFilter {
    [
        ScaleFilter::Nearest,
        ScaleFilter::Bilinear,
        ScaleFilter::Bicubic,
        ScaleFilter::Lanczos3,
    ]
    .get(idx)
    .copied()
    .unwrap_or_default()
}

fn export_format_index(format: ExportFormat) -> usize {
    format as usize
}

#[allow(clippy::too_many_arguments)]
fn show_scale_image(
    ui: &mut Ui,
    theme: &ThemeColors,
    width: &mut i32,
    height: &mut i32,
    lock_aspect: &mut bool,
    aspect: f64,
    filter: &mut ScaleFilter,
    just_opened: bool,
) -> DialogOutcome {
    heading(ui, theme, "Scale image");
    let prev_w = *width;
    let prev_h = *height;
    let preset_picked = dim_pair_with_presets(ui, theme, width, height);
    *width = (*width).clamp(CANVAS_DIM_MIN, CANVAS_DIM_MAX);
    *height = (*height).clamp(CANVAS_DIM_MIN, CANVAS_DIM_MAX);
    ui.add_space(6.0);
    ui.checkbox(lock_aspect, "Lock aspect ratio");
    if *lock_aspect && !preset_picked {
        if *width != prev_w {
            *height = scale_dim_with_aspect(*width, aspect, true);
        } else if *height != prev_h {
            *width = scale_dim_with_aspect(*height, aspect, false);
        }
    }
    ui.add_space(8.0);
    muted_label(ui, theme, "Resampling");
    ui.add_space(4.0);
    let mut filter_idx = scale_filter_index(*filter);
    segmented_control(
        ui,
        theme,
        &["Nearest", "Bilinear", "Bicubic", "Lanczos3"],
        &mut filter_idx,
    );
    *filter = scale_filter_from_index(filter_idx);
    ui.add_space(12.0);
    confirm_cancel_row(
        ui,
        theme,
        just_opened,
        "Scale",
        ButtonKind::Primary,
        || DialogOutcome::ScaleImage {
            width: *width as u32,
            height: *height as u32,
            filter: *filter,
        },
    )
}

fn show_export_image(
    ui: &mut Ui,
    theme: &ThemeColors,
    format: &mut ExportFormat,
    jpeg_quality: &mut u8,
    just_opened: bool,
) -> DialogOutcome {
    heading(ui, theme, "Export image");
    muted_label(ui, theme, "Format");
    ui.add_space(4.0);
    let labels = ExportFormat::ALL.map(|f| f.label());
    let mut format_idx = export_format_index(*format);
    segmented_control(ui, theme, &labels, &mut format_idx);
    *format = ExportFormat::ALL[format_idx];
    ui.add_space(8.0);
    if *format == ExportFormat::Jpeg {
        muted_label(ui, theme, "Quality");
        ui.add_space(4.0);
        let mut quality = (*jpeg_quality).clamp(1, 100) as i32;
        ui.horizontal(|ui| {
            widgets::slider(ui, theme, &mut quality, 1, 100, 180.0);
            ui.label(
                egui::RichText::new(format!("{quality}%"))
                    .size(12.0)
                    .color(theme.text_secondary)
                    .monospace(),
            );
        });
        *jpeg_quality = quality.clamp(1, 100) as u8;
    } else if *format == ExportFormat::Psd {
        muted_label(ui, theme, "Layered Photoshop file (preserves layers)");
    } else if format.is_lossless() {
        muted_label(ui, theme, "Lossless format");
    }
    if *format == ExportFormat::Gif {
        muted_label(ui, theme, "256-color palette");
    }
    ui.add_space(12.0);
    confirm_cancel_row(
        ui,
        theme,
        just_opened,
        "Choose File…",
        ButtonKind::Primary,
        || DialogOutcome::ExportImage {
            format: *format,
            jpeg_quality: (*jpeg_quality).clamp(1, 100),
        },
    )
}

fn show_flatten_save_warning(
    ui: &mut Ui,
    theme: &ThemeColors,
    tab_id: u64,
    path: &Path,
    close_after: bool,
    quit_after: bool,
) -> DialogOutcome {
    heading(ui, theme, "Flatten warning");
    body_label(
        ui,
        theme,
        "Saving a multi-layer document to this format flattens its layers and discards layer metadata.",
    );
    ui.add_space(4.0);
    muted_label(ui, theme, path.display().to_string());
    ui.add_space(12.0);
    let mut outcome = DialogOutcome::KeepOpen;
    // Right-to-left layout renders visually left-to-right as:
    // [Cancel (Secondary)] [Flatten & Save (Danger)] [Export Copy (Secondary)] [Save as .ora (Primary)].
    right_aligned_row(ui, |ui| {
        if action_button(ui, theme, "Save as .ora", ButtonKind::Primary) {
            outcome = DialogOutcome::FlattenWarningSaveOra {
                tab_id,
                path: path.to_path_buf(),
                close_after,
                quit_after,
            };
        }
        if matches!(outcome, DialogOutcome::KeepOpen)
            && action_button(ui, theme, "Export Copy", ButtonKind::Secondary)
        {
            outcome = DialogOutcome::FlattenWarningExportCopy {
                tab_id,
                path: path.to_path_buf(),
            };
        }
        if matches!(outcome, DialogOutcome::KeepOpen)
            && action_button(ui, theme, "Flatten & Save", ButtonKind::Danger)
        {
            outcome = DialogOutcome::FlattenWarningFlattenAndSave {
                tab_id,
                path: path.to_path_buf(),
                close_after,
                quit_after,
            };
        }
        if matches!(outcome, DialogOutcome::KeepOpen)
            && action_button(ui, theme, "Cancel", ButtonKind::Secondary)
        {
            outcome = DialogOutcome::Closed;
        }
    });
    outcome
}

const LIVE_FILTER_LABEL_WIDTH: f32 = 80.0;
const LIVE_FILTER_SLIDER_WIDTH: f32 = 160.0;
const LIVE_FILTER_VALUE_WIDTH: f32 = 56.0;
const LIVE_FILTER_ROW_HEIGHT: f32 = 18.0;

fn live_filter_slider_row(
    ui: &mut Ui,
    theme: &ThemeColors,
    label: &str,
    add_slider: impl FnOnce(&mut Ui) -> (egui::Response, f64, String),
) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(LIVE_FILTER_LABEL_WIDTH, LIVE_FILTER_ROW_HEIGHT),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_width(LIVE_FILTER_LABEL_WIDTH);
                ui.add(
                    egui::Label::new(egui::RichText::new(label).color(theme.text_secondary))
                        .truncate(),
                );
            },
        );
        let (slider, slider_value, value_text) = add_slider(ui);
        slider.widget_info(|| egui::WidgetInfo::slider(ui.is_enabled(), slider_value, label));
        ui.allocate_ui_with_layout(
            Vec2::new(LIVE_FILTER_VALUE_WIDTH, LIVE_FILTER_ROW_HEIGHT),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.set_min_width(LIVE_FILTER_VALUE_WIDTH);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(value_text)
                            .size(12.0)
                            .color(theme.text_secondary)
                            .monospace(),
                    )
                    .truncate(),
                );
            },
        );
    });
}

fn scaled_slider_row(
    ui: &mut Ui,
    theme: &ThemeColors,
    label: &str,
    value: &mut f32,
    range: std::ops::RangeInclusive<i32>,
    scale: f32,
    format_value: impl FnOnce(f32) -> String,
) {
    live_filter_slider_row(ui, theme, label, |ui| {
        let mut steps = (*value / scale).round() as i32;
        let response = widgets::slider(
            ui,
            theme,
            &mut steps,
            *range.start(),
            *range.end(),
            LIVE_FILTER_SLIDER_WIDTH,
        );
        *value = steps.clamp(*range.start(), *range.end()) as f32 * scale;
        (response, *value as f64, format_value(*value))
    });
}

fn filter_int_slider_row(
    ui: &mut Ui,
    theme: &ThemeColors,
    label: &str,
    value: &mut f32,
    min: i32,
    max: i32,
    suffix: &str,
) {
    scaled_slider_row(ui, theme, label, value, min..=max, 1.0, |v| {
        format!("{}{suffix}", v as i32)
    });
}

fn live_filter_actions(
    ui: &mut Ui,
    ctx: &egui::Context,
    theme: &ThemeColors,
    reset: impl FnOnce(),
    comparing: &mut bool,
    just_opened: bool,
) -> Option<LiveFilterAction> {
    ui.add_space(12.0);
    let mut action = None;
    let mut reset_clicked = false;
    ui.horizontal(|ui| {
        if action_button(ui, theme, "Reset", ButtonKind::Secondary) {
            reset();
            reset_clicked = true;
        }
        let compare_btn = widgets::action_button_response(
            ui,
            theme,
            "Original",
            if *comparing {
                ButtonKind::Primary
            } else {
                ButtonKind::Secondary
            },
        );
        *comparing = compare_btn.is_pointer_button_down_on();
        widgets::hover_tooltip(compare_btn, "Hold to compare with original");

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if !reset_clicked
                && (action_button(ui, theme, "Apply", ButtonKind::Primary)
                    || enter_pressed(ctx, just_opened))
            {
                action = Some(LiveFilterAction::Apply);
            }
            if action.is_none() && action_button(ui, theme, "Cancel", ButtonKind::Secondary) {
                action = Some(LiveFilterAction::Cancel);
            }
        });
    });
    action
}

enum LiveFilterAction {
    Cancel,
    Apply,
}

fn live_filter_action_outcome(
    action: Option<LiveFilterAction>,
    apply: impl FnOnce() -> DialogOutcome,
) -> Option<DialogOutcome> {
    match action {
        Some(LiveFilterAction::Cancel) => Some(DialogOutcome::CancelLiveFilter),
        Some(LiveFilterAction::Apply) => Some(apply()),
        None => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn show_brightness_contrast(
    ui: &mut Ui,
    ctx: &egui::Context,
    theme: &ThemeColors,
    brightness: &mut f32,
    contrast: &mut f32,
    last_applied: &mut (f32, f32),
    comparing: &mut bool,
    just_opened: bool,
) -> DialogOutcome {
    heading(ui, theme, "Brightness / Contrast");
    filter_int_slider_row(ui, theme, "Brightness", brightness, -100, 100, "");
    filter_int_slider_row(ui, theme, "Contrast", contrast, -100, 100, "");
    let action = live_filter_actions(
        ui,
        ctx,
        theme,
        || {
            *brightness = 0.0;
            *contrast = 0.0;
        },
        comparing,
        just_opened,
    );
    if let Some(outcome) = live_filter_action_outcome(action, || {
        DialogOutcome::ApplyBrightnessContrast {
            brightness: *brightness,
            contrast: *contrast,
        }
    }) {
        return outcome;
    }
    if (*brightness, *contrast) != *last_applied {
        *last_applied = (*brightness, *contrast);
        DialogOutcome::PreviewBrightnessContrast {
            brightness: *brightness,
            contrast: *contrast,
        }
    } else {
        DialogOutcome::KeepOpen
    }
}

#[allow(clippy::too_many_arguments)]
fn show_hue_saturation(
    ui: &mut Ui,
    ctx: &egui::Context,
    theme: &ThemeColors,
    hue: &mut f32,
    saturation: &mut f32,
    lightness: &mut f32,
    last_applied: &mut (f32, f32, f32),
    comparing: &mut bool,
    just_opened: bool,
) -> DialogOutcome {
    heading(ui, theme, "Hue / Saturation");
    filter_int_slider_row(ui, theme, "Hue", hue, -180, 180, "°");
    filter_int_slider_row(ui, theme, "Saturation", saturation, -100, 100, "");
    filter_int_slider_row(ui, theme, "Lightness", lightness, -100, 100, "");
    let action = live_filter_actions(
        ui,
        ctx,
        theme,
        || {
            *hue = 0.0;
            *saturation = 0.0;
            *lightness = 0.0;
        },
        comparing,
        just_opened,
    );
    if let Some(outcome) = live_filter_action_outcome(action, || {
        DialogOutcome::ApplyHueSaturation {
            hue: *hue,
            saturation: *saturation,
            lightness: *lightness,
        }
    }) {
        return outcome;
    }
    if (*hue, *saturation, *lightness) != *last_applied {
        *last_applied = (*hue, *saturation, *lightness);
        DialogOutcome::PreviewHueSaturation {
            hue: *hue,
            saturation: *saturation,
            lightness: *lightness,
        }
    } else {
        DialogOutcome::KeepOpen
    }
}

fn show_gaussian_blur(
    ui: &mut Ui,
    ctx: &egui::Context,
    theme: &ThemeColors,
    radius: &mut f32,
    last_applied: &mut f32,
    comparing: &mut bool,
    just_opened: bool,
) -> DialogOutcome {
    heading(ui, theme, "Gaussian blur");
    scaled_slider_row(ui, theme, "Radius", radius, 0..=64, 0.5, |r| {
        format!("{r:.1} px")
    });
    let action = live_filter_actions(
        ui,
        ctx,
        theme,
        || {
            *radius = 0.0;
        },
        comparing,
        just_opened,
    );
    if let Some(outcome) = live_filter_action_outcome(action, || {
        DialogOutcome::ApplyGaussianBlur { radius: *radius }
    }) {
        return outcome;
    }
    if (*radius - *last_applied).abs() > 0.01 {
        *last_applied = *radius;
        DialogOutcome::PreviewGaussianBlur { radius: *radius }
    } else {
        DialogOutcome::KeepOpen
    }
}

fn channel_stroke_color(theme: &ThemeColors, channel: ToneChannel) -> Color32 {
    match channel {
        ToneChannel::Rgb => theme.accent,
        ToneChannel::Red => Color32::from_rgb(235, 87, 87),
        ToneChannel::Green => Color32::from_rgb(78, 201, 112),
        ToneChannel::Blue => Color32::from_rgb(75, 156, 229),
    }
}

fn channel_hist_fill(theme: &ThemeColors, channel: ToneChannel, alpha: u8) -> Color32 {
    match channel {
        ToneChannel::Rgb => {
            if theme.dark {
                Color32::from_rgba_unmultiplied(215, 215, 222, alpha)
            } else {
                Color32::from_rgba_unmultiplied(55, 58, 66, alpha)
            }
        }
        ToneChannel::Red => Color32::from_rgba_unmultiplied(235, 87, 87, alpha),
        ToneChannel::Green => Color32::from_rgba_unmultiplied(78, 201, 112, alpha),
        ToneChannel::Blue => Color32::from_rgba_unmultiplied(75, 156, 229, alpha),
    }
}

fn paint_histogram_bars(
    painter: &egui::Painter,
    rect: egui::Rect,
    theme: &ThemeColors,
    histogram: &Histogram,
    channel: ToneChannel,
    alpha: u8,
) {
    let bins = histogram.bins(channel);
    // Normalize against interior bins (1..255) first so large pure-white/black backgrounds
    // don't crush midtone detail into a flat line.
    let interior_max = bins[1..255].iter().copied().max().unwrap_or(0);
    let peak = if interior_max > 0 {
        interior_max
    } else {
        bins.iter().copied().max().unwrap_or(0)
    };
    if peak == 0 {
        return;
    }
    let scale_max = (peak as f32).sqrt();
    let fill = channel_hist_fill(theme, channel, alpha);
    let bar_w = rect.width() / 256.0;
    let h = rect.height();
    let bottom = rect.bottom();
    for (i, &count) in bins.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let norm = ((count as f32).sqrt() / scale_max).clamp(0.0, 1.0);
        let bh = (norm * h).max(1.0);
        let x0 = rect.left() + i as f32 * bar_w;
        let x1 = (x0 + bar_w.max(1.0)).min(rect.right());
        painter.rect_filled(
            egui::Rect::from_min_max(egui::pos2(x0, bottom - bh), egui::pos2(x1, bottom)),
            0.0,
            fill,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn show_levels(
    ui: &mut Ui,
    ctx: &egui::Context,
    theme: &ThemeColors,
    channel: &mut ToneChannel,
    params: &mut LevelsParams,
    last_applied: &mut LevelsParams,
    histogram: &Histogram,
    comparing: &mut bool,
    just_opened: bool,
) -> DialogOutcome {
    heading(ui, theme, "Levels");
    let mut ch_idx = channel.index();
    widgets::segmented_control_full_width(
        ui,
        theme,
        &["RGB", "Red", "Green", "Blue"],
        &mut ch_idx,
    );
    *channel = ToneChannel::from_index(ch_idx);
    ui.add_space(8.0);

    // Live histogram box with input black / midtone / white indicators.
    let hist_w = ui.available_width().max(200.0);
    let hist_h = 74.0;
    let (hist_rect, hist_resp) = ui.allocate_exact_size(Vec2::new(hist_w, hist_h), Sense::click_and_drag());
    let painter = ui.painter();
    painter.rect_filled(hist_rect, CornerRadius::same(6), theme.bg_elevated);
    for q in 1..4 {
        let x = hist_rect.left() + hist_rect.width() * (q as f32 / 4.0);
        painter.vline(x, hist_rect.y_range().shrink(2.0), Stroke::new(1.0, theme.border_subtle));
    }
    paint_histogram_bars(
        painter,
        hist_rect.shrink2(Vec2::new(2.0, 4.0)),
        theme,
        histogram,
        *channel,
        175,
    );

    let ch = params.channel_mut(*channel);
    let inner_x0 = hist_rect.left() + 2.0;
    let inner_w = (hist_rect.width() - 4.0).max(1.0);
    let bx = inner_x0 + (ch.in_black as f32 / 255.0) * inner_w;
    let wx = inner_x0 + (ch.in_white as f32 / 255.0) * inner_w;
    let mid_t = 0.5_f32.powf(ch.gamma.clamp(0.1, 4.0));
    let mx = bx + (wx - bx) * mid_t;

    // Allow dragging directly on the histogram to adjust the nearest black/mid/white stop.
    let drag_id = Id::unique("wooly_levels_hist_drag");
    let mut drag_handle: Option<u8> = ui.data(|d| d.get_temp(drag_id));
    if hist_resp.drag_started() || hist_resp.clicked() {
        if let Some(pos) = hist_resp.interact_pointer_pos() {
            let d_b = (pos.x - bx).abs();
            let d_m = (pos.x - mx).abs();
            let d_w = (pos.x - wx).abs();
            drag_handle = Some(if d_b <= d_m && d_b <= d_w {
                0
            } else if d_w <= d_m {
                2
            } else {
                1
            });
        }
    }
    if hist_resp.dragged() || hist_resp.clicked() {
        if let (Some(handle), Some(pos)) = (drag_handle, hist_resp.interact_pointer_pos()) {
            let t = ((pos.x - inner_x0) / inner_w).clamp(0.0, 1.0);
            match handle {
                0 => {
                    let v = (t * 255.0).round() as u8;
                    ch.in_black = v.min(ch.in_white.saturating_sub(1));
                }
                2 => {
                    let v = (t * 255.0).round() as u8;
                    ch.in_white = v.max(ch.in_black.saturating_add(1));
                }
                _ => {
                    let span = (wx - bx).max(4.0);
                    let mt = ((pos.x - bx) / span).clamp(0.05, 0.95);
                    ch.gamma = (mt.ln() / 0.5_f32.ln()).clamp(0.1, 4.0);
                }
            }
        }
    }
    if !ui.input(|i| i.pointer.primary_down()) {
        drag_handle = None;
    }
    ui.data_mut(|d| {
        if let Some(h) = drag_handle {
            d.insert_temp(drag_id, h);
        } else {
            d.remove_temp::<u8>(drag_id);
        }
    });

    // Recompute marker x positions after potential direct drag.
    let bx = inner_x0 + (ch.in_black as f32 / 255.0) * inner_w;
    let wx = inner_x0 + (ch.in_white as f32 / 255.0) * inner_w;
    let mx = bx + (wx - bx) * 0.5_f32.powf(ch.gamma.clamp(0.1, 4.0));
    let accent = channel_stroke_color(theme, *channel);
    painter.vline(bx, hist_rect.y_range().shrink(1.0), Stroke::new(1.0, theme.text_secondary));
    painter.vline(mx, hist_rect.y_range().shrink(1.0), Stroke::new(1.0, accent));
    painter.vline(wx, hist_rect.y_range().shrink(1.0), Stroke::new(1.0, theme.text_primary));
    for (x, fill_c) in [
        (bx, Color32::from_gray(24)),
        (mx, Color32::from_gray(140)),
        (wx, Color32::from_gray(242)),
    ] {
        let tip = egui::pos2(x, hist_rect.bottom() - 7.0);
        let tri = vec![
            tip,
            egui::pos2(x - 4.5, hist_rect.bottom() - 1.0),
            egui::pos2(x + 4.5, hist_rect.bottom() - 1.0),
        ];
        painter.add(egui::Shape::convex_polygon(
            tri,
            fill_c,
            Stroke::new(1.0, theme.border_strong),
        ));
    }
    painter.rect_stroke(
        hist_rect,
        CornerRadius::same(6),
        Stroke::new(1.0, theme.border_subtle),
        egui::StrokeKind::Inside,
    );

    ui.add_space(8.0);
    ui.horizontal(|ui| {
        muted_label(ui, theme, "Input Levels");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let auto_btn = widgets::toolbar_action_button_response(ui, theme, "Auto", false);
            if auto_btn.clicked() {
                let (b, w) = histogram.auto_levels(*channel);
                ch.in_black = b;
                ch.in_white = w;
                ch.gamma = 1.0;
            }
            widgets::hover_tooltip(
                auto_btn,
                "Auto-stretch black and white points from histogram",
            );
        });
    });
    ui.add_space(4.0);

    let mut in_black = ch.in_black as f32;
    filter_int_slider_row(ui, theme, "Black", &mut in_black, 0, 254, "");
    ch.in_black = (in_black as u8).min(ch.in_white.saturating_sub(1));

    // Log-centered gamma slider: -100..=100 maps cleanly to 0.25..=4.0 with 0 => 1.00.
    live_filter_slider_row(ui, theme, "Gamma", |ui| {
        let mut g_steps = ((ch.gamma.clamp(0.25, 4.0).log2() / 2.0) * 100.0).round() as i32;
        let resp = widgets::slider(ui, theme, &mut g_steps, -100, 100, LIVE_FILTER_SLIDER_WIDTH);
        if resp.changed() {
            let g = 2.0_f32.powf((g_steps as f32 / 100.0) * 2.0);
            ch.gamma = (g * 100.0).round() / 100.0;
        }
        (resp, ch.gamma as f64, format!("{:.2}", ch.gamma))
    });

    let mut in_white = ch.in_white as f32;
    filter_int_slider_row(ui, theme, "White", &mut in_white, 1, 255, "");
    ch.in_white = (in_white as u8).max(ch.in_black.saturating_add(1));

    ui.add_space(6.0);
    muted_label(ui, theme, "Output Levels");
    ui.add_space(4.0);
    let mut out_black = ch.out_black as f32;
    filter_int_slider_row(ui, theme, "Out Black", &mut out_black, 0, 255, "");
    ch.out_black = out_black as u8;

    let mut out_white = ch.out_white as f32;
    filter_int_slider_row(ui, theme, "Out White", &mut out_white, 0, 255, "");
    ch.out_white = out_white as u8;

    let action = live_filter_actions(
        ui,
        ctx,
        theme,
        || {
            *params = LevelsParams::default();
        },
        comparing,
        just_opened,
    );
    if let Some(outcome) =
        live_filter_action_outcome(action, || DialogOutcome::ApplyLevels(*params))
    {
        return outcome;
    }
    if *params != *last_applied {
        *last_applied = *params;
        DialogOutcome::PreviewLevels(*params)
    } else {
        DialogOutcome::KeepOpen
    }
}

#[allow(clippy::too_many_arguments)]
fn show_curves(
    ui: &mut Ui,
    ctx: &egui::Context,
    theme: &ThemeColors,
    channel: &mut ToneChannel,
    params: &mut CurvesParams,
    last_applied: &mut CurvesParams,
    histogram: &Histogram,
    active_point: &mut Option<usize>,
    comparing: &mut bool,
    just_opened: bool,
) -> DialogOutcome {
    heading(ui, theme, "Curves");
    let prev_ch = *channel;
    let mut ch_idx = channel.index();
    widgets::segmented_control_full_width(
        ui,
        theme,
        &["RGB", "Red", "Green", "Blue"],
        &mut ch_idx,
    );
    *channel = ToneChannel::from_index(ch_idx);
    if *channel != prev_ch {
        *active_point = None;
    }
    ui.add_space(6.0);

    // Quick curve presets for the active channel.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let presets: &[(&str, &[(u8, u8)])] = &[
            ("Linear", &[(0, 0), (255, 255)]),
            ("S-Curve", &[(0, 0), (64, 48), (192, 208), (255, 255)]),
            ("Brighten", &[(0, 0), (112, 148), (255, 255)]),
            ("Darken", &[(0, 0), (144, 108), (255, 255)]),
            ("Invert", &[(0, 255), (255, 0)]),
        ];
        for &(label, pts) in presets {
            if widgets::toolbar_action_button(ui, theme, label, false) {
                *params.channel_mut(*channel) = pts.to_vec();
                *active_point = None;
            }
        }
    });
    ui.add_space(6.0);

    // Interactive curve graph + histogram underlay.
    let graph_w = ui.available_width().max(220.0);
    let graph_h = 200.0;
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(graph_w, graph_h), Sense::click_and_drag());
    let inner = rect.shrink(6.0);
    let to_screen = |x: u8, y: u8| -> egui::Pos2 {
        let nx = x as f32 / 255.0;
        let ny = 1.0 - (y as f32 / 255.0);
        egui::pos2(inner.left() + nx * inner.width(), inner.top() + ny * inner.height())
    };
    let from_screen = |p: egui::Pos2| -> (u8, u8) {
        let nx = ((p.x - inner.left()) / inner.width()).clamp(0.0, 1.0);
        let ny = (1.0 - ((p.y - inner.top()) / inner.height())).clamp(0.0, 1.0);
        ((nx * 255.0).round() as u8, (ny * 255.0).round() as u8)
    };

    let pts = params.channel_mut(*channel);
    if pts.len() < 2 {
        *pts = vec![(0, 0), (255, 255)];
    }

    // Right-click on an interior control point removes it.
    if resp.secondary_clicked() {
        if let Some(pos) = resp.interact_pointer_pos() {
            if pts.len() > 2 {
                let hit = pts
                    .iter()
                    .enumerate()
                    .skip(1)
                    .take(pts.len() - 2)
                    .min_by(|(_, a), (_, b)| {
                        to_screen(a.0, a.1)
                            .distance(pos)
                            .total_cmp(&to_screen(b.0, b.1).distance(pos))
                    });
                if let Some((idx, pt)) = hit {
                    if to_screen(pt.0, pt.1).distance(pos) <= 12.0 {
                        pts.remove(idx);
                        *active_point = None;
                    }
                }
            }
        }
    }

    // Primary press: pick nearest control point or insert a new one.
    if resp.drag_started_by(egui::PointerButton::Primary)
        || resp.clicked_by(egui::PointerButton::Primary)
    {
        if let Some(pos) = resp.interact_pointer_pos() {
            let nearest = pts.iter().enumerate().min_by(|(_, a), (_, b)| {
                to_screen(a.0, a.1)
                    .distance(pos)
                    .total_cmp(&to_screen(b.0, b.1).distance(pos))
            });
            if let Some((idx, pt)) = nearest {
                if to_screen(pt.0, pt.1).distance(pos) <= 11.0 {
                    *active_point = Some(idx);
                } else if pts.len() < 16 {
                    let (nx, ny) = from_screen(pos);
                    // Avoid duplicate X coordinates with existing points.
                    if let Some(existing) = pts.iter().position(|p| p.0 == nx) {
                        pts[existing].1 = ny;
                        *active_point = Some(existing);
                    } else {
                        let insert_idx = pts.partition_point(|p| p.0 < nx);
                        pts.insert(insert_idx, (nx, ny));
                        *active_point = Some(insert_idx);
                    }
                }
            }
        }
    }

    // Drag active point smoothly while keeping strictly ordered X coordinates.
    if resp.dragged_by(egui::PointerButton::Primary) {
        if let (Some(idx), Some(pos)) = (*active_point, resp.interact_pointer_pos()) {
            if idx < pts.len() {
                let is_interior = idx > 0 && idx + 1 < pts.len();
                if is_interior && !rect.expand(24.0).contains(pos) {
                    pts.remove(idx);
                    *active_point = None;
                } else {
                    let (mut nx, ny) = from_screen(pos);
                    if idx > 0 {
                        nx = nx.max(pts[idx - 1].0.saturating_add(1));
                    }
                    if idx + 1 < pts.len() {
                        nx = nx.min(pts[idx + 1].0.saturating_sub(1));
                    }
                    pts[idx] = (nx, ny);
                }
            }
        }
    }
    if resp.drag_stopped() {
        // Keep selection highlighted after release; clamp index safely.
        if let Some(idx) = *active_point {
            if idx >= pts.len() {
                *active_point = None;
            }
        }
    }

    // Paint curve box, grid, histogram underlay, spline, and control points.
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(6), theme.bg_elevated);
    paint_histogram_bars(painter, inner, theme, histogram, *channel, 70);
    for q in 1..4 {
        let fx = inner.left() + inner.width() * (q as f32 / 4.0);
        let fy = inner.top() + inner.height() * (q as f32 / 4.0);
        painter.vline(fx, inner.y_range(), Stroke::new(1.0, theme.border_subtle));
        painter.hline(inner.x_range(), fy, Stroke::new(1.0, theme.border_subtle));
    }
    // Identity diagonal reference line.
    painter.line_segment(
        [to_screen(0, 0), to_screen(255, 255)],
        Stroke::new(1.0, theme.border_strong),
    );

    let lut = curve_points_to_lut(pts);
    let mut curve_poly = Vec::with_capacity(65);
    for i in 0..=64usize {
        let x = ((i * 255) / 64) as u8;
        curve_poly.push(to_screen(x, lut[x as usize]));
    }
    let stroke_col = channel_stroke_color(theme, *channel);
    painter.add(egui::Shape::line(curve_poly, Stroke::new(2.0, stroke_col)));

    for (i, &(px, py)) in pts.iter().enumerate() {
        let center = to_screen(px, py);
        let selected = *active_point == Some(i);
        let r = if selected { 5.0 } else { 4.0 };
        painter.circle_filled(
            center,
            r,
            if selected {
                stroke_col
            } else {
                theme.bg_surface
            },
        );
        painter.circle_stroke(
            center,
            r,
            Stroke::new(1.5, if selected { Color32::WHITE } else { stroke_col }),
        );
    }
    painter.rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(1.0, theme.border_subtle),
        egui::StrokeKind::Inside,
    );

    ui.add_space(4.0);
    let readout = if let Some(idx) = active_point.filter(|&i| i < pts.len()) {
        format!(
            "In: {}  ·  Out: {}  (right-click point to remove)",
            pts[idx].0, pts[idx].1
        )
    } else if let Some(pos) = resp.hover_pos() {
        let (hx, _) = from_screen(pos);
        format!("In: {hx}  ·  Out: {}  (click to add point)", lut[hx as usize])
    } else {
        "Click to add · Drag to adjust · Right-click point to remove".to_owned()
    };
    muted_label(ui, theme, readout);

    let action = live_filter_actions(
        ui,
        ctx,
        theme,
        || {
            *params = CurvesParams::default();
            *active_point = None;
        },
        comparing,
        just_opened,
    );
    if let Some(outcome) =
        live_filter_action_outcome(action, || DialogOutcome::ApplyCurves(params.clone()))
    {
        return outcome;
    }
    if *params != *last_applied {
        *last_applied = params.clone();
        DialogOutcome::PreviewCurves(params.clone())
    } else {
        DialogOutcome::KeepOpen
    }
}

fn show_crash_recovery(
    ui: &mut Ui,
    theme: &ThemeColors,
    entries: &[(u64, String, Option<PathBuf>)],
) -> DialogOutcome {
    let items: Vec<CrashRecoveryItem<'_>> = entries
        .iter()
        .map(|(_tab_id, title, path)| CrashRecoveryItem {
            title: title.as_str(),
            path: path.as_deref(),
        })
        .collect();
    match show_crash_recovery_body(ui, theme, "Wooly Paint", &items) {
        Some(CrashRecoveryAction::RecoverTabs) => DialogOutcome::RecoverTabs,
        Some(CrashRecoveryAction::DiscardAll) => DialogOutcome::DiscardRecovery,
        None => DialogOutcome::KeepOpen,
    }
}

fn anchor_offset(old: u32, new: u32, align: i32) -> i32 {
    let delta = new as i32 - old as i32;
    match align {
        0 => 0,
        2 => delta,
        _ => delta / 2,
    }
}

fn fill_premul(fill: CanvasFillMode, bg_straight: [u8; 4]) -> [u8; 4] {
    match fill {
        CanvasFillMode::Transparent => [0, 0, 0, 0],
        CanvasFillMode::White => [255, 255, 255, 255],
        CanvasFillMode::BgColor => {
            let premul = straight_to_premul(&bg_straight);
            [premul[0], premul[1], premul[2], premul[3]]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use egui_kittest::kittest::Queryable;

    fn paint_marker(doc: &mut Document, x: u32, y: u32, px: [u8; 4]) {
        let i = doc.layers[0].idx(x, y);
        doc.layers[0].pixels[i..i + 4].copy_from_slice(&px);
    }

    fn pixel(doc: &Document, x: u32, y: u32) -> [u8; 4] {
        let i = doc.layers[0].idx(x, y);
        [
            doc.layers[0].pixels[i],
            doc.layers[0].pixels[i + 1],
            doc.layers[0].pixels[i + 2],
            doc.layers[0].pixels[i + 3],
        ]
    }

    #[test]
    fn resize_top_left_grow_and_crop() {
        let mut doc = Document::new(4, 4);
        doc.layers[0].pixels.fill(0);
        paint_marker(&mut doc, 0, 0, [1, 2, 3, 255]);
        paint_marker(&mut doc, 3, 3, [9, 8, 7, 255]);

        resize_document_with_anchor(
            &mut doc,
            6,
            6,
            ResizeAnchor::TopLeft,
            CanvasFillMode::White,
            [0, 0, 0, 255],
        );
        assert_eq!((doc.width, doc.height), (6, 6));
        assert_eq!(pixel(&doc, 0, 0), [1, 2, 3, 255]);
        assert_eq!(pixel(&doc, 3, 3), [9, 8, 7, 255]);
        assert_eq!(pixel(&doc, 5, 5), [255, 255, 255, 255]);

        resize_document_with_anchor(
            &mut doc,
            3,
            3,
            ResizeAnchor::TopLeft,
            CanvasFillMode::Transparent,
            [0, 0, 0, 255],
        );
        assert_eq!((doc.width, doc.height), (3, 3));
        assert_eq!(pixel(&doc, 0, 0), [1, 2, 3, 255]);
        assert_eq!(pixel(&doc, 2, 2), [0, 0, 0, 0]);
    }

    #[test]
    fn resize_center_grow_and_crop() {
        let mut doc = Document::new(4, 4);
        doc.layers[0].pixels.fill(0);
        paint_marker(&mut doc, 0, 0, [11, 22, 33, 255]);
        paint_marker(&mut doc, 3, 3, [44, 55, 66, 255]);

        resize_document_with_anchor(
            &mut doc,
            6,
            6,
            ResizeAnchor::Center,
            CanvasFillMode::Transparent,
            [0, 0, 0, 255],
        );
        // offset = (6-4)/2 = 1
        assert_eq!(pixel(&doc, 1, 1), [11, 22, 33, 255]);
        assert_eq!(pixel(&doc, 4, 4), [44, 55, 66, 255]);
        assert_eq!(pixel(&doc, 0, 0), [0, 0, 0, 0]);

        resize_document_with_anchor(
            &mut doc,
            4,
            4,
            ResizeAnchor::Center,
            CanvasFillMode::White,
            [0, 0, 0, 255],
        );
        // offset = (4-6)/2 = -1; old (1,1) maps back to (0,0)
        assert_eq!(pixel(&doc, 0, 0), [11, 22, 33, 255]);
        assert_eq!(pixel(&doc, 3, 3), [44, 55, 66, 255]);
    }

    #[test]
    fn resize_bottom_right_grow_and_crop() {
        let mut doc = Document::new(4, 4);
        doc.layers[0].pixels.fill(0);
        paint_marker(&mut doc, 0, 0, [1, 0, 0, 255]);
        paint_marker(&mut doc, 3, 3, [0, 0, 1, 255]);

        resize_document_with_anchor(
            &mut doc,
            6,
            6,
            ResizeAnchor::BottomRight,
            CanvasFillMode::BgColor,
            [10, 20, 30, 255],
        );
        // offset = 6-4 = 2
        assert_eq!(pixel(&doc, 2, 2), [1, 0, 0, 255]);
        assert_eq!(pixel(&doc, 5, 5), [0, 0, 1, 255]);
        assert_eq!(pixel(&doc, 0, 0), [10, 20, 30, 255]);

        resize_document_with_anchor(
            &mut doc,
            4,
            4,
            ResizeAnchor::BottomRight,
            CanvasFillMode::Transparent,
            [0, 0, 0, 255],
        );
        // offset = 4-6 = -2; grown content at (2,2)/(5,5) maps back to (0,0)/(3,3)
        assert_eq!(pixel(&doc, 0, 0), [1, 0, 0, 255]);
        assert_eq!(pixel(&doc, 3, 3), [0, 0, 1, 255]);
    }

    #[test]
    fn keybind_draft_rejects_brackets_and_deduplicates() {
        let mut draft = AppState::default_tool_keybinds();
        let err = try_assign_keybind(&mut draft, ToolKind::Curve, '[').unwrap_err();
        assert!(err.contains('['));
        let err = try_assign_keybind(&mut draft, ToolKind::Curve, ']').unwrap_err();
        assert!(err.contains(']'));
        assert!(draft
            .iter()
            .any(|(t, k)| *t == ToolKind::Curve && k.is_none()));

        try_assign_keybind(&mut draft, ToolKind::Curve, 'b').unwrap();
        assert!(draft
            .iter()
            .any(|(t, k)| *t == ToolKind::Curve && *k == Some('b')));
        assert!(draft
            .iter()
            .any(|(t, k)| *t == ToolKind::Brush && k.is_none()));

        try_assign_keybind(&mut draft, ToolKind::Polygon, 'B').unwrap();
        assert!(draft
            .iter()
            .any(|(t, k)| *t == ToolKind::Polygon && *k == Some('b')));
        assert!(draft
            .iter()
            .any(|(t, k)| *t == ToolKind::Curve && k.is_none()));
    }

    #[test]
    fn resize_does_not_clamp_above_8192() {
        let mut doc = Document::new(2, 2);
        resize_document_with_anchor(
            &mut doc,
            8200,
            3,
            ResizeAnchor::TopLeft,
            CanvasFillMode::Transparent,
            [0, 0, 0, 255],
        );
        assert_eq!(doc.width, 8200);
        assert_eq!(doc.height, 3);
        assert_eq!(doc.layers[0].width, 8200);
    }

    #[test]
    fn scale_dim_with_aspect_locks_and_clamps() {
        assert_eq!(scale_dim_with_aspect(200, 2.0, true), 100);
        assert_eq!(scale_dim_with_aspect(100, 2.0, false), 200);
        assert_eq!(scale_dim_with_aspect(1, 100.0, true), 1);
        assert_eq!(scale_dim_with_aspect(16384, 2.0, false), 16384);
        assert_eq!(scale_dim_with_aspect(3, 1.5, true), 2);
    }

    #[test]
    fn export_format_helpers_cover_all_raster_types() {
        assert_eq!(ExportFormat::ALL.len(), 6);
        assert_eq!(ExportFormat::Png.label(), "PNG");
        assert_eq!(ExportFormat::Jpeg.extension(), "jpg");
        assert_eq!(ExportFormat::WebP.extension(), "webp");
        assert_eq!(ExportFormat::Bmp.extension(), "bmp");
        assert_eq!(ExportFormat::Gif.extension(), "gif");
        assert_eq!(ExportFormat::Psd.label(), "PSD");
        assert_eq!(ExportFormat::Psd.extension(), "psd");
        assert!(ExportFormat::Png.is_lossless());
        assert!(ExportFormat::WebP.is_lossless());
        assert!(ExportFormat::Bmp.is_lossless());
        assert!(ExportFormat::Psd.is_lossless());
        assert!(!ExportFormat::Jpeg.is_lossless());
        assert!(!ExportFormat::Gif.is_lossless());
        assert_eq!(ExportFormat::default(), ExportFormat::Png);
    }

    #[test]
    fn keybind_draft_covers_all_nineteen_tools() {
        let mut draft = Vec::new();
        ensure_keybind_draft(&mut draft);
        assert_eq!(draft.len(), TOOLS.len());
        assert_eq!(TOOLS.len(), 19);
        for tool in TOOLS {
            assert!(
                draft.iter().any(|(bound, _)| *bound == tool),
                "missing {tool:?}"
            );
        }
        let defaults = AppState::default_tool_keybinds();
        assert_eq!(defaults.len(), 19);
        for tool in TOOLS {
            assert!(defaults.iter().any(|(bound, _)| *bound == tool));
        }
    }

    struct DialogHarnessState {
        modal: ModalDialog,
        state: AppState,
        atlas: IconAtlas,
        theme: ThemeColors,
        outcome: DialogOutcome,
        last_action: DialogOutcome,
    }

    fn dialog_harness(modal: ModalDialog) -> egui_kittest::Harness<'static, DialogHarnessState> {
        egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 800.0))
            .with_accessibility_check(false)
            .with_context_setup(|ctx| {
                super::super::theme::apply_theme(ctx, &ThemeColors::dark());
            })
            .build_ui_state(
                |ui, harness| {
                    harness.outcome = show_modal_dialog(
                        ui.ctx(),
                        &mut harness.modal,
                        &mut harness.state,
                        &mut harness.atlas,
                        &harness.theme,
                    );
                    if !matches!(harness.outcome, DialogOutcome::KeepOpen) {
                        harness.last_action =
                            std::mem::replace(&mut harness.outcome, DialogOutcome::KeepOpen);
                    }
                },
                DialogHarnessState {
                    modal,
                    state: AppState::new(),
                    atlas: IconAtlas::new(),
                    theme: ThemeColors::dark(),
                    outcome: DialogOutcome::KeepOpen,
                    last_action: DialogOutcome::KeepOpen,
                },
            )
    }

    fn switch_dialog(
        harness: &mut egui_kittest::Harness<'static, DialogHarnessState>,
        modal: ModalDialog,
    ) {
        harness.state_mut().modal = modal;
        harness.state_mut().outcome = DialogOutcome::KeepOpen;
        harness.state_mut().last_action = DialogOutcome::KeepOpen;
        harness.run_steps(2);
    }

    fn click_modal(
        harness: &mut egui_kittest::Harness<'static, DialogHarnessState>,
        label: &str,
    ) {
        harness.step();
        harness.get_by_label(label).click();
        harness.step();
    }

    fn enter_input() -> egui::RawInput {
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        raw
    }

    fn live_filter_slider_rects(
        harness: &mut egui_kittest::Harness<'static, DialogHarnessState>,
    ) -> Vec<egui::Rect> {
        let mut rects: Vec<egui::Rect> = harness
            .get_all_by_role(egui::Role::Slider)
            .map(|node| node.rect())
            .collect();
        rects.sort_by(|a, b| a.min.y.total_cmp(&b.min.y));
        rects
    }

    fn assert_slider_x_aligned(rects: &[egui::Rect], expected_count: usize, dialog: &str) {
        assert_eq!(
            rects.len(),
            expected_count,
            "{dialog} should expose {expected_count} slider widgets"
        );
        let first = rects[0];
        for (index, rect) in rects.iter().enumerate() {
            assert!(
                (rect.min.x - first.min.x).abs() <= 0.5,
                "{dialog} slider {index} min.x {} != {}",
                rect.min.x,
                first.min.x
            );
            assert!(
                (rect.max.x - first.max.x).abs() <= 0.5,
                "{dialog} slider {index} max.x {} != {}",
                rect.max.x,
                first.max.x
            );
            assert!(
                (rect.width() - LIVE_FILTER_SLIDER_WIDTH).abs() <= 0.5,
                "{dialog} slider {index} width {} != {LIVE_FILTER_SLIDER_WIDTH}",
                rect.width()
            );
        }
    }

    #[test]
    fn live_filter_sliders_share_aligned_x_bounds() {
        let mut harness = dialog_harness(ModalDialog::BrightnessContrast {
            brightness: 0.0,
            contrast: 0.0,
            last_applied: (0.0, 0.0),
        });
        let brightness_rects = live_filter_slider_rects(&mut harness);
        assert_slider_x_aligned(&brightness_rects, 2, "Brightness / Contrast");

        switch_dialog(
            &mut harness,
            ModalDialog::HueSaturation {
                hue: 0.0,
                saturation: 0.0,
                lightness: 0.0,
                last_applied: (0.0, 0.0, 0.0),
            },
        );
        let hue_rects = live_filter_slider_rects(&mut harness);
        assert_slider_x_aligned(&hue_rects, 3, "Hue / Saturation");

        switch_dialog(
            &mut harness,
            ModalDialog::GaussianBlur {
                radius: 0.0,
                last_applied: 0.0,
            },
        );
        let blur_rects = live_filter_slider_rects(&mut harness);
        assert_slider_x_aligned(&blur_rects, 1, "Gaussian Blur");

        let reference = brightness_rects[0];
        for (dialog, rects) in [
            ("Hue / Saturation", hue_rects.as_slice()),
            ("Gaussian Blur", blur_rects.as_slice()),
        ] {
            for (index, rect) in rects.iter().enumerate() {
                assert!(
                    (rect.min.x - reference.min.x).abs() <= 0.5,
                    "{dialog} slider {index} min.x {} != Brightness / Contrast {}",
                    rect.min.x,
                    reference.min.x
                );
                assert!(
                    (rect.max.x - reference.max.x).abs() <= 0.5,
                    "{dialog} slider {index} max.x {} != Brightness / Contrast {}",
                    rect.max.x,
                    reference.max.x
                );
            }
        }

        harness.ctx.fonts_mut(|fonts| {
            for label in [
                "Brightness",
                "Contrast",
                "Hue",
                "Saturation",
                "Lightness",
                "Radius",
            ] {
                let width = fonts
                    .layout_no_wrap(
                        label.to_owned(),
                        egui::FontId::proportional(13.0),
                        egui::Color32::WHITE,
                    )
                    .size()
                    .x;
                assert!(
                    width <= LIVE_FILTER_LABEL_WIDTH,
                    "label {label:?} width {width} exceeds {LIVE_FILTER_LABEL_WIDTH}"
                );
            }
            for value in ["-180°", "-100", "100", "32.0 px"] {
                let width = fonts
                    .layout_no_wrap(
                        value.to_owned(),
                        egui::FontId::monospace(12.0),
                        egui::Color32::WHITE,
                    )
                    .size()
                    .x;
                assert!(
                    width <= LIVE_FILTER_VALUE_WIDTH,
                    "value {value:?} width {width} exceeds {LIVE_FILTER_VALUE_WIDTH}"
                );
            }
        });
    }

    #[test]
    fn live_filter_preview_triggers_when_values_differ() {
        let mut harness = dialog_harness(ModalDialog::BrightnessContrast {
            brightness: 12.0,
            contrast: -4.0,
            last_applied: (0.0, 0.0),
        });
        match harness.state().last_action {
            DialogOutcome::PreviewBrightnessContrast {
                brightness,
                contrast,
            } => {
                assert_eq!((brightness, contrast), (12.0, -4.0));
            }
            ref other => panic!("expected brightness preview, got {other:?}"),
        }

        switch_dialog(
            &mut harness,
            ModalDialog::HueSaturation {
                hue: 30.0,
                saturation: 10.0,
                lightness: -5.0,
                last_applied: (0.0, 0.0, 0.0),
            },
        );
        match harness.state().last_action {
            DialogOutcome::PreviewHueSaturation {
                hue,
                saturation,
                lightness,
            } => {
                assert_eq!((hue, saturation, lightness), (30.0, 10.0, -5.0));
            }
            ref other => panic!("expected hue preview, got {other:?}"),
        }

        switch_dialog(
            &mut harness,
            ModalDialog::GaussianBlur {
                radius: 4.0,
                last_applied: 0.0,
            },
        );
        match harness.state().last_action {
            DialogOutcome::PreviewGaussianBlur { radius } => assert_eq!(radius, 4.0),
            ref other => panic!("expected blur preview, got {other:?}"),
        }
    }

    #[test]
    fn live_filter_cancel_and_escape_return_cancel_live_filter() {
        let mut harness = dialog_harness(ModalDialog::BrightnessContrast {
            brightness: 8.0,
            contrast: 2.0,
            last_applied: (8.0, 2.0),
        });
        click_modal(&mut harness, "Cancel");
        assert!(matches!(
            harness.state().last_action,
            DialogOutcome::CancelLiveFilter
        ));

        switch_dialog(
            &mut harness,
            ModalDialog::GaussianBlur {
                radius: 2.0,
                last_applied: 2.0,
            },
        );
        harness.event(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.step();
        assert!(matches!(
            harness.state().last_action,
            DialogOutcome::CancelLiveFilter
        ));
    }

    #[test]
    fn live_filter_reset_restores_identity_values() {
        let mut harness = dialog_harness(ModalDialog::BrightnessContrast {
            brightness: 40.0,
            contrast: -15.0,
            last_applied: (40.0, -15.0),
        });
        click_modal(&mut harness, "Reset");
        match &harness.state().modal {
            ModalDialog::BrightnessContrast {
                brightness,
                contrast,
                ..
            } => {
                assert_eq!((*brightness, *contrast), (0.0, 0.0));
            }
            _ => panic!("modal changed"),
        }
        match harness.state().last_action {
            DialogOutcome::PreviewBrightnessContrast {
                brightness,
                contrast,
            } => assert_eq!((brightness, contrast), (0.0, 0.0)),
            ref other => panic!("expected reset preview, got {other:?}"),
        }

        switch_dialog(
            &mut harness,
            ModalDialog::HueSaturation {
                hue: 45.0,
                saturation: 20.0,
                lightness: -8.0,
                last_applied: (45.0, 20.0, -8.0),
            },
        );
        click_modal(&mut harness, "Reset");
        match &harness.state().modal {
            ModalDialog::HueSaturation {
                hue,
                saturation,
                lightness,
                ..
            } => assert_eq!((*hue, *saturation, *lightness), (0.0, 0.0, 0.0)),
            _ => panic!("modal changed"),
        }

        switch_dialog(
            &mut harness,
            ModalDialog::GaussianBlur {
                radius: 6.5,
                last_applied: 6.5,
            },
        );
        click_modal(&mut harness, "Reset");
        match &harness.state().modal {
            ModalDialog::GaussianBlur { radius, .. } => assert_eq!(*radius, 0.0),
            _ => panic!("modal changed"),
        }
    }

    #[test]
    fn new_modals_emit_scale_export_flatten_apply_and_recovery_outcomes() {
        let mut harness = dialog_harness(ModalDialog::ScaleImage {
            width: 320,
            height: 240,
            lock_aspect: true,
            aspect: 320.0 / 240.0,
            filter: ScaleFilter::Bicubic,
        });
        click_modal(&mut harness, "Scale");
        match harness.state().last_action {
            DialogOutcome::ScaleImage {
                width,
                height,
                filter,
            } => {
                assert_eq!((width, height, filter), (320, 240, ScaleFilter::Bicubic));
            }
            ref other => panic!("expected ScaleImage, got {other:?}"),
        }

        switch_dialog(
            &mut harness,
            ModalDialog::ExportImage {
                format: ExportFormat::Jpeg,
                jpeg_quality: 82,
            },
        );
        click_modal(&mut harness, "Choose File…");
        match harness.state().last_action {
            DialogOutcome::ExportImage {
                format,
                jpeg_quality,
            } => {
                assert_eq!(format, ExportFormat::Jpeg);
                assert_eq!(jpeg_quality, 82);
            }
            ref other => panic!("expected ExportImage, got {other:?}"),
        }

        let path = PathBuf::from("/tmp/art.png");
        switch_dialog(
            &mut harness,
            ModalDialog::FlattenSaveWarning {
                tab_id: 9,
                path: path.clone(),
                close_after: true,
                quit_after: false,
            },
        );
        click_modal(&mut harness, "Save as .ora");
        match harness.state().last_action {
            DialogOutcome::FlattenWarningSaveOra {
                tab_id,
                path: ref saved,
                close_after,
                quit_after,
            } => {
                assert_eq!(tab_id, 9);
                assert_eq!(saved, &path);
                assert!(close_after);
                assert!(!quit_after);
            }
            ref other => panic!("expected FlattenWarningSaveOra, got {other:?}"),
        }

        switch_dialog(
            &mut harness,
            ModalDialog::FlattenSaveWarning {
                tab_id: 9,
                path: path.clone(),
                close_after: false,
                quit_after: true,
            },
        );
        click_modal(&mut harness, "Export Copy");
        match harness.state().last_action {
            DialogOutcome::FlattenWarningExportCopy {
                tab_id,
                path: ref saved,
            } => {
                assert_eq!(tab_id, 9);
                assert_eq!(saved, &path);
            }
            ref other => panic!("expected FlattenWarningExportCopy, got {other:?}"),
        }

        switch_dialog(
            &mut harness,
            ModalDialog::FlattenSaveWarning {
                tab_id: 4,
                path: path.clone(),
                close_after: false,
                quit_after: false,
            },
        );
        click_modal(&mut harness, "Flatten & Save");
        match harness.state().last_action {
            DialogOutcome::FlattenWarningFlattenAndSave {
                tab_id,
                path: ref saved,
                close_after,
                quit_after,
            } => {
                assert_eq!(tab_id, 4);
                assert_eq!(saved, &path);
                assert!(!close_after);
                assert!(!quit_after);
            }
            ref other => panic!("expected FlattenWarningFlattenAndSave, got {other:?}"),
        }

        switch_dialog(
            &mut harness,
            ModalDialog::BrightnessContrast {
                brightness: 5.0,
                contrast: -3.0,
                last_applied: (5.0, -3.0),
            },
        );
        click_modal(&mut harness, "Apply");
        match harness.state().last_action {
            DialogOutcome::ApplyBrightnessContrast {
                brightness,
                contrast,
            } => assert_eq!((brightness, contrast), (5.0, -3.0)),
            ref other => panic!("expected ApplyBrightnessContrast, got {other:?}"),
        }

        switch_dialog(
            &mut harness,
            ModalDialog::HueSaturation {
                hue: 12.0,
                saturation: 4.0,
                lightness: -2.0,
                last_applied: (12.0, 4.0, -2.0),
            },
        );
        click_modal(&mut harness, "Apply");
        match harness.state().last_action {
            DialogOutcome::ApplyHueSaturation {
                hue,
                saturation,
                lightness,
            } => assert_eq!((hue, saturation, lightness), (12.0, 4.0, -2.0)),
            ref other => panic!("expected ApplyHueSaturation, got {other:?}"),
        }

        switch_dialog(
            &mut harness,
            ModalDialog::GaussianBlur {
                radius: 3.5,
                last_applied: 3.5,
            },
        );
        click_modal(&mut harness, "Apply");
        match harness.state().last_action {
            DialogOutcome::ApplyGaussianBlur { radius } => assert_eq!(radius, 3.5),
            ref other => panic!("expected ApplyGaussianBlur, got {other:?}"),
        }

        switch_dialog(
            &mut harness,
            ModalDialog::CrashRecovery {
                entries: vec![
                    (1, "Sketch".into(), Some(PathBuf::from("/tmp/sketch.ora"))),
                    (2, "Untitled".into(), None),
                ],
            },
        );
        click_modal(&mut harness, "Recover Tabs");
        assert!(matches!(
            harness.state().last_action,
            DialogOutcome::RecoverTabs
        ));

        switch_dialog(
            &mut harness,
            ModalDialog::CrashRecovery {
                entries: vec![(1, "Sketch".into(), None)],
            },
        );
        click_modal(&mut harness, "Discard All");
        assert!(matches!(
            harness.state().last_action,
            DialogOutcome::DiscardRecovery
        ));
    }

    #[test]
    fn overwrite_confirm_and_keybind_capture() {
        let mut harness = dialog_harness(ModalDialog::OverwriteConfirm {
            path: PathBuf::from("/tmp/existing.png"),
            pending: PendingOverwrite::Save {
                tab_id: 5,
                close_after: false,
                quit_after: false,
            },
        });
        click_modal(&mut harness, "Replace");
        match harness.state().last_action {
            DialogOutcome::ConfirmOverwrite {
                ref path,
                pending: PendingOverwrite::Save { tab_id, .. },
            } => {
                assert_eq!(path, &PathBuf::from("/tmp/existing.png"));
                assert_eq!(tab_id, 5);
            }
            ref other => panic!("expected ConfirmOverwrite, got {other:?}"),
        }

        // Physical key fallback binds on non-Latin Text events.
        let mut draft = AppState::default_tool_keybinds();
        let mut capturing = Some(ToolKind::Brush);
        let mut error = None;
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Text("б".into()));
        raw.events.push(egui::Event::Key {
            key: Key::B,
            physical_key: Some(Key::Q),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut out = ctx.run_ui(raw, |_| {
            capture_keybind_input(&ctx, &mut draft, &mut capturing, &mut error);
        });
        out.textures_delta.clear();
        assert_eq!(capturing, None);
        assert!(draft.iter().any(|(t, k)| *t == ToolKind::Brush && *k == Some('q')));
    }

    #[test]
    fn enter_requires_no_focus_and_not_just_opened() {
        // Destructive OverwriteConfirm must NOT auto-confirm on Enter even after opening frame.
        let ctx = egui::Context::default();
        let mut modal = ModalDialog::OverwriteConfirm {
            path: PathBuf::from("/tmp/existing.png"),
            pending: PendingOverwrite::Save {
                tab_id: 1,
                close_after: false,
                quit_after: false,
            },
        };
        let mut state = AppState::new();
        let mut atlas = IconAtlas::new();
        let theme = ThemeColors::dark();
        let mut outcome = DialogOutcome::KeepOpen;
        let mut out = ctx.run_ui(enter_input(), |_ui| {
            outcome = show_modal_dialog(&ctx, &mut modal, &mut state, &mut atlas, &theme);
        });
        out.textures_delta.clear();
        assert!(
            matches!(outcome, DialogOutcome::KeepOpen),
            "Enter on the opening frame must not confirm"
        );

        let mut out = ctx.run_ui(enter_input(), |_ui| {
            outcome = show_modal_dialog(&ctx, &mut modal, &mut state, &mut atlas, &theme);
        });
        out.textures_delta.clear();
        assert!(
            matches!(outcome, DialogOutcome::KeepOpen),
            "destructive OverwriteConfirm must not auto-confirm on Enter"
        );

        // Non-destructive NewDocument ignores Enter on opening frame, then confirms on the next.
        let ctx = egui::Context::default();
        let mut new_doc = ModalDialog::NewDocument {
            width: 800,
            height: 600,
            fill: CanvasFillMode::White,
        };
        let mut out = ctx.run_ui(enter_input(), |_ui| {
            outcome = show_modal_dialog(&ctx, &mut new_doc, &mut state, &mut atlas, &theme);
        });
        out.textures_delta.clear();
        assert!(
            matches!(outcome, DialogOutcome::KeepOpen),
            "Enter on opening frame must not confirm NewDocument"
        );
        let mut out = ctx.run_ui(enter_input(), |_ui| {
            outcome = show_modal_dialog(&ctx, &mut new_doc, &mut state, &mut atlas, &theme);
        });
        out.textures_delta.clear();
        assert!(matches!(outcome, DialogOutcome::CreateNewDocument { .. }));

        // Enter on focused Cancel activates Cancel instead of the primary action.
        let mut harness = dialog_harness(ModalDialog::OverwriteConfirm {
            path: PathBuf::from("/tmp/existing.png"),
            pending: PendingOverwrite::Save {
                tab_id: 1,
                close_after: false,
                quit_after: false,
            },
        });
        harness.step();
        harness.get_by_label("Cancel").focus();
        harness.step();
        harness.key_down(egui::Key::Enter);
        harness.step();
        assert!(
            matches!(harness.state().last_action, DialogOutcome::Closed),
            "Enter on focused Cancel must cancel, not replace"
        );
        harness.key_up(egui::Key::Enter);
        harness.step();

        let mut harness = dialog_harness(ModalDialog::NewDocument {
            width: 800,
            height: 600,
            fill: CanvasFillMode::White,
        });
        harness.step();
        harness.step();
        harness.key_down(egui::Key::Enter);
        harness.step();
        assert!(matches!(
            harness.state().last_action,
            DialogOutcome::CreateNewDocument { .. }
        ));
        harness.key_up(egui::Key::Enter);
        harness.step();
    }

    #[test]
    fn escape_blocked_for_crash_recovery_and_update_downloading() {
        let mut harness = dialog_harness(ModalDialog::CrashRecovery {
            entries: vec![(1, "Sketch".into(), None)],
        });
        harness.step();
        harness.key_press(egui::Key::Escape);
        harness.step();
        assert!(matches!(harness.state().outcome, DialogOutcome::KeepOpen));

        for update in [
            UpdateDialogState::Downloading {
                version: "1.2.3".into(),
            },
            UpdateDialogState::Checking,
        ] {
            switch_dialog(&mut harness, ModalDialog::Update(update));
            harness.key_press(egui::Key::Escape);
            harness.step();
            assert!(matches!(harness.state().outcome, DialogOutcome::KeepOpen));
        }
    }

    #[test]
    fn keybind_rejects_color_shortcut_keys() {
        for ch in ['x', 'X', 'd', 'D'] {
            let mut draft = AppState::default_tool_keybinds();
            let err = try_assign_keybind(&mut draft, ToolKind::Brush, ch).unwrap_err();
            assert!(
                err.contains('x') || err.contains('d'),
                "unexpected error for {ch}: {err}"
            );
            assert!(draft
                .iter()
                .any(|(t, k)| *t == ToolKind::Brush && *k == Some('b')));
        }
    }

    #[test]
    fn manage_palettes_exports_selected_and_creates_with_fg() {
        let mut harness = dialog_harness(ModalDialog::ManagePalettes {
            selected: 1,
            rename_buf: "Pico-8".into(),
            new_name_buf: String::new(),
            error: None,
        });
        click_modal(&mut harness, "Export…");
        assert!(matches!(
            harness.state().last_action,
            DialogOutcome::ExportPalette(1)
        ));

        switch_dialog(
            &mut harness,
            ModalDialog::ManagePalettes {
                selected: 0,
                rename_buf: "Default".into(),
                new_name_buf: String::new(),
                error: None,
            },
        );
        harness.state_mut().state.fg = [255, 0, 0, 255];
        harness.step();
        let inputs: Vec<_> = harness
            .get_all_by_role(egui::Role::TextInput)
            .collect();
        assert!(inputs.len() >= 2);
        inputs[0].focus();
        inputs[0].type_text("Warm");
        click_modal(&mut harness, "Create");
        let last = harness
            .state()
            .state
            .palette_book
            .entries
            .last()
            .expect("created palette");
        assert_eq!(last.name, "Warm");
        assert_eq!(last.colors, vec![[255, 0, 0, 255]]);
    }

    #[test]
    fn modal_layer_is_set_for_non_live_filter_modals_only() {
        let mut harness = dialog_harness(ModalDialog::NewDocument {
            width: 800,
            height: 600,
            fill: CanvasFillMode::White,
        });
        harness.step();
        assert!(harness.ctx.memory(|m| m.top_modal_layer()).is_some());

        switch_dialog(
            &mut harness,
            ModalDialog::BrightnessContrast {
                brightness: 0.0,
                contrast: 0.0,
                last_applied: (0.0, 0.0),
            },
        );
        assert!(harness.ctx.memory(|m| m.top_modal_layer()).is_none());
    }

    #[test]
    fn empty_unsaved_queue_closes_modal_and_update_shows_checksum_note() {
        let mut harness = dialog_harness(ModalDialog::UnsavedChanges {
            tab_queue: Vec::new(),
            quit_after: false,
        });
        harness.step();
        assert!(matches!(harness.state().last_action, DialogOutcome::Closed));

        switch_dialog(
            &mut harness,
            ModalDialog::Update(UpdateDialogState::Available(UpdateInfo {
                version: updater::Version::new(2, 0, 0),
                tag_name: "v2.0.0".into(),
                release_page_url: "https://example.com/release".into(),
                download_url: "https://example.com/pkg.tar.gz".into(),
                asset_name: "pkg.tar.gz".into(),
                checksum_url: Some("https://example.com/SHA256SUMS.txt".into()),
            })),
        );
        harness.step();
        harness.get_by_label("Downloads are verified with SHA-256.");
    }

    #[test]
    fn scale_and_export_index_helpers_match_enum_order() {
        for (idx, filter) in [
            ScaleFilter::Nearest,
            ScaleFilter::Bilinear,
            ScaleFilter::Bicubic,
            ScaleFilter::Lanczos3,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(scale_filter_index(filter), idx);
            assert_eq!(scale_filter_from_index(idx), filter);
        }
        assert_eq!(scale_filter_from_index(99), ScaleFilter::Bilinear);
        for (idx, format) in ExportFormat::ALL.into_iter().enumerate() {
            assert_eq!(export_format_index(format), idx);
            assert_eq!(ExportFormat::ALL[idx], format);
        }
    }

    #[test]
    fn egui_key_to_char_maps_ascii_alphanumerics_only() {
        for (key, expected) in [
            (Key::A, 'a'),
            (Key::Z, 'z'),
            (Key::Num0, '0'),
            (Key::Num9, '9'),
        ] {
            assert_eq!(egui_key_to_char(key), Some(expected));
        }
        for key in [
            Key::Space,
            Key::Minus,
            Key::OpenBracket,
            Key::F1,
            Key::Escape,
            Key::Enter,
            Key::ArrowUp,
        ] {
            assert_eq!(egui_key_to_char(key), None, "{key:?}");
        }
    }

    #[test]
    fn ensure_keybind_draft_normalizes_duplicates_and_keeps_first() {
        let mut draft = vec![
            (ToolKind::Hand, Some('h')),
            (ToolKind::Brush, Some('q')),
            (ToolKind::Brush, Some('w')),
        ];
        ensure_keybind_draft(&mut draft);
        assert_eq!(draft.len(), TOOL_COUNT);
        assert_eq!(draft[0], (ToolKind::Brush, Some('q')));
        assert_eq!(draft[TOOL_COUNT - 1], (ToolKind::Hand, Some('h')));
        let defaults = AppState::default_tool_keybinds();
        for tool in TOOLS {
            if tool == ToolKind::Brush || tool == ToolKind::Hand {
                continue;
            }
            let expected = defaults.iter().find(|(t, _)| *t == tool).unwrap().1;
            let actual = draft.iter().find(|(t, _)| *t == tool).unwrap().1;
            assert_eq!(actual, expected, "default for {tool:?}");
        }

        let mut complete = AppState::default_tool_keybinds();
        complete.reverse();
        let before = complete.clone();
        ensure_keybind_draft(&mut complete);
        assert_eq!(complete, before);
    }

    #[test]
    fn capture_keybind_input_ignores_modified_and_prefers_text() {
        let ctx = egui::Context::default();
        let mut draft = AppState::default_tool_keybinds();
        let mut capturing = Some(ToolKind::Brush);
        let mut error = None;
        let mut raw = egui::RawInput::default();
        raw.events
            .push(egui::Event::ModifiersChanged(egui::Modifiers::CTRL));
        raw.events.push(egui::Event::Text("q".into()));
        raw.events.push(egui::Event::Key {
            key: Key::Q,
            physical_key: Some(Key::Q),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        });
        let mut out = ctx.run_ui(raw, |_| {
            capture_keybind_input(&ctx, &mut draft, &mut capturing, &mut error);
        });
        out.textures_delta.clear();
        assert_eq!(capturing, Some(ToolKind::Brush));
        assert!(draft
            .iter()
            .any(|(t, k)| *t == ToolKind::Brush && *k == Some('b')));
        assert!(error.is_none());

        let mut raw = egui::RawInput::default();
        raw.events
            .push(egui::Event::ModifiersChanged(egui::Modifiers::NONE));
        raw.events.push(egui::Event::Text("a".into()));
        raw.events.push(egui::Event::Key {
            key: Key::B,
            physical_key: Some(Key::B),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut out = ctx.run_ui(raw, |_| {
            capture_keybind_input(&ctx, &mut draft, &mut capturing, &mut error);
        });
        out.textures_delta.clear();
        assert_eq!(capturing, None);
        assert!(draft
            .iter()
            .any(|(t, k)| *t == ToolKind::Brush && *k == Some('a')));
    }

    #[test]
    fn capture_swallows_unmodified_navigation_keys_only() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        for key in [
            Key::Tab,
            Key::ArrowUp,
            Key::ArrowDown,
            Key::ArrowLeft,
            Key::ArrowRight,
            Key::Enter,
            Key::Space,
        ] {
            raw.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
        }
        raw.events.push(egui::Event::Key {
            key: Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        });
        raw.events.push(egui::Event::Key {
            key: Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut out = ctx.run_ui(raw, |_| {
            swallow_capture_navigation_keys(&ctx);
        });
        out.textures_delta.clear();
        let remaining = ctx.input(|i| i.events.clone());
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().any(|e| matches!(
            e,
            egui::Event::Key { key: Key::Tab, modifiers, .. } if modifiers.ctrl
        )));
        assert!(remaining.iter().any(|e| matches!(
            e,
            egui::Event::Key { key: Key::A, .. }
        )));
    }

    #[test]
    fn unsaved_changes_reports_remaining_queue_and_quit_message() {
        let mut state = AppState::new();
        let t1 = state.active_tab_id;
        let t2 = state.add_tab(Document::new(4, 4), true, false, false);
        let t3 = state.add_tab(Document::new(4, 4), true, false, false);
        let mut harness = dialog_harness(ModalDialog::UnsavedChanges {
            tab_queue: vec![t1, t2, t3],
            quit_after: false,
        });
        harness.state_mut().state = state;
        harness.step();
        harness.get_by_label_contains("documents remaining");
        harness.get_by_label("Don't Save").click();
        harness.step();
        match &harness.state().last_action {
            DialogOutcome::UnsavedDiscard {
                tab_id,
                remaining_queue,
                quit_after,
            } => {
                assert_eq!(*tab_id, t1);
                assert_eq!(remaining_queue, &vec![t2, t3]);
                assert!(!quit_after);
            }
            other => panic!("expected UnsavedDiscard, got {other:?}"),
        }

        let state = AppState::new();
        let t1 = state.active_tab_id;
        harness.state_mut().state = state;
        switch_dialog(
            &mut harness,
            ModalDialog::UnsavedChanges {
                tab_queue: vec![t1],
                quit_after: true,
            },
        );
        harness.get_by_label_contains("before quitting?");
        click_modal(&mut harness, "Save");
        match &harness.state().last_action {
            DialogOutcome::UnsavedSave {
                tab_id,
                remaining_queue,
                quit_after,
            } => {
                assert_eq!(*tab_id, t1);
                assert!(remaining_queue.is_empty());
                assert!(quit_after);
            }
            other => panic!("expected UnsavedSave, got {other:?}"),
        }
    }

    #[test]
    fn update_up_to_date_uses_provided_and_packaged_versions() {
        let mut harness = dialog_harness(ModalDialog::Update(UpdateDialogState::UpToDate {
            current_version: "9.9.9".into(),
        }));
        harness.step();
        harness.get_by_label("You are on the latest version (v9.9.9)");

        switch_dialog(
            &mut harness,
            ModalDialog::Update(UpdateDialogState::UpToDate {
                current_version: String::new(),
            }),
        );
        let expected = format!(
            "You are on the latest version (v{})",
            updater::packaged_version()
        );
        harness.get_by_label(&expected);
        harness.key_press(Key::Enter);
        harness.step();
        assert!(matches!(harness.state().last_action, DialogOutcome::Closed));

        switch_dialog(
            &mut harness,
            ModalDialog::Update(UpdateDialogState::Error("network error".into())),
        );
        harness.key_press(Key::Enter);
        harness.step();
        assert!(matches!(harness.state().last_action, DialogOutcome::Closed));
    }

    #[test]
    fn update_manual_available_opens_release_url_or_closes() {
        let mut harness = dialog_harness(ModalDialog::Update(UpdateDialogState::ManualAvailable {
            version: "3.0.0".into(),
            tag_name: "v3.0.0".into(),
            release_page_url: "https://github.com/Ldcracknell/wooly-paint/releases/tag/v3.0.0"
                .into(),
        }));
        harness.step();
        harness.get_by_label("Version 3.0.0 is available.");
        click_modal(&mut harness, "View Release");
        match &harness.state().last_action {
            DialogOutcome::OpenUrl(url) => {
                assert_eq!(
                    url,
                    "https://github.com/Ldcracknell/wooly-paint/releases/tag/v3.0.0"
                );
            }
            other => panic!("expected OpenUrl, got {other:?}"),
        }

        harness.state_mut().last_action = DialogOutcome::KeepOpen;
        click_modal(&mut harness, "Later");
        assert!(matches!(harness.state().last_action, DialogOutcome::Closed));
    }

    #[test]
    fn scale_image_outcome_uses_clamped_dimensions() {
        let mut harness = dialog_harness(ModalDialog::ScaleImage {
            width: 0,
            height: CANVAS_DIM_MAX + 100,
            lock_aspect: false,
            aspect: 1.0,
            filter: ScaleFilter::Nearest,
        });
        click_modal(&mut harness, "Scale");
        match &harness.state().last_action {
            DialogOutcome::ScaleImage {
                width,
                height,
                filter,
            } => {
                assert_eq!(*width, 1);
                assert_eq!(*height, CANVAS_DIM_MAX as u32);
                assert_eq!(*filter, ScaleFilter::Nearest);
            }
            other => panic!("expected ScaleImage, got {other:?}"),
        }
    }

    #[test]
    fn anchor_grid_click_selects_bottom_right_cell() {
        let ctx = egui::Context::default();
        let theme = ThemeColors::dark();
        let mut anchor = ResizeAnchor::Center;
        let mut start = egui::Pos2::ZERO;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0));
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            start = ui.cursor().min;
            show_anchor_grid(ui, &theme, &mut anchor);
        });
        out.textures_delta.clear();

        let cell = 22.0;
        let gap = 4.0;
        let pos = start
            + egui::vec2(
                2.0 * (cell + gap) + cell * 0.5,
                2.0 * (cell + gap) + cell * 0.5,
            );
        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        raw.events.push(egui::Event::PointerMoved(pos));
        raw.events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        let mut out = ctx.run_ui(raw, |ui| {
            show_anchor_grid(ui, &theme, &mut anchor);
        });
        out.textures_delta.clear();

        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        raw.events.push(egui::Event::PointerMoved(pos));
        raw.events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut out = ctx.run_ui(raw, |ui| {
            show_anchor_grid(ui, &theme, &mut anchor);
        });
        out.textures_delta.clear();
        assert_eq!(anchor, ResizeAnchor::BottomRight);
    }

    #[test]
    fn overwrite_confirm_moves_palette_pending_without_cloning() {
        let expected_colors = vec![[1, 2, 3, 255], [4, 5, 6, 255]];
        let mut harness = dialog_harness(ModalDialog::OverwriteConfirm {
            path: PathBuf::from("/tmp/palette.gpl"),
            pending: PendingOverwrite::Palette {
                suggested_name: "Warm".into(),
                colors: expected_colors.clone(),
            },
        });
        click_modal(&mut harness, "Replace");
        match &harness.state().last_action {
            DialogOutcome::ConfirmOverwrite {
                path,
                pending:
                    PendingOverwrite::Palette {
                        suggested_name,
                        colors,
                    },
            } => {
                assert_eq!(path, &PathBuf::from("/tmp/palette.gpl"));
                assert_eq!(suggested_name, "Warm");
                assert_eq!(colors, &expected_colors);
            }
            other => panic!("expected ConfirmOverwrite, got {other:?}"),
        }
        match &harness.state().modal {
            ModalDialog::OverwriteConfirm { path, pending } => {
                assert!(path.as_os_str().is_empty());
                assert!(matches!(
                    pending,
                    PendingOverwrite::Export {
                        tab_id: 0,
                        jpeg_quality: 0
                    }
                ));
            }
            _ => panic!("modal changed"),
        }
    }

    #[test]
    fn flatten_save_warning_button_order_and_blocks_enter() {
        let mut harness = dialog_harness(ModalDialog::FlattenSaveWarning {
            tab_id: 1,
            path: PathBuf::from("/tmp/art.png"),
            close_after: false,
            quit_after: false,
        });
        harness.run_steps(2);

        let cancel = harness.get_by_label("Cancel").rect();
        let flatten = harness.get_by_label("Flatten & Save").rect();
        let export = harness.get_by_label("Export Copy").rect();
        let save_ora = harness.get_by_label("Save as .ora").rect();

        for (name, rect) in [
            ("Flatten & Save", flatten),
            ("Export Copy", export),
            ("Save as .ora", save_ora),
        ] {
            assert!(
                (rect.center().y - cancel.center().y).abs() <= 1.0,
                "{name} wrapped onto a different row: {rect:?} vs {cancel:?}"
            );
        }
        assert!(
            cancel.center().x < flatten.center().x
                && flatten.center().x < export.center().x
                && export.center().x < save_ora.center().x,
            "unexpected FlattenSaveWarning button order: cancel={} flatten={} export={} save_ora={}",
            cancel.center().x,
            flatten.center().x,
            export.center().x,
            save_ora.center().x,
        );

        // Destructive FlattenSaveWarning must never confirm on Enter.
        let ctx = egui::Context::default();
        let mut modal = ModalDialog::FlattenSaveWarning {
            tab_id: 1,
            path: PathBuf::from("/tmp/art.png"),
            close_after: false,
            quit_after: false,
        };
        let mut state = AppState::new();
        let mut atlas = IconAtlas::new();
        let theme = ThemeColors::dark();
        for frame in 0..2 {
            let mut outcome = DialogOutcome::KeepOpen;
            let mut out = ctx.run_ui(enter_input(), |_| {
                outcome = show_modal_dialog(&ctx, &mut modal, &mut state, &mut atlas, &theme);
            });
            out.textures_delta.clear();
            assert!(
                matches!(outcome, DialogOutcome::KeepOpen),
                "Enter on frame {frame} must not confirm FlattenSaveWarning, got {outcome:?}"
            );
        }
    }

    #[test]
    fn about_dialog_renders_and_dismisses() {
        let mut harness = dialog_harness(ModalDialog::About);
        harness.run_steps(2);
        harness.get_by_label("Wooly Paint");
        harness.get_by_label(&format!("v{}", env!("CARGO_PKG_VERSION")));
        harness.get_by_label("Engine");
        harness.get_by_label("Formats");

        click_modal(&mut harness, "Close");
        assert!(matches!(harness.state().last_action, DialogOutcome::Closed));

        switch_dialog(&mut harness, ModalDialog::About);
        harness.key_press(Key::Escape);
        harness.step();
        assert!(matches!(harness.state().last_action, DialogOutcome::Closed));
    }

    #[test]
    fn reset_modal_open_state_rearms_just_opened_on_immediate_reopen() {
        let ctx = egui::Context::default();
        let mut modal = ModalDialog::NewDocument {
            width: 800,
            height: 600,
            fill: CanvasFillMode::White,
        };
        let mut state = AppState::new();
        let mut atlas = IconAtlas::new();
        let theme = ThemeColors::dark();

        // Frame 1 (opening frame): Enter must not confirm.
        let mut outcome = DialogOutcome::KeepOpen;
        let mut out = ctx.run_ui(enter_input(), |_| {
            outcome = show_modal_dialog(&ctx, &mut modal, &mut state, &mut atlas, &theme);
        });
        out.textures_delta.clear();
        assert!(matches!(outcome, DialogOutcome::KeepOpen));

        // Frame 2: Enter confirms and resets modal open state.
        let mut out = ctx.run_ui(enter_input(), |_| {
            outcome = show_modal_dialog(&ctx, &mut modal, &mut state, &mut atlas, &theme);
        });
        out.textures_delta.clear();
        assert!(matches!(outcome, DialogOutcome::CreateNewDocument { .. }));

        // Frame 3 (immediately re-opened with same ID): just_opened must be true again so Enter is ignored.
        let mut out = ctx.run_ui(enter_input(), |_| {
            outcome = show_modal_dialog(&ctx, &mut modal, &mut state, &mut atlas, &theme);
        });
        out.textures_delta.clear();
        assert!(
            matches!(outcome, DialogOutcome::KeepOpen),
            "re-opened modal must ignore Enter on its opening frame after reset_modal_open_state"
        );
    }

    #[test]
    fn keybinds_uses_static_tool_icons_and_lists_file_and_cut_shortcuts() {
        use egui_kittest::kittest::NodeT;
        let mut harness = dialog_harness(ModalDialog::Keybinds {
            draft: AppState::default_tool_keybinds(),
            capturing: None,
            error: None,
        });
        harness.run_steps(2);
        // Tool icons must be non-interactive images, not clickable buttons named after tools.
        assert!(
            harness
                .get_all_by_role(egui::Role::Button)
                .all(|btn| btn.accesskit_node().label().as_deref() != Some("Brush")),
            "Keybinds tool rows should render static icons rather than clickable icon buttons"
        );

        click_modal(&mut harness, "All Shortcuts");
        harness.step();
        for expected in [
            "File",
            "Ctrl+N",
            "Ctrl+O",
            "Ctrl+S / Ctrl+Shift+S",
            "Ctrl+E",
            "Ctrl+W",
            "Ctrl+Shift+T",
            "Settings",
            "Ctrl+,",
            "Ctrl+Q",
            "Edit & clipboard",
            "Ctrl+X / Ctrl+C / Ctrl+Shift+C",
        ] {
            harness.get_by_label(expected);
        }
    }

    #[test]
    fn gaussian_blur_uses_sentence_case_heading() {
        let mut harness = dialog_harness(ModalDialog::GaussianBlur {
            radius: 0.0,
            last_applied: 0.0,
        });
        harness.step();
        let _ = harness.get_by_role_and_label(egui::Role::Label, "Gaussian blur");
    }

    #[test]
    fn settings_modal_emits_preference_updates_check_updates_and_close() {
        let mut harness = dialog_harness(ModalDialog::Settings);
        harness.run_steps(2);

        let _ = harness.get_by_role_and_label(egui::Role::Label, "Settings");
        let _ = harness.get_by_label("CANVAS & INPUT");
        let _ = harness.get_by_label("UPDATES");

        click_modal(&mut harness, "Light");
        assert!(matches!(
            harness.state().last_action,
            DialogOutcome::SettingsUpdated {
                changes: PaintSettingsChanges {
                    theme: Some(ColorTheme::Light),
                    ..
                },
                close: false,
                check_for_updates: false,
            }
        ));

        click_modal(&mut harness, "GPU compositing");
        assert!(matches!(
            harness.state().last_action,
            DialogOutcome::SettingsUpdated {
                changes: PaintSettingsChanges {
                    gpu_compositing: Some(true),
                    ..
                },
                close: false,
                check_for_updates: false,
            }
        ));

        click_modal(&mut harness, "Stylus pressure: Size");
        assert!(matches!(
            harness.state().last_action,
            DialogOutcome::SettingsUpdated {
                changes: PaintSettingsChanges {
                    pressure_size: Some(false),
                    ..
                },
                close: false,
                check_for_updates: false,
            }
        ));

        click_modal(&mut harness, "Stylus pressure: Opacity");
        assert!(matches!(
            harness.state().last_action,
            DialogOutcome::SettingsUpdated {
                changes: PaintSettingsChanges {
                    pressure_opacity: Some(true),
                    ..
                },
                close: false,
                check_for_updates: false,
            }
        ));

        click_modal(&mut harness, "Check for updates on launch");
        assert!(matches!(
            harness.state().last_action,
            DialogOutcome::SettingsUpdated {
                changes: PaintSettingsChanges {
                    check_updates_on_launch: Some(false),
                    ..
                },
                close: false,
                check_for_updates: false,
            }
        ));

        click_modal(&mut harness, "Check for Updates…");
        assert!(matches!(
            harness.state().last_action,
            DialogOutcome::SettingsUpdated {
                check_for_updates: true,
                ..
            }
        ));

        switch_dialog(&mut harness, ModalDialog::Settings);
        click_modal(&mut harness, "Done");
        assert!(matches!(harness.state().last_action, DialogOutcome::Closed));

        switch_dialog(&mut harness, ModalDialog::Settings);
        harness.key_press(Key::Escape);
        harness.step();
        assert!(matches!(harness.state().last_action, DialogOutcome::Closed));
    }
}
