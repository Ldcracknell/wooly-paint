use crate::document::{
    composite_layers_prefix_into, pixels::{LayerPixels, SIDE}, BlendMode, Document, History,
    HistoryRestore, Layer, LayerMetaSnapshot,
};
use crate::palette::PaletteBook;
use crate::selection::SelectionOp;
use crate::settings::ColorTheme;
use crate::text::TextStyle;
use crate::tools::{
    union_dirty, BrushStampCache, DirtyRect, FillScratch, GradientColorMode, GradientKind,
    ShapeFillMode, ToolKind,
};
use std::collections::{BinaryHeap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Premultiplied RGBA clipboard image shared between app state and paste workers.
pub type ClipboardImage = Arc<(i32, i32, Vec<u8>)>;

static NEXT_FLOATING_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_TAB_ID: AtomicU64 = AtomicU64::new(1);
const GLOBAL_HISTORY_BYTES: usize = 512 * 1024 * 1024;
const MAX_UNUSED_RENDER_BYTES: usize = 16 * 1024 * 1024;

/// These buffers are overwritten in full. Don't copy their old contents on growth,
/// or keep a large document's high-water allocation after switching to a small one.
pub(crate) fn prepare_render_buffer(buffer: &mut Vec<u8>, len: usize) {
    if buffer.len() == len {
        if buffer.capacity() - len > MAX_UNUSED_RENDER_BYTES {
            *buffer = vec![0; len];
        }
        return;
    }
    if buffer.capacity() < len || buffer.capacity() - len > MAX_UNUSED_RENDER_BYTES {
        *buffer = vec![0; len];
    } else {
        buffer.resize(len, 0);
    }
}

/// Copy a premultiplied paste into a freshly created transparent layer. Blending onto
/// zero pixels is the identity, so non-transparent spans are copied directly.
fn paste_into_clear_layer(layer: &mut Layer, x: i32, y: i32, rw: i32, rh: i32, data: &[u8]) {
    if rw <= 0 || rh <= 0 {
        return;
    }
    let lw = layer.width as i32;
    let lh = layer.height as i32;
    let col_start = (-x).max(0);
    let col_end = (lw - x).min(rw);
    let row_start = (-y).max(0);
    let row_end = (lh - y).min(rh);
    if col_end <= col_start || row_end <= row_start {
        return;
    }
    let src = data.as_chunks::<4>().0;
    let left = (x + col_start) as usize;
    let width = (col_end - col_start) as usize;
    for row in row_start..row_end {
        let first = row as usize * rw as usize + col_start as usize;
        let count = src.len().saturating_sub(first).min(width);
        if count == 0 {
            break;
        }
        let dest_row = (y + row) as usize * lw as usize;
        let mut offset = 0usize;
        let mut col = left;
        while offset < count {
            let n = (count - offset).min(SIDE - col % SIDE);
            let source = &src[first + offset..first + offset + n];
            if source.iter().any(|px| px[3] != 0) {
                let start = (dest_row + col) * 4;
                let bytes = source.as_flattened();
                layer
                    .pixels
                    .edit(start..start + bytes.len(), |_, span| span.copy_from_slice(bytes));
            }
            offset += n;
            col += n;
        }
    }
}

#[derive(Clone)]
pub struct FloatingSelection {
    pub id: u64,
    pub w: i32,
    pub h: i32,
    pub data: Vec<u8>,
    pub x: f64,
    pub y: f64,
    /// Clockwise degrees (cairo convention), pivot at bitmap center.
    pub angle_deg: f64,
    pub scale_x: f64,
    pub scale_y: f64,
    pub flip_h: bool,
    pub flip_v: bool,
    /// True when lifted via Move tool (cut pushed an undo entry); false when pasted.
    pub lifted_from_layer: bool,
    /// Original layer index and full pre-lift pixels for single-step Move undo/cancel.
    pub lifted_before: Option<(usize, LayerPixels)>,
    /// True if pasting onto a previously clean tab so discarding/cancelling restores cleanliness.
    pub was_clean_before_paste: bool,
}

impl FloatingSelection {
    pub fn new_pasted(w: i32, h: i32, data: Vec<u8>, x: f64, y: f64) -> Self {
        Self {
            id: NEXT_FLOATING_ID.fetch_add(1, Ordering::Relaxed),
            w,
            h,
            data,
            x,
            y,
            angle_deg: 0.0,
            scale_x: 1.0,
            scale_y: 1.0,
            flip_h: false,
            flip_v: false,
            lifted_from_layer: false,
            lifted_before: None,
            was_clean_before_paste: false,
        }
    }

    pub fn new_lifted(w: i32, h: i32, data: Vec<u8>, x: f64, y: f64) -> Self {
        let mut f = Self::new_pasted(w, h, data, x, y);
        f.lifted_from_layer = true;
        f
    }

    pub fn new_lifted_with_backup(
        w: i32,
        h: i32,
        data: Vec<u8>,
        x: f64,
        y: f64,
        layer_index: usize,
        before: LayerPixels,
    ) -> Self {
        let mut f = Self::new_lifted(w, h, data, x, y);
        f.lifted_before = Some((layer_index, before));
        f
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CurveStage {
    DraggingEndpoints,
    AdjustingControl,
}

#[derive(Clone, Debug)]
pub struct CurveDraft {
    pub start: (f64, f64),
    pub end: (f64, f64),
    pub control: (f64, f64),
    pub stage: CurveStage,
    pub dragging_control: bool,
    pub color: [u8; 4],
}

#[derive(Clone, Debug)]
pub struct PolygonDraft {
    pub points: Vec<(f64, f64)>,
    pub hover: Option<(f64, f64)>,
    pub color: [u8; 4],
}

#[derive(Clone, Debug)]
pub struct TextDraft {
    pub x: f64,
    pub y: f64,
    pub text: String,
    pub color: [u8; 4],
    pub focus_requested: bool,
    pub dragging: Option<(f64, f64)>,
}

#[derive(Clone, Copy, Debug)]
pub enum CropDrag {
    Moving {
        grab_off_x: f64,
        grab_off_y: f64,
    },
    ResizeCorner {
        anchor: (f64, f64),
    },
    ResizeEdge {
        edge: u8,
        anchor: (f64, f64),
    },
    Creating {
        start: (f64, f64),
    },
}

#[derive(Clone, Copy, Debug)]
pub struct CropDraft {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub drag: Option<CropDrag>,
}

#[derive(Clone)]
pub struct LiveFilterBackup {
    pub tab_id: u64,
    pub layer_index: usize,
    pub before: LayerPixels,
    /// Dedicated owned preview buffer, allocated lazily on the first preview tick.
    pub preview: Option<LayerPixels>,
    pub was_modified: bool,
}

pub use crate::selection::Selection;

/// Active drag on the floating selection (handles on the marquee, not sidebar).
#[derive(Clone, Copy, Debug)]
pub enum FloatingDrag {
    Move {
        grab_off_x: f64,
        grab_off_y: f64,
    },
    Rotate {
        base_angle_deg: f64,
        start_pointer_rad: f64,
    },
    ResizeCorner {
        dragged_corner: u8,
        anchor_doc: (f64, f64),
    },
    ResizeEdge {
        edge: u8,
        anchor_doc: (f64, f64),
    },
}

/// Left vs right mouse button color slots (primary / secondary click).
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum ColorSlot {
    #[default]
    Left,
    Right,
}

pub struct PendingUndoSnapshot {
    layer_index: usize,
    before: LayerPixels,
}

/// Damage for one visual revision. Consumers that missed a revision must refresh fully.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisualChange {
    Full,
    LayerProperties,
    Pixels { layer: usize, bounds: DirtyRect },
}

/// Per-tab document and viewport state parked while another tab is active.
pub struct InactiveTabData {
    pub doc: Document,
    pub history: History,
    pub modified: bool,
    pub zoom: f64,
    pub pan_x: f64,
    pub pan_y: f64,
    pub needs_fit: bool,
    pub selection: Option<Selection>,
    pub floating: Option<FloatingSelection>,
    pub document_visual_revision: u64,
    pub layers_stack_revision: u64,
    pub save_revision: u64,
}

/// Metadata and optional parked payload for an open tab.
/// Invariant: `inactive` is `None` iff `id == AppState::active_tab_id`.
pub struct TabSlot {
    pub id: u64,
    pub untitled_number: u32,
    pub pristine_initial: bool,
    pub inactive: Option<InactiveTabData>,
}

pub struct AppState {
    pub doc: Document,
    pub history: History,
    pub tabs: Vec<TabSlot>,
    pub active_tab_id: u64,
    pub active_tab_needs_fit: bool,
    pub next_untitled_number: u32,
    pub tool: ToolKind,
    /// Left mouse button / primary drawing color.
    pub fg: [u8; 4],
    /// Right mouse button / secondary drawing color.
    pub bg: [u8; 4],
    /// GDK button id for the active canvas drag (`BUTTON_PRIMARY` / `BUTTON_SECONDARY`).
    pub pointer_drag_button: u32,
    /// Which color the hue/SV picker edits.
    pub picker_target: ColorSlot,
    pub brush_size: f64,
    /// Remembered size for non-Pixel tools when toggling to/from Pixel.
    pub saved_brush_size: f64,
    /// Remembered size for Pixel tool when toggling to/from other tools.
    pub saved_pixel_size: f64,
    pub brush_hardness: f64,
    pub brush_opacity: f32,
    pub eraser_opacity: f32,
    pub eraser_pixel_mode: bool,
    pub fill_tolerance: u8,
    pub fill_contiguous: bool,
    pub fill_sample_all_layers: bool,
    pub eyedropper_sample_all_layers: bool,
    pub shape_fill_mode: ShapeFillMode,
    pub shape_anti_alias: bool,
    pub gradient_kind: GradientKind,
    pub gradient_mode: GradientColorMode,
    pub selection_op: SelectionOp,
    /// Effective selection op for the active drag (resolved from `selection_op` + Shift/Alt at press).
    pub active_selection_op: Option<SelectionOp>,
    /// True when Shift at press was used to select `Add`/`Intersect` rather than 1:1 shape lock.
    pub selection_shift_used_for_op: bool,
    pub text_style: TextStyle,
    pub text_draft: Option<TextDraft>,
    pub curve_draft: Option<CurveDraft>,
    pub polygon_draft: Option<PolygonDraft>,
    pub lasso_points: Vec<(f64, f64)>,
    pub crop_draft: Option<CropDraft>,
    pub pressure_size: bool,
    pub pressure_opacity: bool,
    pub current_pressure: f32,
    pub check_updates_on_launch: bool,
    pub last_new_doc_width: u32,
    pub last_new_doc_height: u32,
    /// `0` = Transparent, `1` = White, `2` = BG color.
    pub last_new_doc_fill: u8,
    pub left_sidebar_width: f32,
    pub right_sidebar_width: f32,
    pub live_filter_backup: Option<LiveFilterBackup>,
    pub autosaved_revisions: HashMap<u64, u64>,
    pub zoom: f64,
    pub pan_x: f64,
    pub pan_y: f64,
    /// When true, draw 1×1 pixel cell lines over the canvas (document space).
    pub show_pixel_grid: bool,
    pub selection: Option<Selection>,
    pub clipboard: Option<ClipboardImage>,
    pub floating: Option<FloatingSelection>,
    pub undo_snapshot: Option<PendingUndoSnapshot>,
    pub last_doc_pos: Option<(f64, f64)>,
    pub drag_start_doc: Option<(f64, f64)>,
    /// Line / rectangle / ellipse drag: `(tool, x0, y0, x1, y1)` in document space (live preview).
    pub shape_drag_preview: Option<(ToolKind, f64, f64, f64, f64)>,
    /// Move / rotate / resize via on-canvas handles (Move tool + floating).
    pub floating_drag: Option<FloatingDrag>,
    pub modified: bool,
    pub tool_keybinds: Vec<(ToolKind, Option<char>)>,
    /// Most recently used foreground colors (straight RGBA), newest first; at most 8 kept.
    pub recent_colors: Vec<[u8; 4]>,
    /// Named palettes (sidebar); first entry is the built-in default.
    pub palette_book: PaletteBook,
    /// Recently opened documents (paths), newest first; at most 5 kept.
    pub recent_files: Vec<PathBuf>,
    /// Appearance preference persisted with other settings.
    pub color_theme: ColorTheme,
    /// Global preference, independent of the current tab's blend modes.
    pub gpu_compositing: bool,
    /// A launch override must not rewrite the saved preference.
    pub gpu_compositing_override: Option<bool>,
    /// Tool captured at pointer-down so mid-drag tool switches cannot corrupt the stroke.
    pub active_drag_tool: Option<ToolKind>,
    /// Monotonically bumped on every document mutation, including incremental stroke commits.
    pub save_revision: u64,
    /// Bumped when layer pixels, stack, visibility, opacity, or canvas size change (not selection/pan/zoom).
    pub document_visual_revision: u64,
    last_change: VisualChange,
    /// Generation of the layer stack, including committed pixel edits.
    pub layers_stack_revision: u64,
    /// Cached full-document composite (premultiplied RGBA), valid when `composite_cache_at_revision == document_visual_revision`.
    pub composite_cache_premul: Vec<u8>,
    pub composite_cache_at_revision: u64,
    /// Persistent brush falloff + subpixel mask cache across drag events and strokes.
    pub brush_stamp_cache: BrushStampCache,
    /// Reused across fills, not retained per tab.
    pub fill_scratch: FillScratch,
    /// While true, incremental dirty-rect compositing is used during brush/pixel/eraser strokes.
    pub brush_stroke_in_progress: bool,
    /// Distance from the latest stroke sample to the next brush dab, carried across drag events.
    pub stroke_next_dab_distance: f64,
    /// Previous raw document-space brush sample, used to smooth fast strokes into curves.
    pub stroke_smooth_prev_doc: Option<(f64, f64)>,
    pub stroke_smooth_started: bool,
    /// During brush/pixel/eraser stroke: only paint inside this selection (captured at press; `None` = no clip).
    pub stroke_paint_clip: Option<Selection>,
    /// Reusable cached premul RGBA of layers strictly below `active_layer`.
    /// Empty when no visible layers exist below `active_layer`.
    pub below_cache_buf: Vec<u8>,
    pub below_cache_has_content: bool,
    pub below_cache_revision: u64,
    pub below_cache_active_layer: usize,
    pub below_cache_doc_wh: (u32, u32),
    /// Document-space pixels touched since the last canvas composite update.
    pub stroke_dirty_rect: Option<(i32, i32, i32, i32)>,
    /// Bounds committed while a brush stroke is still in progress; merged into the
    /// next dirty rect only while the stroke remains active so release uploads stay tail-only.
    stroke_commit_bounds: Option<(i32, i32, i32, i32)>,
    /// Union of dirty rects touched during the current stroke, used to defer the full
    /// below-layer composite until a stroke grows large enough to amortize it.
    stroke_accum_dirty: Option<(i32, i32, i32, i32)>,
}

impl AppState {
    pub fn gpu_compositing_enabled(&self) -> bool {
        self.gpu_compositing_override.unwrap_or(self.gpu_compositing)
    }

    /// Paint color for the active pointer drag (left → [`Self::fg`], right → [`Self::bg`]).
    pub fn active_paint_color(&self) -> [u8; 4] {
        if self.pointer_drag_button == 3 {
            self.bg
        } else {
            self.fg
        }
    }

    pub fn default_tool_keybinds() -> Vec<(ToolKind, Option<char>)> {
        vec![
            (ToolKind::Brush, Some('b')),
            (ToolKind::Pixel, Some('p')),
            (ToolKind::Eraser, Some('e')),
            (ToolKind::Eyedropper, Some('k')),
            (ToolKind::Fill, Some('f')),
            (ToolKind::Gradient, Some('g')),
            (ToolKind::Line, Some('l')),
            (ToolKind::Curve, None),
            (ToolKind::Rect, Some('r')),
            (ToolKind::Ellipse, Some('o')),
            (ToolKind::Polygon, None),
            (ToolKind::Text, Some('t')),
            (ToolKind::SelectRect, Some('s')),
            (ToolKind::SelectEllipse, None),
            (ToolKind::SelectLasso, Some('a')),
            (ToolKind::MagicSelect, Some('w')),
            (ToolKind::Crop, Some('c')),
            (ToolKind::Move, Some('m')),
            (ToolKind::Hand, Some('h')),
        ]
    }

    pub fn new() -> Self {
        Self::with_doc(Document::new(800, 600))
    }

    pub fn with_doc(doc: Document) -> Self {
        let initial_tab_id = NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            doc,
            history: History::new(),
            tabs: vec![TabSlot {
                id: initial_tab_id,
                untitled_number: 1,
                pristine_initial: true,
                inactive: None,
            }],
            active_tab_id: initial_tab_id,
            active_tab_needs_fit: true,
            next_untitled_number: 2,
            tool: ToolKind::Brush,
            fg: [0, 0, 0, 255],
            bg: [255, 255, 255, 255],
            pointer_drag_button: 1,
            picker_target: ColorSlot::Left,
            brush_size: 8.0,
            saved_brush_size: 8.0,
            saved_pixel_size: 1.0,
            brush_hardness: 0.85,
            brush_opacity: 1.0,
            eraser_opacity: 1.0,
            eraser_pixel_mode: false,
            fill_tolerance: 32,
            fill_contiguous: true,
            fill_sample_all_layers: false,
            eyedropper_sample_all_layers: true,
            shape_fill_mode: ShapeFillMode::Outline,
            shape_anti_alias: true,
            gradient_kind: GradientKind::Linear,
            gradient_mode: GradientColorMode::FgToBg,
            selection_op: SelectionOp::Replace,
            active_selection_op: None,
            selection_shift_used_for_op: false,
            text_style: TextStyle::default(),
            text_draft: None,
            curve_draft: None,
            polygon_draft: None,
            lasso_points: Vec::new(),
            crop_draft: None,
            pressure_size: true,
            pressure_opacity: false,
            current_pressure: 1.0,
            check_updates_on_launch: true,
            last_new_doc_width: 800,
            last_new_doc_height: 600,
            last_new_doc_fill: 1,
            left_sidebar_width: wooly_settings::DEFAULT_LEFT_SIDEBAR_WIDTH,
            right_sidebar_width: wooly_settings::DEFAULT_RIGHT_SIDEBAR_WIDTH,
            live_filter_backup: None,
            autosaved_revisions: HashMap::new(),
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            show_pixel_grid: false,
            selection: None,
            clipboard: None,
            floating: None,
            undo_snapshot: None,
            last_doc_pos: None,
            drag_start_doc: None,
            shape_drag_preview: None,
            floating_drag: None,
            modified: false,
            tool_keybinds: Self::default_tool_keybinds(),
            recent_colors: Vec::new(),
            palette_book: PaletteBook::new_builtin_only(),
            recent_files: Vec::new(),
            color_theme: ColorTheme::System,
            gpu_compositing: false,
            gpu_compositing_override: None,
            active_drag_tool: None,
            save_revision: 0,
            document_visual_revision: 0,
            last_change: VisualChange::Full,
            layers_stack_revision: 0,
            composite_cache_premul: Vec::new(),
            composite_cache_at_revision: u64::MAX,
            brush_stamp_cache: BrushStampCache::new(),
            fill_scratch: FillScratch::default(),
            brush_stroke_in_progress: false,
            stroke_next_dab_distance: 0.0,
            stroke_smooth_prev_doc: None,
            stroke_smooth_started: false,
            stroke_paint_clip: None,
            below_cache_buf: Vec::new(),
            below_cache_has_content: false,
            below_cache_revision: u64::MAX,
            below_cache_active_layer: usize::MAX,
            below_cache_doc_wh: (0, 0),
            stroke_dirty_rect: None,
            stroke_commit_bounds: None,
            stroke_accum_dirty: None,
        }
    }

    /// Ensure the cached composite of layers strictly below `active_layer` is up-to-date.
    /// Reuses the buffer across strokes and skips allocation/compositing entirely when no visible
    /// layers exist below `active_layer` (e.g. single-layer or bottom-layer painting).
    /// Small early stroke frames defer the full prefix build so the dirty-rect patch path can
    /// composite just the touched region from layer 0; long strokes build the cache once.
    pub fn ensure_stroke_composite_below(&mut self) {
        let w = self.doc.width;
        let h = self.doc.height;
        let active = self.doc.active_layer;

        if self.below_cache_matches(w, h, active) {
            return;
        }

        let any_visible_below = self
            .doc
            .layers
            .iter()
            .take(active)
            .any(|l| l.visible && l.opacity > 0.0);

        if !any_visible_below {
            self.below_cache_has_content = false;
        } else if self.defer_below_cache(w, h) {
            self.below_cache_has_content = false;
            return;
        } else {
            let len = (w * h * 4) as usize;
            prepare_render_buffer(&mut self.below_cache_buf, len);
            composite_layers_prefix_into(&mut self.below_cache_buf, w, h, &self.doc.layers, active);
            self.below_cache_has_content = true;
        }
        self.below_cache_revision = self.layers_stack_revision;
        self.below_cache_active_layer = active;
        self.below_cache_doc_wh = (w, h);
    }

    fn below_cache_matches(&self, w: u32, h: u32, active: usize) -> bool {
        self.below_cache_revision == self.layers_stack_revision
            && self.below_cache_active_layer == active
            && self.below_cache_doc_wh == (w, h)
    }

    fn defer_below_cache(&self, w: u32, h: u32) -> bool {
        const DEFER_MIN_PIXELS: u64 = 1 << 20;
        if !self.brush_stroke_in_progress {
            return false;
        }
        let Some((_, _, rw, rh)) = self.stroke_accum_dirty else {
            return false;
        };
        let touched = (rw.max(0) as u64).saturating_mul(rh.max(0) as u64);
        let total = (w as u64).saturating_mul(h as u64);
        total >= DEFER_MIN_PIXELS && touched < (total / 2).max(1)
    }

    pub fn below_cache_valid(&self) -> bool {
        let (dw, dh) = (self.doc.width, self.doc.height);
        self.below_cache_matches(dw, dh, self.doc.active_layer)
            && (!self.below_cache_has_content || self.below_cache_buf.len() == (dw * dh * 4) as usize)
    }

    fn bump_save_revision(&mut self) {
        self.save_revision = self.save_revision.wrapping_add(1);
    }

    fn bump_visual_revision(&mut self, change: VisualChange) {
        self.last_change = change;
        self.document_visual_revision = self.document_visual_revision.wrapping_add(1);
        self.bump_save_revision();
    }

    /// Invalidate composite cache (call after any change that affects flattened pixels).
    pub fn bump_document_revision(&mut self) {
        self.bump_visual_revision(VisualChange::Full);
    }

    /// Floating-selection transforms change the overlay and the saved state, not
    /// the layer stack composite, so keep the document visual revision stable.
    pub fn bump_floating_revision(&mut self) {
        self.bump_save_revision();
    }

    /// Invalidate both composite cache AND the cached "layers below active" composite
    /// (call on layer stack edits, visibility/opacity/blend changes, undo/redo, resize, open/new).
    pub fn bump_stack_revision(&mut self) {
        self.bump_document_revision();
        self.layers_stack_revision = self.layers_stack_revision.wrapping_add(1);
        self.release_oversized_render_buffers();
    }

    pub fn bump_layer_properties(&mut self, layer: usize) {
        self.bump_visual_revision(VisualChange::LayerProperties);
        self.advance_layer_revision(layer);
    }

    /// Invalidate caches after a pixel change on `layer` while preserving the
    /// cached composite of layers below it when possible.
    pub fn bump_layer_pixels(&mut self, layer: usize) {
        self.bump_visual_revision(VisualChange::Full);
        self.advance_layer_revision(layer);
    }

    pub fn bump_layer_pixels_bounds(&mut self, layer: usize, bounds: (i32, i32, i32, i32)) {
        self.bump_visual_revision(VisualChange::Pixels { layer, bounds });
        self.advance_layer_revision(layer);
    }

    /// Drop full-canvas composite caches that no longer fit the current document
    /// (tab switch, document shrink, or close) instead of retaining them for the session.
    fn release_oversized_render_buffers(&mut self) {
        let doc_bytes = (self.doc.width as usize)
            .saturating_mul(self.doc.height as usize)
            .saturating_mul(4);
        let limit = doc_bytes.saturating_add(MAX_UNUSED_RENDER_BYTES);
        if self.composite_cache_premul.capacity() > limit {
            self.composite_cache_premul = Vec::new();
            self.composite_cache_at_revision = u64::MAX;
        }
        if self.below_cache_buf.capacity() > limit {
            self.below_cache_buf = Vec::new();
            self.below_cache_has_content = false;
            self.below_cache_revision = u64::MAX;
            self.below_cache_active_layer = usize::MAX;
            self.below_cache_doc_wh = (0, 0);
        }
    }

    fn advance_layer_revision(&mut self, layer: usize) {
        // Never promote a stale prefix or one containing the edited layer.
        let reuse_prefix = self.below_cache_revision == self.layers_stack_revision
            && layer >= self.below_cache_active_layer;
        self.layers_stack_revision = self.layers_stack_revision.wrapping_add(1);
        if reuse_prefix {
            self.below_cache_revision = self.layers_stack_revision;
        }
    }

    pub fn change_since(&self, revision: u64) -> VisualChange {
        if revision.wrapping_add(1) == self.document_visual_revision {
            self.last_change
        } else {
            VisualChange::Full
        }
    }

    pub fn add_stroke_dirty_rect(&mut self, rect: Option<(i32, i32, i32, i32)>) {
        let Some((_, _, w, h)) = rect else {
            return;
        };
        if w <= 0 || h <= 0 {
            return;
        }
        self.stroke_dirty_rect = union_dirty(self.stroke_dirty_rect, rect);
        self.stroke_accum_dirty = union_dirty(self.stroke_accum_dirty, rect);
    }

    pub fn take_stroke_dirty_rect(&mut self) -> Option<(i32, i32, i32, i32)> {
        if self.brush_stroke_in_progress {
            if let Some(bounds) = self.stroke_commit_bounds.take() {
                self.stroke_dirty_rect = union_dirty(self.stroke_dirty_rect, Some(bounds));
            }
        } else {
            self.stroke_commit_bounds = None;
            self.stroke_accum_dirty = None;
        }
        self.stroke_dirty_rect.take()
    }

    /// Drop GPU-adjacent composite caches so heap blocks are freed before exit.
    #[cfg(test)]
    pub fn release_drawing_caches(&mut self) {
        self.fill_scratch = FillScratch::default();
        self.below_cache_buf = Vec::new();
        self.below_cache_has_content = false;
        self.below_cache_revision = u64::MAX;
        self.below_cache_active_layer = usize::MAX;
        self.below_cache_doc_wh = (0, 0);
        self.stroke_dirty_rect = None;
        self.stroke_commit_bounds = None;
        self.stroke_accum_dirty = None;
        self.composite_cache_premul = Vec::new();
        self.composite_cache_at_revision = u64::MAX;
    }

    pub fn widget_to_doc(&self, wx: f64, wy: f64) -> (f64, f64) {
        ((wx - self.pan_x) / self.zoom, (wy - self.pan_y) / self.zoom)
    }

    #[cfg(test)]
    pub fn begin_full_undo(&mut self) {
        self.begin_stroke_undo();
    }

    /// Pin the tile directory. The first write to each tile detaches it, so even
    /// very long diagonal strokes snapshot only the tiles actually touched.
    /// An existing snapshot is never overwritten: it holds the pre-stroke baseline.
    pub fn begin_stroke_undo(&mut self) {
        if self.undo_snapshot.is_some() {
            return;
        }
        self.stroke_accum_dirty = None;
        self.undo_snapshot = self.doc.active_layer_ref().map(|layer| PendingUndoSnapshot {
            layer_index: self.doc.active_layer,
            before: layer.pixels.clone(),
        });
    }

    /// Enforce the global history budget after commits made directly to an inactive tab's history.
    pub fn trim_global_history(&mut self) {
        self.trim_histories(GLOBAL_HISTORY_BYTES);
    }

    /// Keep the active tab's per-document allowance. Trim the heaviest
    /// background history first; an oversized newest edit is still undoable.
    fn trim_histories(&mut self, limit: usize) {
        let available = limit.saturating_sub(self.history.retained_bytes());
        let mut heap = BinaryHeap::new();
        let mut parked = 0usize;
        for (idx, slot) in self.tabs.iter().enumerate() {
            if let Some(d) = slot.inactive.as_ref() {
                let bytes = d.history.retained_bytes();
                if bytes > 0 {
                    parked += bytes;
                    heap.push((bytes, idx));
                }
            }
        }
        while parked > available {
            let Some((_, idx)) = heap.pop() else {
                break;
            };
            let Some(history) = self.tabs[idx]
                .inactive
                .as_mut()
                .map(|d| &mut d.history)
            else {
                break;
            };
            let evicted = history.evict_oldest();
            if evicted == 0 {
                break;
            }
            parked = parked.saturating_sub(evicted);
            let remaining = history.retained_bytes();
            if remaining > 0 {
                heap.push((remaining, idx));
            }
        }
    }

    pub fn commit_stroke_undo(&mut self) -> bool {
        let Some(snapshot) = self.undo_snapshot.take() else {
            return false;
        };
        let Some(layer) = self.doc.layers.get_mut(snapshot.layer_index) else {
            return false;
        };
        let Some(bounds) = self.history.commit_pixels(
            snapshot.layer_index, &snapshot.before, &mut layer.pixels,
        ) else {
            return false;
        };
        self.trim_global_history();
        self.modified = true;
        self.advance_layer_revision(snapshot.layer_index);
        self.bump_document_revision();
        self.last_change = VisualChange::Pixels {
            layer: snapshot.layer_index,
            bounds,
        };
        if self.brush_stroke_in_progress {
            self.stroke_commit_bounds = union_dirty(self.stroke_commit_bounds, Some(bounds));
        } else {
            self.add_stroke_dirty_rect(Some(bounds));
        }
        true
    }

    #[cfg(test)]
    pub fn undo(&mut self) -> bool {
        self.restore_history(false).is_some()
    }

    #[cfg(test)]
    pub fn redo(&mut self) -> bool {
        self.restore_history(true).is_some()
    }

    pub fn undo_restore(&mut self) -> Option<HistoryRestore> {
        self.restore_history(false)
    }

    pub fn redo_restore(&mut self) -> Option<HistoryRestore> {
        self.restore_history(true)
    }

    fn restore_history(&mut self, redo: bool) -> Option<HistoryRestore> {
        let prev_dims = (self.doc.width, self.doc.height);
        let outcome = self.history.restore_entry(&mut self.doc, redo)?;
        self.trim_global_history();
        self.modified = true;
        match outcome {
            HistoryRestore::Pixels { layer, bounds } => {
                self.advance_layer_revision(layer);
                self.bump_document_revision();
                self.last_change = VisualChange::Pixels { layer, bounds };
                self.add_stroke_dirty_rect(Some(bounds));
            }
            HistoryRestore::LayerProperties(layer) => {
                if self.history.take_meta_visual_change() {
                    self.bump_layer_properties(layer);
                } else {
                    self.bump_save_revision();
                }
            }
            HistoryRestore::StackChanged => {
                self.bump_stack_revision();
            }
            HistoryRestore::GeometryChanged => {
                if (self.doc.width, self.doc.height) != prev_dims {
                    self.active_tab_needs_fit = true;
                }
                self.selection = None;
                self.floating = None;
                self.floating_drag = None;
                self.crop_draft = None;
                self.text_draft = None;
                self.curve_draft = None;
                self.polygon_draft = None;
                self.lasso_points.clear();
                self.shape_drag_preview = None;
                self.drag_start_doc = None;
                self.bump_stack_revision();
            }
        }
        Some(outcome)
    }

    pub fn active_layer_locked(&self) -> bool {
        self.doc.active_layer_ref().is_some_and(|l| l.locked)
    }

    pub fn finish_history_mutation(&mut self) {
        self.trim_global_history();
        self.modified = true;
    }

    pub fn add_layer_above_active_undoable(&mut self) -> usize {
        let prev_active = self.doc.active_layer;
        let insert_at = (prev_active + 1).min(self.doc.layers.len());
        self.doc.add_layer();
        let layer = self.doc.layers.pop().expect("add_layer pushes a layer");
        self.doc.layers.insert(insert_at, layer);
        self.doc.active_layer = insert_at;
        self.history.push_layer_added(insert_at, prev_active);
        self.finish_history_mutation();
        self.bump_stack_revision();
        insert_at
    }

    pub fn duplicate_active_layer_undoable(&mut self) -> Option<usize> {
        let i = self.doc.active_layer;
        if i >= self.doc.layers.len() {
            return None;
        }
        let prev_active = i;
        let mut clone = self.doc.layers[i].clone();
        if clone.name.is_empty() {
            clone.name = format!("Layer {} copy", i + 1);
        } else {
            clone.name.push_str(" copy");
        }
        let insert_at = i + 1;
        self.doc.layers.insert(insert_at, clone);
        self.doc.active_layer = insert_at;
        self.history.push_layer_added(insert_at, prev_active);
        self.finish_history_mutation();
        self.bump_stack_revision();
        Some(insert_at)
    }

    pub fn remove_layer_undoable(&mut self, index: usize) -> bool {
        if self.floating.is_some()
            || self.doc.layers.len() <= 1
            || index >= self.doc.layers.len()
            || self.doc.layers[index].locked
        {
            return false;
        }
        let prev_active = self.doc.active_layer;
        let removed = self.doc.layers[index].clone();
        if !self.doc.remove_layer(index) {
            return false;
        }
        self.history.push_layer_removed(index, removed, prev_active);
        self.finish_history_mutation();
        self.bump_stack_revision();
        true
    }

    pub fn move_layer_undoable(&mut self, from: usize, to: usize) -> bool {
        let len = self.doc.layers.len();
        if self.floating.is_some() || from >= len || to >= len || from == to {
            return false;
        }
        let prev_active = self.doc.active_layer;
        self.doc.move_layer(from, to);
        self.history.push_layer_moved(from, to, prev_active);
        self.finish_history_mutation();
        self.bump_stack_revision();
        true
    }

    pub fn merge_down_undoable(&mut self, index: usize) -> bool {
        if self.floating.is_some()
            || index == 0
            || index >= self.doc.layers.len()
            || self.doc.layers[index].locked
            || self.doc.layers[index - 1].locked
        {
            return false;
        }
        self.push_document_snapshot_and_apply(false, |doc| doc.merge_down(index))
    }

    pub fn merge_visible_undoable(&mut self) -> bool {
        let visible_count = self.doc.layers.iter().filter(|layer| layer.visible).count();
        if self.floating.is_some()
            || visible_count < 2
            || self
                .doc
                .layers
                .iter()
                .any(|layer| layer.visible && layer.locked)
        {
            return false;
        }
        self.push_document_snapshot_and_apply(false, |doc| doc.merge_visible())
    }

    pub fn flatten_visible_undoable(&mut self) -> bool {
        if self.floating.is_some()
            || self.doc.layers.len() <= 1
            || self.doc.layers.iter().any(|layer| layer.locked)
        {
            return false;
        }
        self.push_document_snapshot_and_apply(false, |doc| doc.flatten_visible())
    }

    pub fn clear_layer_undoable(&mut self, index: usize) -> bool {
        let Some(layer) = self.doc.layers.get(index) else {
            return false;
        };
        if layer.locked {
            return false;
        }
        let before = layer.pixels.clone();
        if !self.doc.clear_layer(index) {
            return false;
        }
        let mut bounds: Option<DirtyRect> = None;
        let mut non_clear = 0usize;
        for i in 0..before.tile_count() {
            if !before.is_clear(i) {
                non_clear += 1;
                bounds = union_dirty(bounds, Some(before.tile_bounds(i)));
            }
        }
        let mut bounds = bounds.unwrap_or((0, 0, self.doc.width as i32, self.doc.height as i32));
        if non_clear > before.tile_count() / 8 {
            self.history.commit_layer_swap(index, before, bounds);
        } else if let Some(committed) = self.history.commit_pixels(
            index,
            &before,
            &mut self.doc.layers[index].pixels,
        ) {
            bounds = committed;
        } else {
            return false;
        }
        self.finish_history_mutation();
        self.bump_layer_pixels_bounds(index, bounds);
        self.add_stroke_dirty_rect(Some(bounds));
        true
    }

    fn set_layer_flag_undoable(
        &mut self,
        index: usize,
        visual: bool,
        changed: impl FnOnce(&Layer) -> bool,
        apply: impl FnOnce(&mut Layer),
    ) -> bool {
        let Some(layer) = self.doc.layers.get_mut(index) else {
            return false;
        };
        if !changed(layer) {
            return false;
        }
        let before = LayerMetaSnapshot::from_layer_props(layer);
        apply(layer);
        self.history.push_layer_meta(index, before);
        self.finish_history_mutation();
        if visual {
            self.bump_layer_properties(index);
        } else {
            self.bump_save_revision();
        }
        true
    }

    pub fn set_layer_visible_undoable(&mut self, index: usize, visible: bool) -> bool {
        self.set_layer_flag_undoable(
            index,
            true,
            |layer| layer.visible != visible,
            |layer| layer.visible = visible,
        )
    }

    pub fn set_layer_blend_undoable(&mut self, index: usize, blend: BlendMode) -> bool {
        self.set_layer_flag_undoable(
            index,
            true,
            |layer| layer.blend != blend,
            |layer| layer.blend = blend,
        )
    }

    pub fn set_layer_alpha_lock_undoable(&mut self, index: usize, alpha_lock: bool) -> bool {
        self.set_layer_flag_undoable(
            index,
            false,
            |layer| layer.alpha_lock != alpha_lock,
            |layer| layer.alpha_lock = alpha_lock,
        )
    }

    pub fn set_layer_locked_undoable(&mut self, index: usize, locked: bool) -> bool {
        self.set_layer_flag_undoable(
            index,
            false,
            |layer| layer.locked != locked,
            |layer| layer.locked = locked,
        )
    }

    pub fn rename_layer_undoable(&mut self, index: usize, new_name: String) -> bool {
        let trimmed_len = new_name.trim().len();
        if trimmed_len == 0 {
            return false;
        }
        let Some(layer) = self.doc.layers.get_mut(index) else {
            return false;
        };
        if layer.name.len() == trimmed_len && layer.name == new_name.trim() {
            return false;
        }
        let new_owned = if trimmed_len == new_name.len() {
            new_name
        } else {
            new_name.trim().to_string()
        };
        let old_name = std::mem::replace(&mut layer.name, new_owned);
        let before = LayerMetaSnapshot::from_layer_with_name(layer, old_name);
        self.history.push_layer_meta(index, before);
        self.finish_history_mutation();
        self.bump_save_revision();
        true
    }

    pub fn commit_layer_meta_undoable(&mut self, index: usize, before: LayerMetaSnapshot) -> bool {
        let Some(layer) = self.doc.layers.get(index) else {
            return false;
        };
        if before.matches(layer) {
            return false;
        }
        self.history.push_layer_meta(index, before);
        self.finish_history_mutation();
        self.bump_layer_properties(index);
        true
    }

    pub fn push_document_snapshot_and_apply(
        &mut self,
        clear_selection: bool,
        f: impl FnOnce(&mut Document) -> bool,
    ) -> bool {
        let before = self.doc.clone();
        if !f(&mut self.doc) {
            return false;
        }
        self.history.push_document_snapshot_owned(before, &self.doc);
        if clear_selection {
            self.selection = None;
        }
        self.finish_history_mutation();
        self.bump_stack_revision();
        true
    }

    /// Commit a document transformed off-thread with the same history semantics
    /// as [`Self::push_document_snapshot_and_apply`].
    pub fn apply_document_snapshot(
        &mut self,
        before: Document,
        after: Document,
        clear_selection: bool,
    ) {
        self.history.push_document_snapshot_owned(before, &after);
        self.doc = after;
        if clear_selection {
            self.selection = None;
        }
        self.finish_history_mutation();
        self.bump_stack_revision();
    }

    fn transform_layer_undoable(
        &mut self,
        index: usize,
        forward: fn(&mut Document, usize) -> bool,
        inverse: fn(&mut Document, usize) -> bool,
        reversible: bool,
    ) -> bool {
        let Some(layer) = self.doc.layers.get(index) else {
            return false;
        };
        if layer.locked {
            return false;
        }
        let before = layer.pixels.clone();
        if !forward(&mut self.doc, index) {
            return false;
        }
        let unchanged = before == self.doc.layers[index].pixels;
        if unchanged {
            self.doc.layers[index].pixels = before;
            return false;
        }
        let (width, height) = {
            let layer = &self.doc.layers[index];
            (layer.width, layer.height)
        };
        let bounds = (0, 0, width as i32, height as i32);
        if reversible {
            self.history.push_layer_transform(index, forward, inverse);
        } else {
            self.history.commit_layer_swap(index, before, bounds);
        }
        self.finish_history_mutation();
        self.bump_layer_pixels_bounds(index, bounds);
        self.add_stroke_dirty_rect(Some(bounds));
        true
    }

    pub fn flip_layer_x_undoable(&mut self, index: usize) -> bool {
        self.transform_layer_undoable(
            index,
            |doc, i| doc.flip_layer_x(i),
            |doc, i| doc.flip_layer_x(i),
            true,
        )
    }

    pub fn flip_layer_y_undoable(&mut self, index: usize) -> bool {
        self.transform_layer_undoable(
            index,
            |doc, i| doc.flip_layer_y(i),
            |doc, i| doc.flip_layer_y(i),
            true,
        )
    }

    pub fn rotate_layer_90_cw_undoable(&mut self, index: usize) -> bool {
        let reversible = self.doc.width == self.doc.height;
        self.transform_layer_undoable(
            index,
            |doc, i| doc.rotate_layer_90_cw(i),
            |doc, i| doc.rotate_layer_90_ccw(i),
            reversible,
        )
    }

    pub fn rotate_layer_90_ccw_undoable(&mut self, index: usize) -> bool {
        let reversible = self.doc.width == self.doc.height;
        self.transform_layer_undoable(
            index,
            |doc, i| doc.rotate_layer_90_ccw(i),
            |doc, i| doc.rotate_layer_90_cw(i),
            reversible,
        )
    }

    pub fn rotate_layer_180_undoable(&mut self, index: usize) -> bool {
        self.transform_layer_undoable(
            index,
            |doc, i| doc.rotate_layer_180(i),
            |doc, i| doc.rotate_layer_180(i),
            true,
        )
    }

    pub fn paste_as_new_layer_undoable(
        &mut self,
        w: i32,
        h: i32,
        premul: &[u8],
        x: i32,
        y: i32,
    ) -> Option<usize> {
        if w <= 0 || h <= 0 {
            return None;
        }
        let prev_active = self.doc.active_layer;
        let insert_at = (prev_active + 1).min(self.doc.layers.len());
        let mut layer = Layer::new(
            self.doc.width,
            self.doc.height,
            format!("Pasted {}", self.doc.layers.len() + 1),
        );
        paste_into_clear_layer(&mut layer, x, y, w, h, premul);
        self.doc.layers.insert(insert_at, layer);
        self.doc.active_layer = insert_at;
        self.history.push_layer_added(insert_at, prev_active);
        self.finish_history_mutation();
        self.bump_stack_revision();
        Some(insert_at)
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub fn active_tab_index(&self) -> usize {
        self.tabs
            .iter()
            .position(|t| t.id == self.active_tab_id)
            .unwrap_or(0)
    }

    pub fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    pub fn tab_ids(&self) -> Vec<u64> {
        self.tabs.iter().map(|t| t.id).collect()
    }

    pub fn move_tab(&mut self, from_id: u64, to_id: u64) -> bool {
        if from_id == to_id {
            return false;
        }
        let Some(from_idx) = self.tabs.iter().position(|t| t.id == from_id) else {
            return false;
        };
        let Some(to_idx) = self.tabs.iter().position(|t| t.id == to_id) else {
            return false;
        };
        if from_idx == to_idx {
            return false;
        }
        let slot = self.tabs.remove(from_idx);
        self.tabs.insert(to_idx, slot);
        true
    }

    fn slot_doc<'a>(&'a self, slot: &'a TabSlot) -> Option<&'a Document> {
        if slot.id == self.active_tab_id {
            Some(&self.doc)
        } else {
            slot.inactive.as_ref().map(|d| &d.doc)
        }
    }

    pub fn tab_doc(&self, id: u64) -> Option<&Document> {
        if id == self.active_tab_id {
            Some(&self.doc)
        } else {
            self.slot_doc(self.tabs.iter().find(|t| t.id == id)?)
        }
    }

    #[cfg(test)]
    pub fn tab_modified(&self, id: u64) -> Option<bool> {
        if id == self.active_tab_id {
            Some(self.modified)
        } else {
            self.tabs
                .iter()
                .find(|t| t.id == id)?
                .inactive
                .as_ref()
                .map(|d| d.modified)
        }
    }

    pub fn tab_has_floating(&self, id: u64) -> bool {
        if id == self.active_tab_id {
            self.floating.is_some()
        } else {
            self.tabs
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| t.inactive.as_ref())
                .is_some_and(|d| d.floating.is_some())
        }
    }

    fn display_base_name_for(&self, slot: &TabSlot, doc: &Document) -> String {
        if let Some(p) = doc.path.as_deref() {
            let filename = p
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_owned)
                .unwrap_or_else(|| p.to_string_lossy().into_owned());
            let parent = p
                .parent()
                .and_then(|dir| dir.file_name())
                .and_then(|n| n.to_str());
            let mut collides = false;
            let mut parent_collides = false;
            for other in &self.tabs {
                if other.id == slot.id {
                    continue;
                }
                let Some(op) = self.slot_doc(other).and_then(|d| d.path.as_deref()) else {
                    continue;
                };
                if op == p
                    || !op
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|on| on == filename)
                {
                    continue;
                }
                collides = true;
                let Some(parent) = parent else {
                    break;
                };
                if op
                    .parent()
                    .and_then(|dir| dir.file_name())
                    .and_then(|n| n.to_str())
                    .is_some_and(|op_parent| op_parent == parent)
                {
                    parent_collides = true;
                    break;
                }
            }
            if collides {
                if let Some(parent) = parent {
                    if parent_collides {
                        return p.to_string_lossy().into_owned();
                    }
                    return format!("{parent}/{filename}");
                }
            }
            filename
        } else if slot.untitled_number <= 1 {
            "Untitled".to_string()
        } else {
            format!("Untitled {}", slot.untitled_number)
        }
    }

    pub fn tab_display_base_name(&self, id: u64) -> String {
        let Some(slot) = self.tabs.iter().find(|t| t.id == id) else {
            return "Untitled".to_string();
        };
        let Some(doc) = self.slot_doc(slot) else {
            return "Untitled".to_string();
        };
        self.display_base_name_for(slot, doc)
    }

    #[cfg(test)]
    pub fn tab_title(&self, id: u64) -> String {
        let base = self.tab_display_base_name(id);
        if self.tab_modified(id).unwrap_or(false) {
            format!("• {base}")
        } else {
            base
        }
    }

    pub fn tab_tooltip(&self, id: u64) -> String {
        let Some(slot) = self.tabs.iter().find(|t| t.id == id) else {
            return String::new();
        };
        let Some(doc) = self.slot_doc(slot) else {
            return String::new();
        };
        let label = doc
            .path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.display_base_name_for(slot, doc));
        format!("{label}  —  {}×{}", doc.width, doc.height)
    }

    pub fn is_blank_untitled_tab(&self, id: u64) -> bool {
        if id == self.active_tab_id {
            self.doc.path.is_none()
                && self.doc.width == 800
                && self.doc.height == 600
                && !self.modified
                && !self.history.can_undo()
                && !self.history.can_redo()
                && self.floating.is_none()
                && self.live_filter_backup.is_none()
                && self.doc.layers.len() == 1
        } else if let Some(d) = self
            .tabs
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.inactive.as_ref())
        {
            d.doc.path.is_none()
                && d.doc.width == 800
                && d.doc.height == 600
                && !d.modified
                && !d.history.can_undo()
                && !d.history.can_redo()
                && d.floating.is_none()
                && d.doc.layers.len() == 1
        } else {
            false
        }
    }

    pub fn is_pristine_untitled_tab(&self, id: u64) -> bool {
        let Some(slot) = self.tabs.iter().find(|t| t.id == id) else {
            return false;
        };
        slot.pristine_initial && self.is_blank_untitled_tab(id)
    }

    pub fn reset_active_tab_to_pristine_untitled(&mut self) {
        self.replace_active_tab_document(Document::new(800, 600), false, true);
        if let Some(idx) = self.tab_index(self.active_tab_id) {
            self.tabs[idx].untitled_number = 1;
        }
        if self.tabs.len() == 1 {
            self.next_untitled_number = 2;
        }
    }

    pub fn can_reuse_active_pristine_tab(&self) -> bool {
        self.tabs.len() == 1 && self.is_pristine_untitled_tab(self.active_tab_id)
    }

    pub fn find_tab_by_path(&self, path: &Path) -> Option<u64> {
        for slot in &self.tabs {
            let Some(p) = self.slot_doc(slot).and_then(|d| d.path.as_deref()) else {
                continue;
            };
            if p == path {
                return Some(slot.id);
            }
        }
        let target_canon = std::fs::canonicalize(path).ok()?;
        for slot in &self.tabs {
            let Some(p) = self.slot_doc(slot).and_then(|d| d.path.as_deref()) else {
                continue;
            };
            if p != path && std::fs::canonicalize(p).ok().as_ref() == Some(&target_canon) {
                return Some(slot.id);
            }
        }
        None
    }

    #[cfg(test)]
    pub fn modified_tab_ids(&self) -> Vec<u64> {
        self.tabs
            .iter()
            .filter(|t| self.tab_modified(t.id) == Some(true))
            .map(|t| t.id)
            .collect()
    }

    pub fn tab_save_revision(&self, id: u64) -> Option<u64> {
        if id == self.active_tab_id {
            Some(self.save_revision)
        } else {
            self.tabs
                .iter()
                .find(|t| t.id == id)?
                .inactive
                .as_ref()
                .map(|d| d.save_revision)
        }
    }

    pub fn tab_needs_save_prompt(&self, id: u64) -> bool {
        if id == self.active_tab_id {
            self.modified || self.floating.is_some()
        } else {
            self.tabs
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| t.inactive.as_ref())
                .is_some_and(|d| d.modified || d.floating.is_some())
        }
    }

    #[cfg(test)]
    pub fn any_tab_modified(&self) -> bool {
        self.tabs
            .iter()
            .any(|t| self.tab_modified(t.id) == Some(true))
    }

    #[cfg(test)]
    pub fn clear_all_modified(&mut self) {
        self.modified = false;
        for slot in &mut self.tabs {
            if let Some(d) = slot.inactive.as_mut() {
                d.modified = false;
            }
        }
    }

    pub fn set_tab_saved(&mut self, id: u64, new_path: Option<PathBuf>) -> bool {
        self.update_tab_after_save(id, new_path, true)
    }

    pub fn set_tab_path_keep_modified(&mut self, id: u64, new_path: PathBuf) -> bool {
        self.update_tab_after_save(id, Some(new_path), false)
    }

    fn update_tab_after_save(
        &mut self,
        id: u64,
        new_path: Option<PathBuf>,
        mark_clean: bool,
    ) -> bool {
        let Some(idx) = self.tab_index(id) else {
            return false;
        };
        let has_new_path = new_path.is_some();
        if id == self.active_tab_id {
            if let Some(p) = new_path {
                self.doc.path = Some(p);
            }
            if mark_clean {
                self.modified = false;
            }
        } else if let Some(d) = self.tabs[idx].inactive.as_mut() {
            if let Some(p) = new_path {
                d.doc.path = Some(p);
            }
            if mark_clean {
                d.modified = false;
            }
        } else {
            return false;
        }
        self.tabs[idx].pristine_initial = false;
        if has_new_path {
            self.tabs[idx].untitled_number = 0;
        }
        true
    }

    fn restore_live_filter_pixels(&mut self) {
        if let Some(backup) = self.live_filter_backup.take() {
            if backup.tab_id == self.active_tab_id {
                if let Some(layer) = self.doc.layers.get_mut(backup.layer_index) {
                    layer.pixels = backup.before;
                }
                self.modified = backup.was_modified;
                self.bump_stack_revision();
            }
        }
    }

    fn clear_transient_interaction_and_caches(&mut self) {
        self.restore_live_filter_pixels();
        self.last_change = VisualChange::Full;
        self.undo_snapshot = None;
        self.last_doc_pos = None;
        self.drag_start_doc = None;
        self.shape_drag_preview = None;
        self.floating_drag = None;
        self.brush_stroke_in_progress = false;
        self.stroke_commit_bounds = None;
        self.stroke_next_dab_distance = 0.0;
        self.stroke_smooth_prev_doc = None;
        self.stroke_smooth_started = false;
        self.stroke_paint_clip = None;
        self.stroke_dirty_rect = None;
        self.stroke_accum_dirty = None;
        self.brush_stamp_cache.finish_stroke();
        self.composite_cache_at_revision = u64::MAX;
        self.below_cache_revision = u64::MAX;
        self.below_cache_active_layer = usize::MAX;
        self.below_cache_doc_wh = (0, 0);
        self.below_cache_has_content = false;
        self.active_drag_tool = None;
        self.text_draft = None;
        self.curve_draft = None;
        self.polygon_draft = None;
        self.lasso_points.clear();
        self.crop_draft = None;
        self.current_pressure = 1.0;
        self.active_selection_op = None;
        self.selection_shift_used_for_op = false;
        self.release_oversized_render_buffers();
    }

    pub fn switch_to_tab(&mut self, target_id: u64) -> bool {
        if target_id == self.active_tab_id {
            return false;
        }
        let Some(target_idx) = self.tab_index(target_id) else {
            return false;
        };
        let Some(prev_idx) = self.tab_index(self.active_tab_id) else {
            return false;
        };
        let Some(incoming) = self.tabs[target_idx].inactive.take() else {
            return false;
        };
        self.restore_live_filter_pixels();
        let outgoing = InactiveTabData {
            doc: std::mem::replace(&mut self.doc, incoming.doc),
            history: std::mem::replace(&mut self.history, incoming.history),
            modified: std::mem::replace(&mut self.modified, incoming.modified),
            zoom: std::mem::replace(&mut self.zoom, incoming.zoom),
            pan_x: std::mem::replace(&mut self.pan_x, incoming.pan_x),
            pan_y: std::mem::replace(&mut self.pan_y, incoming.pan_y),
            needs_fit: std::mem::replace(&mut self.active_tab_needs_fit, incoming.needs_fit),
            selection: std::mem::replace(&mut self.selection, incoming.selection),
            floating: std::mem::replace(&mut self.floating, incoming.floating),
            document_visual_revision: std::mem::replace(
                &mut self.document_visual_revision,
                incoming.document_visual_revision,
            ),
            layers_stack_revision: std::mem::replace(
                &mut self.layers_stack_revision,
                incoming.layers_stack_revision,
            ),
            save_revision: std::mem::replace(&mut self.save_revision, incoming.save_revision),
        };
        self.tabs[prev_idx].inactive = Some(outgoing);
        self.active_tab_id = target_id;
        self.clear_transient_interaction_and_caches();
        true
    }

    pub fn add_tab(
        &mut self,
        doc: Document,
        modified: bool,
        pristine_initial: bool,
        activate: bool,
    ) -> u64 {
        let id = NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed);
        let untitled_number = if doc.path.is_none() {
            let any_untitled = self
                .tabs
                .iter()
                .any(|t| self.slot_doc(t).is_some_and(|d| d.path.is_none()));
            if !any_untitled && pristine_initial {
                self.next_untitled_number = 2;
                1
            } else {
                let n = self.next_untitled_number.max(1);
                self.next_untitled_number = n.saturating_add(1);
                n
            }
        } else {
            0
        };
        let data = InactiveTabData {
            doc,
            history: History::new(),
            modified,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            needs_fit: true,
            selection: None,
            floating: None,
            document_visual_revision: 0,
            layers_stack_revision: 0,
            save_revision: 0,
        };
        self.tabs.push(TabSlot {
            id,
            untitled_number,
            pristine_initial,
            inactive: Some(data),
        });
        if activate {
            self.switch_to_tab(id);
        }
        id
    }

    pub fn add_tab_after(
        &mut self,
        after_id: u64,
        doc: Document,
        modified: bool,
        pristine_initial: bool,
        activate: bool,
    ) -> u64 {
        let insert_idx = self
            .tab_index(after_id)
            .map(|idx| idx + 1)
            .unwrap_or(self.tabs.len());
        let id = self.add_tab(doc, modified, pristine_initial, false);
        if insert_idx < self.tabs.len().saturating_sub(1) {
            if let Some(slot) = self.tabs.pop() {
                self.tabs.insert(insert_idx, slot);
            }
        }
        if activate {
            self.switch_to_tab(id);
        }
        id
    }

    pub fn replace_active_tab_document(
        &mut self,
        doc: Document,
        modified: bool,
        pristine_initial: bool,
    ) {
        let has_path = doc.path.is_some();
        self.clear_transient_interaction_and_caches();
        self.doc = doc;
        self.history.clear();
        self.selection = None;
        self.floating = None;
        self.zoom = 1.0;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.active_tab_needs_fit = true;
        self.modified = modified;
        self.bump_stack_revision();
        if let Some(idx) = self.tab_index(self.active_tab_id) {
            self.tabs[idx].pristine_initial = pristine_initial;
            if has_path {
                self.tabs[idx].untitled_number = 0;
            }
        }
    }

    pub fn close_tab(&mut self, target_id: u64, preferred_next_id: Option<u64>) -> Option<u64> {
        if self.tabs.len() <= 1 {
            return None;
        }
        let idx = self.tab_index(target_id)?;
        if target_id != self.active_tab_id {
            self.tabs.remove(idx);
            return Some(self.active_tab_id);
        }
        let next_id = preferred_next_id
            .filter(|&cid| cid != target_id && self.tab_index(cid).is_some())
            .unwrap_or_else(|| {
                if idx + 1 < self.tabs.len() {
                    self.tabs[idx + 1].id
                } else {
                    self.tabs[idx - 1].id
                }
            });
        if !self.switch_to_tab(next_id) {
            return None;
        }
        self.tabs.remove(idx);
        Some(next_id)
    }

    #[cfg(test)]
    pub fn reorder_tab(&mut self, id: u64, new_pos: usize) -> bool {
        let Some(old_pos) = self.tab_index(id) else {
            return false;
        };
        let clamped = new_pos.min(self.tabs.len() - 1);
        if old_pos == clamped {
            return false;
        }
        let slot = self.tabs.remove(old_pos);
        self.tabs.insert(clamped, slot);
        true
    }

    #[cfg(test)]
    pub fn assert_tab_invariants(&self) {
        assert!(!self.tabs.is_empty(), "tabs must never be empty");
        let mut seen = std::collections::HashSet::new();
        let mut active_count = 0usize;
        for slot in &self.tabs {
            assert!(seen.insert(slot.id), "duplicate tab id {}", slot.id);
            if slot.id == self.active_tab_id {
                active_count += 1;
                assert!(
                    slot.inactive.is_none(),
                    "active tab {} must not have inactive payload",
                    slot.id
                );
            } else {
                assert!(
                    slot.inactive.is_some(),
                    "inactive tab {} must have inactive payload",
                    slot.id
                );
            }
        }
        assert_eq!(active_count, 1, "expected exactly one active tab slot");
    }

    pub fn normalize_rect(x0: f64, y0: f64, x1: f64, y1: f64) -> (i32, i32, i32, i32) {
        let min_x = x0.min(x1).floor() as i32;
        let min_y = y0.min(y1).floor() as i32;
        let max_x = x0.max(x1).ceil() as i32;
        let max_y = y0.max(y1).ceil() as i32;
        let w = (max_x - min_x).max(1);
        let h = (max_y - min_y).max(1);
        (min_x, min_y, w, h)
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn t11_appstate_new() {
        let app = AppState::new();
        assert_eq!(app.doc.width, 800);
        assert_eq!(app.doc.height, 600);
        assert_eq!(app.tool, ToolKind::Brush);
        assert_eq!(app.fg, [0, 0, 0, 255]);
        assert_eq!(app.bg, [255, 255, 255, 255]);
        assert_eq!(app.brush_size, 8.0);
        assert_eq!(app.brush_hardness, 0.85);
        assert_eq!(app.zoom, 1.0);
        assert_eq!(
            app.left_sidebar_width,
            wooly_settings::DEFAULT_LEFT_SIDEBAR_WIDTH
        );
        assert_eq!(
            app.right_sidebar_width,
            wooly_settings::DEFAULT_RIGHT_SIDEBAR_WIDTH
        );
        assert_eq!(app.composite_cache_at_revision, u64::MAX);
        assert_eq!(app.below_cache_revision, u64::MAX);
    }

    #[test]
    fn t11_active_paint_color() {
        let mut app = AppState::new();
        assert_eq!(app.active_paint_color(), [0, 0, 0, 255]);
        app.pointer_drag_button = 2;
        assert_eq!(app.active_paint_color(), [0, 0, 0, 255]);
        app.pointer_drag_button = 3;
        assert_eq!(app.active_paint_color(), [255, 255, 255, 255]);
    }

    #[test]
    fn t11_default_tool_keybinds() {
        let binds = AppState::default_tool_keybinds();
        assert_eq!(binds.len(), ToolKind::ALL.len());
        let mut seen_keys = HashSet::new();
        let mut seen_tools = HashSet::new();
        for (tool, key) in binds {
            assert!(seen_tools.insert(tool.dropdown_index()), "duplicate tool {tool:?}");
            if let Some(k) = key {
                assert!(seen_keys.insert(k), "duplicate key {k:?}");
            }
        }
    }

    #[test]
    fn t11_widget_to_doc() {
        let mut app = AppState::new();
        assert_eq!(app.widget_to_doc(10.0, 20.0), (10.0, 20.0));
        app.pan_x = 100.0;
        assert_eq!(app.widget_to_doc(100.0, 20.0), (0.0, 20.0));
        app.pan_x = 0.0;
        app.zoom = 0.5;
        assert_eq!(app.widget_to_doc(100.0, 20.0), (200.0, 40.0));
    }

    #[test]
    fn t11_normalize_rect() {
        assert_eq!(AppState::normalize_rect(0.0, 0.0, 10.0, 10.0), (0, 0, 10, 10));
        assert_eq!(AppState::normalize_rect(10.0, 10.0, 0.0, 0.0), (0, 0, 10, 10));
        assert_eq!(AppState::normalize_rect(0.5, 0.5, 10.5, 10.5), (0, 0, 11, 11));
        assert_eq!(AppState::normalize_rect(5.0, 5.0, 5.0, 5.0), (5, 5, 1, 1));
    }

    #[test]
    fn t11_floating_selection_ids() {
        let f1 = FloatingSelection::new_pasted(10, 10, vec![1u8; 400], 0.0, 0.0);
        let f2 = FloatingSelection::new_lifted(20, 20, vec![2u8; 1600], 1.0, 1.0);
        assert!(f1.id < f2.id);
        assert!(!f1.lifted_from_layer);
        assert!(f2.lifted_from_layer);
    }

    #[test]
    fn t12_add_stroke_dirty_rect_ignores_none_and_invalid_and_unions_and_takes() {
        let mut state = AppState::new();
        state.add_stroke_dirty_rect(None);
        state.add_stroke_dirty_rect(Some((0, 0, 0, 10)));
        state.add_stroke_dirty_rect(Some((0, 0, -5, 10)));
        state.add_stroke_dirty_rect(Some((0, 0, 10, 0)));
        state.add_stroke_dirty_rect(Some((0, 0, 10, -5)));
        assert!(state.stroke_dirty_rect.is_none());

        state.add_stroke_dirty_rect(Some((10, 10, 20, 30)));
        state.add_stroke_dirty_rect(Some((5, 5, 25, 25)));
        assert_eq!(state.stroke_dirty_rect, Some((5, 5, 25, 35)));

        state.add_stroke_dirty_rect(Some((100, 100, 10, 10)));
        assert_eq!(state.stroke_dirty_rect, Some((5, 5, 105, 105)));

        assert_eq!(state.take_stroke_dirty_rect(), Some((5, 5, 105, 105)));
        assert!(state.stroke_dirty_rect.is_none());
    }

    #[test]
    fn t12_bump_revisions() {
        let mut state = AppState::new();
        state.bump_document_revision();
        assert_eq!(state.document_visual_revision, 1);
        assert_eq!(state.layers_stack_revision, 0);
        assert_eq!(state.save_revision, 1);

        state.bump_stack_revision();
        assert_eq!(state.document_visual_revision, 2);
        assert_eq!(state.layers_stack_revision, 1);
        assert_eq!(state.save_revision, 2);
    }

    #[test]
    fn t12_ensure_stroke_composite_below_and_validity() {
        let mut state = AppState::with_doc(Document::new(8, 8));
        assert!(!state.below_cache_valid());

        state.ensure_stroke_composite_below();
        assert!(!state.below_cache_has_content);
        assert!(state.below_cache_valid());

        // Hidden lower layer -> still no content below active
        state.doc.add_layer();
        state.doc.layers[0].visible = false;
        state.bump_stack_revision();
        assert!(!state.below_cache_valid());
        state.ensure_stroke_composite_below();
        assert!(!state.below_cache_has_content);

        // Visible lower layer with positive opacity -> buffer populated
        state.doc.layers[0].visible = true;
        state.doc.layers[0].opacity = 1.0;
        state.bump_stack_revision();
        state.ensure_stroke_composite_below();
        assert!(state.below_cache_has_content);
        assert!(state.below_cache_valid());

        // Active layer change invalidates cache
        state.doc.active_layer = 0;
        assert!(!state.below_cache_valid());
    }

    #[test]
    fn t12_release_drawing_caches_clears_buffers_and_resets_sentinels() {
        let mut state = AppState::new();
        state.below_cache_buf.resize(400, 1);
        state.below_cache_has_content = true;
        state.below_cache_revision = 3;
        state.composite_cache_premul.resize(400, 2);
        state.composite_cache_at_revision = 4;
        state.stroke_dirty_rect = Some((0, 0, 10, 10));

        state.release_drawing_caches();
        assert!(state.below_cache_buf.is_empty());
        assert!(!state.below_cache_has_content);
        assert_eq!(state.below_cache_revision, u64::MAX);
        assert!(state.composite_cache_premul.is_empty());
        assert_eq!(state.composite_cache_at_revision, u64::MAX);
        assert!(state.stroke_dirty_rect.is_none());
    }

    #[test]
    fn t13_stroke_undo_sparse_tile_roundtrip() {
        let mut state = AppState::with_doc(Document::new(100, 100));
        let orig = state.doc.layers[0].pixels.clone();

        state.begin_stroke_undo();
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        let edited = state.doc.layers[0].pixels.clone();

        assert!(state.commit_stroke_undo());
        assert!(state.modified);
        assert!(state.undo());
        assert_eq!(state.doc.layers[0].pixels, orig);
        assert!(state.redo());
        assert_eq!(state.doc.layers[0].pixels, edited);
    }

    #[test]
    fn t13_stroke_undo_noop_when_unmodified() {
        let mut state = AppState::with_doc(Document::new(64, 64));
        state.begin_stroke_undo();
        assert!(!state.commit_stroke_undo());
        assert!(!state.history.can_undo());
    }

    #[test]
    fn t13_full_undo_change_detection_and_roundtrip() {
        let mut state = AppState::with_doc(Document::new(16, 16));
        let orig = state.doc.layers[0].pixels.clone();

        state.begin_full_undo();
        assert!(!state.commit_stroke_undo());

        state.begin_full_undo();
        state.doc.layers[0].pixels[0] = 42;
        let edited = state.doc.layers[0].pixels.clone();
        assert!(state.commit_stroke_undo());
        assert!(state.undo());
        assert_eq!(state.doc.layers[0].pixels, orig);
        assert!(state.redo());
        assert_eq!(state.doc.layers[0].pixels, edited);
    }

    #[test]
    fn stroke_history_tracks_partial_edge_tiles_and_not_empty_interior() {
        let mut state = AppState::with_doc(Document::new(513, 257));
        let before = state.doc.layers[0].pixels.clone();
        state.begin_stroke_undo();
        let pixels = &mut state.doc.layers[0].pixels;
        pixels[0] = 42;
        let last = pixels.len() - 1;
        pixels[last] = 90;
        assert!(state.commit_stroke_undo());
        let after = state.doc.layers[0].pixels.clone();
        assert!(after.same_tile(&before, 1));
        assert!(state.history.retained_bytes() < 512);
        assert!(state.undo());
        assert_eq!(state.doc.layers[0].pixels, before);
        assert!(state.redo());
        assert_eq!(state.doc.layers[0].pixels, after);
    }

    #[test]
    fn global_history_budget_trims_parked_tabs_without_breaking_redo() {
        let mut s = AppState::new();
        let first = s.active_tab_id;
        for c in [1, 2, 3] {
            s.begin_stroke_undo();
            s.doc.layers[0].pixels[0] = c;
            assert!(s.commit_stroke_undo());
        }
        assert!(s.undo());
        let bytes = s.history.retained_bytes() / 3;
        s.add_tab(Document::new(64, 64), false, false, true);
        s.begin_stroke_undo();
        s.doc.layers[0].pixels[0] = 4;
        assert!(s.commit_stroke_undo());
        s.trim_histories(bytes * 2);
        assert!(s.history.can_undo());
        assert!(s.switch_to_tab(first));
        assert!(!s.history.can_undo());
        assert!(s.redo());
        assert_eq!(s.doc.layers[0].pixels[0], 3);
    }

    #[test]
    fn t25_initial_tab_invariants_and_pristine_state() {
        let state = AppState::new();
        state.assert_tab_invariants();
        assert_eq!(state.tab_count(), 1);
        assert_eq!(state.active_tab_index(), 0);
        let id = state.active_tab_id;
        assert_eq!(state.tab_index(id), Some(0));
        assert_eq!(state.tab_ids(), vec![id]);
        assert_eq!(state.tab_title(id), "Untitled");
        assert_eq!(state.tab_display_base_name(id), "Untitled");
        assert_eq!(state.tab_tooltip(id), "Untitled  —  800×600");
        assert_eq!(state.tab_modified(id), Some(false));
        assert!(state.is_pristine_untitled_tab(id));
        assert!(state.can_reuse_active_pristine_tab());
        assert!(!state.any_tab_modified());
        assert!(state.modified_tab_ids().is_empty());
    }

    #[test]
    fn t25_switch_tabs_preserves_per_tab_state_and_clears_caches() {
        let mut state = AppState::with_doc(Document::new(32, 32));
        let tab1 = state.active_tab_id;
        state.doc.add_layer();
        state.doc.layers[1].pixels[0..4].copy_from_slice(&[10, 20, 30, 255]);
        state.begin_full_undo();
        state.doc.layers[1].pixels[0..4].copy_from_slice(&[40, 50, 60, 255]);
        assert!(state.commit_stroke_undo());
        state.zoom = 2.5;
        state.pan_x = 120.0;
        state.pan_y = -45.0;
        state.selection = Some(Selection::Rect(1, 2, 10, 12));
        let f1 = FloatingSelection::new_pasted(4, 4, vec![7u8; 64], 3.0, 4.0);
        let f1_id = f1.id;
        state.floating = Some(f1);

        // Populate transient interaction & cache fields before switching.
        state.brush_stroke_in_progress = true;
        state.stroke_next_dab_distance = 3.5;
        state.stroke_smooth_prev_doc = Some((1.0, 2.0));
        state.stroke_smooth_started = true;
        state.stroke_paint_clip = Some(Selection::Rect(0, 0, 5, 5));
        state.stroke_dirty_rect = Some((0, 0, 8, 8));
        state.last_doc_pos = Some((5.0, 6.0));
        state.drag_start_doc = Some((1.0, 1.0));
        state.shape_drag_preview = Some((ToolKind::Line, 0.0, 0.0, 9.0, 9.0));
        state.floating_drag = Some(FloatingDrag::Move {
            grab_off_x: 1.0,
            grab_off_y: 2.0,
        });
        state.composite_cache_at_revision = state.document_visual_revision;
        state.below_cache_revision = state.layers_stack_revision;
        state.below_cache_active_layer = 1;
        state.below_cache_doc_wh = (32, 32);
        state.below_cache_has_content = true;

        let mut doc2 = Document::new(64, 48);
        doc2.layers[0].pixels[0..4].copy_from_slice(&[99, 88, 77, 255]);
        let tab2 = state.add_tab(doc2, false, false, true);
        state.assert_tab_invariants();
        assert_eq!(state.active_tab_id, tab2);
        assert_eq!(state.doc.width, 64);
        assert_eq!(state.doc.height, 48);
        assert!(!state.modified);
        assert!(!state.history.can_undo());
        assert!(state.selection.is_none());
        assert!(state.floating.is_none());
        assert!(state.active_tab_needs_fit);

        // Transient interaction and caches cleared on switch.
        assert!(!state.brush_stroke_in_progress);
        assert_eq!(state.stroke_next_dab_distance, 0.0);
        assert!(state.stroke_smooth_prev_doc.is_none());
        assert!(!state.stroke_smooth_started);
        assert!(state.stroke_paint_clip.is_none());
        assert!(state.stroke_dirty_rect.is_none());
        assert!(state.last_doc_pos.is_none());
        assert!(state.drag_start_doc.is_none());
        assert!(state.shape_drag_preview.is_none());
        assert!(state.floating_drag.is_none());
        assert_eq!(state.composite_cache_at_revision, u64::MAX);
        assert_eq!(state.below_cache_revision, u64::MAX);
        assert_eq!(state.below_cache_active_layer, usize::MAX);
        assert_eq!(state.below_cache_doc_wh, (0, 0));
        assert!(!state.below_cache_has_content);

        // Edit tab2 and verify history is isolated from tab1.
        state.begin_full_undo();
        state.doc.layers[0].pixels[0] = 200;
        assert!(state.commit_stroke_undo());
        assert!(state.undo());
        assert_eq!(state.doc.layers[0].pixels[0], 99);
        assert!(state.redo());
        assert_eq!(state.doc.layers[0].pixels[0], 200);

        // Switch back to tab1 and verify everything survived intact.
        assert!(!state.switch_to_tab(tab2));
        assert!(!state.switch_to_tab(999_999));
        assert!(state.switch_to_tab(tab1));
        state.assert_tab_invariants();
        assert_eq!(state.doc.width, 32);
        assert_eq!(state.doc.layers.len(), 2);
        assert_eq!(&state.doc.layers[1].pixels[0..4], &[40, 50, 60, 255]);
        assert!(state.modified);
        assert_eq!(state.zoom, 2.5);
        assert_eq!(state.pan_x, 120.0);
        assert_eq!(state.pan_y, -45.0);
        assert!(matches!(state.selection, Some(Selection::Rect(1, 2, 10, 12))));
        assert_eq!(state.floating.as_ref().map(|f| f.id), Some(f1_id));
        assert!(state.undo());
        assert_eq!(&state.doc.layers[1].pixels[0..4], &[10, 20, 30, 255]);
        assert!(state.redo());
        assert_eq!(&state.doc.layers[1].pixels[0..4], &[40, 50, 60, 255]);
    }

    #[test]
    fn t25_pristine_reuse_and_replace_active_document() {
        // Modified
        let mut s = AppState::new();
        s.modified = true;
        assert!(!s.can_reuse_active_pristine_tab());

        // Added layer
        let mut s = AppState::new();
        s.doc.add_layer();
        assert!(!s.can_reuse_active_pristine_tab());

        // Has undo
        let mut s = AppState::new();
        s.begin_full_undo();
        s.doc.layers[0].pixels[0] = 1;
        assert!(s.commit_stroke_undo());
        s.modified = false;
        assert!(!s.can_reuse_active_pristine_tab());

        // Floating selection
        let mut s = AppState::new();
        s.floating = Some(FloatingSelection::new_pasted(2, 2, vec![0u8; 16], 0.0, 0.0));
        assert!(!s.can_reuse_active_pristine_tab());

        // Multiple tabs
        let mut s = AppState::new();
        s.add_tab(Document::new(16, 16), false, false, false);
        assert!(!s.can_reuse_active_pristine_tab());

        // Replace active pristine tab clears pristine_initial and untitled_number
        let mut s = AppState::new();
        let mut loaded = Document::new(128, 96);
        loaded.path = Some(PathBuf::from("/tmp/art.png"));
        s.zoom = 3.0;
        s.active_tab_needs_fit = false;
        s.replace_active_tab_document(loaded, false, false);
        s.assert_tab_invariants();
        assert!(!s.can_reuse_active_pristine_tab());
        assert!(!s.is_pristine_untitled_tab(s.active_tab_id));
        assert!(s.active_tab_needs_fit);
        assert_eq!(s.zoom, 1.0);
        assert_eq!(s.tab_display_base_name(s.active_tab_id), "art.png");
    }

    #[test]
    fn t25_find_tab_by_path_exact_and_canonical() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t25_paths_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let sub = temp_dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let p1 = sub.join("a.png");
        let p2 = sub.join("b.png");
        std::fs::write(&p1, b"a").unwrap();
        std::fs::write(&p2, b"b").unwrap();

        let mut state = AppState::new();
        let mut d1 = Document::new(8, 8);
        d1.path = Some(p1.clone());
        state.replace_active_tab_document(d1, false, false);
        let tab1 = state.active_tab_id;

        let mut d2 = Document::new(8, 8);
        d2.path = Some(p2.clone());
        let tab2 = state.add_tab(d2, false, false, false);

        assert_eq!(state.find_tab_by_path(&p1), Some(tab1));
        assert_eq!(state.find_tab_by_path(&p2), Some(tab2));
        let dotdot_p1 = sub.join("..").join("sub").join("a.png");
        let dotdot_p2 = sub.join("..").join("sub").join("b.png");
        assert_eq!(state.find_tab_by_path(&dotdot_p1), Some(tab1));
        assert_eq!(state.find_tab_by_path(&dotdot_p2), Some(tab2));
        assert_eq!(state.find_tab_by_path(&sub.join("missing.png")), None);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t25_tab_titles_untitled_numbering_and_collision_disambiguation() {
        let mut state = AppState::new();
        let u1 = state.active_tab_id;
        let u2 = state.add_tab(Document::new(10, 10), false, false, false);
        let u3 = state.add_tab(Document::new(10, 10), true, false, false);
        assert_eq!(state.tab_display_base_name(u1), "Untitled");
        assert_eq!(state.tab_display_base_name(u2), "Untitled 2");
        assert_eq!(state.tab_display_base_name(u3), "Untitled 3");
        assert_eq!(state.tab_title(u3), "• Untitled 3");
        assert_eq!(state.tab_tooltip(u2), "Untitled 2  —  10×10");

        let mut d_a = Document::new(20, 30);
        d_a.path = Some(PathBuf::from("/work/dir_a/icon.png"));
        let id_a = state.add_tab(d_a, false, false, false);
        assert_eq!(state.tab_display_base_name(id_a), "icon.png");

        let mut d_b = Document::new(40, 50);
        d_b.path = Some(PathBuf::from("/work/dir_b/icon.png"));
        let id_b = state.add_tab(d_b, true, false, false);
        assert_eq!(state.tab_display_base_name(id_a), "dir_a/icon.png");
        assert_eq!(state.tab_display_base_name(id_b), "dir_b/icon.png");
        assert_eq!(state.tab_title(id_b), "• dir_b/icon.png");
        assert_eq!(state.tab_tooltip(id_a), "/work/dir_a/icon.png  —  20×30");

        // Closing one colliding tab restores the plain basename.
        assert!(state.close_tab(id_b, None).is_some());
        assert_eq!(state.tab_display_base_name(id_a), "icon.png");

        // Shared parent directory name falls back to full path.
        let mut d_p1 = Document::new(10, 10);
        d_p1.path = Some(PathBuf::from("/root_a/sub/sprite.png"));
        let id_p1 = state.add_tab(d_p1, false, false, false);
        let mut d_p2 = Document::new(10, 10);
        d_p2.path = Some(PathBuf::from("/root_b/sub/sprite.png"));
        let id_p2 = state.add_tab(d_p2, false, false, false);
        assert_eq!(state.tab_display_base_name(id_p1), "/root_a/sub/sprite.png");
        assert_eq!(state.tab_display_base_name(id_p2), "/root_b/sub/sprite.png");
    }

    #[test]
    fn t25_set_tab_saved_active_inactive_and_missing() {
        let mut state = AppState::new();
        let tab1 = state.active_tab_id;
        state.modified = true;
        let tab2 = state.add_tab(Document::new(16, 16), true, false, true);
        state.assert_tab_invariants();

        // Save inactive tab1 while tab2 is active.
        assert!(state.set_tab_saved(tab1, Some(PathBuf::from("/tmp/saved1.png"))));
        assert_eq!(state.tab_modified(tab1), Some(false));
        assert_eq!(state.tab_display_base_name(tab1), "saved1.png");
        assert!(!state.is_pristine_untitled_tab(tab1));
        assert_eq!(state.tab_modified(tab2), Some(true));

        // Save active tab2.
        assert!(state.set_tab_saved(tab2, Some(PathBuf::from("/tmp/saved2.ora"))));
        assert!(!state.modified);
        assert_eq!(state.tab_display_base_name(tab2), "saved2.ora");
        assert!(!state.any_tab_modified());

        // Concurrent-edit path update preserves modified=true.
        state.modified = true;
        assert!(state.set_tab_path_keep_modified(tab2, PathBuf::from("/tmp/saved2_v2.ora")));
        assert!(state.modified);
        assert_eq!(state.tab_display_base_name(tab2), "saved2_v2.ora");

        // Closed / nonexistent id returns false.
        assert!(!state.set_tab_saved(999_999, None));
    }

    #[test]
    fn t25_modified_queries_and_clear_all_modified() {
        let mut state = AppState::new();
        let t1 = state.active_tab_id;
        state.modified = true;
        let t2 = state.add_tab(Document::new(8, 8), false, false, false);
        let t3 = state.add_tab(Document::new(8, 8), true, false, false);

        assert!(state.any_tab_modified());
        assert_eq!(state.modified_tab_ids(), vec![t1, t3]);
        assert!(state.reorder_tab(t3, 0));
        assert_eq!(state.modified_tab_ids(), vec![t3, t1]);
        assert_eq!(state.tab_ids(), vec![t3, t1, t2]);

        state.clear_all_modified();
        assert!(!state.any_tab_modified());
        assert!(state.modified_tab_ids().is_empty());
        state.assert_tab_invariants();
    }

    #[test]
    fn t25_close_tab_variants_and_last_tab_replacement() {
        let mut state = AppState::new();
        let t1 = state.active_tab_id;
        assert_eq!(state.close_tab(t1, None), None);

        let t2 = state.add_tab(Document::new(16, 16), false, false, false);
        let t3 = state.add_tab(Document::new(24, 24), false, false, false);

        // Close inactive tab keeps active tab unchanged.
        assert_eq!(state.close_tab(t3, None), Some(t1));
        assert_eq!(state.tab_ids(), vec![t1, t2]);
        state.assert_tab_invariants();

        // Close active tab with preferred_next_id.
        let t4 = state.add_tab(Document::new(32, 32), false, false, false);
        assert_eq!(state.close_tab(t1, Some(t4)), Some(t4));
        assert_eq!(state.active_tab_id, t4);
        assert_eq!(state.tab_ids(), vec![t2, t4]);
        state.assert_tab_invariants();

        // Close active tab without preferred_next_id falls back to neighbor.
        assert_eq!(state.close_tab(t4, None), Some(t2));
        assert_eq!(state.active_tab_id, t2);
        assert_eq!(state.tab_ids(), vec![t2]);
        state.assert_tab_invariants();

        // Last-tab replacement workflow: add fresh pristine tab, then close old tab.
        let fresh = state.add_tab(Document::new(800, 600), false, true, true);
        assert_eq!(state.close_tab(t2, Some(fresh)), Some(fresh));
        assert_eq!(state.tab_ids(), vec![fresh]);
        assert!(state.is_pristine_untitled_tab(fresh));
        state.assert_tab_invariants();
    }

    #[test]
    fn t25_reorder_tab_bounds_and_active_identity() {
        let mut state = AppState::new();
        let t1 = state.active_tab_id;
        let t2 = state.add_tab(Document::new(8, 8), false, false, false);
        let t3 = state.add_tab(Document::new(8, 8), false, false, false);

        assert!(!state.reorder_tab(999_999, 0));
        assert!(!state.reorder_tab(t1, 0));
        assert!(state.reorder_tab(t1, 99)); // clamped to end
        assert_eq!(state.tab_ids(), vec![t2, t3, t1]);
        assert_eq!(state.active_tab_id, t1);
        assert_eq!(state.active_tab_index(), 2);
        state.assert_tab_invariants();
    }

    #[test]
    fn t25_blank_untitled_and_reset_sole_tab() {
        let mut state = AppState::new();
        let tab1 = state.active_tab_id;
        // Untouched 800×600 tab 2 is blank even though pristine_initial is false.
        let tab2 = state.add_tab(Document::new(800, 600), false, false, true);
        assert!(!state.is_pristine_untitled_tab(tab2));
        assert!(state.is_blank_untitled_tab(tab2));
        assert!(state.is_blank_untitled_tab(tab1));

        // Custom-sized, named, modified, multi-layer, or undo-bearing tabs are not blank.
        let tab_custom = state.add_tab(Document::new(64, 64), false, false, false);
        assert!(!state.is_blank_untitled_tab(tab_custom));

        let mut named = Document::new(800, 600);
        named.path = Some(PathBuf::from("/tmp/named.png"));
        let tab_named = state.add_tab(named, false, false, false);
        assert!(!state.is_blank_untitled_tab(tab_named));

        let tab_mod = state.add_tab(Document::new(800, 600), true, false, false);
        assert!(!state.is_blank_untitled_tab(tab_mod));

        let mut multi = Document::new(800, 600);
        multi.add_layer();
        let tab_multi = state.add_tab(multi, false, false, false);
        assert!(!state.is_blank_untitled_tab(tab_multi));

        let mut undo_state = AppState::new();
        undo_state.begin_full_undo();
        undo_state.doc.layers[0].pixels[0] = 1;
        assert!(undo_state.commit_stroke_undo());
        undo_state.modified = false;
        assert!(!undo_state.is_blank_untitled_tab(undo_state.active_tab_id));

        // Reset sole named/modified tab in-place to pristine Untitled.
        let mut sole = AppState::new();
        let sole_id = sole.active_tab_id;
        let mut dirty = Document::new(120, 90);
        dirty.path = Some(PathBuf::from("/tmp/dirty.png"));
        dirty.add_layer();
        sole.replace_active_tab_document(dirty, true, false);
        sole.selection = Some(Selection::Rect(0, 0, 10, 10));
        sole.floating = Some(FloatingSelection::new_pasted(2, 2, vec![1u8; 16], 0.0, 0.0));
        sole.next_untitled_number = 5;

        sole.reset_active_tab_to_pristine_untitled();
        sole.assert_tab_invariants();
        assert_eq!(sole.active_tab_id, sole_id);
        assert_eq!(sole.tab_count(), 1);
        assert_eq!(sole.tab_display_base_name(sole_id), "Untitled");
        assert_eq!(sole.doc.width, 800);
        assert_eq!(sole.doc.height, 600);
        assert!(sole.doc.path.is_none());
        assert!(!sole.modified);
        assert!(!sole.history.can_undo());
        assert!(!sole.history.can_redo());
        assert!(sole.selection.is_none());
        assert!(sole.floating.is_none());
        assert_eq!(sole.doc.layers.len(), 1);
        assert!(sole.is_pristine_untitled_tab(sole_id));
        assert!(sole.is_blank_untitled_tab(sole_id));
        assert_eq!(sole.next_untitled_number, 2);
    }

    #[test]
    fn t12_save_revision_bumps_on_stroke_commit() {
        let mut state = AppState::with_doc(Document::new(32, 32));
        let start_save = state.save_revision;
        let start_visual = state.document_visual_revision;
        let start_stack = state.layers_stack_revision;

        state.begin_stroke_undo();
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[9, 8, 7, 255]);
        assert!(state.commit_stroke_undo());
        assert_eq!(state.document_visual_revision, start_visual + 1);
        assert_eq!(state.layers_stack_revision, start_stack + 1);
        assert_eq!(state.save_revision, start_save + 1);
        assert!(state.modified);
        assert!(matches!(
            state.change_since(start_visual),
            VisualChange::Pixels { layer: 0, .. }
        ));
        assert!(state.take_stroke_dirty_rect().is_some());
    }

    #[test]
    fn t12_below_cache_invalidates_after_lower_layer_edit() {
        let mut state = AppState::with_doc(Document::new(8, 8));
        state.doc.add_layer();
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        state.doc.active_layer = 1;
        state.bump_stack_revision();
        state.ensure_stroke_composite_below();
        assert!(state.below_cache_valid());
        assert!(state.below_cache_has_content);
        let cached = state.below_cache_buf.clone();

        // Edit Layer 0, then return to Layer 1: cache must rebuild, not stamp stale pixels.
        state.doc.active_layer = 0;
        state.begin_full_undo();
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[40, 50, 60, 255]);
        assert!(state.commit_stroke_undo());
        state.doc.active_layer = 1;
        assert!(!state.below_cache_valid());
        state.ensure_stroke_composite_below();
        assert!(state.below_cache_valid());
        assert_ne!(state.below_cache_buf, cached);
        assert_eq!(&state.below_cache_buf[0..4], &[40, 50, 60, 255]);
    }

    #[test]
    fn begin_stroke_undo_keeps_existing_snapshot_and_mid_stroke_commit_queues_bounds() {
        let mut state = AppState::with_doc(Document::new(16, 16));
        state.begin_stroke_undo();
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        state.begin_stroke_undo();
        state.doc.layers[0].pixels[4..8].copy_from_slice(&[4, 5, 6, 255]);
        assert!(state.commit_stroke_undo());
        assert_eq!(&state.doc.layers[0].pixels[0..4], &[1, 2, 3, 255]);
        assert!(state.undo());
        assert_eq!(state.doc.layers[0].pixel_premul(0, 0), [255, 255, 255, 255]);
        assert_eq!(state.doc.layers[0].pixel_premul(1, 0), [255, 255, 255, 255]);

        let mut state = AppState::with_doc(Document::new(32, 32));
        state.brush_stroke_in_progress = true;
        state.begin_stroke_undo();
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[9, 9, 9, 255]);
        assert!(state.commit_stroke_undo());
        assert_eq!(
            state.take_stroke_dirty_rect(),
            Some((0, 0, 32, 32)),
            "mid-stroke commit bounds must reach the dirty rect while the stroke is active"
        );

        // A release commit while the stroke is ending stays tail-only.
        state.brush_stroke_in_progress = true;
        state.begin_stroke_undo();
        state.doc.layers[0].pixels[4..8].copy_from_slice(&[7, 7, 7, 255]);
        assert!(state.commit_stroke_undo());
        state.brush_stroke_in_progress = false;
        assert!(state.take_stroke_dirty_rect().is_none());
    }

    #[test]
    fn live_filter_backup_restores_pixels_and_modified_on_tab_switch_and_clear() {
        let mut state = AppState::with_doc(Document::new(8, 8));
        state.doc.layers[0].pixels.fill_color([10, 10, 10, 255]);
        let tab_a = state.active_tab_id;
        state.modified = false;
        state.live_filter_backup = Some(LiveFilterBackup {
            tab_id: tab_a,
            layer_index: 0,
            before: state.doc.layers[0].pixels.clone(),
            preview: None,
            was_modified: false,
        });
        state.doc.layers[0].pixels.fill_color([200, 200, 200, 255]);
        state.modified = true;
        assert!(!state.is_blank_untitled_tab(tab_a));

        let tab_b = state.add_tab(Document::new(8, 8), false, false, true);
        assert_eq!(state.active_tab_id, tab_b);
        assert!(state.live_filter_backup.is_none());
        assert!(state.switch_to_tab(tab_a));
        assert_eq!(state.doc.layers[0].pixel_premul(0, 0), [10, 10, 10, 255]);
        assert!(!state.modified);

        state.live_filter_backup = Some(LiveFilterBackup {
            tab_id: tab_a,
            layer_index: 0,
            before: state.doc.layers[0].pixels.clone(),
            preview: None,
            was_modified: false,
        });
        state.doc.layers[0].pixels.fill_color([220, 220, 220, 255]);
        state.modified = true;
        state.clear_transient_interaction_and_caches();
        assert_eq!(state.doc.layers[0].pixel_premul(0, 0), [10, 10, 10, 255]);
        assert!(!state.modified);
        assert!(state.live_filter_backup.is_none());
    }

    #[test]
    fn geometry_undo_clears_selection_floating_and_all_drafts() {
        let mut state = AppState::with_doc(Document::new(16, 16));
        state.begin_full_undo();
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[5, 5, 5, 255]);
        assert!(state.commit_stroke_undo());
        assert!(state.push_document_snapshot_and_apply(true, |doc| {
            doc.flip_x();
            true
        }));
        state.selection = Some(Selection::Rect(0, 0, 4, 4));
        state.floating = Some(FloatingSelection::new_pasted(2, 2, vec![1u8; 16], 0.0, 0.0));
        state.floating_drag = Some(FloatingDrag::Move {
            grab_off_x: 0.0,
            grab_off_y: 0.0,
        });
        state.crop_draft = Some(CropDraft {
            x: 0,
            y: 0,
            w: 4,
            h: 4,
            drag: None,
        });
        state.text_draft = Some(TextDraft {
            x: 0.0,
            y: 0.0,
            text: "hi".into(),
            color: [0, 0, 0, 255],
            focus_requested: false,
            dragging: None,
        });
        state.curve_draft = Some(CurveDraft {
            start: (0.0, 0.0),
            end: (4.0, 4.0),
            control: (2.0, 0.0),
            stage: CurveStage::DraggingEndpoints,
            dragging_control: false,
            color: [0, 0, 0, 255],
        });
        state.polygon_draft = Some(PolygonDraft {
            points: vec![(0.0, 0.0), (4.0, 0.0)],
            hover: None,
            color: [0, 0, 0, 255],
        });
        state.lasso_points = vec![(0.0, 0.0), (4.0, 0.0)];
        state.shape_drag_preview = Some((ToolKind::Rect, 0.0, 0.0, 4.0, 4.0));
        state.drag_start_doc = Some((0.0, 0.0));

        assert!(matches!(
            state.undo_restore(),
            Some(HistoryRestore::GeometryChanged)
        ));
        assert!(state.selection.is_none());
        assert!(state.floating.is_none());
        assert!(state.floating_drag.is_none());
        assert!(state.crop_draft.is_none());
        assert!(state.text_draft.is_none());
        assert!(state.curve_draft.is_none());
        assert!(state.polygon_draft.is_none());
        assert!(state.lasso_points.is_empty());
        assert!(state.shape_drag_preview.is_none());
        assert!(state.drag_start_doc.is_none());
    }

    #[test]
    fn layer_stack_guards_reject_floating_and_locked_layers() {
        let mut state = AppState::with_doc(Document::new(8, 8));
        state.doc.add_layer();
        state.doc.add_layer();
        state.doc.active_layer = 1;
        state.floating = Some(FloatingSelection::new_pasted(2, 2, vec![1u8; 16], 0.0, 0.0));
        assert!(!state.remove_layer_undoable(1));
        assert!(!state.move_layer_undoable(1, 2));
        assert!(!state.merge_down_undoable(1));
        assert!(!state.merge_visible_undoable());
        assert!(!state.flatten_visible_undoable());

        state.floating = None;
        state.doc.layers[1].locked = true;
        assert!(!state.remove_layer_undoable(1));
        assert!(!state.merge_down_undoable(1));
        assert!(!state.merge_down_undoable(2));
        assert!(!state.merge_visible_undoable());
        assert!(!state.flatten_visible_undoable());

        state.doc.layers[1].locked = false;
        state.doc.layers[2].locked = true;
        assert!(!state.merge_visible_undoable());
        assert!(!state.flatten_visible_undoable());
        state.doc.layers[2].locked = false;
        assert!(state.merge_down_undoable(1));

        let mut single = AppState::with_doc(Document::new(8, 8));
        single.doc.layers[0].visible = false;
        assert!(!single.flatten_visible_undoable());
    }

    #[test]
    fn bump_layer_pixels_preserves_below_cache_for_active_layer_only() {
        let mut state = AppState::with_doc(Document::new(8, 8));
        state.doc.add_layer();
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        state.doc.active_layer = 1;
        state.bump_stack_revision();
        state.ensure_stroke_composite_below();
        assert!(state.below_cache_valid());
        let cached = state.below_cache_buf.clone();

        state.doc.layers[1].pixels[0..4].copy_from_slice(&[9, 9, 9, 255]);
        state.bump_layer_pixels(1);
        assert!(state.below_cache_valid());
        assert_eq!(state.below_cache_buf, cached);

        state.doc.layers[0].pixels[0..4].copy_from_slice(&[4, 4, 4, 255]);
        state.bump_layer_pixels(0);
        assert!(!state.below_cache_valid());
    }

    #[test]
    fn bump_floating_revision_keeps_document_visual_revision() {
        let mut state = AppState::new();
        let save = state.save_revision;
        let visual = state.document_visual_revision;
        state.bump_floating_revision();
        assert_eq!(state.save_revision, save + 1);
        assert_eq!(state.document_visual_revision, visual);
    }

    #[test]
    fn clear_layer_undoable_swaps_pixels_and_roundtrips() {
        let mut state = AppState::with_doc(Document::new(130, 70));
        let pixels = &mut state.doc.layers[0].pixels;
        let len = pixels.len();
        pixels.edit(0..len, |_, dst| {
            for (i, b) in dst.iter_mut().enumerate() {
                *b = (i as u8).wrapping_mul(13).wrapping_add(3);
            }
        });
        let before = state.doc.layers[0].pixels.clone();
        let before_bytes = before.heap_bytes();
        assert!(state.clear_layer_undoable(0));
        assert!(state.doc.layers[0].pixels.is_all_clear());
        assert_eq!(state.history.retained_bytes(), before_bytes);
        assert!(matches!(
            state.change_since(state.document_visual_revision.wrapping_sub(1)),
            VisualChange::Pixels { layer: 0, .. }
        ));
        assert!(state.take_stroke_dirty_rect().is_some());
        assert!(state.undo());
        assert_eq!(state.doc.layers[0].pixels, before);
        assert!(state.redo());
        assert!(state.doc.layers[0].pixels.is_all_clear());
        assert!(!state.clear_layer_undoable(0));
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        state.doc.layers[0].locked = true;
        assert!(!state.clear_layer_undoable(0));
        assert_eq!(state.doc.layers[0].pixels[0..4], [1, 2, 3, 255]);
    }

    #[test]
    fn sparse_clear_layer_undoable_uses_compact_delta_entry() {
        let mut state = AppState::with_doc(Document::new(2048, 2048));
        state.doc.layers[0].pixels.fill_color([0, 0, 0, 0]);
        state.doc.layers[0].pixels[(10 * 2048 + 10) * 4..(10 * 2048 + 10) * 4 + 4]
            .copy_from_slice(&[9, 8, 7, 255]);
        let before = state.doc.layers[0].pixels.clone();
        let full_bytes = before.heap_bytes();
        assert!(state.clear_layer_undoable(0));
        assert!(state.doc.layers[0].pixels.is_all_clear());
        assert!(state.history.retained_bytes() < full_bytes);
        assert!(state.undo());
        assert_eq!(state.doc.layers[0].pixels, before);
        assert!(state.redo());
        assert!(state.doc.layers[0].pixels.is_all_clear());
    }

    #[test]
    fn layer_transform_history_roundtrips_and_uses_compact_entries() {
        fn paint(doc: &mut Document, layer: usize) {
            let len = doc.layers[layer].pixels.len();
            doc.layers[layer].pixels.edit(0..len, |at, dst| {
                for (i, b) in dst.iter_mut().enumerate() {
                    *b = ((at + i) as u8).wrapping_mul(29).wrapping_add(5);
                }
            });
        }
        for (name, op) in [("flip_x", 0u8), ("flip_y", 1), ("rot180", 2)] {
            let mut state = AppState::with_doc(Document::new(100, 60));
            paint(&mut state.doc, 0);
            let original = state.doc.layers[0].pixels.clone();
            let mut reference = state.doc.clone();
            match op {
                0 => {
                    reference.flip_layer_x(0);
                }
                1 => {
                    reference.flip_layer_y(0);
                }
                _ => {
                    reference.rotate_layer_180(0);
                }
            }
            let ok = match op {
                0 => state.flip_layer_x_undoable(0),
                1 => state.flip_layer_y_undoable(0),
                _ => state.rotate_layer_180_undoable(0),
            };
            assert!(ok, "{name}");
            assert_eq!(
                state.doc.layers[0].pixels, reference.layers[0].pixels,
                "{name}"
            );
            assert_eq!(state.history.retained_bytes(), 0, "{name}");
            assert!(state.undo(), "{name}");
            assert_eq!(state.doc.layers[0].pixels, original, "{name}");
            assert!(state.redo(), "{name}");
            assert_eq!(
                state.doc.layers[0].pixels, reference.layers[0].pixels,
                "{name}"
            );
        }
        for (cw, name) in [(true, "rot90cw"), (false, "rot90ccw")] {
            let mut state = AppState::with_doc(Document::new(64, 64));
            paint(&mut state.doc, 0);
            let original = state.doc.layers[0].pixels.clone();
            let mut reference = state.doc.clone();
            let ok = if cw {
                reference.rotate_layer_90_cw(0);
                state.rotate_layer_90_cw_undoable(0)
            } else {
                reference.rotate_layer_90_ccw(0);
                state.rotate_layer_90_ccw_undoable(0)
            };
            assert!(ok, "{name}");
            assert_eq!(
                state.doc.layers[0].pixels, reference.layers[0].pixels,
                "{name}"
            );
            assert_eq!(state.history.retained_bytes(), 0, "{name}");
            assert!(state.undo(), "{name}");
            assert_eq!(state.doc.layers[0].pixels, original, "{name}");
            assert!(state.redo(), "{name}");
            assert_eq!(
                state.doc.layers[0].pixels, reference.layers[0].pixels,
                "{name}"
            );
        }
        let mut state = AppState::with_doc(Document::new(96, 48));
        paint(&mut state.doc, 0);
        let original = state.doc.layers[0].pixels.clone();
        let mut reference = state.doc.clone();
        reference.rotate_layer_90_cw(0);
        assert!(state.rotate_layer_90_cw_undoable(0));
        assert_eq!(state.doc.layers[0].pixels, reference.layers[0].pixels);
        assert!(state.history.retained_bytes() > 0);
        assert!(state.undo());
        assert_eq!(state.doc.layers[0].pixels, original);
        assert!(state.redo());
        assert_eq!(state.doc.layers[0].pixels, reference.layers[0].pixels);

        let mut sym = AppState::with_doc(Document::new(64, 64));
        sym.doc.layers[0].pixels.fill_color([255; 4]);
        assert!(!sym.flip_layer_x_undoable(0));
        assert!(!sym.history.can_undo());
        let mut locked = AppState::with_doc(Document::new(16, 16));
        paint(&mut locked.doc, 0);
        locked.doc.layers[0].locked = true;
        assert!(!locked.flip_layer_x_undoable(0));
        assert!(!locked.history.can_undo());
    }

    #[test]
    fn paste_as_new_layer_undoable_matches_paste_rect_reference() {
        let mut state = AppState::with_doc(Document::new(100, 70));
        state.doc.add_layer();
        state.doc.active_layer = 0;
        let (w, h) = (40i32, 30i32);
        let mut premul = vec![0u8; (w * h * 4) as usize];
        for (i, px) in premul.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = i as i32 % w;
            let y = i as i32 / w;
            if x < 10 && y < 10 {
                continue;
            }
            let a = ((x * 7 + y * 13) % 256) as u8;
            *px = [a / 2, a / 3, a / 4, a];
        }
        let mut reference = Layer::new(100, 70, "Pasted 3");
        crate::tools::paste_rect(&mut reference, -5, -4, w, h, &premul);
        let idx = state
            .paste_as_new_layer_undoable(w, h, &premul, -5, -4)
            .unwrap();
        assert_eq!(idx, 1);
        assert_eq!(state.doc.active_layer, 1);
        assert_eq!(state.doc.layers[1].name, "Pasted 3");
        assert_eq!(state.doc.layers[1].pixels, reference.pixels);
        assert!(state.undo());
        assert_eq!(state.doc.layers.len(), 2);
        assert!(state.redo());
        assert_eq!(state.doc.layers.len(), 3);
        assert_eq!(state.doc.layers[1].pixels, reference.pixels);
        let idx2 = state
            .paste_as_new_layer_undoable(10, 10, &[255u8; 400], 200, 200)
            .unwrap();
        assert!(state.doc.layers[idx2].pixels.is_all_clear());
    }

    #[test]
    fn trim_histories_evicts_heaviest_parked_tab_and_keeps_redo_chains() {
        let mut state = AppState::with_doc(Document::new(64, 64));
        state.begin_stroke_undo();
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        assert!(state.commit_stroke_undo());
        let active_bytes = state.history.retained_bytes();

        let mut light = Document::new(64, 64);
        light.layers[0].pixels.fill_color([10, 10, 10, 255]);
        let light_id = state.add_tab(light, false, false, false);
        let slot = state.tabs.iter_mut().find(|t| t.id == light_id).unwrap();
        let d = slot.inactive.as_mut().unwrap();
        d.history.push_layer_added(1, 0);
        d.history.push_layer_moved(0, 1, 0);
        for v in 1..=3u8 {
            let before = d.doc.layers[0].pixels.clone();
            d.doc.layers[0].pixels[0..4].copy_from_slice(&[v, v, v, 255]);
            d.history.commit_pixels(0, &before, &mut d.doc.layers[0].pixels);
        }
        let light_bytes = d.history.retained_bytes();

        let mut heavy = Document::new(64, 64);
        heavy.layers[0].pixels.fill_color([20, 20, 20, 255]);
        let heavy_id = state.add_tab(heavy, false, false, false);
        let slot = state.tabs.iter_mut().find(|t| t.id == heavy_id).unwrap();
        let d = slot.inactive.as_mut().unwrap();
        for step in 0..6u8 {
            let before = d.doc.layers[0].pixels.clone();
            let len = d.doc.layers[0].pixels.len();
            d.doc.layers[0].pixels.edit(0..len, |_, dst| {
                for (i, b) in dst.iter_mut().enumerate() {
                    *b = (i as u8).wrapping_mul(31).wrapping_add(step);
                }
            });
            d.history.commit_pixels(0, &before, &mut d.doc.layers[0].pixels);
        }
        let heavy_bytes = d.history.retained_bytes();
        assert!(heavy_bytes > light_bytes * 4);
        {
            let slot = state.tabs.iter_mut().find(|t| t.id == heavy_id).unwrap();
            let d = slot.inactive.as_mut().unwrap();
            assert!(d.history.undo(&mut d.doc));
        }
        let heavy_after_undo = state
            .tabs
            .iter()
            .find(|t| t.id == heavy_id)
            .unwrap()
            .inactive
            .as_ref()
            .unwrap()
            .history
            .retained_bytes();
        let limit = active_bytes + heavy_after_undo / 2 + light_bytes;
        state.trim_histories(limit);
        let light_after = state
            .tabs
            .iter()
            .find(|t| t.id == light_id)
            .unwrap()
            .inactive
            .as_ref()
            .unwrap()
            .history
            .retained_bytes();
        let heavy_after = state
            .tabs
            .iter()
            .find(|t| t.id == heavy_id)
            .unwrap()
            .inactive
            .as_ref()
            .unwrap()
            .history
            .retained_bytes();
        assert_eq!(light_after, light_bytes);
        assert!(heavy_after < heavy_after_undo);
        assert!(active_bytes + light_after + heavy_after <= limit);
        let slot = state.tabs.iter_mut().find(|t| t.id == heavy_id).unwrap();
        let d = slot.inactive.as_mut().unwrap();
        assert!(d.history.can_redo());
        assert!(d.history.redo(&mut d.doc));
    }

    #[test]
    fn restore_history_skips_visual_bump_for_non_visual_meta() {
        let mut state = AppState::with_doc(Document::new(8, 8));
        assert!(state.set_layer_locked_undoable(0, true));
        let visual = state.document_visual_revision;
        let stack = state.layers_stack_revision;
        let save = state.save_revision;
        assert!(state.undo());
        assert!(!state.doc.layers[0].locked);
        assert_eq!(state.document_visual_revision, visual);
        assert_eq!(state.layers_stack_revision, stack);
        assert_eq!(state.save_revision, save + 1);
        assert!(state.redo());
        assert!(state.doc.layers[0].locked);
        assert_eq!(state.document_visual_revision, visual);

        assert!(state.rename_layer_undoable(0, "Renamed".into()));
        let visual = state.document_visual_revision;
        assert!(state.undo());
        assert_eq!(state.doc.layers[0].name, "Background");
        assert_eq!(state.document_visual_revision, visual);
        assert!(state.redo());
        assert_eq!(state.doc.layers[0].name, "Renamed");

        assert!(state.set_layer_visible_undoable(0, false));
        let visual = state.document_visual_revision;
        assert!(state.undo());
        assert!(state.doc.layers[0].visible);
        assert_eq!(state.document_visual_revision, visual + 1);
    }

    #[test]
    fn below_cache_defers_small_strokes_on_large_docs_and_matches_full_composite() {
        let mut state = AppState::with_doc(Document::new(1024, 1024));
        state.doc.layers[0].pixels.fill_color([10, 20, 30, 255]);
        state.doc.add_layer();
        state.doc.layers[1].pixels.fill_color([40, 50, 60, 255]);
        state.doc.add_layer();
        state.doc.layers[2].pixels.fill_color([70, 80, 90, 255]);
        state.doc.active_layer = 2;
        state.bump_stack_revision();
        state.brush_stroke_in_progress = true;
        state.begin_stroke_undo();
        state.doc.layers[2].pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        state.add_stroke_dirty_rect(Some((0, 0, 16, 16)));
        state.ensure_stroke_composite_below();
        assert!(!state.below_cache_valid());
        assert!(!state.below_cache_has_content);
        let w = state.doc.width;
        let h = state.doc.height;
        let full = state.doc.composite();
        let mut patched = vec![0u8; (w * h * 4) as usize];
        crate::document::composite_layers_from_below_region_into(
            &mut patched,
            w,
            h,
            &state.doc.layers,
            0,
            None,
            (0, 0, 16, 16),
        );
        for y in 0..16 {
            let start = (y * w * 4) as usize;
            assert_eq!(&patched[start..start + 16 * 4], &full[start..start + 16 * 4]);
        }
        state.add_stroke_dirty_rect(Some((0, 0, 1024, 600)));
        state.ensure_stroke_composite_below();
        assert!(state.below_cache_valid());
        assert!(state.below_cache_has_content);
        let mut expected_below = vec![0u8; (w * h * 4) as usize];
        composite_layers_prefix_into(&mut expected_below, w, h, &state.doc.layers, 2);
        assert_eq!(state.below_cache_buf, expected_below);

        let mut small = AppState::with_doc(Document::new(320, 160));
        small.doc.add_layer();
        small.doc.add_layer();
        small.doc.layers[2].pixels.fill(80);
        small.doc.active_layer = 1;
        small.bump_stack_revision();
        small.brush_stroke_in_progress = true;
        small.begin_stroke_undo();
        small.add_stroke_dirty_rect(Some((0, 0, 8, 8)));
        small.ensure_stroke_composite_below();
        assert!(small.below_cache_valid());
    }

    #[test]
    fn oversized_render_buffers_release_on_tab_switch_and_doc_shrink() {
        let mut state = AppState::with_doc(Document::new(8, 8));
        state.composite_cache_premul = Vec::with_capacity(20 * 1024 * 1024);
        state.composite_cache_at_revision = 7;
        state.below_cache_buf = Vec::with_capacity(20 * 1024 * 1024);
        state.below_cache_has_content = true;
        state.below_cache_revision = 3;
        state.below_cache_active_layer = 0;
        state.below_cache_doc_wh = (8, 8);
        state.bump_stack_revision();
        assert!(state.composite_cache_premul.capacity() <= 16 * 1024 * 1024 + 256);
        assert_eq!(state.composite_cache_at_revision, u64::MAX);
        assert!(state.below_cache_buf.capacity() <= 16 * 1024 * 1024 + 256);
        assert!(!state.below_cache_has_content);
        assert_eq!(state.below_cache_revision, u64::MAX);

        state.composite_cache_premul = vec![0u8; 8 * 8 * 4];
        state.composite_cache_at_revision = 9;
        state.below_cache_buf = vec![0u8; 8 * 8 * 4];
        state.below_cache_has_content = true;
        state.below_cache_revision = 4;
        state.below_cache_active_layer = 0;
        state.below_cache_doc_wh = (8, 8);
        state.bump_stack_revision();
        assert_eq!(state.composite_cache_premul.len(), 8 * 8 * 4);
        assert_eq!(state.below_cache_buf.len(), 8 * 8 * 4);

        state.composite_cache_premul = Vec::with_capacity(20 * 1024 * 1024);
        state.below_cache_buf = Vec::with_capacity(20 * 1024 * 1024);
        let tab2 = state.add_tab(Document::new(8, 8), false, false, true);
        assert_eq!(state.active_tab_id, tab2);
        assert!(state.composite_cache_premul.capacity() <= 16 * 1024 * 1024 + 256);
        assert!(state.below_cache_buf.capacity() <= 16 * 1024 * 1024 + 256);
    }

    #[test]
    fn prepare_render_buffer_reuses_within_slack_and_shrinks_oversized() {
        let mut buf = Vec::with_capacity(64);
        buf.resize(16, 7);
        prepare_render_buffer(&mut buf, 16);
        assert_eq!(buf.len(), 16);
        assert_eq!(buf[0], 7);
        prepare_render_buffer(&mut buf, 32);
        assert_eq!(buf.len(), 32);
        assert_eq!(&buf[..16], &[7u8; 16]);
        assert_eq!(&buf[16..], &[0u8; 16]);
        let mut big = Vec::with_capacity(20 * 1024 * 1024);
        big.resize(16, 1);
        prepare_render_buffer(&mut big, 16);
        assert!(big.capacity() <= 16 * 1024 * 1024 + 16);
        assert_eq!(big.len(), 16);
    }

    #[test]
    fn hidden_below_layers_keep_buffer_allocation_without_content() {
        let mut state = AppState::with_doc(Document::new(8, 8));
        state.doc.add_layer();
        state.doc.layers[0].pixels.fill_color([1, 2, 3, 255]);
        state.doc.active_layer = 1;
        state.bump_stack_revision();
        state.ensure_stroke_composite_below();
        assert!(state.below_cache_has_content);
        let len = state.below_cache_buf.len();
        assert_eq!(len, 8 * 8 * 4);
        state.doc.layers[0].visible = false;
        state.bump_stack_revision();
        state.ensure_stroke_composite_below();
        assert!(!state.below_cache_has_content);
        assert_eq!(state.below_cache_buf.len(), len);
        assert!(state.below_cache_valid());
    }

    #[test]
    fn tab_helpers_single_pass_match_expected_titles_and_paths() {
        let mut state = AppState::with_doc(Document::new(8, 8));
        let t1 = state.active_tab_id;
        let mut d2 = Document::new(8, 8);
        d2.path = Some(PathBuf::from("/a/dir1/not_on_disk.png"));
        let t2 = state.add_tab(d2, false, false, false);
        assert_eq!(
            state.find_tab_by_path(Path::new("/a/dir1/not_on_disk.png")),
            Some(t2)
        );
        assert_eq!(
            state.find_tab_by_path(Path::new("/a/dir1/missing.png")),
            None
        );
        assert_eq!(state.tab_display_base_name(t2), "not_on_disk.png");
        assert_eq!(
            state.tab_tooltip(t2),
            "/a/dir1/not_on_disk.png  —  8×8"
        );
        let mut d3 = Document::new(8, 8);
        d3.path = Some(PathBuf::from("/b/dir2/not_on_disk.png"));
        let t3 = state.add_tab(d3, false, false, false);
        assert_eq!(state.tab_display_base_name(t2), "dir1/not_on_disk.png");
        assert_eq!(state.tab_display_base_name(t3), "dir2/not_on_disk.png");
        let mut d4 = Document::new(8, 8);
        d4.path = Some(PathBuf::from("/c/dir1/not_on_disk.png"));
        let t4 = state.add_tab(d4, false, false, false);
        assert_eq!(
            state.tab_display_base_name(t2),
            "/a/dir1/not_on_disk.png"
        );
        assert_eq!(
            state.tab_display_base_name(t4),
            "/c/dir1/not_on_disk.png"
        );
        assert_eq!(state.tab_display_base_name(t3), "dir2/not_on_disk.png");
        let mut d5 = Document::new(8, 8);
        d5.path = Some(PathBuf::from("/a/dir1/not_on_disk.png"));
        let t5 = state.add_tab(d5, false, false, false);
        assert_eq!(
            state.tab_display_base_name(t2),
            "/a/dir1/not_on_disk.png"
        );
        assert_eq!(
            state.tab_display_base_name(t5),
            "/a/dir1/not_on_disk.png"
        );
        assert_eq!(
            state.find_tab_by_path(Path::new("/a/dir1/not_on_disk.png")),
            Some(t2)
        );

        state.modified = true;
        assert!(state.tab_needs_save_prompt(t1));
        assert!(!state.tab_needs_save_prompt(t2));
        state.modified = false;
        state.floating = Some(FloatingSelection::new_pasted(2, 2, vec![0u8; 16], 0.0, 0.0));
        assert!(state.tab_needs_save_prompt(t1));
        state.floating = None;
        assert!(!state.tab_needs_save_prompt(t1));
        {
            let slot = state.tabs.iter_mut().find(|t| t.id == t2).unwrap();
            slot.inactive.as_mut().unwrap().modified = true;
        }
        assert!(state.tab_needs_save_prompt(t2));
        {
            let slot = state.tabs.iter_mut().find(|t| t.id == t2).unwrap();
            slot.inactive.as_mut().unwrap().modified = false;
            slot.inactive.as_mut().unwrap().floating =
                Some(FloatingSelection::new_pasted(2, 2, vec![0u8; 16], 0.0, 0.0));
        }
        assert!(state.tab_needs_save_prompt(t2));
    }

    #[test]
    #[ignore]
    fn b10_measure_history_hot_paths() {
        use std::time::Instant;
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1e3;

        // clear_layer_undoable + undo + redo on a dense 4096² layer.
        let mut clear = AppState::with_doc(Document::new(4096, 4096));
        clear.doc.layers[0].pixels.fill_color([17, 23, 29, 255]);
        let len = clear.doc.layers[0].pixels.len();
        clear.doc.layers[0].pixels.edit(0..len, |_, dst| {
            for (i, b) in dst.iter_mut().enumerate() {
                *b = b.wrapping_add((i as u8).wrapping_mul(31).wrapping_add(7));
            }
        });
        let t = Instant::now();
        assert!(clear.clear_layer_undoable(0));
        let clear_ms = ms(t.elapsed());
        let clear_bytes = clear.history.retained_bytes();
        let t = Instant::now();
        assert!(clear.undo());
        let undo_ms = ms(t.elapsed());
        let t = Instant::now();
        assert!(clear.redo());
        let redo_ms = ms(t.elapsed());
        println!(
            "clear_4096: clear_ms={clear_ms:.2} undo_ms={undo_ms:.2} redo_ms={redo_ms:.2} retained_bytes={clear_bytes}"
        );

        // commit_pixels on dense 4096² tiles.
        let mut dense = AppState::with_doc(Document::new(4096, 4096));
        dense.doc.layers[0].pixels.fill_color([17, 23, 29, 255]);
        let before = dense.doc.layers[0].pixels.clone();
        let len = dense.doc.layers[0].pixels.len();
        dense.doc.layers[0].pixels.edit(0..len, |_, dst| {
            for (i, b) in dst.iter_mut().enumerate() {
                *b = b.wrapping_add((i as u8).wrapping_mul(31).wrapping_add(7));
            }
        });
        let t = Instant::now();
        let bounds = dense
            .history
            .commit_pixels(0, &before, &mut dense.doc.layers[0].pixels);
        let commit_ms = ms(t.elapsed());
        assert!(bounds.is_some());
        let commit_bytes = dense.history.retained_bytes();
        let t = Instant::now();
        assert!(dense.undo());
        let dense_undo_ms = ms(t.elapsed());
        let t = Instant::now();
        assert!(dense.redo());
        let dense_redo_ms = ms(t.elapsed());
        println!(
            "dense_commit_4096: commit_ms={commit_ms:.2} undo_ms={dense_undo_ms:.2} redo_ms={dense_redo_ms:.2} retained_bytes={commit_bytes}"
        );

        // trim_histories across 12 parked tabs with 20 dense commits each.
        let mut trim = AppState::with_doc(Document::new(128, 128));
        for tab in 0..12u32 {
            let mut doc = Document::new(256, 256);
            doc.layers[0].pixels.fill_color([5, 5, 5, 255]);
            let id = trim.add_tab(doc, false, false, false);
            let slot = trim.tabs.iter_mut().find(|t| t.id == id).unwrap();
            let d = slot.inactive.as_mut().unwrap();
            for step in 0..20u32 {
                let before = d.doc.layers[0].pixels.clone();
                let len = d.doc.layers[0].pixels.len();
                d.doc.layers[0].pixels.edit(0..len, |_, dst| {
                    for (i, b) in dst.iter_mut().enumerate() {
                        *b = b.wrapping_add(
                            ((i as u32 + step * 13 + tab * 7) as u8).wrapping_mul(29),
                        );
                    }
                });
                d.history.commit_pixels(0, &before, &mut d.doc.layers[0].pixels);
            }
        }
        let parked: usize = trim
            .tabs
            .iter()
            .filter_map(|t| t.inactive.as_ref())
            .map(|d| d.history.retained_bytes())
            .sum();
        let limit = trim.history.retained_bytes() + parked / 2;
        let t = Instant::now();
        trim.trim_histories(limit);
        let trim_ms = ms(t.elapsed());
        let remaining: usize = trim
            .tabs
            .iter()
            .filter_map(|t| t.inactive.as_ref())
            .map(|d| d.history.retained_bytes())
            .sum();
        println!(
            "trim_histories: trim_ms={trim_ms:.3} parked_before={parked} parked_after={remaining} limit={limit}"
        );
    }
}
