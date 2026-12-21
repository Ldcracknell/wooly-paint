//! Darkline-styled modal dialogs for document, palette, keybind, and update flows.

use super::theme::ThemeColors;
use super::widgets::{self, segmented_control};
use crate::assets_embed::{IconAtlas, UiIcon};
use crate::document::{straight_to_premul, Document};
use crate::palette::BUILTIN_PALETTE_NAME;
use crate::state::AppState;
use crate::tools::ToolKind;
use crate::updater::{self, UpdateInfo};
use egui::{Align2, Color32, CornerRadius, Frame, Id, Key, Order, Sense, Stroke, Ui, Vec2};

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

const CANVAS_DIM_MIN: i32 = 1;
const CANVAS_DIM_MAX: i32 = 16384;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasFillMode {
    Transparent,
    White,
    BgColor,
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

#[derive(Clone, Debug)]
pub enum UpdateDialogState {
    Checking,
    UpToDate { current_version: String },
    Available(UpdateInfo),
    Downloading { version: String },
    Error(String),
}

#[derive(Clone)]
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
}

#[derive(Clone)]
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
    ExportPalette,
    SaveKeybinds(Vec<(ToolKind, Option<char>)>),
    ConfirmDeleteLayer {
        owner_tab_id: u64,
        layer_idx: usize,
    },
    DownloadUpdate(UpdateInfo),
    OpenUrl(String),
}

/// Draw the dimmed scrim and the active Darkline modal. Returns the user's action.
pub fn show_modal_dialog(
    ctx: &egui::Context,
    modal: &mut ModalDialog,
    state: &mut AppState,
    atlas: &mut IconAtlas,
    theme: &ThemeColors,
) -> DialogOutcome {
    paint_scrim(ctx);
    let capturing = matches!(
        modal,
        ModalDialog::Keybinds {
            capturing: Some(_),
            ..
        }
    );
    if !capturing && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
        return DialogOutcome::Closed;
    }

    let mut outcome = DialogOutcome::KeepOpen;
    let min_width = match modal {
        ModalDialog::ManagePalettes { .. } => 560.0,
        ModalDialog::Keybinds { .. } => 440.0,
        ModalDialog::OversizePaste { .. } | ModalDialog::UnsavedChanges { .. } => 400.0,
        _ => 360.0,
    };

    egui::Window::new(modal_window_id(modal))
        .id(Id::unique("wooly_modal_dialog"))
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .movable(false)
        .order(Order::Foreground)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .min_width(min_width)
        .frame(
            Frame::new()
                .fill(theme.bg_surface)
                .stroke(Stroke::new(1.0, theme.border_strong))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::same(16)),
        )
        .show(ctx, |ui| {
            ui.set_min_width(min_width);
            outcome = match modal {
                ModalDialog::NewDocument {
                    width,
                    height,
                    fill,
                } => show_new_document(ui, ctx, theme, width, height, fill),
                ModalDialog::ResizeCanvas {
                    width,
                    height,
                    anchor,
                    fill,
                } => show_resize_canvas(ui, ctx, theme, width, height, anchor, fill),
                ModalDialog::UnsavedChanges {
                    tab_queue,
                    quit_after,
                } => show_unsaved_changes(ui, theme, state, tab_queue, *quit_after),
                ModalDialog::OversizePaste { w, h, premul_data } => {
                    show_oversize_paste(ui, theme, state, *w, *h, premul_data)
                }
                ModalDialog::NewPalette {
                    name,
                    error,
                    focus_requested,
                } => show_new_palette(ui, ctx, theme, name, error, focus_requested),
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
                } => show_keybinds(ui, ctx, theme, atlas, draft, capturing, error),
                ModalDialog::DeleteLayerConfirm {
                    owner_tab_id,
                    layer_idx,
                    layer_name,
                } => show_delete_layer(ui, theme, *owner_tab_id, *layer_idx, layer_name),
                ModalDialog::Update(update) => show_update_dialog(ui, theme, update),
                ModalDialog::Alert { title, message } => show_alert(ui, theme, title, message),
            };
        });

    outcome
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
    let Some(new_len) = (new_w as usize)
        .checked_mul(new_h as usize)
        .and_then(|n| n.checked_mul(4))
    else {
        return;
    };

    let old_w = doc.width;
    let old_h = doc.height;
    let dx = anchor_offset(old_w, new_w, anchor.align_x());
    let dy = anchor_offset(old_h, new_h, anchor.align_y());
    let fill_px = fill_premul(fill, bg_straight);

    for (layer_idx, layer) in doc.layers.iter_mut().enumerate() {
        let layer_fill = if layer_idx == 0 {
            fill_px
        } else {
            [0, 0, 0, 0]
        };
        let mut next = vec![0u8; new_len];
        if layer_fill != [0, 0, 0, 0] {
            for px in next.chunks_exact_mut(4) {
                px.copy_from_slice(&layer_fill);
            }
        }
        for y in 0..new_h {
            let src_y = y as i32 - dy;
            if src_y < 0 || src_y >= old_h as i32 {
                continue;
            }
            for x in 0..new_w {
                let src_x = x as i32 - dx;
                if src_x < 0 || src_x >= old_w as i32 {
                    continue;
                }
                let si = layer.idx(src_x as u32, src_y as u32);
                let di = ((y * new_w + x) * 4) as usize;
                if si + 4 <= layer.pixels.len() && di + 4 <= next.len() {
                    next[di..di + 4].copy_from_slice(&layer.pixels[si..si + 4]);
                }
            }
        }
        layer.pixels = next;
        layer.width = new_w;
        layer.height = new_h;
    }
    doc.width = new_w;
    doc.height = new_h;
}

/// Assign `key` to `tool` in a keybind draft. Rejects `[` / `]` and clears duplicates.
pub fn try_assign_keybind(
    draft: &mut [(ToolKind, Option<char>)],
    tool: ToolKind,
    key: char,
) -> Result<(), String> {
    if key == '[' || key == ']' {
        return Err("`[` and `]` adjust brush size and cannot be used as tool shortcuts.".into());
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

fn paint_scrim(ctx: &egui::Context) {
    let rect = ctx.viewport_rect();
    egui::Area::new(Id::unique("wooly_modal_scrim"))
        .order(Order::Middle)
        .fixed_pos(rect.min)
        .interactable(true)
        .show(ctx, |ui| {
            ui.painter()
                .rect_filled(rect, 0.0, Color32::from_black_alpha(140));
            ui.allocate_rect(rect, Sense::click());
        });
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
    }
}

fn heading(ui: &mut Ui, theme: &ThemeColors, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .size(16.0)
            .color(theme.text_primary)
            .strong(),
    );
    ui.add_space(8.0);
}

fn body_label(ui: &mut Ui, theme: &ThemeColors, text: impl Into<String>) {
    ui.label(egui::RichText::new(text.into()).color(theme.text_secondary));
}

fn muted_label(ui: &mut Ui, theme: &ThemeColors, text: impl Into<String>) {
    ui.label(
        egui::RichText::new(text.into())
            .size(12.0)
            .color(theme.text_muted),
    );
}

fn error_label(ui: &mut Ui, theme: &ThemeColors, text: &str) {
    ui.label(egui::RichText::new(text).color(theme.danger).size(12.0));
}

fn darkline_button(ui: &mut Ui, theme: &ThemeColors, label: &str, kind: ButtonKind) -> bool {
    let fill = match kind {
        ButtonKind::Primary => theme.accent,
        ButtonKind::Secondary => theme.bg_elevated,
        ButtonKind::Danger => theme.danger,
    };
    let text = match kind {
        ButtonKind::Primary if theme.dark => theme.bg_base,
        ButtonKind::Primary => Color32::WHITE,
        ButtonKind::Danger => Color32::WHITE,
        ButtonKind::Secondary => theme.text_primary,
    };
    let stroke = match kind {
        ButtonKind::Secondary => Stroke::new(1.0, theme.border_strong),
        _ => Stroke::NONE,
    };
    ui.add(
        egui::Button::new(egui::RichText::new(label).color(text).size(13.0))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(6))
            .min_size(Vec2::new(72.0, 28.0)),
    )
    .clicked()
}

#[derive(Clone, Copy)]
enum ButtonKind {
    Primary,
    Secondary,
    Danger,
}

fn enter_pressed(ctx: &egui::Context) -> bool {
    ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Enter))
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

fn dim_row(ui: &mut Ui, theme: &ThemeColors, label: &str, value: &mut i32) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(label).color(theme.text_secondary));
        ui.add(
            egui::DragValue::new(value)
                .range(CANVAS_DIM_MIN..=CANVAS_DIM_MAX)
                .speed(1.0),
        );
    });
}

fn show_new_document(
    ui: &mut Ui,
    ctx: &egui::Context,
    theme: &ThemeColors,
    width: &mut i32,
    height: &mut i32,
    fill: &mut CanvasFillMode,
) -> DialogOutcome {
    heading(ui, theme, "New document");
    dim_row(ui, theme, "Width", width);
    dim_row(ui, theme, "Height", height);
    ui.add_space(6.0);
    muted_label(ui, theme, "Presets");
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        for (label, w, h) in [
            ("512×512", 512, 512),
            ("800×600", 800, 600),
            ("1024×1024", 1024, 1024),
            ("1920×1080", 1920, 1080),
        ] {
            if darkline_button(ui, theme, label, ButtonKind::Secondary) {
                *width = w;
                *height = h;
            }
        }
    });
    ui.add_space(8.0);
    show_fill_mode(ui, theme, fill);
    ui.add_space(12.0);
    let mut outcome = DialogOutcome::KeepOpen;
    ui.horizontal(|ui| {
        if darkline_button(ui, theme, "Cancel", ButtonKind::Secondary) {
            outcome = DialogOutcome::Closed;
        }
        if darkline_button(ui, theme, "Create", ButtonKind::Primary) || enter_pressed(ctx) {
            outcome = DialogOutcome::CreateNewDocument {
                width: clamp_dim(*width),
                height: clamp_dim(*height),
                fill: *fill,
            };
        }
    });
    outcome
}

fn show_resize_canvas(
    ui: &mut Ui,
    ctx: &egui::Context,
    theme: &ThemeColors,
    width: &mut i32,
    height: &mut i32,
    anchor: &mut ResizeAnchor,
    fill: &mut CanvasFillMode,
) -> DialogOutcome {
    heading(ui, theme, "Resize canvas");
    dim_row(ui, theme, "Width", width);
    dim_row(ui, theme, "Height", height);
    ui.add_space(8.0);
    muted_label(ui, theme, "Anchor");
    ui.add_space(4.0);
    show_anchor_grid(ui, theme, anchor);
    ui.add_space(8.0);
    show_fill_mode(ui, theme, fill);
    ui.add_space(12.0);
    let mut outcome = DialogOutcome::KeepOpen;
    ui.horizontal(|ui| {
        if darkline_button(ui, theme, "Cancel", ButtonKind::Secondary) {
            outcome = DialogOutcome::Closed;
        }
        if darkline_button(ui, theme, "Resize", ButtonKind::Primary) || enter_pressed(ctx) {
            outcome = DialogOutcome::ResizeCanvas {
                width: clamp_dim(*width),
                height: clamp_dim(*height),
                anchor: *anchor,
                fill: *fill,
            };
        }
    });
    outcome
}

fn show_anchor_grid(ui: &mut Ui, theme: &ThemeColors, anchor: &mut ResizeAnchor) {
    let cell = 22.0;
    let gap = 4.0;
    let size = cell * 3.0 + gap * 2.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    for (row, anchors) in ResizeAnchor::GRID.iter().enumerate() {
        for (col, candidate) in anchors.iter().copied().enumerate() {
            let min = egui::pos2(
                rect.left() + col as f32 * (cell + gap),
                rect.top() + row as f32 * (cell + gap),
            );
            let cell_rect = egui::Rect::from_min_size(min, Vec2::splat(cell));
            let id = ui.scope_id().with(("anchor", row, col));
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
    heading(ui, theme, "Unsaved changes");
    let Some(&tab_id) = tab_queue.first() else {
        return DialogOutcome::Closed;
    };
    let name = state.tab_display_base_name(tab_id);
    if tab_queue.len() > 1 {
        body_label(
            ui,
            theme,
            format!(
                "Save changes to \"{name}\" before closing? ({} documents remaining)",
                tab_queue.len()
            ),
        );
    } else if quit_after {
        body_label(
            ui,
            theme,
            format!("Save changes to \"{name}\" before quitting?"),
        );
    } else {
        body_label(
            ui,
            theme,
            format!("Save changes to \"{name}\" before closing?"),
        );
    }
    ui.add_space(12.0);
    let remaining: Vec<u64> = tab_queue.iter().copied().skip(1).collect();
    let mut outcome = DialogOutcome::KeepOpen;
    ui.horizontal(|ui| {
        if darkline_button(ui, theme, "Cancel", ButtonKind::Secondary) {
            outcome = DialogOutcome::Closed;
        }
        if darkline_button(ui, theme, "Don't Save", ButtonKind::Danger) {
            outcome = DialogOutcome::UnsavedDiscard {
                tab_id,
                remaining_queue: remaining.clone(),
                quit_after,
            };
        }
        if darkline_button(ui, theme, "Save", ButtonKind::Primary) {
            outcome = DialogOutcome::UnsavedSave {
                tab_id,
                remaining_queue: remaining,
                quit_after,
            };
        }
    });
    outcome
}

fn show_oversize_paste(
    ui: &mut Ui,
    theme: &ThemeColors,
    state: &AppState,
    w: i32,
    h: i32,
    premul_data: &mut Vec<u8>,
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
    ui.horizontal(|ui| {
        if darkline_button(ui, theme, "Cancel", ButtonKind::Secondary) {
            outcome = DialogOutcome::Closed;
        }
        if darkline_button(ui, theme, "Keep Canvas Size", ButtonKind::Secondary) {
            outcome = DialogOutcome::OversizePasteApply {
                w,
                h,
                premul_data: std::mem::take(premul_data),
                expand_canvas: false,
            };
        }
        if darkline_button(ui, theme, "Expand Canvas", ButtonKind::Primary) {
            outcome = DialogOutcome::OversizePasteApply {
                w,
                h,
                premul_data: std::mem::take(premul_data),
                expand_canvas: true,
            };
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
    let confirm = enter_pressed(ctx);
    ui.horizontal(|ui| {
        if darkline_button(ui, theme, "Cancel", ButtonKind::Secondary) {
            outcome = DialogOutcome::Closed;
        }
        if darkline_button(ui, theme, "Create", ButtonKind::Primary) || confirm {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                *error = Some("Enter a palette name.".into());
            } else {
                outcome = DialogOutcome::CreatePalette(trimmed.to_string());
            }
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
    if state.palette_book.entries.is_empty() {
        state.palette_book = crate::palette::PaletteBook::new_builtin_only();
    }
    *selected = (*selected).min(state.palette_book.entries.len() - 1);

    let mut outcome = DialogOutcome::KeepOpen;
    let mut palettes_changed = false;
    ui.columns(2, |cols| {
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
            if darkline_button(ui, theme, "Create", ButtonKind::Secondary) {
                let trimmed = new_name_buf.trim();
                if trimmed.is_empty() {
                    *error = Some("Enter a palette name.".into());
                } else {
                    state
                        .palette_book
                        .push_palette(trimmed, vec![[0, 0, 0, 255]]);
                    *selected = state.palette_book.entries.len() - 1;
                    *rename_buf = state.palette_book.entries[*selected].name.clone();
                    new_name_buf.clear();
                    *error = None;
                    palettes_changed = true;
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if darkline_button(ui, theme, "Import", ButtonKind::Secondary) {
                    outcome = DialogOutcome::ImportPalette;
                }
                if darkline_button(ui, theme, "Export", ButtonKind::Secondary) {
                    outcome = DialogOutcome::ExportPalette;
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
                if darkline_button(ui, theme, "Apply", ButtonKind::Primary) {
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
                let can_delete = *selected != 0
                    && state.palette_book.entries.len() > 1
                    && state
                        .palette_book
                        .entries
                        .get(*selected)
                        .is_some_and(|p| p.name != BUILTIN_PALETTE_NAME || *selected != 0);
                ui.add_enabled_ui(can_delete, |ui| {
                    if darkline_button(ui, theme, "Delete", ButtonKind::Danger)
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
            let color_count = state
                .palette_book
                .entries
                .get(pal_idx)
                .map(|p| p.colors.len())
                .unwrap_or(0);
            let mut remove_idx = None;
            egui::ScrollArea::vertical()
                .id_salt("manage_palette_swatches")
                .max_height(180.0)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let colors = state
                            .palette_book
                            .entries
                            .get(pal_idx)
                            .map(|p| p.colors.clone())
                            .unwrap_or_default();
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
                            if color_count > 1 {
                                ui.painter().text(
                                    remove_rect.center(),
                                    Align2::CENTER_CENTER,
                                    "×",
                                    egui::FontId::proportional(10.0),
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
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if darkline_button(ui, theme, "Close", ButtonKind::Secondary) {
            crate::settings::persist(state);
            outcome = DialogOutcome::Closed;
        }
    });
    outcome
}

fn show_keybinds(
    ui: &mut Ui,
    ctx: &egui::Context,
    theme: &ThemeColors,
    atlas: &mut IconAtlas,
    draft: &mut Vec<(ToolKind, Option<char>)>,
    capturing: &mut Option<ToolKind>,
    error: &mut Option<String>,
) -> DialogOutcome {
    heading(ui, theme, "Keybinds");
    ensure_keybind_draft(draft);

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
        }
    }

    egui::ScrollArea::vertical()
        .id_salt("keybind_list")
        .max_height(320.0)
        .show(ui, |ui| {
            for tool in TOOLS {
                ui.horizontal(|ui| {
                    let _ = widgets::icon_button(
                        ui,
                        atlas,
                        theme,
                        UiIcon::Tool(tool),
                        false,
                        tool.display_name(),
                    );
                    ui.label(egui::RichText::new(tool.display_name()).color(theme.text_primary));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if darkline_button(ui, theme, "Clear", ButtonKind::Secondary) {
                            if let Some((_, bound)) = draft.iter_mut().find(|(t, _)| *t == tool) {
                                *bound = None;
                            }
                            if *capturing == Some(tool) {
                                *capturing = None;
                            }
                            *error = None;
                        }
                        let capturing_this = *capturing == Some(tool);
                        let pill = if capturing_this {
                            "Press a key…".to_string()
                        } else {
                            draft
                                .iter()
                                .find(|(t, _)| *t == tool)
                                .and_then(|(_, k)| *k)
                                .map(|k| k.to_string())
                                .unwrap_or_else(|| "Unassigned".to_string())
                        };
                        if darkline_button(
                            ui,
                            theme,
                            &pill,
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
        });

    if let Some(err) = error.as_deref() {
        ui.add_space(6.0);
        error_label(ui, theme, err);
    }
    ui.add_space(12.0);
    let mut outcome = DialogOutcome::KeepOpen;
    ui.horizontal(|ui| {
        if darkline_button(ui, theme, "Reset Defaults", ButtonKind::Secondary) {
            *draft = AppState::default_tool_keybinds();
            *capturing = None;
            *error = None;
        }
        if darkline_button(ui, theme, "Cancel", ButtonKind::Secondary) {
            outcome = DialogOutcome::Closed;
        }
        if darkline_button(ui, theme, "Save", ButtonKind::Primary) {
            outcome = DialogOutcome::SaveKeybinds(draft.clone());
        }
    });
    outcome
}

fn ensure_keybind_draft(draft: &mut Vec<(ToolKind, Option<char>)>) {
    if draft.len() == TOOLS.len() && TOOLS.iter().all(|t| draft.iter().any(|(d, _)| d == t)) {
        return;
    }
    let defaults = AppState::default_tool_keybinds();
    let mut next = Vec::with_capacity(TOOLS.len());
    for tool in TOOLS {
        let key = draft
            .iter()
            .find(|(t, _)| *t == tool)
            .map(|(_, k)| *k)
            .or_else(|| defaults.iter().find(|(t, _)| *t == tool).map(|(_, k)| *k))
            .unwrap_or(None);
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
    let modifiers = ctx.input(|i| i.modifiers);
    if modifiers.ctrl || modifiers.alt || modifiers.command || modifiers.mac_cmd {
        return;
    }
    let texts: Vec<String> = ctx.input(|i| {
        i.events
            .iter()
            .filter_map(|e| match e {
                egui::Event::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    });
    for text in texts {
        for ch in text.chars() {
            match try_assign_keybind(draft, tool, ch) {
                Ok(()) => {
                    *capturing = None;
                    *error = None;
                    return;
                }
                Err(msg) => {
                    *error = Some(msg);
                    return;
                }
            }
        }
    }
}

fn show_delete_layer(
    ui: &mut Ui,
    theme: &ThemeColors,
    owner_tab_id: u64,
    layer_idx: usize,
    layer_name: &str,
) -> DialogOutcome {
    heading(ui, theme, "Delete layer");
    body_label(
        ui,
        theme,
        format!("Delete layer \"{layer_name}\"? This cannot be undone from this dialog."),
    );
    ui.add_space(12.0);
    let mut outcome = DialogOutcome::KeepOpen;
    ui.horizontal(|ui| {
        if darkline_button(ui, theme, "Cancel", ButtonKind::Secondary) {
            outcome = DialogOutcome::Closed;
        }
        if darkline_button(ui, theme, "Delete", ButtonKind::Danger) {
            outcome = DialogOutcome::ConfirmDeleteLayer {
                owner_tab_id,
                layer_idx,
            };
        }
    });
    outcome
}

fn show_update_dialog(
    ui: &mut Ui,
    theme: &ThemeColors,
    update: &UpdateDialogState,
) -> DialogOutcome {
    heading(ui, theme, "Updates");
    let mut outcome = DialogOutcome::KeepOpen;
    match update {
        UpdateDialogState::Checking => {
            ui.horizontal(|ui| {
                ui.spinner();
                body_label(ui, theme, "Checking for updates…");
            });
        }
        UpdateDialogState::UpToDate { current_version } => {
            let version = if current_version.is_empty() {
                updater::packaged_version().to_string()
            } else {
                current_version.clone()
            };
            body_label(
                ui,
                theme,
                format!("You are on the latest version (v{version})"),
            );
            ui.add_space(12.0);
            if darkline_button(ui, theme, "Close", ButtonKind::Primary) {
                outcome = DialogOutcome::Closed;
            }
        }
        UpdateDialogState::Available(info) => {
            body_label(ui, theme, format!("Version {} is available.", info.version));
            ui.add_space(4.0);
            muted_label(
                ui,
                theme,
                format!(
                    "Release {} — download and install to update.",
                    info.tag_name
                ),
            );
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if darkline_button(ui, theme, "Later", ButtonKind::Secondary) {
                    outcome = DialogOutcome::Closed;
                }
                if darkline_button(ui, theme, "View Release", ButtonKind::Secondary) {
                    outcome = DialogOutcome::OpenUrl(info.release_page_url.clone());
                }
                if darkline_button(ui, theme, "Download & Install", ButtonKind::Primary) {
                    outcome = DialogOutcome::DownloadUpdate(info.clone());
                }
            });
        }
        UpdateDialogState::Downloading { version } => {
            ui.horizontal(|ui| {
                ui.spinner();
                body_label(ui, theme, format!("Downloading version {version}…"));
            });
        }
        UpdateDialogState::Error(message) => {
            error_label(ui, theme, message);
            ui.add_space(12.0);
            if darkline_button(ui, theme, "Close", ButtonKind::Primary) {
                outcome = DialogOutcome::Closed;
            }
        }
    }
    outcome
}

fn show_alert(ui: &mut Ui, theme: &ThemeColors, title: &str, message: &str) -> DialogOutcome {
    heading(ui, theme, title);
    body_label(ui, theme, message);
    ui.add_space(12.0);
    if darkline_button(ui, theme, "OK", ButtonKind::Primary) {
        DialogOutcome::Closed
    } else {
        DialogOutcome::KeepOpen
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
        let err = try_assign_keybind(&mut draft, ToolKind::Rect, '[').unwrap_err();
        assert!(err.contains('['));
        let err = try_assign_keybind(&mut draft, ToolKind::Rect, ']').unwrap_err();
        assert!(err.contains(']'));
        assert!(draft
            .iter()
            .any(|(t, k)| *t == ToolKind::Rect && k.is_none()));

        try_assign_keybind(&mut draft, ToolKind::Rect, 'b').unwrap();
        assert!(draft
            .iter()
            .any(|(t, k)| *t == ToolKind::Rect && *k == Some('b')));
        assert!(draft
            .iter()
            .any(|(t, k)| *t == ToolKind::Brush && k.is_none()));

        try_assign_keybind(&mut draft, ToolKind::Ellipse, 'B').unwrap();
        assert!(draft
            .iter()
            .any(|(t, k)| *t == ToolKind::Ellipse && *k == Some('b')));
        assert!(draft
            .iter()
            .any(|(t, k)| *t == ToolKind::Rect && k.is_none()));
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
}
