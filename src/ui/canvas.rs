//! GPU-backed canvas viewport: composite upload, overlays, and all 12 tools.

use crate::assets_embed::IconAtlas;
use crate::document::{
    blend_layer_premul, composite_layers_from_below_into, composite_layers_from_below_region_into,
    BlendMode, Layer,
};
use crate::floating::{
    self, apply_floating_resize_corner, apply_floating_resize_edge, float_press_at,
    floating_image_to_doc_matrix, floating_quad_and_uvs, floating_rotate_handle_doc,
    floating_transform_center, rasterize_floating_to_premul_clipped, FloatPress, FLOAT_HANDLE_PX,
};
use crate::selection::{chain_outline_loops, region_mask_outline_segments, Selection, SelectionOp};
use crate::state::{
    AppState, ColorSlot, CropDrag, CropDraft, CurveDraft, CurveStage, FloatingDrag,
    FloatingSelection, PolygonDraft, TextDraft, VisualChange,
};
use crate::text::{
    rasterize_text_to_premul, rasterize_text_to_premul_checked, stamp_text_onto_layer,
    TextRasterError, TextStampError,
};
use crate::tools::{
    clear_rect, clear_region_selection, copy_rect, copy_region_selection, draw_ellipse_styled,
    draw_gradient, draw_line_styled, draw_polygon, draw_quadratic_curve, draw_rect_styled,
    flood_fill_with_options, flood_select_with_options, layer_content_bbox, paste_rect_ex,
    sample_composite_premul, stamp_circle_ex, stamp_square_ex, stroke_line_spaced_ex,
    stroke_line_square_ex, stroke_quadratic_spaced_ex, union_dirty, GradientColorMode,
    GradientKind, ShapeFillMode, ToolKind,
};
use crate::ui::theme::ThemeColors;
use egui::{
    Color32, ColorImage, CursorIcon, Mesh, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, TextureFilter,
    TextureOptions, Vec2,
};

const ZOOM_MIN: f64 = 0.05;
const ZOOM_MAX: f64 = 32.0;
const ZOOM_FIT_PAD: f64 = 16.0;
const CHECKER_PX: f32 = 8.0;
const SELECT_CLICK_PX: f64 = 3.0;
const MAX_LASSO_POINTS: usize = 4096;
const LASSO_MIN_SCREEN_PX: f64 = 2.0;

use std::sync::Arc;

const MAGIC_SELECT_ASYNC_PIXELS: u64 = 512 * 512;
const SHAPE_PREVIEW_MAX_SIDE: i32 = 2048;

type InStackFloatKey = (u64, u64, u64, u64, u64, u64, bool, bool, usize, u64);
#[derive(PartialEq, Eq)]
struct ShapePreviewKey {
    tool: ToolKind,
    x0: u64,
    y0: u64,
    x1: u64,
    y1: u64,
    brush_size: u64,
    brush_hardness: u64,
    outline_col: [u8; 4],
    fill_col: [u8; 4],
    fill_mode: ShapeFillMode,
    aa: bool,
    mask_ptr: usize,
    doc_revision: u64,
    rect: crate::tools::DirtyRect,
}

/// Lightweight events reported back to the app shell after a canvas frame.
#[derive(Clone, Debug, Default)]
pub struct CanvasOutcome {
    pub color_picked: Option<ColorSlot>,
    pub recent_color_used: Option<[u8; 4]>,
    pub cursor_doc_pos: Option<(f64, f64)>,
    pub hidden_layer_paint_warning: bool,
    pub locked_layer_warning: bool,
    pub pending_magic_select: Option<(u32, u32, SelectionOp)>,
}

/// Persistent GPU textures and pointer/pan state for the canvas viewport.
pub struct CanvasViewState {
    gpu: Option<super::gpu::Compositor>,
    gpu_requested: bool,
    pub canvas_texture: Option<egui::TextureHandle>,
    // A CPU fallback still has to fit egui's per-texture dimension limit.
    oversized_tiles: Vec<(crate::tools::DirtyRect, egui::TextureHandle)>,
    pub uploaded_revision: u64,
    pub uploaded_doc_wh: (u32, u32),
    pub uploaded_tab_id: u64,
    pub floating_texture: Option<egui::TextureHandle>,
    pub floating_texture_id: Option<u64>,
    floating_texture_filter: Option<TextureFilter>,
    pub cursor_doc_pos: Option<(f64, f64)>,
    pub last_viewport_rect: Rect,
    pub space_panning: bool,
    pub mmb_panning: bool,
    pub pan_drag_origin_screen: Option<Pos2>,
    pub pan_drag_origin_pan: (f64, f64),
    uploaded_filter: TextureFilter,
    checkerboard: Option<(bool, egui::TextureHandle)>,
    text_preview_tex: Option<(u64, egui::TextureHandle, i32, i32)>,
    text_preview_error: Option<(u64, TextStampError)>,
    text_commit_error: Option<(u64, &'static str)>,
    alt_eyedropper_active: bool,
    in_stack_float_key: Option<InStackFloatKey>,
    in_stack_float_prev_rect: Option<crate::tools::DirtyRect>,
    cached_outline_loops: Option<(usize, usize, Vec<Vec<(i32, i32)>>)>,
    shape_preview_tex: Option<(ShapePreviewKey, crate::tools::DirtyRect, egui::TextureHandle)>,
    content_bbox_cache: Option<ContentBboxCache>,
}

type ContentBboxCache = (u64, usize, u32, u32, Option<(i32, i32, i32, i32)>);

impl Default for CanvasViewState {
    fn default() -> Self {
        Self::new()
    }
}

impl CanvasViewState {
    pub fn new() -> Self {
        Self {
            gpu: None,
            gpu_requested: false,
            canvas_texture: None,
            oversized_tiles: Vec::new(),
            uploaded_revision: u64::MAX,
            uploaded_doc_wh: (0, 0),
            uploaded_tab_id: 0,
            floating_texture: None,
            floating_texture_id: None,
            floating_texture_filter: None,
            cursor_doc_pos: None,
            last_viewport_rect: Rect::NOTHING,
            space_panning: false,
            mmb_panning: false,
            pan_drag_origin_screen: None,
            pan_drag_origin_pan: (0.0, 0.0),
            uploaded_filter: TextureFilter::Linear,
            checkerboard: None,
            text_preview_tex: None,
            text_preview_error: None,
            text_commit_error: None,
            alt_eyedropper_active: false,
            in_stack_float_key: None,
            in_stack_float_prev_rect: None,
            cached_outline_loops: None,
            shape_preview_tex: None,
            content_bbox_cache: None,
        }
    }

    /// Apply changes before painting: the previous frame may still reference
    /// the registered GPU texture when the Settings menu action is handled.
    pub(super) fn sync_gpu_preference(
        &mut self,
        enabled: bool,
        renderer: Option<&eframe::egui_wgpu::RenderState>,
    ) -> Result<(), &'static str> {
        if self.gpu_requested == enabled {
            return Ok(());
        }
        // Only retry a failed initialization when explicitly re-enabled.
        self.gpu_requested = enabled;
        self.gpu = if enabled {
            Some(renderer.and_then(super::gpu::Compositor::new)
                .ok_or("GPU compositing unavailable. Using CPU.")?)
        } else {
            None
        };
        Ok(())
    }

    /// Drop GPU textures after a tab switch or document resize.
    pub fn invalidate_textures(&mut self) {
        self.canvas_texture = None;
        self.oversized_tiles.clear();
        self.uploaded_revision = u64::MAX;
        self.uploaded_doc_wh = (0, 0);
        self.uploaded_tab_id = 0;
        self.floating_texture = None;
        self.floating_texture_id = None;
        self.floating_texture_filter = None;
        self.uploaded_filter = TextureFilter::Linear;
        self.text_preview_tex = None;
        self.text_preview_error = None;
        self.text_commit_error = None;
        self.alt_eyedropper_active = false;
        self.in_stack_float_key = None;
        self.in_stack_float_prev_rect = None;
        self.cached_outline_loops = None;
        self.shape_preview_tex = None;
        self.content_bbox_cache = None;
    }

    pub fn zoom_to_fit(state: &mut AppState, viewport: Rect) {
        let vw = viewport.width() as f64;
        let vh = viewport.height() as f64;
        let dw = state.doc.width.max(1) as f64;
        let dh = state.doc.height.max(1) as f64;
        if vw < 32.0 || vh < 32.0 {
            return;
        }
        let zoom = ((vw - 2.0 * ZOOM_FIT_PAD) / dw)
            .min((vh - 2.0 * ZOOM_FIT_PAD) / dh)
            .clamp(ZOOM_MIN, ZOOM_MAX);
        state.zoom = zoom;
        state.pan_x = (vw - dw * zoom) * 0.5;
        state.pan_y = (vh - dh * zoom) * 0.5;
        state.active_tab_needs_fit = false;
    }

    pub fn zoom_step(state: &mut AppState, viewport: Rect, factor: f64) {
        if !viewport.is_positive() {
            return;
        }
        state.active_tab_needs_fit = false;
        let center = viewport.center();
        Self::zoom_at_screen_pos(state, viewport, center, factor);
    }

    pub fn zoom_at_screen_pos(state: &mut AppState, viewport: Rect, cursor: Pos2, factor: f64) {
        if !viewport.is_positive()
            || !cursor.x.is_finite()
            || !cursor.y.is_finite()
            || !factor.is_finite()
            || factor <= 0.0
        {
            return;
        }
        let old = state.zoom.max(1e-9);
        let new_zoom = (old * factor).clamp(ZOOM_MIN, ZOOM_MAX);
        if (new_zoom - old).abs() < 1e-12 {
            return;
        }
        let lx = (cursor.x - viewport.min.x) as f64;
        let ly = (cursor.y - viewport.min.y) as f64;
        let doc_x = (lx - state.pan_x) / old;
        let doc_y = (ly - state.pan_y) / old;
        state.zoom = new_zoom;
        state.pan_x = lx - doc_x * new_zoom;
        state.pan_y = ly - doc_y * new_zoom;
        state.active_tab_needs_fit = false;
    }

    pub fn zoom_100(state: &mut AppState, viewport: Rect) {
        let factor = if state.zoom.abs() < 1e-12 {
            1.0
        } else {
            1.0 / state.zoom
        };
        Self::zoom_step(state, viewport, factor);
    }

    /// Rasterize `state.floating` onto the active layer with undo, then clear it.
    pub fn commit_floating(state: &mut AppState) -> bool {
        if state.brush_stroke_in_progress {
            finish_brush_stroke(state);
        }
        if state.active_layer_locked() {
            return false;
        }
        let Some(floating) = state.floating.take() else {
            return false;
        };
        state.floating_drag = None;
        let dw = state.doc.width;
        let dh = state.doc.height;
        let rasterized = rasterize_floating_to_premul_clipped(&floating, dw, dh);
        if let Some((orig_idx, before)) = floating.lifted_before {
            let active = state.doc.active_layer;
            if orig_idx == active {
                if let Some((x, y, w, h, pixels)) = rasterized {
                    if let Some(layer) = state.doc.layers.get_mut(active) {
                        paste_rect_ex(layer, x, y, w, h, &pixels, layer.alpha_lock);
                    }
                }
                if let Some(layer) = state.doc.layers.get_mut(orig_idx) {
                    if let Some(bounds) = state.history.commit_pixels(orig_idx, &before, &mut layer.pixels) {
                        state.finish_history_mutation();
                        state.bump_stack_revision();
                        state.add_stroke_dirty_rect(Some(bounds));
                    } else {
                        state.bump_document_revision();
                    }
                }
                return true;
            } else {
                let mut doc_before = state.doc.clone();
                if let Some(l) = doc_before.layers.get_mut(orig_idx) {
                    l.pixels = before;
                }
                if let Some((x, y, w, h, pixels)) = rasterized {
                    if let Some(layer) = state.doc.layers.get_mut(active) {
                        paste_rect_ex(layer, x, y, w, h, &pixels, layer.alpha_lock);
                    }
                }
                state.history.push_document_snapshot(&doc_before);
                state.finish_history_mutation();
                state.bump_stack_revision();
                return true;
            }
        }
        let Some((x, y, w, h, pixels)) = rasterized else {
            if floating.lifted_from_layer {
                state.modified = true;
                state.bump_stack_revision();
                return true;
            }
            return false;
        };
        state.begin_stroke_undo();
        if let Some(layer) = state.doc.active_layer_mut() {
            paste_rect_ex(layer, x, y, w, h, &pixels, layer.alpha_lock);
        }
        let committed = state.commit_stroke_undo();
        if committed {
            true
        } else if floating.lifted_from_layer {
            state.modified = true;
            state.bump_stack_revision();
            true
        } else {
            // Pasted float that landed without changing pixels still needs a visual refresh.
            state.bump_document_revision();
            true
        }
    }

    /// Restore a lifted selection to its source layer without adding history.
    pub fn cancel_floating(state: &mut AppState) -> bool {
        let Some(floating) = state.floating.take() else {
            return false;
        };
        state.floating_drag = None;
        if let Some((index, before)) = floating.lifted_before {
            if let Some(layer) = state.doc.layers.get_mut(index) {
                layer.pixels = before;
                state.bump_stack_revision();
            }
        } else if !floating.lifted_from_layer && floating.was_clean_before_paste {
            // If the tab was saved while the float was active, discarding it now
            // diverges from the file on disk, so keep the tab dirty.
            state.modified = !state.modified;
            state.bump_document_revision();
        }
        true
    }

    /// Move a floating selection by a document-space delta.
    pub fn nudge_floating(state: &mut AppState, dx: f64, dy: f64) -> bool {
        let Some(f) = state.floating.as_mut() else {
            return false;
        };
        f.x += dx;
        f.y += dy;
        mark_floating_changed(state);
        true
    }

    pub fn invert_selection(state: &mut AppState) {
        Self::commit_floating(state);
        state.selection = Selection::invert(state.selection.as_ref(), state.doc.width, state.doc.height);
    }

    pub fn commit_curve_draft(state: &mut AppState) -> bool {
        if state.active_layer_locked() {
            return false;
        }
        let Some(draft) = state.curve_draft.take() else {
            return false;
        };
        let radius = brush_radius(state);
        let hardness = state.brush_hardness;
        let aa = state.shape_anti_alias;
        state.begin_stroke_undo();
        let dirty = {
            let clip = &state.selection;
            let Some(layer) = state.doc.active_layer_mut() else {
                state.undo_snapshot = None;
                return false;
            };
            draw_quadratic_curve(
                layer,
                draft.start.0,
                draft.start.1,
                draft.control.0,
                draft.control.1,
                draft.end.0,
                draft.end.1,
                radius,
                hardness,
                draft.color,
                aa,
                clip.as_ref(),
                layer.alpha_lock,
                &mut state.brush_stamp_cache,
            )
        };
        if dirty.is_some() {
            state.commit_stroke_undo()
        } else {
            state.undo_snapshot = None;
            false
        }
    }

    pub fn cancel_curve_draft(state: &mut AppState) -> bool {
        state.curve_draft.take().is_some()
    }

    pub fn commit_polygon_draft(state: &mut AppState) -> bool {
        if state.active_layer_locked() {
            return false;
        }
        let Some(draft) = state.polygon_draft.take() else {
            return false;
        };
        if draft.points.len() < 3 {
            return false;
        }
        let radius = brush_radius(state);
        let hardness = state.brush_hardness;
        let fill_mode = state.shape_fill_mode;
        let aa = state.shape_anti_alias;
        let outline_color = draft.color;
        let fill_color = match fill_mode {
            ShapeFillMode::Fill => draft.color,
            ShapeFillMode::FillAndOutline => {
                if state.pointer_drag_button == 3 {
                    state.fg
                } else {
                    state.bg
                }
            }
            ShapeFillMode::Outline => draft.color,
        };
        state.begin_stroke_undo();
        let dirty = {
            let clip = &state.selection;
            let Some(layer) = state.doc.active_layer_mut() else {
                state.undo_snapshot = None;
                return false;
            };
            draw_polygon(
                layer,
                &draft.points,
                radius,
                hardness,
                outline_color,
                fill_color,
                fill_mode,
                aa,
                clip.as_ref(),
                layer.alpha_lock,
                &mut state.brush_stamp_cache,
            )
        };
        if dirty.is_some() {
            state.commit_stroke_undo()
        } else {
            state.undo_snapshot = None;
            false
        }
    }

    pub fn cancel_polygon_draft(state: &mut AppState) -> bool {
        state.polygon_draft.take().is_some()
    }

    pub fn commit_text_draft(state: &mut AppState) -> bool {
        if state.active_layer_locked() {
            return false;
        }
        let Some(draft) = state.text_draft.as_ref() else {
            return false;
        };
        if draft.text.trim().is_empty() {
            state.text_draft = None;
            return false;
        }
        let x = draft.x.round() as i32;
        let y = draft.y.round() as i32;
        let text = draft.text.clone();
        let color = draft.color;
        let style = state.text_style.clone();
        state.begin_stroke_undo();
        let dirty = {
            let clip = &state.selection;
            let Some(layer) = state.doc.active_layer_mut() else {
                state.undo_snapshot = None;
                return false;
            };
            stamp_text_onto_layer(
                layer,
                x,
                y,
                &text,
                &style,
                color,
                clip.as_ref(),
                layer.alpha_lock,
            )
        };
        if dirty.is_some() {
            state.text_draft = None;
            state.commit_stroke_undo()
        } else {
            state.undo_snapshot = None;
            false
        }
    }

    pub fn cancel_text_draft(state: &mut AppState) -> bool {
        state.text_draft.take().is_some()
    }

    pub fn apply_crop_draft(state: &mut AppState) -> bool {
        let Some(draft) = state.crop_draft.take() else {
            return false;
        };
        if draft.w <= 0 || draft.h <= 0 {
            return false;
        }
        let applied = state.push_document_snapshot_and_apply(true, |doc| {
            doc.crop(draft.x, draft.y, draft.w as u32, draft.h as u32)
        });
        if applied {
            state.active_tab_needs_fit = true;
        }
        applied
    }

    pub fn cancel_crop_draft(state: &mut AppState) -> bool {
        state.crop_draft.take().is_some()
    }

    pub fn has_active_draft(state: &AppState) -> bool {
        state.text_draft.is_some()
            || state.curve_draft.is_some()
            || state.polygon_draft.is_some()
            || state.crop_draft.is_some()
    }

    /// Finish an in-progress stroke or drop a live shape/select/hand/float drag.
    pub fn cancel_or_finish_active_drag(state: &mut AppState) {
        finish_active_drag_only(state);
        state.text_draft = None;
        state.curve_draft = None;
        state.polygon_draft = None;
        state.crop_draft = None;
    }

    pub fn switch_tool(state: &mut AppState, new_tool: ToolKind) {
        let old = state.tool;
        if old == new_tool {
            finish_active_drag_only(state);
            return;
        }
        if old == ToolKind::Text {
            if state
                .text_draft
                .as_ref()
                .is_some_and(|d| !d.text.trim().is_empty())
            {
                if !Self::commit_text_draft(state) {
                    if state.active_layer_locked() {
                        Self::cancel_text_draft(state);
                    } else {
                        // Keep the Text tool and draft open so the inline error stays visible.
                        finish_active_drag_only(state);
                        return;
                    }
                }
            } else {
                Self::cancel_text_draft(state);
            }
        }
        finish_active_drag_only(state);
        if new_tool != ToolKind::Move {
            Self::commit_floating(state);
        }
        if old == ToolKind::Curve {
            Self::cancel_curve_draft(state);
        }
        if old == ToolKind::Polygon {
            Self::cancel_polygon_draft(state);
        }
        if old == ToolKind::Crop {
            Self::cancel_crop_draft(state);
        }
        if old == ToolKind::Pixel {
            state.saved_pixel_size = state.brush_size;
            state.brush_size = state.saved_brush_size;
        } else if new_tool == ToolKind::Pixel {
            state.saved_brush_size = state.brush_size;
            state.brush_size = state.saved_pixel_size;
        }
        state.tool = new_tool;
    }

    /// Delete the floating selection, or clear the selected region on the active layer.
    pub fn delete_selection_or_floating(state: &mut AppState) -> bool {
        if state.brush_stroke_in_progress {
            finish_brush_stroke(state);
        }
        if state.active_layer_locked() {
            return false;
        }
        if let Some(floating) = state.floating.take() {
            state.floating_drag = None;
            if let Some((orig_idx, before)) = floating.lifted_before {
                if let Some(layer) = state.doc.layers.get_mut(orig_idx) {
                    if let Some(bounds) = state.history.commit_pixels(orig_idx, &before, &mut layer.pixels) {
                        state.finish_history_mutation();
                        state.bump_stack_revision();
                        state.add_stroke_dirty_rect(Some(bounds));
                    } else {
                        state.bump_stack_revision();
                    }
                }
            } else if floating.lifted_from_layer {
                state.modified = true;
                state.bump_stack_revision();
            } else if floating.was_clean_before_paste {
                // If the tab was saved while the float was active, deleting it now
                // diverges from the file on disk, so keep the tab dirty.
                state.modified = !state.modified;
                state.bump_document_revision();
            }
            // Pasted floats that were never committed leave a clean document clean.
            return true;
        }
        let Some(selection) = state.selection.clone() else {
            return false;
        };
        match selection {
            Selection::Rect(x, y, w, h) => {
                if w <= 0 || h <= 0 {
                    return false;
                }
                state.begin_stroke_undo();
                if let Some(layer) = state.doc.active_layer_mut() {
                    clear_rect(layer, x, y, w, h);
                }
                state.commit_stroke_undo()
            }
            Selection::Region {
                mask,
                tight_bbox,
                width,
                height,
                seed_color,
                ..
            } => {
                let bbox = tight_bbox.or_else(|| {
                    crate::tools::region_tight_bbox(&mask, width, height)
                });
                let Some((x, y, w, h)) = bbox else {
                    return false;
                };
                state.begin_stroke_undo();
                if let Some(layer) = state.doc.active_layer_mut() {
                    clear_region_selection(layer, &mask, x, y, w, h, seed_color);
                }
                state.commit_stroke_undo()
            }
        }
    }

    pub fn select_all(state: &mut AppState) {
        Self::commit_floating(state);
        state.selection = Some(Selection::Rect(
            0,
            0,
            state.doc.width as i32,
            state.doc.height as i32,
        ));
    }

    pub fn deselect(state: &mut AppState) {
        Self::commit_floating(state);
        state.selection = None;
    }

    pub fn show_canvas(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        atlas: &mut IconAtlas,
        theme: &ThemeColors,
        modal_open: bool,
        space_held: bool,
    ) -> CanvasOutcome {
        let mut outcome = CanvasOutcome::default();
        let available = ui.available_rect_before_wrap();
        let response = ui.allocate_rect(available, Sense::click_and_drag());
        let viewport = response.rect;
        self.last_viewport_rect = viewport;

        if state.active_tab_needs_fit {
            Self::zoom_to_fit(state, viewport);
        }

        let revision_before_input = state.document_visual_revision;
        let pointer = ui.input(|i| i.pointer.hover_pos().or(i.pointer.interact_pos()));
        let pointer_in = pointer.filter(|p| viewport.contains(*p));
        self.cursor_doc_pos = pointer_in.map(|p| screen_to_doc(state, viewport, p));
        outcome.cursor_doc_pos = self.cursor_doc_pos;

        if !modal_open {
            update_pressure_from_events(ui.ctx(), state);
            if let Some(poly) = state.polygon_draft.as_mut() {
                poly.hover = self.cursor_doc_pos;
            }
            self.handle_input(
                ui,
                state,
                &response,
                viewport,
                space_held,
                pointer,
                &mut outcome,
            );
        } else {
            self.reset_pan();
            self.alt_eyedropper_active = false;
        }

        // Include the current pointer sample (especially the release) in this frame.
        self.sync_gpu_textures(ui.ctx(), state);
        self.sync_text_preview_texture(ui.ctx(), state);
        self.paint_viewport(ui, state, theme, viewport);
        if !modal_open && state.text_draft.is_some() {
            self.show_text_editor_overlay(ui.ctx(), state, viewport, theme);
        }

        let canvas_hovered = response.hovered();
        let panning = self.mmb_panning
            || self.space_panning
            || state.active_drag_tool == Some(ToolKind::Hand);
        let alt_held = !modal_open && ui.input(|i| i.modifiers.alt);
        let alt_pick = self.alt_eyedropper_active
            || (alt_held
                && state.active_drag_tool.is_none()
                && is_alt_eyedropper_tool(state.tool));
        let active_cursor_pos = if canvas_hovered {
            pointer_in
        } else if state.active_drag_tool.is_some() {
            pointer
        } else {
            None
        };
        let show_canvas_cursor =
            !modal_open && (canvas_hovered || panning || state.active_drag_tool.is_some());

        if show_canvas_cursor {
            if let Some(os_cursor) = hardware_override_cursor(state, panning, self.cursor_doc_pos) {
                ui.ctx().set_cursor_icon(os_cursor);
            } else if let Some(pos) = active_cursor_pos {
                let display_tool = if alt_pick {
                    ToolKind::Eyedropper
                } else {
                    state.active_drag_tool.unwrap_or(state.tool)
                };
                if !alt_pick && !panning {
                    paint_brush_size_preview(ui.ctx(), state, viewport, display_tool, pos);
                }
                paint_tool_cursor_icon(ui.ctx(), atlas, display_tool, pos);
                ui.ctx().set_cursor_icon(CursorIcon::None);
            }
        }

        // Pointer motion wakes egui. Only a commit needs a follow-up pass to
        // update panels drawn before the canvas.
        if revision_before_input != state.document_visual_revision {
            ui.ctx().request_repaint();
        }

        outcome
    }

    fn sync_gpu_textures(&mut self, ctx: &egui::Context, state: &mut AppState) {
        let w = state.doc.width;
        let h = state.doc.height;
        if w == 0 || h == 0 {
            return;
        }
        let filter = if state.zoom >= 1.5 {
            TextureFilter::Nearest
        } else {
            TextureFilter::Linear
        };
        let options = texture_options(filter);
        let expected = (w * h * 4) as usize;
        if state.composite_cache_premul.len() != expected {
            state.composite_cache_at_revision = u64::MAX;
        }

        let tab_changed = self.uploaded_tab_id != state.active_tab_id;
        let size_changed = self.uploaded_doc_wh != (w, h);
        let filter_changed = self.uploaded_filter != filter;
        let dims_or_tab = tab_changed
            || size_changed
            || (self.canvas_texture.is_none() && self.oversized_tiles.is_empty());

        let dirty = state
            .take_stroke_dirty_rect()
            .and_then(|r| clip_rect_to_doc(w, h, r));
        let revision = state.document_visual_revision;
        let change_since_uploaded = state.change_since(self.uploaded_revision);
        let pixel_bounds = match change_since_uploaded {
            VisualChange::Pixels { bounds, .. } if state.brush_stroke_in_progress => {
                clip_rect_to_doc(w, h, bounds)
            }
            _ => None,
        };
        let patch_dirty = union_dirty(dirty, pixel_bounds);
        let in_stack_float = float_needs_in_stack_composite(state);
        if !in_stack_float {
            if let Some(gpu) = &mut self.gpu {
                let previous = (!tab_changed && !size_changed).then_some(self.uploaded_revision);
                if gpu.sync(state, previous, dirty, filter) {
                    self.canvas_texture = None;
                    self.oversized_tiles.clear();
                    self.in_stack_float_key = None;
                    self.in_stack_float_prev_rect = None;
                    // Live samples don't advance the revision. The eyedropper and
                    // CPU fallback must never see a stale flattened image as valid.
                    if patch_dirty.is_some() {
                        state.composite_cache_at_revision = u64::MAX;
                    }
                    self.uploaded_doc_wh = (w, h);
                    self.uploaded_tab_id = state.active_tab_id;
                    self.uploaded_filter = filter;
                    self.uploaded_revision = revision;
                    self.sync_floating_texture(ctx, state);
                    return;
                }
            }
        }

        if state.brush_stroke_in_progress {
            state.ensure_stroke_composite_below();
        }
        // Live samples retain the revision until commit. A single pixel-only commit
        // can also advance both caches, even when its last sample was already uploaded.
        let can_patch = !dims_or_tab
            && !filter_changed
            && state.composite_cache_at_revision == self.uploaded_revision
            && (self.uploaded_revision == revision
                || matches!(change_since_uploaded, VisualChange::Pixels { .. }));

        if can_patch {
            if let Some(rect @ (x, y, rw, rh)) = patch_dirty {
                // One-shot edits needn't build a full prefix just to patch a small area.
                let cached = state.below_cache_valid();
                let active = if cached { state.doc.active_layer } else { 0 };
                let below = (cached && state.below_cache_has_content)
                    .then_some(state.below_cache_buf.as_slice());
                composite_layers_from_below_region_into(
                    &mut state.composite_cache_premul,
                    w,
                    h,
                    &state.doc.layers,
                    active,
                    below,
                    rect,
                );
                let pixels = &state.composite_cache_premul;
                if let Some(tex) = self.canvas_texture.as_mut() {
                    let patch = extract_premul_rect(pixels, w, x, y, rw, rh);
                    tex.set_partial([x as usize, y as usize], patch, options);
                }
                for &mut ((tx, ty, tw, th), ref mut tex) in &mut self.oversized_tiles {
                    if let Some((dx, dy, pw, ph)) =
                        clip_rect_to_doc(tw as u32, th as u32, (x - tx, y - ty, rw, rh))
                    {
                        let patch = extract_premul_rect(pixels, w, tx + dx, ty + dy, pw, ph);
                        tex.set_partial([dx as usize, dy as usize], patch, options);
                    }
                }
            }
        } else {
            if patch_dirty.is_some() {
                state.composite_cache_at_revision = u64::MAX;
            }
            ensure_composite_cache(state);
            let pixels = &state.composite_cache_premul;
            let side = ctx.input(|i| i.max_texture_side.max(1)) as u32;
            self.oversized_tiles.clear();
            if w.max(h) > side {
                self.canvas_texture = None;
                for y in (0..h).step_by(side as usize) {
                    for x in (0..w).step_by(side as usize) {
                        let tw = side.min(w - x) as i32;
                        let th = side.min(h - y) as i32;
                        let (x, y) = (x as i32, y as i32);
                        let image = extract_premul_rect(pixels, w, x, y, tw, th);
                        let tex = ctx.load_texture("wooly_canvas_tile", image, options);
                        self.oversized_tiles.push(((x, y, tw, th), tex));
                    }
                }
            } else {
                let image = ColorImage::from_rgba_premultiplied([w as usize, h as usize], pixels);
                match self.canvas_texture.as_mut() {
                    Some(tex) if !size_changed && !tab_changed => tex.set(image, options),
                    _ => {
                        self.canvas_texture =
                            Some(ctx.load_texture("wooly_canvas", image, options));
                    }
                }
            }
            self.uploaded_doc_wh = (w, h);
            self.uploaded_tab_id = state.active_tab_id;
            self.uploaded_filter = filter;
        }

        self.uploaded_revision = revision;
        state.composite_cache_at_revision = revision;
        if in_stack_float {
            self.sync_in_stack_floating_patch(state, options);
        } else {
            if let Some(prev_rect) = self.in_stack_float_prev_rect.take() {
                if !dims_or_tab && !filter_changed {
                    self.upload_composite_rect(
                        &state.composite_cache_premul,
                        w,
                        h,
                        prev_rect,
                        options,
                    );
                }
            }
            self.in_stack_float_key = None;
        }
        self.sync_floating_texture(ctx, state);
    }

    fn upload_composite_rect(
        &mut self,
        pixels: &[u8],
        doc_w: u32,
        doc_h: u32,
        rect: crate::tools::DirtyRect,
        options: TextureOptions,
    ) {
        let Some((x, y, rw, rh)) = clip_rect_to_doc(doc_w, doc_h, rect) else {
            return;
        };
        if let Some(tex) = self.canvas_texture.as_mut() {
            let patch = extract_premul_rect(pixels, doc_w, x, y, rw, rh);
            tex.set_partial([x as usize, y as usize], patch, options);
        }
        for &mut ((tx, ty, tw, th), ref mut tex) in &mut self.oversized_tiles {
            if let Some((dx, dy, pw, ph)) =
                clip_rect_to_doc(tw as u32, th as u32, (x - tx, y - ty, rw, rh))
            {
                let patch = extract_premul_rect(pixels, doc_w, tx + dx, ty + dy, pw, ph);
                tex.set_partial([dx as usize, dy as usize], patch, options);
            }
        }
    }

    fn sync_in_stack_floating_patch(&mut self, state: &AppState, options: TextureOptions) {
        let Some(f) = state.floating.as_ref() else {
            return;
        };
        let key: InStackFloatKey = (
            f.id,
            f.x.to_bits(),
            f.y.to_bits(),
            f.angle_deg.to_bits(),
            f.scale_x.to_bits(),
            f.scale_y.to_bits(),
            f.flip_h,
            f.flip_v,
            state.doc.active_layer,
            state.document_visual_revision,
        );
        if self.in_stack_float_key == Some(key) {
            return;
        }
        let doc_w = state.doc.width;
        let doc_h = state.doc.height;
        let prev_rect = self.in_stack_float_prev_rect.take();
        if let Some(prev) = prev_rect {
            self.upload_composite_rect(&state.composite_cache_premul, doc_w, doc_h, prev, options);
        }
        let active_idx = state.doc.active_layer;
        let new_rect = if let Some(active) = state.doc.layers.get(active_idx) {
            if !active.visible || active.opacity <= 0.0 {
                None
            } else if let Some((fx, fy, fw, fh, fpix)) =
                rasterize_floating_to_premul_clipped(f, doc_w, doc_h)
            {
                let rect = (fx, fy, fw, fh);
                let patched = composite_region_with_floating(
                    &state.doc,
                    active_idx,
                    rect,
                    &fpix,
                );
                let img = ColorImage::from_rgba_premultiplied([fw as usize, fh as usize], &patched);
                if let Some(tex) = self.canvas_texture.as_mut() {
                    tex.set_partial([fx as usize, fy as usize], img, options);
                }
                for &mut ((tx, ty, tw, th), ref mut tex) in &mut self.oversized_tiles {
                    if let Some((dx, dy, pw, ph)) =
                        clip_rect_to_doc(tw as u32, th as u32, (fx - tx, fy - ty, fw, fh))
                    {
                        let patch = extract_premul_rect(
                            &patched,
                            fw as u32,
                            tx + dx - fx,
                            ty + dy - fy,
                            pw,
                            ph,
                        );
                        tex.set_partial([dx as usize, dy as usize], patch, options);
                    }
                }
                Some(rect)
            } else {
                None
            }
        } else {
            None
        };
        self.in_stack_float_key = Some(key);
        self.in_stack_float_prev_rect = new_rect;
    }

    fn sync_floating_texture(&mut self, ctx: &egui::Context, state: &AppState) {
        let Some(f) = state.floating.as_ref() else {
            self.floating_texture = None;
            self.floating_texture_id = None;
            self.floating_texture_filter = None;
            return;
        };
        let desired_filter = if floating::use_nearest_filter(f) {
            TextureFilter::Nearest
        } else {
            TextureFilter::Linear
        };
        if self.floating_texture_id == Some(f.id)
            && self.floating_texture_filter == Some(desired_filter)
            && self.floating_texture.is_some()
        {
            return;
        }
        let fw = f.w.max(0) as usize;
        let fh = f.h.max(0) as usize;
        if fw == 0 || fh == 0 || f.data.len() < fw * fh * 4 {
            self.floating_texture = None;
            self.floating_texture_id = None;
            self.floating_texture_filter = None;
            return;
        }
        let image = ColorImage::from_rgba_premultiplied([fw, fh], &f.data);
        let options = texture_options(desired_filter);
        self.floating_texture = Some(ctx.load_texture(
            format!("wooly_float_{}", f.id),
            image,
            options,
        ));
        self.floating_texture_id = Some(f.id);
        self.floating_texture_filter = Some(desired_filter);
    }

    fn paint_viewport(
        &mut self,
        ui: &mut egui::Ui,
        state: &AppState,
        theme: &ThemeColors,
        viewport: Rect,
    ) {
        let painter = ui.painter().with_clip_rect(viewport);
        painter.rect_filled(viewport, 0.0, theme.canvas_well);

        let doc_rect = snap_screen_rect(doc_screen_rect(state, viewport));
        let visible = doc_rect.intersect(viewport);
        if visible.is_positive() {
            let (dark, texture) = self.checkerboard.get_or_insert_with(|| {
                (theme.dark, ui.ctx().load_texture(
                    "canvas_checkerboard",
                    checkerboard_tile(theme.dark),
                    TextureOptions::NEAREST_REPEAT,
                ))
            });
            if *dark != theme.dark {
                texture.set(checkerboard_tile(theme.dark), TextureOptions::NEAREST_REPEAT);
                *dark = theme.dark;
            }
            let uv = checker_uv(visible, doc_rect);
            painter.image(texture.id(), visible, uv, Color32::WHITE);
        }

        let texture_id = self
            .canvas_texture
            .as_ref()
            .map(|tex| tex.id())
            .or_else(|| self.gpu.as_ref()?.texture_id());
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        if let Some(id) = texture_id {
            painter.image(id, doc_rect, uv, Color32::WHITE);
        }
        for &((x, y, w, h), ref tex) in &self.oversized_tiles {
            let at = |x: i32, y: i32| {
                doc_rect.lerp_inside([
                    x as f32 / state.doc.width as f32,
                    y as f32 / state.doc.height as f32,
                ])
            };
            let rect = Rect::from_min_max(at(x, y), at(x + w, y + h));
            painter.image(tex.id(), rect, uv, Color32::WHITE);
        }

        painter.rect_stroke(
            doc_rect,
            0.0,
            Stroke::new(1.0, theme.border_strong),
            StrokeKind::Outside,
        );

        if let (Some(f), Some(tex)) = (state.floating.as_ref(), self.floating_texture.as_ref()) {
            if !float_needs_in_stack_composite(state) {
                paint_floating_mesh(&painter, state, viewport, f, tex);
            }
        }

        if let Some((tool, x0, y0, x1, y1)) = state.shape_drag_preview {
            if matches!(tool, ToolKind::Line | ToolKind::Rect | ToolKind::Ellipse)
                && matches!(state.selection, Some(Selection::Region { .. }))
            {
                self.paint_region_clipped_shape_preview(
                    ui.ctx(),
                    &painter,
                    state,
                    viewport,
                    tool,
                    x0,
                    y0,
                    x1,
                    y1,
                );
            } else {
                self.shape_preview_tex = None;
                paint_shape_preview(&painter, state, viewport, tool, x0, y0, x1, y1);
            }
        } else {
            self.shape_preview_tex = None;
        }

        if state.show_pixel_grid && state.zoom >= 4.0 {
            paint_pixel_grid(&painter, state, viewport, doc_rect);
        }

        if state.floating.is_none() {
            if let Some(sel) = state.selection.as_ref() {
                self.paint_selection_marquee(&painter, state, viewport, sel);
            } else {
                self.cached_outline_loops = None;
            }
        }

        if let Some(f) = state.floating.as_ref() {
            paint_floating_handles(&painter, state, viewport, f);
        }

        if !state.lasso_points.is_empty() {
            paint_lasso_preview(&painter, state, viewport);
        }

        if let Some(curve) = state.curve_draft.as_ref() {
            paint_curve_preview(&painter, state, viewport, curve);
        }

        if let Some(poly) = state.polygon_draft.as_ref() {
            paint_polygon_preview(&painter, state, viewport, poly, theme);
        }

        if let Some(text) = state.text_draft.as_ref() {
            paint_text_preview(
                &painter,
                state,
                viewport,
                text,
                self.text_preview_tex.as_ref(),
                theme,
            );
        }

        if let Some(crop) = state.crop_draft.as_ref() {
            paint_crop_overlay(&painter, state, viewport, crop, theme);
        }
    }

    fn sync_text_preview_texture(&mut self, ctx: &egui::Context, state: &AppState) {
        let Some(draft) = state.text_draft.as_ref() else {
            self.text_preview_tex = None;
            self.text_preview_error = None;
            return;
        };
        if draft.text.trim().is_empty() {
            self.text_preview_tex = None;
            self.text_preview_error = None;
            return;
        }
        let key = text_preview_hash(&draft.text, &state.text_style, draft.color);
        if self.text_preview_tex.as_ref().is_some_and(|(k, ..)| *k == key) {
            return;
        }
        if self.text_preview_error.is_some_and(|(k, _)| k == key) {
            return;
        }
        match rasterize_text_to_premul_checked(&draft.text, &state.text_style, draft.color) {
            Ok((w, h, premul)) => {
                let image =
                    ColorImage::from_rgba_premultiplied([w as usize, h as usize], &premul);
                let tex = ctx.load_texture("wooly_text_preview", image, TextureOptions::NEAREST);
                self.text_preview_tex = Some((key, tex, w, h));
                self.text_preview_error = None;
            }
            Err(err) => {
                self.text_preview_tex = None;
                self.text_preview_error = Some((key, TextStampError::Raster(err)));
            }
        }
    }

    fn show_text_editor_overlay(
        &mut self,
        ctx: &egui::Context,
        state: &mut AppState,
        viewport: Rect,
        theme: &ThemeColors,
    ) {
        let (dx, dy) = match state.text_draft.as_ref() {
            Some(d) => (d.x, d.y),
            None => return,
        };
        let preview_h = self
            .text_preview_tex
            .as_ref()
            .map(|(_, _, _, h)| (*h as f64).max(20.0))
            .unwrap_or(24.0);
        let anchor = doc_to_screen(state, viewport, dx, dy + preview_h + 6.0);
        let key = state
            .text_draft
            .as_ref()
            .map(|d| text_preview_hash(&d.text, &state.text_style, d.color));
        let error_msg = self
            .text_commit_error
            .filter(|(k, _)| Some(*k) == key)
            .map(|(_, msg)| msg)
            .or_else(|| {
                self.text_preview_error
                    .filter(|(k, _)| Some(*k) == key)
                    .map(|(_, err)| text_error_message(err))
            });
        let Some(draft) = state.text_draft.as_mut() else {
            return;
        };
        let pos = Pos2::new(
            anchor.x.clamp(viewport.left() + 8.0, (viewport.right() - 250.0).max(viewport.left() + 8.0)),
            anchor.y.clamp(viewport.top() + 8.0, (viewport.bottom() - 120.0).max(viewport.top() + 8.0)),
        );
        let mut do_commit = false;
        let mut do_cancel = false;
        egui::Area::new(egui::Id::unique("wooly_inline_text_editor"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(theme.bg_surface)
                    .stroke(Stroke::new(1.0, theme.border_strong))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_min_width(220.0);
                        let edit = ui.add(
                            egui::TextEdit::multiline(&mut draft.text)
                                .desired_rows(2)
                                .desired_width(220.0)
                                .hint_text("Type text…"),
                        );
                        if draft.focus_requested {
                            let placing_button_down = ui.input(|i| i.pointer.primary_down());
                            if !placing_button_down {
                                // Request after TextEdit has processed the release frame, so
                                // the placing click cannot immediately move focus elsewhere.
                                edit.request_focus();
                                draft.focus_requested = false;
                            } else {
                                ui.ctx().request_repaint();
                            }
                        }
                        if ui.input(|i| {
                            (i.modifiers.ctrl || i.modifiers.command)
                                && i.key_pressed(egui::Key::Enter)
                        }) {
                            do_commit = true;
                        }
                        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                            do_cancel = true;
                        }
                        if let Some(msg) = error_msg {
                            ui.label(egui::RichText::new(msg).color(theme.danger).size(11.0));
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui.button("Commit").on_hover_text("Ctrl+Enter").clicked() {
                                do_commit = true;
                            }
                            if ui.button("Cancel").on_hover_text("Esc").clicked() {
                                do_cancel = true;
                            }
                        });
                    });
            });
        if do_commit {
            if !CanvasViewState::commit_text_draft(state) {
                let msg = if state.active_layer_locked() {
                    "Layer is locked"
                } else if let Some(draft) = state.text_draft.as_ref() {
                    match rasterize_text_to_premul_checked(&draft.text, &state.text_style, draft.color) {
                        Err(err) => text_error_message(TextStampError::Raster(err)),
                        Ok(_) => "Text is outside the canvas or selection",
                    }
                } else {
                    "Could not commit text"
                };
                let current_key = state
                    .text_draft
                    .as_ref()
                    .map(|d| text_preview_hash(&d.text, &state.text_style, d.color));
                if let Some(k) = current_key {
                    self.text_commit_error = Some((k, msg));
                }
            } else {
                self.text_commit_error = None;
            }
        } else if do_cancel {
            CanvasViewState::cancel_text_draft(state);
            self.text_commit_error = None;
        }
    }

    fn handle_input(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        response: &egui::Response,
        viewport: Rect,
        space_held: bool,
        pointer: Option<Pos2>,
        outcome: &mut CanvasOutcome,
    ) {
        let hovered = response.hovered();
        let pointer_gone = pointer.is_none() || !hovered && !response.is_pointer_button_down_on();

        // Smooth wheel zoom toward the pointer. Ignore dy == 0 so a horizontal swipe cannot zoom.
        if hovered {
            let dy = ui.input(|i| i.smooth_scroll_delta.y) as f64;
            if dy != 0.0 {
                if let Some(p) = pointer {
                    let factor = 1.0018_f64.powf(dy);
                    Self::zoom_at_screen_pos(state, viewport, p, factor);
                }
            }
        }

        let (mmb_down, mmb_pressed, mmb_released, primary_down, secondary_down, primary_pressed,
            secondary_pressed, primary_released, secondary_released, shift, alt) = ui.input(|i| {
            (
                i.pointer.middle_down(),
                i.pointer.button_pressed(egui::PointerButton::Middle),
                i.pointer.button_released(egui::PointerButton::Middle),
                i.pointer.primary_down(),
                i.pointer.secondary_down(),
                i.pointer.primary_pressed(),
                i.pointer.secondary_pressed(),
                i.pointer.primary_released(),
                i.pointer.secondary_released(),
                i.modifiers.shift,
                i.modifiers.alt,
            )
        });

        if pointer_gone && (self.mmb_panning || self.space_panning) && !mmb_down && !primary_down {
            self.reset_pan();
        }
        if mmb_released || (!mmb_down && self.mmb_panning) {
            self.mmb_panning = false;
            if !self.space_panning {
                self.pan_drag_origin_screen = None;
            }
        }
        let hand_panning = state.active_drag_tool == Some(ToolKind::Hand);
        if self.space_panning && (!space_held || !primary_down) {
            self.space_panning = false;
            if !self.mmb_panning && !hand_panning {
                self.pan_drag_origin_screen = None;
            }
        }

        if hovered && mmb_pressed {
            self.begin_pan(state, pointer, true, false);
        }
        if hovered && space_held && primary_pressed && state.active_drag_tool.is_none() {
            self.begin_pan(state, pointer, false, true);
        }

        if (self.mmb_panning || self.space_panning) && (mmb_down || (self.space_panning && primary_down))
        {
            if let (Some(origin), Some(p)) = (self.pan_drag_origin_screen, pointer) {
                state.pan_x = self.pan_drag_origin_pan.0 + (p.x - origin.x) as f64;
                state.pan_y = self.pan_drag_origin_pan.1 + (p.y - origin.y) as f64;
            }
            return;
        }

        if state.tool == ToolKind::Hand
            && state.active_drag_tool.is_none()
            && hovered
            && primary_pressed
            && !space_held
        {
            state.active_drag_tool = Some(ToolKind::Hand);
            self.begin_pan(state, pointer, false, false);
        }
        if state.active_drag_tool == Some(ToolKind::Hand) {
            if primary_down {
                if self.pan_drag_origin_screen.is_none() {
                    self.begin_pan(state, pointer, false, false);
                }
                if let (Some(origin), Some(p)) = (self.pan_drag_origin_screen, pointer) {
                    state.pan_x = self.pan_drag_origin_pan.0 + (p.x - origin.x) as f64;
                    state.pan_y = self.pan_drag_origin_pan.1 + (p.y - origin.y) as f64;
                }
            }
            if primary_released || !primary_down || pointer.is_none() {
                state.active_drag_tool = None;
                self.pan_drag_origin_screen = None;
            }
            return;
        }

        // Continue an in-progress tool drag even if the pointer leaves the viewport.
        if let Some(tool) = state.active_drag_tool {
            let button_down = if state.pointer_drag_button == 3 {
                secondary_down
            } else {
                primary_down
            };
            if let Some(p) = pointer {
                let doc = screen_to_doc(state, viewport, p);
                self.cursor_doc_pos = Some(doc);
                outcome.cursor_doc_pos = Some(doc);
                if button_down {
                    if state.selection_shift_used_for_op && !shift {
                        state.selection_shift_used_for_op = false;
                    }
                    let shape_shift = shift && !state.selection_shift_used_for_op;
                    dispatch_drag(state, tool, doc, shape_shift, outcome);
                }
            }
            let released = if state.pointer_drag_button == 3 {
                secondary_released || !secondary_down
            } else {
                primary_released || !primary_down
            };
            if released {
                let doc = pointer
                    .map(|p| screen_to_doc(state, viewport, p))
                    .or(self.cursor_doc_pos)
                    .unwrap_or((0.0, 0.0));
                let shape_shift = shift && !state.selection_shift_used_for_op;
                dispatch_release(state, tool, doc, shape_shift, outcome);
                state.active_drag_tool = None;
                state.pointer_drag_button = 1;
                state.active_selection_op = None;
                state.selection_shift_used_for_op = false;
                self.alt_eyedropper_active = false;
            }
            return;
        }

        if !hovered {
            return;
        }

        let press_button = if primary_pressed {
            Some(1u32)
        } else if secondary_pressed {
            Some(3u32)
        } else {
            None
        };
        let Some(button) = press_button else {
            return;
        };
        let Some(p) = pointer else {
            return;
        };
        if space_held && button == 1 {
            return;
        }

        let alt_held = ui.input(|i| i.modifiers.alt);
        if alt_held && is_alt_eyedropper_tool(state.tool) {
            self.alt_eyedropper_active = true;
            state.pointer_drag_button = button;
            state.active_drag_tool = Some(ToolKind::Eyedropper);
            let doc = screen_to_doc(state, viewport, p);
            sample_eyedropper(state, doc, outcome);
            return;
        }

        let tool = state.tool;
        if button == 3
            && !matches!(
                tool,
                ToolKind::Brush
                    | ToolKind::Pixel
                    | ToolKind::Eraser
                    | ToolKind::Eyedropper
                    | ToolKind::Fill
                    | ToolKind::Gradient
                    | ToolKind::Line
                    | ToolKind::Curve
                    | ToolKind::Rect
                    | ToolKind::Ellipse
                    | ToolKind::Polygon
                    | ToolKind::Text
            )
        {
            return;
        }

        state.pointer_drag_button = button;
        if tool == ToolKind::Polygon {
            let doc = screen_to_doc(state, viewport, p);
            press_polygon(state, doc, response.double_clicked(), outcome);
            return;
        }
        state.active_drag_tool = Some(tool);
        let doc = screen_to_doc(state, viewport, p);
        dispatch_press_with_alt(state, tool, doc, shift, alt, &mut self.content_bbox_cache, outcome);
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_region_clipped_shape_preview(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        state: &AppState,
        viewport: Rect,
        tool: ToolKind,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
    ) {
        let Some(Selection::Region {
            mask,
            tight_bbox,
            width: sel_w,
            height: sel_h,
            ..
        }) = state.selection.as_ref()
        else {
            paint_shape_preview(painter, state, viewport, tool, x0, y0, x1, y1);
            return;
        };
        let Some((sx, sy, sw, sh)) = tight_bbox.or_else(|| {
            crate::tools::region_tight_bbox(mask, *sel_w, *sel_h)
        }) else {
            return;
        };
        let (vd0x, vd0y) = screen_to_doc(state, viewport, viewport.min);
        let (vd1x, vd1y) = screen_to_doc(state, viewport, viewport.max);
        let rx0 = sx.max(0).max(vd0x.floor() as i32);
        let ry0 = sy.max(0).max(vd0y.floor() as i32);
        let rx1 = (sx + sw).min(state.doc.width as i32).min(vd1x.ceil() as i32);
        let ry1 = (sy + sh).min(state.doc.height as i32).min(vd1y.ceil() as i32);
        let rw = rx1 - rx0;
        let rh = ry1 - ry0;
        if rw <= 0 || rh <= 0 || rw > SHAPE_PREVIEW_MAX_SIDE || rh > SHAPE_PREVIEW_MAX_SIDE {
            paint_shape_preview(painter, state, viewport, tool, x0, y0, x1, y1);
            return;
        }
        let rect = (rx0, ry0, rw, rh);
        let outline_col = state.active_paint_color();
        let fill_col = if state.pointer_drag_button == 3 {
            state.fg
        } else {
            state.bg
        };
        let key = ShapePreviewKey {
            tool,
            x0: x0.to_bits(),
            y0: y0.to_bits(),
            x1: x1.to_bits(),
            y1: y1.to_bits(),
            brush_size: state.brush_size.to_bits(),
            brush_hardness: state.brush_hardness.to_bits(),
            outline_col,
            fill_col,
            fill_mode: state.shape_fill_mode,
            aa: state.shape_anti_alias,
            mask_ptr: Arc::as_ptr(mask) as usize,
            doc_revision: state.document_visual_revision,
            rect,
        };
        let needs_rebuild = self
            .shape_preview_tex
            .as_ref()
            .is_none_or(|(k, _, _)| *k != key);
        if needs_rebuild {
            let mut layer = Layer::new(rw as u32, rh as u32, "shape_preview");
            let mut cache = crate::tools::BrushStampCache::new();
            let radius = (state.brush_size * 0.5).max(0.5);
            let ox = rx0 as f64;
            let oy = ry0 as f64;
            match tool {
                ToolKind::Line => {
                    draw_line_styled(
                        &mut layer,
                        x0 - ox,
                        y0 - oy,
                        x1 - ox,
                        y1 - oy,
                        radius,
                        state.brush_hardness,
                        outline_col,
                        state.shape_anti_alias,
                        None,
                        false,
                        &mut cache,
                    );
                }
                ToolKind::Rect => {
                    draw_rect_styled(
                        &mut layer,
                        x0 - ox,
                        y0 - oy,
                        x1 - ox,
                        y1 - oy,
                        radius,
                        state.brush_hardness,
                        outline_col,
                        fill_col,
                        state.shape_fill_mode,
                        state.shape_anti_alias,
                        None,
                        false,
                        &mut cache,
                    );
                }
                ToolKind::Ellipse => {
                    draw_ellipse_styled(
                        &mut layer,
                        x0 - ox,
                        y0 - oy,
                        x1 - ox,
                        y1 - oy,
                        radius,
                        state.brush_hardness,
                        outline_col,
                        fill_col,
                        state.shape_fill_mode,
                        state.shape_anti_alias,
                        None,
                        false,
                        &mut cache,
                    );
                }
                _ => {}
            }
            let mut pixels = vec![0u8; (rw * rh * 4) as usize];
            layer.pixels.read_into(0, &mut pixels);
            for iy in 0..rh {
                let dy = (ry0 + iy) as usize;
                for ix in 0..rw {
                    let dx = (rx0 + ix) as usize;
                    if mask.get(dx, dy) == 0 {
                        let i = ((iy * rw + ix) * 4) as usize;
                        pixels[i..i + 4].fill(0);
                    }
                }
            }
            let img = ColorImage::from_rgba_premultiplied([rw as usize, rh as usize], &pixels);
            let opts = if state.zoom >= 1.5 {
                TextureOptions::NEAREST
            } else {
                TextureOptions::LINEAR
            };
            let tex = match self.shape_preview_tex.take() {
                Some((_, _, mut existing)) => {
                    existing.set(img, opts);
                    existing
                }
                None => ctx.load_texture("wooly_shape_preview", img, opts),
            };
            self.shape_preview_tex = Some((key, rect, tex));
        }
        if let Some((_, (px, py, pw, ph), ref tex)) = self.shape_preview_tex {
            let min = doc_to_screen(state, viewport, px as f64, py as f64);
            let max = doc_to_screen(state, viewport, (px + pw) as f64, (py + ph) as f64);
            painter.image(
                tex.id(),
                Rect::from_min_max(min, max),
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        }
    }

    fn paint_selection_marquee(
        &mut self,
        painter: &egui::Painter,
        state: &AppState,
        viewport: Rect,
        sel: &Selection,
    ) {
        match sel {
            Selection::Rect(x, y, w, h) => {
                self.cached_outline_loops = None;
                let a = doc_to_screen(state, viewport, *x as f64, *y as f64);
                let b = doc_to_screen(state, viewport, (*x + *w) as f64, *y as f64);
                let c = doc_to_screen(state, viewport, (*x + *w) as f64, (*y + *h) as f64);
                let d = doc_to_screen(state, viewport, *x as f64, (*y + *h) as f64);
                paint_dashed_polyline(painter, &[a, b, c, d, a], 0.0);
            }
            Selection::Region {
                outline_segments, ..
            } => {
                let ptr = Arc::as_ptr(outline_segments) as usize;
                let len = outline_segments.len();
                let needs = self
                    .cached_outline_loops
                    .as_ref()
                    .is_none_or(|(p, l, _)| *p != ptr || *l != len);
                if needs {
                    let loops = chain_outline_loops(outline_segments);
                    self.cached_outline_loops = Some((ptr, len, loops));
                }
                let Some((_, _, ref loops)) = self.cached_outline_loops else {
                    return;
                };
                let vis = viewport.expand(4.0);
                for lp in loops {
                    let mut dist = 0.0_f32;
                    let mut run: Vec<Pos2> = Vec::new();
                    let mut run_start_dist = 0.0_f32;
                    for pair in lp.windows(2) {
                        let a = doc_to_screen(state, viewport, pair[0].0 as f64, pair[0].1 as f64);
                        let b = doc_to_screen(state, viewport, pair[1].0 as f64, pair[1].1 as f64);
                        let seg_len = a.distance(b);
                        let seg_rect = Rect::from_two_pos(a, b).expand(2.0);
                        if vis.intersects(seg_rect) {
                            if run.is_empty() {
                                run_start_dist = dist;
                                run.push(a);
                            }
                            run.push(b);
                        } else if run.len() >= 2 {
                            paint_dashed_polyline(painter, &run, run_start_dist);
                            run.clear();
                        }
                        dist += seg_len;
                    }
                    if run.len() >= 2 {
                        paint_dashed_polyline(painter, &run, run_start_dist);
                    }
                }
            }
        }
    }

    fn begin_pan(&mut self, state: &AppState, pointer: Option<Pos2>, mmb: bool, space: bool) {
        self.mmb_panning = mmb;
        self.space_panning = space || self.space_panning;
        self.pan_drag_origin_screen = pointer;
        self.pan_drag_origin_pan = (state.pan_x, state.pan_y);
    }

    fn reset_pan(&mut self) {
        self.mmb_panning = false;
        self.space_panning = false;
        self.pan_drag_origin_screen = None;
    }
}

fn texture_options(filter: TextureFilter) -> TextureOptions {
    match filter {
        TextureFilter::Nearest => TextureOptions::NEAREST,
        TextureFilter::Linear => TextureOptions::LINEAR,
    }
}

fn doc_to_screen(state: &AppState, viewport: Rect, x: f64, y: f64) -> Pos2 {
    Pos2::new(
        viewport.min.x + (x * state.zoom + state.pan_x) as f32,
        viewport.min.y + (y * state.zoom + state.pan_y) as f32,
    )
}

fn screen_to_doc(state: &AppState, viewport: Rect, p: Pos2) -> (f64, f64) {
    let lx = (p.x - viewport.min.x) as f64;
    let ly = (p.y - viewport.min.y) as f64;
    let z = state.zoom.max(1e-9);
    ((lx - state.pan_x) / z, (ly - state.pan_y) / z)
}

fn doc_screen_rect(state: &AppState, viewport: Rect) -> Rect {
    let min = doc_to_screen(state, viewport, 0.0, 0.0);
    let max = doc_to_screen(
        state,
        viewport,
        state.doc.width as f64,
        state.doc.height as f64,
    );
    Rect::from_min_max(min, max)
}

fn snap_screen_rect(rect: Rect) -> Rect {
    Rect::from_min_max(
        Pos2::new(rect.min.x.round(), rect.min.y.round()),
        Pos2::new(rect.max.x.round(), rect.max.y.round()),
    )
}

fn clip_rect_to_doc(w: u32, h: u32, rect: (i32, i32, i32, i32)) -> Option<(i32, i32, i32, i32)> {
    let (x, y, rw, rh) = rect;
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + rw).min(w as i32);
    let y1 = (y + rh).min(h as i32);
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some((x0, y0, x1 - x0, y1 - y0))
    }
}

fn extract_premul_rect(buf: &[u8], doc_w: u32, x: i32, y: i32, rw: i32, rh: i32) -> ColorImage {
    let mut pixels = Vec::with_capacity(rw as usize * rh as usize);
    let stride = doc_w as usize * 4;
    let row_bytes = (rw * 4) as usize;
    for row in 0..rh {
        let src = (y + row) as usize * stride + x as usize * 4;
        pixels.extend(buf[src..src + row_bytes].chunks_exact(4).map(|p| {
            Color32::from_rgba_premultiplied(p[0], p[1], p[2], p[3])
        }));
    }
    ColorImage::new([rw as usize, rh as usize], pixels)
}

fn checker_uv(visible: Rect, doc_rect: Rect) -> Rect {
    let uv_min = (visible.min - doc_rect.min) / (2.0 * CHECKER_PX);
    Rect::from_min_size(
        Pos2::new(uv_min.x, uv_min.y),
        visible.size() / (2.0 * CHECKER_PX),
    )
}

fn checkerboard_tile(dark: bool) -> ColorImage {
    let (c0, c1) = if dark {
        (Color32::from_gray(0x2c), Color32::from_gray(0x3a))
    } else {
        (Color32::from_gray(0xc8), Color32::from_gray(0xf4))
    };
    ColorImage::new([2, 2], vec![c0, c1, c1, c0])
}

fn paint_floating_mesh(
    painter: &egui::Painter,
    state: &AppState,
    viewport: Rect,
    f: &FloatingSelection,
    tex: &egui::TextureHandle,
) {
    let (quad, uvs) = floating_quad_and_uvs(f);
    let mut mesh = Mesh::with_texture(tex.id());
    for i in 0..4 {
        let pos = doc_to_screen(state, viewport, quad[i].0, quad[i].1);
        mesh.vertices.push(egui::epaint::Vertex {
            pos,
            uv: Pos2::new(uvs[i].0, uvs[i].1),
            color: Color32::WHITE,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(Shape::mesh(mesh));
}

fn paint_shape_preview(
    painter: &egui::Painter,
    state: &AppState,
    viewport: Rect,
    tool: ToolKind,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
) {
    let doc_clip = snap_screen_rect(doc_screen_rect(state, viewport));
    let mut clip = painter.clip_rect().intersect(doc_clip);
    if tool != ToolKind::SelectRect {
        if let Some(Selection::Rect(sx, sy, sw, sh)) = state.selection.as_ref() {
            let smin = doc_to_screen(state, viewport, *sx as f64, *sy as f64);
            let smax = doc_to_screen(state, viewport, (*sx + *sw) as f64, (*sy + *sh) as f64);
            clip = clip.intersect(Rect::from_min_max(smin, smax));
        }
    }
    let painter = painter.with_clip_rect(clip);
    let color = rgba_to_color32(state.active_paint_color());
    let secondary = rgba_to_color32(if state.pointer_drag_button == 3 {
        state.fg
    } else {
        state.bg
    });
    let width = (state.brush_size * state.zoom).max(1.0) as f32;
    let p0 = doc_to_screen(state, viewport, x0, y0);
    let p1 = doc_to_screen(state, viewport, x1, y1);
    match tool {
        ToolKind::Line => {
            painter.line_segment([p0, p1], Stroke::new(width, color));
        }
        ToolKind::Rect => {
            let r = Rect::from_two_pos(p0, p1);
            match state.shape_fill_mode {
                ShapeFillMode::Outline => {
                    painter.rect_stroke(r, 0.0, Stroke::new(width, color), StrokeKind::Middle);
                }
                ShapeFillMode::Fill => {
                    painter.rect_filled(r, 0.0, color);
                }
                ShapeFillMode::FillAndOutline => {
                    let inner = r.shrink(width * 0.5);
                    if inner.is_positive() {
                        painter.rect_filled(inner, 0.0, secondary);
                    }
                    painter.rect_stroke(r, 0.0, Stroke::new(width, color), StrokeKind::Middle);
                }
            }
        }
        ToolKind::Ellipse => {
            let cx = (x0 + x1) * 0.5;
            let cy = (y0 + y1) * 0.5;
            let rx = (x1 - x0).abs() * 0.5;
            let ry = (y1 - y0).abs() * 0.5;
            let steps = crate::tools::ellipse_outline_segment_count(
                rx,
                ry,
                state.brush_size * 0.5,
                state.brush_hardness,
            )
            .clamp(24, 256) as usize;
            let mut pts = Vec::with_capacity(steps + 1);
            for i in 0..=steps {
                let t = i as f64 / steps as f64 * std::f64::consts::TAU;
                pts.push(doc_to_screen(
                    state,
                    viewport,
                    cx + rx * t.cos(),
                    cy + ry * t.sin(),
                ));
            }
            match state.shape_fill_mode {
                ShapeFillMode::Outline => {
                    painter.add(Shape::line(pts, Stroke::new(width, color)));
                }
                ShapeFillMode::Fill => {
                    painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
                }
                ShapeFillMode::FillAndOutline => {
                    let irx = (rx - state.brush_size * 0.5).max(0.0);
                    let iry = (ry - state.brush_size * 0.5).max(0.0);
                    if irx > 0.0 && iry > 0.0 {
                        let mut fill_pts = Vec::with_capacity(steps);
                        for i in 0..steps {
                            let t = i as f64 / steps as f64 * std::f64::consts::TAU;
                            fill_pts.push(doc_to_screen(
                                state,
                                viewport,
                                cx + irx * t.cos(),
                                cy + iry * t.sin(),
                            ));
                        }
                        painter.add(Shape::convex_polygon(fill_pts, secondary, Stroke::NONE));
                    }
                    painter.add(Shape::line(pts, Stroke::new(width, color)));
                }
            }
        }
        ToolKind::SelectRect => {
            let a = doc_to_screen(state, viewport, x0, y0);
            let b = doc_to_screen(state, viewport, x1, y0);
            let c = doc_to_screen(state, viewport, x1, y1);
            let d = doc_to_screen(state, viewport, x0, y1);
            paint_dashed_polyline(&painter, &[a, b, c, d, a], 0.0);
        }
        ToolKind::SelectEllipse => {
            let cx = (x0 + x1) * 0.5;
            let cy = (y0 + y1) * 0.5;
            let rx = (x1 - x0).abs() * 0.5;
            let ry = (y1 - y0).abs() * 0.5;
            let steps = 64usize;
            for i in 0..steps {
                let t0 = i as f64 / steps as f64 * std::f64::consts::TAU;
                let t1 = (i + 1) as f64 / steps as f64 * std::f64::consts::TAU;
                let a = doc_to_screen(state, viewport, cx + rx * t0.cos(), cy + ry * t0.sin());
                let b = doc_to_screen(state, viewport, cx + rx * t1.cos(), cy + ry * t1.sin());
                paint_dashed_segment(&painter, a, b);
            }
        }
        ToolKind::Gradient => {
            let end_col = match state.gradient_mode {
                GradientColorMode::FgToBg => secondary,
                GradientColorMode::FgToTransparent => Color32::TRANSPARENT,
            };
            painter.line_segment([p0, p1], Stroke::new(2.5, Color32::from_black_alpha(180)));
            painter.line_segment([p0, p1], Stroke::new(1.0, Color32::WHITE));
            if state.gradient_kind == GradientKind::Radial {
                let r_screen = p0.distance(p1);
                painter.circle_stroke(p0, r_screen, Stroke::new(1.0, Color32::from_white_alpha(160)));
            }
            painter.circle_filled(p0, 5.0, color);
            painter.circle_stroke(p0, 5.0, Stroke::new(1.0, Color32::WHITE));
            painter.circle_filled(p1, 5.0, end_col);
            painter.circle_stroke(p1, 5.0, Stroke::new(1.0, Color32::WHITE));
        }
        _ => {}
    }
}

fn paint_pixel_grid(painter: &egui::Painter, state: &AppState, viewport: Rect, doc_rect: Rect) {
    let vis = snap_screen_rect(doc_rect).intersect(viewport);
    if !vis.is_positive() {
        return;
    }
    let (dx0, dy0) = screen_to_doc(state, viewport, vis.min);
    let (dx1, dy1) = screen_to_doc(state, viewport, vis.max);
    let col0 = dx0.floor().max(0.0) as i32;
    let row0 = dy0.floor().max(0.0) as i32;
    let col1 = dx1.ceil().min(state.doc.width as f64) as i32;
    let row1 = dy1.ceil().min(state.doc.height as f64) as i32;
    let stroke = Stroke::new(1.0, Color32::from_black_alpha(50));
    for col in col0..=col1 {
        let x = doc_to_screen(state, viewport, col as f64, 0.0).x;
        painter.vline(x, vis.y_range(), stroke);
    }
    for row in row0..=row1 {
        let y = doc_to_screen(state, viewport, 0.0, row as f64).y;
        painter.hline(vis.x_range(), y, stroke);
    }
}

fn paint_dashed_segment(painter: &egui::Painter, a: Pos2, b: Pos2) {
    paint_dashed_polyline(painter, &[a, b], 0.0);
}

fn clip_segment_params(a: Pos2, b: Pos2, rect: Rect) -> Option<(f32, f32)> {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let mut t0 = 0.0_f32;
    let mut t1 = 1.0_f32;
    let p = [-dx, dx, -dy, dy];
    let q = [
        a.x - rect.min.x,
        rect.max.x - a.x,
        a.y - rect.min.y,
        rect.max.y - a.y,
    ];
    for i in 0..4 {
        if p[i] == 0.0 {
            if q[i] < 0.0 {
                return None;
            }
        } else {
            let r = q[i] / p[i];
            if p[i] < 0.0 {
                if r > t1 {
                    return None;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return None;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }
    (t0 < t1).then_some((t0, t1))
}

fn paint_dashed_polyline(painter: &egui::Painter, pts: &[Pos2], start_dist: f32) {
    const DASH: f32 = 4.0;
    const PERIOD: f32 = DASH * 2.0;
    if pts.len() < 2 {
        return;
    }
    let clip = painter.clip_rect().expand(2.0);
    if !clip.is_positive() {
        return;
    }
    let white = Stroke::new(1.0, Color32::WHITE);
    let black = Stroke::new(1.0, Color32::BLACK);
    let mut dist = start_dist.rem_euclid(PERIOD);
    for pair in pts.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let delta = b - a;
        let seg_len = delta.length();
        if seg_len <= 1e-4 {
            continue;
        }
        let dir = delta / seg_len;
        if let Some((t0, t1)) = clip_segment_params(a, b, clip) {
            let start = t0 * seg_len;
            let end = t1 * seg_len;
            let mut t = start;
            while t < end {
                let phase = (dist + t).rem_euclid(PERIOD);
                let is_white = phase < DASH;
                let remain_in_dash = if is_white {
                    DASH - phase
                } else {
                    PERIOD - phase
                }
                .max(1e-3);
                let next_t = (t + remain_in_dash).min(end);
                painter.line_segment(
                    [a + dir * t, a + dir * next_t],
                    if is_white { white } else { black },
                );
                t = next_t;
            }
        }
        dist = (dist + seg_len).rem_euclid(PERIOD);
    }
}

fn float_needs_in_stack_composite(state: &AppState) -> bool {
    if state.floating.is_none() {
        return false;
    }
    let active_idx = state.doc.active_layer;
    let Some(active) = state.doc.layers.get(active_idx) else {
        return false;
    };
    if !active.visible || active.opacity < 1.0 || active.blend != BlendMode::Normal || active.alpha_lock
    {
        return true;
    }
    state
        .doc
        .layers
        .iter()
        .skip(active_idx + 1)
        .any(|l| l.visible && l.opacity > 0.0)
}

fn composite_region_with_floating(
    doc: &crate::document::Document,
    active_idx: usize,
    rect: crate::tools::DirtyRect,
    float_pixels: &[u8],
) -> Vec<u8> {
    let (rx, ry, rw, rh) = rect;
    let mut dst = vec![0u8; (rw * rh * 4) as usize];
    for (idx, layer) in doc.layers.iter().enumerate() {
        if !layer.visible || layer.opacity <= 0.0 {
            continue;
        }
        let mut patch = copy_rect(layer, rx, ry, rw, rh);
        if idx == active_idx {
            let mut tmp = Layer::new(rw as u32, rh as u32, "float_tmp");
            tmp.pixels.copy_from_slice(&patch);
            paste_rect_ex(&mut tmp, 0, 0, rw, rh, float_pixels, layer.alpha_lock);
            tmp.pixels.read_into(0, &mut patch);
        }
        blend_layer_premul(&mut dst, &patch, layer.opacity, layer.blend);
    }
    dst
}

fn paint_floating_handles(
    painter: &egui::Painter,
    state: &AppState,
    viewport: Rect,
    f: &FloatingSelection,
) {
    let (quad, _) = floating_quad_and_uvs(f);
    let sp: [Pos2; 4] = std::array::from_fn(|i| doc_to_screen(state, viewport, quad[i].0, quad[i].1));
    for i in 0..4 {
        painter.line_segment([sp[i], sp[(i + 1) % 4]], Stroke::new(1.0, Color32::WHITE));
        painter.line_segment(
            [sp[i], sp[(i + 1) % 4]],
            Stroke::new(1.0, Color32::from_black_alpha(80)),
        );
    }
    let hs = FLOAT_HANDLE_PX as f32;
    let draw_handle = |p: Pos2| {
        let r = Rect::from_center_size(p, Vec2::splat(hs));
        painter.rect_filled(r, 0.0, Color32::from_white_alpha(242));
        painter.rect_stroke(
            r,
            0.0,
            Stroke::new(1.0, Color32::from_gray(30)),
            StrokeKind::Outside,
        );
    };
    for p in sp {
        draw_handle(p);
    }
    for i in 0..4 {
        let mid = Pos2::new((sp[i].x + sp[(i + 1) % 4].x) * 0.5, (sp[i].y + sp[(i + 1) % 4].y) * 0.5);
        draw_handle(mid);
    }
    let top_mid = Pos2::new((sp[0].x + sp[1].x) * 0.5, (sp[0].y + sp[1].y) * 0.5);
    let rot = floating_rotate_handle_doc(f, state.zoom);
    let rot_s = doc_to_screen(state, viewport, rot.0, rot.1);
    painter.line_segment([top_mid, rot_s], Stroke::new(1.0, Color32::WHITE));
    painter.circle_filled(rot_s, hs * 0.5, Color32::from_white_alpha(242));
    painter.circle_stroke(rot_s, hs * 0.5, Stroke::new(1.0, Color32::from_gray(30)));
}

fn rgba_to_color32(c: [u8; 4]) -> Color32 {
    Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3])
}

fn paint_tool_cursor_icon(
    ctx: &egui::Context,
    atlas: &mut IconAtlas,
    tool: ToolKind,
    pos: Pos2,
) {
    let (tex, (hx, hy)) = atlas.cursor_texture(ctx, tool);
    let size = tex.resolution_vec2();
    let min = Pos2::new((pos.x - hx as f32).round(), (pos.y - hy as f32).round());
    let rect = Rect::from_min_size(min, size);
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        egui::Id::unique("wooly_tool_cursor"),
    ));
    painter.image(
        tex.id(),
        rect,
        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
        Color32::WHITE,
    );
}

/// Hardware OS cursor overrides for grabbing/panning or floating transform resize/rotate handles.
/// Returns `None` when the custom white-haloed Lucide tool cursor should be drawn instead.
fn hardware_override_cursor(
    state: &AppState,
    panning: bool,
    pointer_doc: Option<(f64, f64)>,
) -> Option<CursorIcon> {
    if panning {
        return Some(CursorIcon::Grabbing);
    }
    if state.tool == ToolKind::Move {
        let (x, y) = pointer_doc?;
        let f = state.floating.as_ref()?;
        return match float_press_at(x, y, state.zoom, f) {
            FloatPress::Rotate => Some(CursorIcon::Grab),
            FloatPress::Corner(i) => Some(if i % 2 == 0 {
                CursorIcon::ResizeNwSe
            } else {
                CursorIcon::ResizeNeSw
            }),
            FloatPress::Edge(e) => Some(if e % 2 == 0 {
                CursorIcon::ResizeVertical
            } else {
                CursorIcon::ResizeHorizontal
            }),
            FloatPress::Body | FloatPress::Outside => None,
        };
    }
    None
}

fn push_recent_color(state: &mut AppState, color: [u8; 4], outcome: &mut CanvasOutcome) {
    crate::palette::push_recent_color(&mut state.recent_colors, color);
    outcome.recent_color_used = Some(color);
}

fn layer_hidden_or_transparent(state: &AppState) -> bool {
    state
        .doc
        .active_layer_ref()
        .map(|l| !l.visible || l.opacity <= 0.0)
        .unwrap_or(true)
}

fn in_doc_bounds(state: &AppState, x: f64, y: f64) -> bool {
    x >= 0.0 && y >= 0.0 && x < state.doc.width as f64 && y < state.doc.height as f64
}

fn finish_active_drag_only(state: &mut AppState) {
    if state.brush_stroke_in_progress {
        finish_brush_stroke(state);
    }
    state.shape_drag_preview = None;
    state.drag_start_doc = None;
    state.floating_drag = None;
    state.active_drag_tool = None;
    state.pointer_drag_button = 1;
    state.lasso_points.clear();
    if let Some(d) = state.crop_draft.as_mut() {
        d.drag = None;
    }
    if let Some(d) = state.curve_draft.as_mut() {
        d.dragging_control = false;
    }
    if let Some(d) = state.text_draft.as_mut() {
        d.dragging = None;
    }
}

fn mark_floating_changed(state: &mut AppState) {
    state.modified = true;
    state.save_revision = state.save_revision.wrapping_add(1);
}

fn text_error_message(err: TextStampError) -> &'static str {
    match err {
        TextStampError::Raster(TextRasterError::Empty) => "Text is empty",
        TextStampError::Raster(TextRasterError::InvalidSize) => "Invalid text size",
        TextStampError::Raster(TextRasterError::TransparentColor) => "Text color is transparent",
        TextStampError::Raster(TextRasterError::TooLarge) => "Text is too large to render",
        TextStampError::Raster(TextRasterError::NoInk) => "Text has no visible ink",
        TextStampError::OutsideCanvas => "Text is outside the canvas or selection",
    }
}

fn finish_brush_stroke(state: &mut AppState) {
    if !state.brush_stroke_in_progress {
        return;
    }
    // Leave the final sample queued for sync_gpu_textures, just like a drag sample.
    state.commit_stroke_undo();
    state.brush_stroke_in_progress = false;
    state.stroke_next_dab_distance = 0.0;
    state.stroke_smooth_prev_doc = None;
    state.stroke_smooth_started = false;
    state.stroke_paint_clip = None;
}

fn brush_radius(state: &AppState) -> f64 {
    (state.brush_size * 0.5).max(0.5)
}

fn paint_color_for_tool(state: &AppState, tool: ToolKind) -> [u8; 4] {
    if tool == ToolKind::Eraser {
        [0, 0, 0, 255]
    } else {
        state.active_paint_color()
    }
}

fn update_pressure_from_events(ctx: &egui::Context, state: &mut AppState) {
    let (touch_force, touch_ended, mouse_pressed) = ctx.input(|i| {
        let mut force: Option<f32> = None;
        let mut ended = false;
        let mut pressed = false;
        for ev in &i.events {
            match ev {
                egui::Event::Touch {
                    phase: egui::TouchPhase::End | egui::TouchPhase::Cancel,
                    ..
                } => {
                    ended = true;
                    force = None;
                }
                egui::Event::Touch { force: Some(f), .. } => {
                    force = Some(*f);
                    ended = false;
                }
                egui::Event::PointerButton { pressed: true, .. } => {
                    pressed = true;
                }
                _ => {}
            }
        }
        (force, ended, pressed)
    });
    if let Some(f) = touch_force {
        state.current_pressure = f.clamp(0.05, 1.0);
    } else if touch_ended || mouse_pressed {
        state.current_pressure = 1.0;
    }
}

fn is_alt_eyedropper_tool(tool: ToolKind) -> bool {
    matches!(
        tool,
        ToolKind::Brush
            | ToolKind::Pixel
            | ToolKind::Eraser
            | ToolKind::Fill
            | ToolKind::Gradient
            | ToolKind::Line
            | ToolKind::Curve
            | ToolKind::Rect
            | ToolKind::Ellipse
            | ToolKind::Polygon
            | ToolKind::Text
    )
}

fn effective_brush_radius(state: &AppState) -> f64 {
    let p = if state.pressure_size {
        state.current_pressure.clamp(0.05, 1.0) as f64
    } else {
        1.0
    };
    (state.brush_size * 0.5 * p).max(0.5)
}

fn effective_opacity_scale(state: &AppState, tool: ToolKind) -> f64 {
    let base = if tool == ToolKind::Eraser {
        state.eraser_opacity
    } else {
        state.brush_opacity
    }
    .clamp(0.01, 1.0) as f64;
    let p = if state.pressure_opacity {
        state.current_pressure.clamp(0.05, 1.0) as f64
    } else {
        1.0
    };
    (base * p).clamp(0.01, 1.0)
}

fn scale_color_alpha(color: [u8; 4], scale: f64) -> [u8; 4] {
    [
        color[0],
        color[1],
        color[2],
        ((color[3] as f64) * scale.clamp(0.0, 1.0))
            .round()
            .clamp(0.0, 255.0) as u8,
    ]
}

fn paint_brush_size_preview(
    ctx: &egui::Context,
    state: &AppState,
    viewport: Rect,
    tool: ToolKind,
    screen_pos: Pos2,
) {
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("wooly_brush_preview"),
    )).with_clip_rect(viewport);
    if tool == ToolKind::Brush || (tool == ToolKind::Eraser && !state.eraser_pixel_mode) {
        let r = (state.brush_size * 0.5 * state.zoom).max(1.0) as f32;
        painter.circle_stroke(screen_pos, r, Stroke::new(1.5, Color32::from_black_alpha(190)));
        painter.circle_stroke(screen_pos, r, Stroke::new(1.0, Color32::from_white_alpha(230)));
    } else if tool == ToolKind::Pixel || (tool == ToolKind::Eraser && state.eraser_pixel_mode) {
        let doc = screen_to_doc(state, viewport, screen_pos);
        let s = (state.brush_size.floor() as i32).max(1);
        let ax = doc.0.floor() as i32;
        let ay = doc.1.floor() as i32;
        let x0 = ax - (s - 1) / 2;
        let y0 = ay - (s - 1) / 2;
        let min = doc_to_screen(state, viewport, x0 as f64, y0 as f64);
        let max = doc_to_screen(state, viewport, (x0 + s) as f64, (y0 + s) as f64);
        let rect = Rect::from_min_max(min, max);
        painter.rect_stroke(
            rect,
            0.0,
            Stroke::new(1.5, Color32::from_black_alpha(190)),
            StrokeKind::Outside,
        );
        painter.rect_stroke(
            rect,
            0.0,
            Stroke::new(1.0, Color32::from_white_alpha(230)),
            StrokeKind::Inside,
        );
    }
}

fn paint_lasso_preview(painter: &egui::Painter, state: &AppState, viewport: Rect) {
    let pts = &state.lasso_points;
    if pts.len() < 2 {
        return;
    }
    for pair in pts.windows(2) {
        let a = doc_to_screen(state, viewport, pair[0].0, pair[0].1);
        let b = doc_to_screen(state, viewport, pair[1].0, pair[1].1);
        paint_dashed_segment(painter, a, b);
    }
    let last = doc_to_screen(state, viewport, pts[pts.len() - 1].0, pts[pts.len() - 1].1);
    let first = doc_to_screen(state, viewport, pts[0].0, pts[0].1);
    paint_dashed_segment(painter, last, first);
}

fn paint_curve_preview(
    painter: &egui::Painter,
    state: &AppState,
    viewport: Rect,
    curve: &CurveDraft,
) {
    let steps = 48usize;
    let mut pts = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let t = i as f64 / steps as f64;
        let mt = 1.0 - t;
        let x = mt * mt * curve.start.0 + 2.0 * mt * t * curve.control.0 + t * t * curve.end.0;
        let y = mt * mt * curve.start.1 + 2.0 * mt * t * curve.control.1 + t * t * curve.end.1;
        pts.push(doc_to_screen(state, viewport, x, y));
    }
    let width = (state.brush_size * state.zoom).max(1.0) as f32;
    painter.add(Shape::line(pts, Stroke::new(width, rgba_to_color32(curve.color))));
    if curve.stage == CurveStage::AdjustingControl {
        let s0 = doc_to_screen(state, viewport, curve.start.0, curve.start.1);
        let s1 = doc_to_screen(state, viewport, curve.end.0, curve.end.1);
        let sc = doc_to_screen(state, viewport, curve.control.0, curve.control.1);
        paint_dashed_segment(painter, s0, sc);
        paint_dashed_segment(painter, sc, s1);
        painter.circle_filled(sc, 5.0, Color32::WHITE);
        painter.circle_stroke(sc, 5.0, Stroke::new(1.5, Color32::BLACK));
    }
}

fn paint_polygon_preview(
    painter: &egui::Painter,
    state: &AppState,
    viewport: Rect,
    poly: &PolygonDraft,
    theme: &ThemeColors,
) {
    if poly.points.is_empty() {
        return;
    }
    let width = (state.brush_size * state.zoom).max(1.0) as f32;
    let col = rgba_to_color32(poly.color);
    for pair in poly.points.windows(2) {
        let a = doc_to_screen(state, viewport, pair[0].0, pair[0].1);
        let b = doc_to_screen(state, viewport, pair[1].0, pair[1].1);
        painter.line_segment([a, b], Stroke::new(width, col));
    }
    if let Some(hover) = poly.hover {
        let last = poly.points[poly.points.len() - 1];
        paint_dashed_segment(
            painter,
            doc_to_screen(state, viewport, last.0, last.1),
            doc_to_screen(state, viewport, hover.0, hover.1),
        );
        if poly.points.len() >= 3 {
            let first = poly.points[0];
            paint_dashed_segment(
                painter,
                doc_to_screen(state, viewport, hover.0, hover.1),
                doc_to_screen(state, viewport, first.0, first.1),
            );
        }
    }
    for (i, &(x, y)) in poly.points.iter().enumerate() {
        let p = doc_to_screen(state, viewport, x, y);
        let fill = if i == 0 && poly.points.len() >= 3 {
            theme.accent
        } else {
            Color32::WHITE
        };
        painter.circle_filled(p, 4.0, fill);
        painter.circle_stroke(p, 4.0, Stroke::new(1.0, Color32::BLACK));
    }
}

fn paint_text_preview(
    painter: &egui::Painter,
    state: &AppState,
    viewport: Rect,
    draft: &TextDraft,
    tex_info: Option<&(u64, egui::TextureHandle, i32, i32)>,
    theme: &ThemeColors,
) {
    let (w, h) = if let Some((_, tex, tw, th)) = tex_info {
        let min = doc_to_screen(state, viewport, draft.x, draft.y);
        let max = doc_to_screen(state, viewport, draft.x + *tw as f64, draft.y + *th as f64);
        painter.image(
            tex.id(),
            Rect::from_min_max(min, max),
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        (*tw as f64, *th as f64)
    } else {
        (40.0, 24.0)
    };
    let rect = Rect::from_min_max(
        doc_to_screen(state, viewport, draft.x, draft.y),
        doc_to_screen(state, viewport, draft.x + w, draft.y + h),
    );
    painter.rect_stroke(rect, 0.0, Stroke::new(1.0, theme.accent), StrokeKind::Outside);
}

fn paint_crop_overlay(
    painter: &egui::Painter,
    state: &AppState,
    viewport: Rect,
    crop: &CropDraft,
    theme: &ThemeColors,
) {
    let doc_rect = snap_screen_rect(doc_screen_rect(state, viewport));
    let crop_rect = Rect::from_min_max(
        doc_to_screen(state, viewport, crop.x as f64, crop.y as f64),
        doc_to_screen(
            state,
            viewport,
            (crop.x + crop.w) as f64,
            (crop.y + crop.h) as f64,
        ),
    );
    let scrim = Color32::from_black_alpha(140);
    // Top, bottom, left, right dimmed regions around crop rect
    let top = Rect::from_min_max(doc_rect.min, Pos2::new(doc_rect.right(), crop_rect.top()));
    let bottom = Rect::from_min_max(Pos2::new(doc_rect.left(), crop_rect.bottom()), doc_rect.max);
    let left = Rect::from_min_max(
        Pos2::new(doc_rect.left(), crop_rect.top()),
        Pos2::new(crop_rect.left(), crop_rect.bottom()),
    );
    let right = Rect::from_min_max(
        Pos2::new(crop_rect.right(), crop_rect.top()),
        Pos2::new(doc_rect.right(), crop_rect.bottom()),
    );
    for r in [top, bottom, left, right] {
        if r.is_positive() {
            painter.rect_filled(r, 0.0, scrim);
        }
    }
    painter.rect_stroke(crop_rect, 0.0, Stroke::new(1.5, Color32::WHITE), StrokeKind::Inside);
    let third_stroke = Stroke::new(1.0, Color32::from_white_alpha(80));
    for i in 1..3 {
        let tx = crop_rect.left() + crop_rect.width() * i as f32 / 3.0;
        let ty = crop_rect.top() + crop_rect.height() * i as f32 / 3.0;
        painter.vline(tx, crop_rect.y_range(), third_stroke);
        painter.hline(crop_rect.x_range(), ty, third_stroke);
    }
    let hs = 7.0;
    let pts = [
        crop_rect.left_top(),
        crop_rect.center_top(),
        crop_rect.right_top(),
        crop_rect.right_center(),
        crop_rect.right_bottom(),
        crop_rect.center_bottom(),
        crop_rect.left_bottom(),
        crop_rect.left_center(),
    ];
    for p in pts {
        let r = Rect::from_center_size(p, Vec2::splat(hs));
        painter.rect_filled(r, 0.0, theme.accent);
        painter.rect_stroke(r, 0.0, Stroke::new(1.0, Color32::WHITE), StrokeKind::Outside);
    }
}

fn text_preview_hash(text: &str, style: &crate::text::TextStyle, color: [u8; 4]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    style.font_name.hash(&mut h);
    style.size_px.to_bits().hash(&mut h);
    style.bold.hash(&mut h);
    style.anti_alias.hash(&mut h);
    (style.align as u8).hash(&mut h);
    color.hash(&mut h);
    h.finish()
}

fn stamp_brush_point(state: &mut AppState, tool: ToolKind, x: f64, y: f64) -> Option<(i32, i32, i32, i32)> {
    let color = paint_color_for_tool(state, tool);
    let eraser = tool == ToolKind::Eraser;
    let pixel_mode = tool == ToolKind::Pixel || (eraser && state.eraser_pixel_mode);
    let size = state.brush_size;
    let hardness = state.brush_hardness;
    let radius = effective_brush_radius(state);
    let opacity_scale = effective_opacity_scale(state, tool);
    let dirty = {
        let clip = &state.stroke_paint_clip;
        let layer = state.doc.active_layer_mut()?;
        let alpha_lock = layer.alpha_lock;
        if pixel_mode {
            let scaled = scale_color_alpha(color, opacity_scale);
            stamp_square_ex(layer, x, y, size, scaled, eraser, alpha_lock, clip.as_ref())
        } else {
            stamp_circle_ex(
                layer,
                x,
                y,
                radius,
                hardness,
                color,
                eraser,
                opacity_scale,
                alpha_lock,
                clip.as_ref(),
                &mut state.brush_stamp_cache,
            )
        }
    };
    if let Some(rect) = dirty {
        state.add_stroke_dirty_rect(Some(rect));
    }
    dirty
}

fn stroke_brush_line(
    state: &mut AppState,
    tool: ToolKind,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
) {
    let color = paint_color_for_tool(state, tool);
    let eraser = tool == ToolKind::Eraser;
    let pixel_mode = tool == ToolKind::Pixel || (eraser && state.eraser_pixel_mode);
    let size = state.brush_size;
    let hardness = state.brush_hardness;
    let radius = effective_brush_radius(state);
    let opacity_scale = effective_opacity_scale(state, tool);
    let dirty = {
        let clip = &state.stroke_paint_clip;
        let layer = match state.doc.active_layer_mut() {
            Some(l) => l,
            None => return,
        };
        let alpha_lock = layer.alpha_lock;
        if pixel_mode {
            let scaled = scale_color_alpha(color, opacity_scale);
            stroke_line_square_ex(
                layer,
                x0,
                y0,
                x1,
                y1,
                size,
                scaled,
                eraser,
                alpha_lock,
                clip.as_ref(),
            )
        } else {
            stroke_line_spaced_ex(
                layer,
                x0,
                y0,
                x1,
                y1,
                radius,
                hardness,
                color,
                eraser,
                opacity_scale,
                opacity_scale,
                None,
                alpha_lock,
                clip.as_ref(),
                &mut state.stroke_next_dab_distance,
                &mut state.brush_stamp_cache,
            )
        }
    };
    if let Some(rect) = dirty {
        state.add_stroke_dirty_rect(Some(rect));
    }
}

fn begin_paint_stroke(state: &mut AppState, outcome: &mut CanvasOutcome) {
    if layer_hidden_or_transparent(state) {
        outcome.hidden_layer_paint_warning = true;
    }
    state.begin_stroke_undo();
    state.stroke_paint_clip = state.selection.clone();
    state.brush_stroke_in_progress = true;
    state.stroke_next_dab_distance = 0.0;
    state.stroke_smooth_prev_doc = None;
    state.stroke_smooth_started = false;
}

fn resolve_selection_op(
    base: SelectionOp,
    has_selection: bool,
    shift: bool,
    alt: bool,
) -> (SelectionOp, bool) {
    if !has_selection {
        return (base, false);
    }
    if shift && alt {
        (SelectionOp::Intersect, true)
    } else if shift && base == SelectionOp::Replace {
        (SelectionOp::Add, true)
    } else if alt {
        (SelectionOp::Subtract, false)
    } else {
        (base, false)
    }
}

#[cfg(test)]
fn dispatch_press(
    state: &mut AppState,
    tool: ToolKind,
    doc: (f64, f64),
    shift: bool,
    outcome: &mut CanvasOutcome,
) {
    let mut bbox_cache = None;
    dispatch_press_with_alt(state, tool, doc, shift, false, &mut bbox_cache, outcome);
}

fn dispatch_press_with_alt(
    state: &mut AppState,
    tool: ToolKind,
    doc: (f64, f64),
    shift: bool,
    alt: bool,
    bbox_cache: &mut Option<ContentBboxCache>,
    outcome: &mut CanvasOutcome,
) {
    if state.active_layer_locked() && is_pixel_mutating_tool(tool) {
        outcome.locked_layer_warning = true;
        return;
    }
    match tool {
        ToolKind::Brush | ToolKind::Eraser | ToolKind::Pixel => {
            begin_paint_stroke(state, outcome);
            if shift {
                if let Some((lx, ly)) = state.last_doc_pos {
                    stamp_brush_point(state, tool, lx, ly);
                    stroke_brush_line(state, tool, lx, ly, doc.0, doc.1);
                } else {
                    stamp_brush_point(state, tool, doc.0, doc.1);
                }
            } else {
                stamp_brush_point(state, tool, doc.0, doc.1);
            }
            state.last_doc_pos = Some(doc);
            if tool != ToolKind::Eraser {
                push_recent_color(state, state.active_paint_color(), outcome);
            }
        }
        ToolKind::Eyedropper => sample_eyedropper(state, doc, outcome),
        ToolKind::Fill => apply_fill(state, doc, outcome),
        ToolKind::Gradient | ToolKind::Line | ToolKind::Rect | ToolKind::Ellipse => {
            if layer_hidden_or_transparent(state) {
                outcome.hidden_layer_paint_warning = true;
            }
            state.drag_start_doc = Some(doc);
            state.shape_drag_preview = Some((tool, doc.0, doc.1, doc.0, doc.1));
        }
        ToolKind::Curve => press_curve(state, doc, outcome),
        ToolKind::Polygon => press_polygon(state, doc, false, outcome),
        ToolKind::Text => press_text(state, doc, outcome),
        ToolKind::SelectRect | ToolKind::SelectEllipse => {
            let (op, used_shift) =
                resolve_selection_op(state.selection_op, state.selection.is_some(), shift, alt);
            state.active_selection_op = Some(op);
            state.selection_shift_used_for_op = used_shift;
            state.drag_start_doc = Some(doc);
            if tool == ToolKind::SelectEllipse {
                state.shape_drag_preview = Some((tool, doc.0, doc.1, doc.0, doc.1));
            }
        }
        ToolKind::SelectLasso => {
            let (op, used_shift) =
                resolve_selection_op(state.selection_op, state.selection.is_some(), shift, alt);
            state.active_selection_op = Some(op);
            state.selection_shift_used_for_op = used_shift;
            state.lasso_points.clear();
            state.lasso_points.push(doc);
        }
        ToolKind::MagicSelect => {
            let (op, _) =
                resolve_selection_op(state.selection_op, state.selection.is_some(), shift, alt);
            if (state.doc.width as u64).saturating_mul(state.doc.height as u64)
                > MAGIC_SELECT_ASYNC_PIXELS
            {
                if in_doc_bounds(state, doc.0, doc.1) {
                    outcome.pending_magic_select =
                        Some((doc.0.floor() as u32, doc.1.floor() as u32, op));
                }
            } else {
                apply_magic_select_with_op(state, doc, op);
            }
        }
        ToolKind::Crop => press_crop(state, doc),
        ToolKind::Move => press_move(state, doc, bbox_cache),
        ToolKind::Hand => {}
    }
}

fn dispatch_drag(
    state: &mut AppState,
    tool: ToolKind,
    doc: (f64, f64),
    shift: bool,
    outcome: &mut CanvasOutcome,
) {
    if state.active_layer_locked() && is_pixel_mutating_tool(tool) {
        outcome.locked_layer_warning = true;
        return;
    }
    match tool {
        ToolKind::Brush => drag_brush(state, tool, doc),
        ToolKind::Eraser if !state.eraser_pixel_mode => drag_brush(state, tool, doc),
        ToolKind::Pixel | ToolKind::Eraser => drag_pixel_ex(state, tool, doc),
        ToolKind::Eyedropper => sample_eyedropper(state, doc, outcome),
        ToolKind::Gradient | ToolKind::Line | ToolKind::Rect | ToolKind::Ellipse | ToolKind::SelectEllipse => {
            if let Some((x0, y0)) = state.drag_start_doc {
                let (x1, y1) = constrain_shape(tool, x0, y0, doc.0, doc.1, shift);
                state.shape_drag_preview = Some((tool, x0, y0, x1, y1));
            }
        }
        ToolKind::Curve => drag_curve(state, doc, shift),
        ToolKind::Text => {
            if let Some(d) = state.text_draft.as_mut() {
                if let Some((ox, oy)) = d.dragging {
                    d.x = (doc.0 - ox).floor();
                    d.y = (doc.1 - oy).floor();
                }
            }
        }
        ToolKind::SelectRect => {
            let op = state.active_selection_op.unwrap_or(state.selection_op);
            if op == SelectionOp::Replace {
                if let Some((x0, y0)) = state.drag_start_doc {
                    let (x1, y1) = if shift {
                        constrain_square(x0, y0, doc.0, doc.1)
                    } else {
                        (doc.0, doc.1)
                    };
                    if let Some(rect) = clip_selection_rect(state, x0, y0, x1, y1) {
                        state.selection = Some(Selection::Rect(rect.0, rect.1, rect.2, rect.3));
                    }
                }
            } else if let Some((x0, y0)) = state.drag_start_doc {
                let (x1, y1) = if shift {
                    constrain_square(x0, y0, doc.0, doc.1)
                } else {
                    (doc.0, doc.1)
                };
                state.shape_drag_preview = Some((ToolKind::SelectRect, x0, y0, x1, y1));
            }
        }
        ToolKind::SelectLasso => push_lasso_point(state, doc),
        ToolKind::Crop => drag_crop(state, doc),
        ToolKind::Move => drag_move(state, doc, shift),
        _ => {}
    }
}

fn dispatch_release(
    state: &mut AppState,
    tool: ToolKind,
    doc: (f64, f64),
    shift: bool,
    outcome: &mut CanvasOutcome,
) {
    if state.active_layer_locked() && is_pixel_mutating_tool(tool) {
        outcome.locked_layer_warning = true;
        state.brush_stroke_in_progress = false;
        state.drag_start_doc = None;
        state.shape_drag_preview = None;
        return;
    }
    match tool {
        ToolKind::Brush | ToolKind::Eraser | ToolKind::Pixel => {
            let pixel_mode =
                tool == ToolKind::Pixel || (tool == ToolKind::Eraser && state.eraser_pixel_mode);
            if let Some((lx, ly)) = state.last_doc_pos {
                if pixel_mode {
                    if lx.floor() as i32 != doc.0.floor() as i32
                        || ly.floor() as i32 != doc.1.floor() as i32
                    {
                        stroke_brush_line(state, tool, lx, ly, doc.0, doc.1);
                    }
                } else if (doc.0 - lx).abs() > 1e-6 || (doc.1 - ly).abs() > 1e-6 {
                    stroke_brush_line(state, tool, lx, ly, doc.0, doc.1);
                    stamp_brush_point(state, tool, doc.0, doc.1);
                }
            }
            state.last_doc_pos = Some(doc);
            finish_brush_stroke(state);
        }
        ToolKind::Gradient => commit_gradient(state, doc, shift, outcome),
        ToolKind::Line | ToolKind::Rect | ToolKind::Ellipse => {
            commit_shape(state, tool, doc, shift, outcome);
        }
        ToolKind::Curve => release_curve(state),
        ToolKind::Text => {
            if let Some(d) = state.text_draft.as_mut() {
                d.dragging = None;
            }
        }
        ToolKind::SelectRect => {
            release_select_rect(state, doc, shift);
        }
        ToolKind::SelectEllipse => {
            release_select_ellipse(state, doc, shift);
        }
        ToolKind::SelectLasso => {
            release_select_lasso(state, doc);
        }
        ToolKind::Crop => {
            if let Some(d) = state.crop_draft.as_mut() {
                d.drag = None;
            }
        }
        ToolKind::Move => {
            state.floating_drag = None;
        }
        ToolKind::Eyedropper => sample_eyedropper(state, doc, outcome),
        _ => {}
    }
    state.drag_start_doc = None;
    state.shape_drag_preview = None;
}

fn is_pixel_mutating_tool(tool: ToolKind) -> bool {
    matches!(tool, ToolKind::Brush | ToolKind::Pixel | ToolKind::Eraser | ToolKind::Fill
        | ToolKind::Gradient | ToolKind::Line | ToolKind::Curve | ToolKind::Rect
        | ToolKind::Ellipse | ToolKind::Polygon | ToolKind::Text | ToolKind::Move)
}


fn drag_pixel_ex(state: &mut AppState, tool: ToolKind, doc: (f64, f64)) {
    let Some((lx, ly)) = state.last_doc_pos else {
        stamp_brush_point(state, tool, doc.0, doc.1);
        state.last_doc_pos = Some(doc);
        return;
    };
    // No 0.25 doc-distance drop: Bresenham must run whenever the cell changes, even at 32× zoom.
    if lx.floor() as i32 != doc.0.floor() as i32 || ly.floor() as i32 != doc.1.floor() as i32 {
        stroke_brush_line(state, tool, lx, ly, doc.0, doc.1);
        state.last_doc_pos = Some(doc);
    }
}

fn drag_brush(state: &mut AppState, tool: ToolKind, doc: (f64, f64)) {
    let Some((lx, ly)) = state.last_doc_pos else {
        stamp_brush_point(state, tool, doc.0, doc.1);
        state.last_doc_pos = Some(doc);
        return;
    };
    let dx = doc.0 - lx;
    let dy = doc.1 - ly;
    if dx * dx + dy * dy < 1e-8 {
        return;
    }
    let color = paint_color_for_tool(state, tool);
    let hardness = state.brush_hardness;
    let radius = effective_brush_radius(state);
    let opacity_scale = effective_opacity_scale(state, tool);
    let eraser = tool == ToolKind::Eraser;

    if !state.stroke_smooth_started {
        let mx = (lx + doc.0) * 0.5;
        let my = (ly + doc.1) * 0.5;
        let dirty = {
            let Some(layer) = state.doc.active_layer_mut() else {
                return;
            };
            let alpha_lock = layer.alpha_lock;
            stroke_line_spaced_ex(
                layer,
                lx,
                ly,
                mx,
                my,
                radius,
                hardness,
                color,
                eraser,
                opacity_scale,
                opacity_scale,
                None,
                alpha_lock,
                state.stroke_paint_clip.as_ref(),
                &mut state.stroke_next_dab_distance,
                &mut state.brush_stamp_cache,
            )
        };
        if let Some(rect) = dirty {
            state.add_stroke_dirty_rect(Some(rect));
        }
        state.stroke_smooth_started = true;
        state.stroke_smooth_prev_doc = Some(doc);
        state.last_doc_pos = Some((mx, my));
        return;
    }

    let prev_raw = state.stroke_smooth_prev_doc.unwrap_or((lx, ly));
    let sx = (prev_raw.0 + doc.0) * 0.5;
    let sy = (prev_raw.1 + doc.1) * 0.5;
    let dirty = {
        let Some(layer) = state.doc.active_layer_mut() else {
            return;
        };
        let alpha_lock = layer.alpha_lock;
        stroke_quadratic_spaced_ex(
            layer,
            lx,
            ly,
            prev_raw.0,
            prev_raw.1,
            sx,
            sy,
            radius,
            hardness,
            color,
            eraser,
            opacity_scale,
            opacity_scale,
            None,
            alpha_lock,
            state.stroke_paint_clip.as_ref(),
            &mut state.stroke_next_dab_distance,
            &mut state.brush_stamp_cache,
        )
    };
    if let Some(rect) = dirty {
        state.add_stroke_dirty_rect(Some(rect));
    }
    state.stroke_smooth_prev_doc = Some(doc);
    state.last_doc_pos = Some((sx, sy));
}

fn sample_eyedropper(state: &mut AppState, doc: (f64, f64), outcome: &mut CanvasOutcome) {
    let x = doc.0.floor() as i32;
    let y = doc.1.floor() as i32;
    // Bounds check BEFORE compositing.
    if x < 0 || y < 0 || x >= state.doc.width as i32 || y >= state.doc.height as i32 {
        return;
    }
    let straight = if state.eyedropper_sample_all_layers {
        ensure_composite_cache(state);
        sample_composite_premul(
            &state.composite_cache_premul,
            state.doc.width,
            state.doc.height,
            x,
            y,
        )
    } else {
        state.doc.active_layer_ref().map(|layer| {
            let p = layer.pixel_premul(x as u32, y as u32);
            if p[3] == 0 {
                [0, 0, 0, 0]
            } else if p[3] == 255 {
                p
            } else {
                let a = p[3] as u32;
                [
                    ((p[0] as u32 * 255 + a / 2) / a).min(255) as u8,
                    ((p[1] as u32 * 255 + a / 2) / a).min(255) as u8,
                    ((p[2] as u32 * 255 + a / 2) / a).min(255) as u8,
                    p[3],
                ]
            }
        })
    };
    let Some(straight) = straight else {
        return;
    };
    if state.pointer_drag_button == 3 {
        state.bg = straight;
        state.picker_target = ColorSlot::Right;
        outcome.color_picked = Some(ColorSlot::Right);
    } else {
        state.fg = straight;
        state.picker_target = ColorSlot::Left;
        outcome.color_picked = Some(ColorSlot::Left);
        push_recent_color(state, straight, outcome);
    }
}

fn ensure_composite_cache(state: &mut AppState) {
    let w = state.doc.width;
    let h = state.doc.height;
    let expected = (w * h * 4) as usize;
    if state.composite_cache_premul.len() != expected
        || state.composite_cache_at_revision != state.document_visual_revision
    {
        crate::state::prepare_render_buffer(&mut state.composite_cache_premul, expected);
        let cached = state.below_cache_valid();
        let (active, below) = if cached && state.below_cache_has_content {
            (state.doc.active_layer, Some(state.below_cache_buf.as_slice()))
        } else if cached {
            (state.doc.active_layer, None)
        } else {
            (0, None)
        };
        composite_layers_from_below_into(
            &mut state.composite_cache_premul,
            w,
            h,
            &state.doc.layers,
            active,
            below,
        );
        state.composite_cache_at_revision = state.document_visual_revision;
    }
}

fn apply_fill(state: &mut AppState, doc: (f64, f64), outcome: &mut CanvasOutcome) {
    if !in_doc_bounds(state, doc.0, doc.1) {
        return;
    }
    if let Some(sel) = state.selection.as_ref() {
        if !sel.contains_point(doc.0, doc.1) {
            return;
        }
    }
    if layer_hidden_or_transparent(state) {
        outcome.hidden_layer_paint_warning = true;
    }
    let x = doc.0.floor() as u32;
    let y = doc.1.floor() as u32;
    let color = state.active_paint_color();
    let premul = straight_rgba_to_premul(color);
    let tol = state.fill_tolerance;
    let contiguous = state.fill_contiguous;
    let sample_all = state.fill_sample_all_layers;
    if sample_all {
        ensure_composite_cache(state);
    }
    if state.doc.active_layer_ref().is_none() {
        return;
    }
    state.begin_stroke_undo();
    {
        let AppState {
            doc,
            composite_cache_premul,
            fill_scratch,
            selection,
            ..
        } = state;
        let Some(layer) = doc.active_layer_mut() else {
            return;
        };
        let alpha_lock = layer.alpha_lock;
        let sample = sample_all.then_some(composite_cache_premul.as_slice());
        flood_fill_with_options(
            layer,
            (x, y),
            premul,
            tol,
            contiguous,
            sample,
            selection.as_ref(),
            alpha_lock,
            fill_scratch,
        );
    }
    if state.commit_stroke_undo() {
        push_recent_color(state, color, outcome);
    }
}

#[cfg(test)]
fn apply_magic_select(state: &mut AppState, doc: (f64, f64)) {
    apply_magic_select_with_op(state, doc, state.selection_op);
}

fn apply_magic_select_with_op(state: &mut AppState, doc: (f64, f64), op: SelectionOp) {
    if !in_doc_bounds(state, doc.0, doc.1) {
        return;
    }
    let x = doc.0.floor() as u32;
    let y = doc.1.floor() as u32;
    let contiguous = state.fill_contiguous;
    let sample_all = state.fill_sample_all_layers;
    if sample_all {
        ensure_composite_cache(state);
    }
    let Some(layer) = state.doc.active_layer_ref() else {
        return;
    };
    let seed_color = if state.fill_tolerance > 0 {
        if sample_all {
            let comp = &state.composite_cache_premul;
            let i = ((y * state.doc.width + x) * 4) as usize;
            Some([comp[i], comp[i + 1], comp[i + 2], comp[i + 3]])
        } else {
            Some(layer.pixel_premul(x, y))
        }
    } else {
        None
    };
    let (mask, bbox) = flood_select_with_options(
        layer,
        x,
        y,
        state.fill_tolerance,
        contiguous,
        sample_all.then_some(state.composite_cache_premul.as_slice()),
    );
    if bbox.is_none() {
        if op == SelectionOp::Replace {
            state.selection = None;
        }
        return;
    }
    let outline = region_mask_outline_segments(&mask, state.doc.width, state.doc.height);
    let incoming = Selection::Region {
        width: state.doc.width,
        height: state.doc.height,
        mask: mask.into(),
        tight_bbox: bbox,
        outline_segments: outline.into(),
        seed_color,
    };
    if op == SelectionOp::Replace || state.selection.is_none() {
        state.selection = Some(incoming);
    } else {
        state.selection = Selection::combine(
            state.selection.as_ref(),
            incoming,
            op,
            state.doc.width,
            state.doc.height,
        );
    }
}

fn constrain_shape(tool: ToolKind, x0: f64, y0: f64, x1: f64, y1: f64, shift: bool) -> (f64, f64) {
    if !shift {
        return (x1, y1);
    }
    match tool {
        ToolKind::Line | ToolKind::Gradient => constrain_line_15(x0, y0, x1, y1),
        ToolKind::Rect | ToolKind::Ellipse | ToolKind::SelectRect | ToolKind::SelectEllipse => {
            constrain_square(x0, y0, x1, y1)
        }
        _ => (x1, y1),
    }
}

fn constrain_line_15(x0: f64, y0: f64, x1: f64, y1: f64) -> (f64, f64) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1e-9 {
        return (x1, y1);
    }
    let step = std::f64::consts::PI / 12.0;
    let ang = dy.atan2(dx);
    let snapped = (ang / step).round() * step;
    (x0 + len * snapped.cos(), y0 + len * snapped.sin())
}

fn constrain_square(x0: f64, y0: f64, x1: f64, y1: f64) -> (f64, f64) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let s = dx.abs().max(dy.abs());
    let sx = if dx < 0.0 { -1.0 } else { 1.0 };
    let sy = if dy < 0.0 { -1.0 } else { 1.0 };
    (x0 + s * sx, y0 + s * sy)
}

fn commit_shape(
    state: &mut AppState,
    tool: ToolKind,
    doc: (f64, f64),
    shift: bool,
    outcome: &mut CanvasOutcome,
) {
    let Some((x0, y0)) = state.drag_start_doc else {
        return;
    };
    let (x1, y1) = constrain_shape(tool, x0, y0, doc.0, doc.1, shift);
    let outline_color = state.active_paint_color();
    let fill_color = match state.shape_fill_mode {
        ShapeFillMode::Fill => outline_color,
        ShapeFillMode::FillAndOutline => {
            if state.pointer_drag_button == 3 {
                state.fg
            } else {
                state.bg
            }
        }
        ShapeFillMode::Outline => outline_color,
    };
    let radius = brush_radius(state);
    let hardness = state.brush_hardness;
    let fill_mode = state.shape_fill_mode;
    let aa = state.shape_anti_alias;
    state.begin_stroke_undo();
    let dirty = {
        let clip = &state.selection;
        let Some(layer) = state.doc.active_layer_mut() else {
            state.undo_snapshot = None;
            return;
        };
        let alpha_lock = layer.alpha_lock;
        match tool {
            ToolKind::Line => draw_line_styled(
                layer,
                x0,
                y0,
                x1,
                y1,
                radius,
                hardness,
                outline_color,
                aa,
                clip.as_ref(),
                alpha_lock,
                &mut state.brush_stamp_cache,
            ),
            ToolKind::Rect => draw_rect_styled(
                layer,
                x0,
                y0,
                x1,
                y1,
                radius,
                hardness,
                outline_color,
                fill_color,
                fill_mode,
                aa,
                clip.as_ref(),
                alpha_lock,
                &mut state.brush_stamp_cache,
            ),
            ToolKind::Ellipse => draw_ellipse_styled(
                layer,
                x0,
                y0,
                x1,
                y1,
                radius,
                hardness,
                outline_color,
                fill_color,
                fill_mode,
                aa,
                clip.as_ref(),
                alpha_lock,
                &mut state.brush_stamp_cache,
            ),
            _ => None,
        }
    };
    if dirty.is_some() {
        if state.commit_stroke_undo() {
            push_recent_color(state, outline_color, outcome);
        }
    } else {
        state.undo_snapshot = None;
    }
}

fn commit_gradient(
    state: &mut AppState,
    doc: (f64, f64),
    shift: bool,
    outcome: &mut CanvasOutcome,
) {
    let Some((x0, y0)) = state.drag_start_doc else {
        return;
    };
    let (x1, y1) = constrain_shape(ToolKind::Gradient, x0, y0, doc.0, doc.1, shift);
    let color0 = state.active_paint_color();
    let secondary = if state.pointer_drag_button == 3 {
        state.fg
    } else {
        state.bg
    };
    let color1 = match state.gradient_mode {
        GradientColorMode::FgToBg => secondary,
        GradientColorMode::FgToTransparent => [color0[0], color0[1], color0[2], 0],
    };
    let kind = state.gradient_kind;
    state.begin_stroke_undo();
    let dirty = {
        let clip = &state.selection;
        let Some(layer) = state.doc.active_layer_mut() else {
            state.undo_snapshot = None;
            return;
        };
        draw_gradient(
            layer,
            x0,
            y0,
            x1,
            y1,
            kind,
            color0,
            color1,
            clip.as_ref(),
            layer.alpha_lock,
        )
    };
    if dirty.is_some() {
        if state.commit_stroke_undo() {
            push_recent_color(state, color0, outcome);
        }
    } else {
        state.undo_snapshot = None;
    }
}

fn press_curve(state: &mut AppState, doc: (f64, f64), outcome: &mut CanvasOutcome) {
    if layer_hidden_or_transparent(state) {
        outcome.hidden_layer_paint_warning = true;
    }
    if let Some(d) = state.curve_draft.as_mut() {
        if d.stage == CurveStage::AdjustingControl {
            let dist = ((doc.0 - d.control.0).powi(2) + (doc.1 - d.control.1).powi(2)).sqrt()
                * state.zoom;
            if dist <= 18.0 {
                d.dragging_control = true;
                d.control = doc;
            } else {
                CanvasViewState::commit_curve_draft(state);
            }
            return;
        }
    }
    let color = state.active_paint_color();
    state.curve_draft = Some(CurveDraft {
        start: doc,
        end: doc,
        control: doc,
        stage: CurveStage::DraggingEndpoints,
        dragging_control: false,
        color,
    });
}

fn drag_curve(state: &mut AppState, doc: (f64, f64), shift: bool) {
    let Some(d) = state.curve_draft.as_mut() else {
        return;
    };
    match d.stage {
        CurveStage::DraggingEndpoints => {
            let (ex, ey) = if shift {
                constrain_line_15(d.start.0, d.start.1, doc.0, doc.1)
            } else {
                doc
            };
            d.end = (ex, ey);
            d.control = ((d.start.0 + ex) * 0.5, (d.start.1 + ey) * 0.5);
        }
        CurveStage::AdjustingControl => {
            if d.dragging_control {
                d.control = doc;
            }
        }
    }
}

fn release_curve(state: &mut AppState) {
    let Some(d) = state.curve_draft.as_mut() else {
        return;
    };
    if d.stage == CurveStage::DraggingEndpoints {
        let len = ((d.end.0 - d.start.0).powi(2) + (d.end.1 - d.start.1).powi(2)).sqrt();
        if len < 0.5 {
            state.curve_draft = None;
        } else {
            d.stage = CurveStage::AdjustingControl;
        }
    } else {
        d.dragging_control = false;
    }
}

fn press_polygon(
    state: &mut AppState,
    doc: (f64, f64),
    double_clicked: bool,
    outcome: &mut CanvasOutcome,
) {
    if state.active_layer_locked() {
        outcome.locked_layer_warning = true;
        return;
    }
    if layer_hidden_or_transparent(state) {
        outcome.hidden_layer_paint_warning = true;
    }
    if let Some(d) = state.polygon_draft.as_mut() {
        if double_clicked && d.points.len() >= 3 {
            CanvasViewState::commit_polygon_draft(state);
            return;
        }
        if d.points.len() >= 3 {
            let first = d.points[0];
            let dist = ((doc.0 - first.0).powi(2) + (doc.1 - first.1).powi(2)).sqrt() * state.zoom;
            if dist <= 10.0 {
                CanvasViewState::commit_polygon_draft(state);
                return;
            }
        }
        d.points.push(doc);
        d.hover = Some(doc);
        return;
    }
    state.polygon_draft = Some(PolygonDraft {
        points: vec![doc],
        hover: Some(doc),
        color: state.active_paint_color(),
    });
}

fn press_text(state: &mut AppState, doc: (f64, f64), outcome: &mut CanvasOutcome) {
    if layer_hidden_or_transparent(state) {
        outcome.hidden_layer_paint_warning = true;
    }
    if let Some(d) = state.text_draft.as_mut() {
        let (bw, bh) = if d.text.trim().is_empty() {
            (40.0, 24.0)
        } else {
            rasterize_text_to_premul(&d.text, &state.text_style, d.color)
                .map(|(w, h, _)| (w as f64, h as f64))
                .unwrap_or((40.0, 24.0))
        };
        if doc.0 >= d.x && doc.0 <= d.x + bw && doc.1 >= d.y && doc.1 <= d.y + bh {
            d.dragging = Some((doc.0 - d.x, doc.1 - d.y));
            return;
        }
        let had_text = !d.text.trim().is_empty();
        if had_text {
            CanvasViewState::commit_text_draft(state);
        } else {
            CanvasViewState::cancel_text_draft(state);
        }
        return;
    }
    state.text_draft = Some(TextDraft {
        x: doc.0.floor(),
        y: doc.1.floor(),
        text: String::new(),
        color: state.active_paint_color(),
        focus_requested: true,
        dragging: None,
    });
}

fn press_crop(state: &mut AppState, doc: (f64, f64)) {
    let hit_r = floating::floating_handle_radius_doc(state.zoom);
    if let Some(d) = state.crop_draft.as_mut() {
        let x0 = d.x as f64;
        let y0 = d.y as f64;
        let x1 = (d.x + d.w) as f64;
        let y1 = (d.y + d.h) as f64;
        let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
        for (i, &(cx, cy)) in corners.iter().enumerate() {
            if ((doc.0 - cx).powi(2) + (doc.1 - cy).powi(2)).sqrt() <= hit_r {
                let opp = corners[(i + 2) % 4];
                d.drag = Some(CropDrag::ResizeCorner { anchor: opp });
                return;
            }
        }
        if (doc.1 - y0).abs() <= hit_r && doc.0 >= x0 && doc.0 <= x1 {
            d.drag = Some(CropDrag::ResizeEdge {
                edge: 0,
                anchor: (x0, y1),
            });
            return;
        }
        if (doc.0 - x1).abs() <= hit_r && doc.1 >= y0 && doc.1 <= y1 {
            d.drag = Some(CropDrag::ResizeEdge {
                edge: 1,
                anchor: (x0, y0),
            });
            return;
        }
        if (doc.1 - y1).abs() <= hit_r && doc.0 >= x0 && doc.0 <= x1 {
            d.drag = Some(CropDrag::ResizeEdge {
                edge: 2,
                anchor: (x0, y0),
            });
            return;
        }
        if (doc.0 - x0).abs() <= hit_r && doc.1 >= y0 && doc.1 <= y1 {
            d.drag = Some(CropDrag::ResizeEdge {
                edge: 3,
                anchor: (x1, y0),
            });
            return;
        }
        if doc.0 >= x0 && doc.0 <= x1 && doc.1 >= y0 && doc.1 <= y1 {
            d.drag = Some(CropDrag::Moving {
                grab_off_x: doc.0 - x0,
                grab_off_y: doc.1 - y0,
            });
            return;
        }
    }
    let sx = doc.0.floor().clamp(0.0, state.doc.width.saturating_sub(1) as f64) as i32;
    let sy = doc.1.floor().clamp(0.0, state.doc.height.saturating_sub(1) as f64) as i32;
    state.crop_draft = Some(CropDraft {
        x: sx,
        y: sy,
        w: 1,
        h: 1,
        drag: Some(CropDrag::Creating {
            start: (sx as f64, sy as f64),
        }),
    });
}

fn drag_crop(state: &mut AppState, doc: (f64, f64)) {
    let dw = state.doc.width as i32;
    let dh = state.doc.height as i32;
    let Some(d) = state.crop_draft.as_mut() else {
        return;
    };
    let Some(drag) = d.drag else {
        return;
    };
    let clamp_rect = |x0: f64, y0: f64, x1: f64, y1: f64| -> (i32, i32, i32, i32) {
        let min_x = x0.min(x1).floor().clamp(0.0, (dw - 1).max(0) as f64) as i32;
        let min_y = y0.min(y1).floor().clamp(0.0, (dh - 1).max(0) as f64) as i32;
        let max_x = x0.max(x1).ceil().clamp((min_x + 1) as f64, dw as f64) as i32;
        let max_y = y0.max(y1).ceil().clamp((min_y + 1) as f64, dh as f64) as i32;
        (min_x, min_y, (max_x - min_x).max(1), (max_y - min_y).max(1))
    };
    match drag {
        CropDrag::Creating { start } | CropDrag::ResizeCorner { anchor: start } => {
            let (x, y, w, h) = clamp_rect(start.0, start.1, doc.0, doc.1);
            d.x = x;
            d.y = y;
            d.w = w;
            d.h = h;
        }
        CropDrag::ResizeEdge { edge, anchor } => {
            let (x, y, w, h) = match edge {
                0 | 2 => clamp_rect(d.x as f64, anchor.1, (d.x + d.w) as f64, doc.1),
                _ => clamp_rect(anchor.0, d.y as f64, doc.0, (d.y + d.h) as f64),
            };
            d.x = x;
            d.y = y;
            d.w = w;
            d.h = h;
        }
        CropDrag::Moving {
            grab_off_x,
            grab_off_y,
        } => {
            let max_x = (dw - d.w).max(0);
            let max_y = (dh - d.h).max(0);
            d.x = (doc.0 - grab_off_x).round().clamp(0.0, max_x as f64) as i32;
            d.y = (doc.1 - grab_off_y).round().clamp(0.0, max_y as f64) as i32;
        }
    }
}

fn clip_selection_rect(
    state: &AppState,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
) -> Option<(i32, i32, i32, i32)> {
    let (x, y, w, h) = AppState::normalize_rect(x0, y0, x1, y1);
    clip_rect_to_doc(state.doc.width, state.doc.height, (x, y, w, h))
}

fn release_select_rect(state: &mut AppState, doc: (f64, f64), shift: bool) {
    let op = state.active_selection_op.unwrap_or(state.selection_op);
    let Some((x0, y0)) = state.drag_start_doc else {
        return;
    };
    let (x1, y1) = if shift {
        constrain_square(x0, y0, doc.0, doc.1)
    } else {
        (doc.0, doc.1)
    };
    let dist_screen = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt() * state.zoom;
    if dist_screen < SELECT_CLICK_PX {
        if op == SelectionOp::Replace {
            state.selection = None;
        }
        return;
    }
    let Some((x, y, w, h)) = clip_selection_rect(state, x0, y0, x1, y1) else {
        if op == SelectionOp::Replace {
            state.selection = None;
        }
        return;
    };
    let incoming = Selection::Rect(x, y, w, h);
    if op == SelectionOp::Replace {
        state.selection = Some(incoming);
    } else {
        state.selection = Selection::combine(
            state.selection.as_ref(),
            incoming,
            op,
            state.doc.width,
            state.doc.height,
        );
    }
}

fn release_select_ellipse(state: &mut AppState, doc: (f64, f64), shift: bool) {
    let op = state.active_selection_op.unwrap_or(state.selection_op);
    let Some((x0, y0)) = state.drag_start_doc else {
        return;
    };
    let (x1, y1) = if shift {
        constrain_square(x0, y0, doc.0, doc.1)
    } else {
        (doc.0, doc.1)
    };
    let dist_screen = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt() * state.zoom;
    if dist_screen < SELECT_CLICK_PX {
        if op == SelectionOp::Replace {
            state.selection = None;
        }
        return;
    }
    let Some(incoming) =
        Selection::from_ellipse(x0, y0, x1, y1, state.doc.width, state.doc.height)
    else {
        if op == SelectionOp::Replace {
            state.selection = None;
        }
        return;
    };
    state.selection = Selection::combine(
        state.selection.as_ref(),
        incoming,
        op,
        state.doc.width,
        state.doc.height,
    );
}

fn push_lasso_point(state: &mut AppState, doc: (f64, f64)) {
    let min_doc = (LASSO_MIN_SCREEN_PX / state.zoom.max(1e-6)).max(1e-6);
    let min_sq = min_doc * min_doc;
    let push = state.lasso_points.last().is_none_or(|&(lx, ly)| {
        let dx = doc.0 - lx;
        let dy = doc.1 - ly;
        dx * dx + dy * dy >= min_sq
    });
    if !push {
        return;
    }
    if state.lasso_points.len() >= MAX_LASSO_POINTS {
        decimate_lasso_points(&mut state.lasso_points);
    }
    state.lasso_points.push(doc);
}

fn decimate_lasso_points(points: &mut Vec<(f64, f64)>) {
    let mut decimated: Vec<(f64, f64)> = points.iter().step_by(2).copied().collect();
    if let Some(&last) = points.last() {
        if decimated.last() != Some(&last) {
            decimated.push(last);
        }
    }
    *points = decimated;
}

fn release_select_lasso(state: &mut AppState, doc: (f64, f64)) {
    push_lasso_point(state, doc);
    let op = state.active_selection_op.unwrap_or(state.selection_op);
    let mut points = std::mem::take(&mut state.lasso_points);
    while points.len() > MAX_LASSO_POINTS {
        decimate_lasso_points(&mut points);
    }
    if points.len() < 3 {
        if op == SelectionOp::Replace {
            state.selection = None;
        }
        return;
    }
    let Some(incoming) = Selection::from_polygon(&points, state.doc.width, state.doc.height) else {
        if op == SelectionOp::Replace {
            state.selection = None;
        }
        return;
    };
    state.selection = Selection::combine(
        state.selection.as_ref(),
        incoming,
        op,
        state.doc.width,
        state.doc.height,
    );
}

fn press_move(
    state: &mut AppState,
    doc: (f64, f64),
    bbox_cache: &mut Option<ContentBboxCache>,
) {
    if let Some(f) = state.floating.as_ref() {
        match float_press_at(doc.0, doc.1, state.zoom, f) {
            FloatPress::Body => {
                state.floating_drag = Some(FloatingDrag::Move {
                    grab_off_x: doc.0 - f.x,
                    grab_off_y: doc.1 - f.y,
                });
            }
            FloatPress::Corner(i) => {
                let opp = (i + 2) % 4;
                let fw = f.w.max(1) as f64;
                let fh = f.h.max(1) as f64;
                let m = floating_image_to_doc_matrix(f);
                let (lx, ly) = floating::corner_local(opp, fw, fh);
                let anchor = m.transform_point(lx, ly);
                state.floating_drag = Some(FloatingDrag::ResizeCorner {
                    dragged_corner: i,
                    anchor_doc: anchor,
                });
            }
            FloatPress::Edge(e) => {
                let fw = f.w.max(1) as f64;
                let fh = f.h.max(1) as f64;
                let m = floating_image_to_doc_matrix(f);
                let (lx, ly) = floating::edge_anchor_local_for_resize(e, fw, fh);
                let anchor = m.transform_point(lx, ly);
                state.floating_drag = Some(FloatingDrag::ResizeEdge {
                    edge: e,
                    anchor_doc: anchor,
                });
            }
            FloatPress::Rotate => {
                let c = floating_transform_center(f);
                let start = (doc.1 - c.1).atan2(doc.0 - c.0);
                state.floating_drag = Some(FloatingDrag::Rotate {
                    base_angle_deg: f.angle_deg,
                    start_pointer_rad: start,
                });
            }
            FloatPress::Outside => {
                CanvasViewState::commit_floating(state);
            }
        }
        return;
    }

    if let Some(sel) = state.selection.clone() {
        if !sel.contains_point(doc.0, doc.1) {
            return;
        }
        lift_selection(state, &sel, doc);
        return;
    }
    // No selection: lift the active layer's non-empty content bounding box.
    let key = (
        state.document_visual_revision,
        state.doc.active_layer,
        state.doc.width,
        state.doc.height,
    );
    let cached = bbox_cache.as_ref().and_then(|(rev, layer, w, h, bbox)| {
        ((*rev, *layer, *w, *h) == key).then_some(*bbox)
    });
    let bbox = match cached {
        Some(bbox) => bbox,
        None => {
            let bbox = state
                .doc
                .active_layer_ref()
                .and_then(layer_content_bbox);
            *bbox_cache = Some((key.0, key.1, key.2, key.3, bbox));
            bbox
        }
    };
    if let Some((bx, by, bw, bh)) = bbox {
        lift_selection(state, &Selection::Rect(bx, by, bw, bh), doc);
    }
}

fn lift_selection(state: &mut AppState, sel: &Selection, doc: (f64, f64)) {
    let layer_idx = state.doc.active_layer;
    match sel {
        Selection::Rect(x, y, w, h) => {
            if *w <= 0 || *h <= 0 {
                return;
            }
            let (before, data) = {
                let Some(layer) = state.doc.active_layer_ref() else {
                    return;
                };
                let data = copy_rect(layer, *x, *y, *w, *h);
                if data.chunks_exact(4).all(|px| px[3] == 0) {
                    return;
                }
                (layer.pixels.clone(), data)
            };
            if let Some(layer) = state.doc.active_layer_mut() {
                clear_rect(layer, *x, *y, *w, *h);
            }
            state.modified = true;
            state.bump_stack_revision();
            state.add_stroke_dirty_rect(Some((*x, *y, *w, *h)));
            let f = FloatingSelection::new_lifted_with_backup(
                *w,
                *h,
                data,
                *x as f64,
                *y as f64,
                layer_idx,
                before,
            );
            state.floating_drag = Some(FloatingDrag::Move {
                grab_off_x: doc.0 - f.x,
                grab_off_y: doc.1 - f.y,
            });
            state.floating = Some(f);
        }
        Selection::Region {
            mask,
            tight_bbox,
            width,
            height,
            seed_color,
            ..
        } => {
            let bbox = tight_bbox.or_else(|| crate::tools::region_tight_bbox(mask, *width, *height));
            let Some((x, y, w, h)) = bbox else {
                return;
            };
            let (before, data) = {
                let Some(layer) = state.doc.active_layer_ref() else {
                    return;
                };
                let data = copy_region_selection(layer, mask, x, y, w, h, *seed_color);
                if data.chunks_exact(4).all(|px| px[3] == 0) {
                    return;
                }
                (layer.pixels.clone(), data)
            };
            if let Some(layer) = state.doc.active_layer_mut() {
                clear_region_selection(layer, mask, x, y, w, h, *seed_color);
            }
            state.modified = true;
            state.bump_stack_revision();
            state.add_stroke_dirty_rect(Some((x, y, w, h)));
            let f = FloatingSelection::new_lifted_with_backup(
                w,
                h,
                data,
                x as f64,
                y as f64,
                layer_idx,
                before,
            );
            state.floating_drag = Some(FloatingDrag::Move {
                grab_off_x: doc.0 - f.x,
                grab_off_y: doc.1 - f.y,
            });
            state.floating = Some(f);
        }
    }
}

fn floating_transform_bits(f: &FloatingSelection) -> (u64, u64, u64, u64, u64, bool, bool) {
    (
        f.x.to_bits(),
        f.y.to_bits(),
        f.angle_deg.to_bits(),
        f.scale_x.to_bits(),
        f.scale_y.to_bits(),
        f.flip_h,
        f.flip_v,
    )
}

fn apply_floating_resize_corner_uniform(
    f: &mut FloatingSelection,
    dragged_corner: u8,
    anchor_doc: (f64, f64),
    p_doc: (f64, f64),
) {
    let fw = f.w.max(1) as f64;
    let fh = f.h.max(1) as f64;
    let opp = (dragged_corner + 2) % 4;
    let (ax, ay) = floating::corner_local(opp, fw, fh);
    let (dx, dy) = floating::corner_local(dragged_corner, fw, fh);
    let ux_a = ax - fw * 0.5;
    let uy_a = ay - fh * 0.5;
    let ux_d = dx - fw * 0.5;
    let uy_d = dy - fh * 0.5;
    let dux = ux_d - ux_a;
    let duy = uy_d - uy_a;
    let mut fh_s = if f.flip_h { -1.0 } else { 1.0 };
    let mut fv_s = if f.flip_v { -1.0 } else { 1.0 };
    let vx = p_doc.0 - anchor_doc.0;
    let vy = p_doc.1 - anchor_doc.1;
    let (wx, wy) = floating::Affine2::identity()
        .rotate(-f.angle_deg.to_radians())
        .transform_distance(vx, vy);
    let eps = 1e-6;
    let mut sx = f.scale_x;
    let mut sy = f.scale_y;
    if dux.abs() > eps {
        let mut raw = wx / (fh_s * dux);
        if raw < 0.0 {
            f.flip_h = !f.flip_h;
            fh_s = -fh_s;
            raw = -raw;
        }
        sx = raw.clamp(0.02, 100.0);
    }
    if duy.abs() > eps {
        let mut raw = wy / (fv_s * duy);
        if raw < 0.0 {
            f.flip_v = !f.flip_v;
            fv_s = -fv_s;
            raw = -raw;
        }
        sy = raw.clamp(0.02, 100.0);
    }
    let s = sx.max(sy);
    let sxu_x = s * fh_s * ux_a;
    let sxu_y = s * fv_s * uy_a;
    let (rx, ry) = floating::Affine2::identity()
        .rotate(f.angle_deg.to_radians())
        .transform_distance(sxu_x, sxu_y);
    let cx = anchor_doc.0 - rx;
    let cy = anchor_doc.1 - ry;
    f.x = cx - fw * 0.5;
    f.y = cy - fh * 0.5;
    f.scale_x = s;
    f.scale_y = s;
}

fn drag_move(state: &mut AppState, doc: (f64, f64), shift: bool) {
    let Some(drag) = state.floating_drag else {
        return;
    };
    let Some(f) = state.floating.as_mut() else {
        return;
    };
    let before = floating_transform_bits(f);
    match drag {
        FloatingDrag::Move {
            grab_off_x,
            grab_off_y,
        } => {
            if floating::use_nearest_filter(f) {
                f.x = (doc.0 - grab_off_x).round();
                f.y = (doc.1 - grab_off_y).round();
            } else {
                f.x = doc.0 - grab_off_x;
                f.y = doc.1 - grab_off_y;
            }
        }
        FloatingDrag::Rotate {
            base_angle_deg,
            start_pointer_rad,
        } => {
            let c = floating_transform_center(f);
            let now = (doc.1 - c.1).atan2(doc.0 - c.0);
            let mut angle = base_angle_deg + (now - start_pointer_rad).to_degrees();
            if shift {
                angle = (angle / 15.0).round() * 15.0;
            }
            f.angle_deg = angle;
        }
        FloatingDrag::ResizeCorner {
            dragged_corner,
            anchor_doc,
        } => {
            if shift {
                apply_floating_resize_corner_uniform(f, dragged_corner, anchor_doc, doc);
            } else {
                apply_floating_resize_corner(f, dragged_corner, anchor_doc, doc);
            }
        }
        FloatingDrag::ResizeEdge { edge, anchor_doc } => {
            apply_floating_resize_edge(f, edge, anchor_doc, doc);
        }
    }
    if floating_transform_bits(f) != before {
        mark_floating_changed(state);
    }
}

fn straight_rgba_to_premul(c: [u8; 4]) -> [u8; 4] {
    let v = crate::document::straight_to_premul(&c);
    [v[0], v[1], v[2], v[3]]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use crate::tools::ToolKind;

    fn viewport() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))
    }

    #[test]
    fn canvas_view_state_default_and_invalidate() {
        let mut view = CanvasViewState::new();
        assert!(view.canvas_texture.is_none());
        assert_eq!(view.uploaded_revision, u64::MAX);
        view.uploaded_revision = 3;
        view.uploaded_doc_wh = (10, 10);
        view.invalidate_textures();
        assert_eq!(view.uploaded_revision, u64::MAX);
        assert_eq!(view.uploaded_doc_wh, (0, 0));
        let _ = CanvasViewState::default();
    }

    #[test]
    fn unavailable_gpu_falls_back_without_retrying_every_frame() {
        let ctx = egui::Context::default();
        let mut view = CanvasViewState::new();
        let mut state = AppState::new();
        assert!(view.sync_gpu_preference(true, None).is_err());
        view.sync_gpu_preference(true, None).unwrap();
        view.sync_gpu_textures(&ctx, &mut state);
        assert!(view.canvas_texture.is_some());
        view.sync_gpu_preference(false, None).unwrap();
        assert!(view.sync_gpu_preference(true, None).is_err());
    }

    #[test]
    #[ignore = "requires a compute-capable wgpu adapter"]
    fn gpu_canvas_matches_cpu_through_opacity_strokes_and_fallback() {
        use crate::document::BlendMode;
        use eframe::egui_wgpu::{RendererOptions, WgpuSetup};

        let rs = egui_kittest::wgpu::create_render_state(
            WgpuSetup::without_display_handle(),
            RendererOptions::default(),
        );
        eprintln!("Canvas test adapter: {:?}", rs.adapter.get_info());
        let ctx = egui::Context::default();
        let mut view = CanvasViewState::new();
        view.sync_gpu_preference(true, Some(&rs)).unwrap();
        let mut state = AppState::new();
        state.doc = Document::new(67, 73);
        for _ in 1..5 {
            state.doc.add_layer();
        }
        for (i, layer) in state.doc.layers.iter_mut().enumerate() {
            let mut pixels = Vec::new();
            for p in 0..67 * 73 {
                let a = (p * 31 + i * 17) as u8;
                pixels.extend_from_slice(&[a / 5, a / 3, a, a]);
            }
            clear_rect(layer, 0, 0, 67, 73);
            crate::tools::paste_rect(layer, 0, 0, 67, 73, &pixels);
            layer.opacity = 1.0 - i as f32 * 0.15;
        }
        state.doc.active_layer = 2;
        view.sync_gpu_textures(&ctx, &mut state);
        let id = view.gpu.as_ref().unwrap().texture_id().unwrap();
        view.gpu.as_ref().unwrap().assert_matches(&state.doc);
        for opacity in [0.0, 0.001, 0.5, 1.0, 0.86] {
            state.doc.layers[2].opacity = opacity;
            state.bump_layer_properties(2);
            view.sync_gpu_textures(&ctx, &mut state);
            view.gpu.as_ref().unwrap().assert_matches(&state.doc);
        }
        state.doc.layers[4].visible = false;
        state.bump_layer_properties(4);
        state.zoom = 4.0;
        view.sync_gpu_textures(&ctx, &mut state);
        assert!(state.composite_cache_premul.is_empty());
        assert!(!state.below_cache_valid());
        ensure_composite_cache(&mut state);
        let mut out = CanvasOutcome::default();
        dispatch_press(&mut state, ToolKind::Brush, (10., 6.), false, &mut out);
        view.sync_gpu_textures(&ctx, &mut state);
        assert_eq!(state.composite_cache_at_revision, u64::MAX);
        view.gpu.as_ref().unwrap().assert_matches(&state.doc);
        dispatch_release(&mut state, ToolKind::Brush, (22., 6.), false, &mut out);
        view.sync_gpu_textures(&ctx, &mut state);
        view.gpu.as_ref().unwrap().assert_matches(&state.doc);
        assert_eq!(view.gpu.as_ref().unwrap().texture_id(), Some(id));
        assert!(view.canvas_texture.is_none());

        state.doc.active_layer = 3;
        assert!(state.undo());
        view.sync_gpu_textures(&ctx, &mut state);
        view.gpu.as_ref().unwrap().assert_matches(&state.doc);
        assert!(state.redo());
        view.sync_gpu_textures(&ctx, &mut state);
        view.gpu.as_ref().unwrap().assert_matches(&state.doc);

        state.doc.layers[2].blend = BlendMode::Multiply;
        state.bump_layer_properties(2);
        view.sync_gpu_textures(&ctx, &mut state);
        assert!(rs.renderer.read().texture(&id).is_none());
        assert!(view.canvas_texture.is_some());
        assert_eq!(state.composite_cache_premul, state.doc.composite());
        state.doc.layers[2].blend = BlendMode::Normal;
        state.bump_layer_properties(2);
        view.sync_gpu_textures(&ctx, &mut state);
        view.gpu.as_ref().unwrap().assert_matches(&state.doc);

        // A missed stack edit must not be mistaken for just a slider update.
        state.doc.layers.swap(0, 1);
        state.bump_stack_revision();
        state.doc.layers[4].visible = true;
        state.bump_layer_properties(4);
        view.sync_gpu_textures(&ctx, &mut state);
        view.gpu.as_ref().unwrap().assert_matches(&state.doc);

        let registered = view.gpu.as_ref().unwrap().texture_id().unwrap();
        let revision = state.save_revision;
        view.sync_gpu_preference(false, Some(&rs)).unwrap();
        assert!(rs.renderer.read().texture(&registered).is_none());
        view.sync_gpu_textures(&ctx, &mut state);
        assert!(view.canvas_texture.is_some());
        assert_eq!(state.composite_cache_premul, state.doc.composite());
        view.sync_gpu_preference(true, Some(&rs)).unwrap();
        view.sync_gpu_textures(&ctx, &mut state);
        assert!(view.canvas_texture.is_none());
        view.gpu.as_ref().unwrap().assert_matches(&state.doc);
        assert_eq!(revision, state.save_revision);
    }

    #[test]
    fn oversized_cpu_fallback_patches_both_sides_of_a_texture_boundary() {
        let ctx = egui::Context::default();
        let side = ctx.input(|i| i.max_texture_side);
        let mut view = CanvasViewState::new();
        let mut state = AppState::new();
        state.doc = Document::new(side as u32 + 3, 5);
        view.sync_gpu_textures(&ctx, &mut state);
        assert_eq!(view.oversized_tiles.len(), 2);
        assert!(view.canvas_texture.is_none());
        ctx.tex_manager().write().take_delta().clear();

        let x = side as i32 - 1;
        clear_rect(&mut state.doc.layers[0], x, 2, 3, 1);
        state.add_stroke_dirty_rect(Some((x, 2, 3, 1)));
        view.sync_gpu_textures(&ctx, &mut state);
        let mut delta = ctx.tex_manager().write().take_delta();
        for (i, pos, width) in [(0, side - 1, 1), (1, 0, 2)] {
            let change = &delta.set[&view.oversized_tiles[i].1.id()][0];
            assert_eq!(change.pos, Some([pos, 2]));
            assert_eq!(change.image.resolution(), [width, 1]);
        }
        delta.clear();
        assert_eq!(state.composite_cache_premul, state.doc.composite());
    }

    #[test]
    fn stroke_release_uploads_only_the_tail_and_retains_the_prefix() {
        let ctx = egui::Context::default();
        let mut view = CanvasViewState::new();
        let mut state = AppState::new();
        state.doc = Document::new(320, 160);
        state.doc.add_layer();
        state.doc.add_layer();
        state.doc.layers[2].pixels.fill(80);
        state.doc.active_layer = 1;
        view.sync_gpu_textures(&ctx, &mut state);
        assert!(!state.below_cache_valid());
        assert_eq!(state.composite_cache_premul, state.doc.composite());
        let id = view.canvas_texture.as_ref().unwrap().id();
        let mut outcome = CanvasOutcome::default();
        dispatch_press(&mut state, ToolKind::Brush, (20., 40.), false, &mut outcome);
        view.sync_gpu_textures(&ctx, &mut state);
        assert!(state.below_cache_valid());
        dispatch_drag(&mut state, ToolKind::Brush, (140., 40.), false, &mut outcome);
        view.sync_gpu_textures(&ctx, &mut state);
        ctx.tex_manager().write().take_delta().clear();

        dispatch_release(&mut state, ToolKind::Brush, (150., 40.), false, &mut outcome);
        let (x, y, w, h) = state.stroke_dirty_rect.unwrap();
        assert!(x > 20 && w < 100 && h < 32);
        view.sync_gpu_textures(&ctx, &mut state);
        let mut delta = ctx.tex_manager().write().take_delta();
        let changes = &delta.set[&id];
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].pos, Some([x as usize, y as usize]));
        assert_eq!(changes[0].image.resolution(), [w as usize, h as usize]);
        delta.clear();
        assert_eq!(state.composite_cache_premul, state.doc.composite());
        assert!(state.below_cache_valid());
        assert_eq!(state.save_revision, 1);
        assert_eq!(view.uploaded_revision, state.document_visual_revision);
        view.sync_gpu_textures(&ctx, &mut state);
        assert!(ctx.tex_manager().write().take_delta().is_empty());
    }

    #[test]
    fn history_refreshes_only_the_changed_tile_even_under_another_active_layer() {
        let ctx = egui::Context::default();
        let mut view = CanvasViewState::new();
        let mut state = AppState::new();
        state.doc = Document::new(133, 97);
        state.doc.add_layer();
        state.doc.layers[1].pixels.fill(80);
        state.doc.active_layer = 0;
        state.begin_stroke_undo();
        clear_rect(&mut state.doc.layers[0], 130, 90, 1, 1);
        assert!(state.commit_stroke_undo());
        state.doc.active_layer = 1;
        view.sync_gpu_textures(&ctx, &mut state);
        assert!(!state.below_cache_valid());
        let id = view.canvas_texture.as_ref().unwrap().id();
        ctx.tex_manager().write().take_delta().clear();
        for redo in [false, true] {
            assert!(if redo { state.redo() } else { state.undo() });
            view.sync_gpu_textures(&ctx, &mut state);
            let mut delta = ctx.tex_manager().write().take_delta();
            let patch = &delta.set[&id][0];
            assert_eq!(patch.pos, Some([128, 64]));
            assert_eq!(patch.image.resolution(), [5, 33]);
            delta.clear();
            assert_eq!(state.composite_cache_premul, state.doc.composite());
        }
    }

    #[test]
    fn missed_stack_change_forces_full_refresh_even_with_pending_pixels() {
        let ctx = egui::Context::default();
        let mut view = CanvasViewState::new();
        let mut state = AppState::new();
        state.doc = Document::new(160, 100);
        view.sync_gpu_textures(&ctx, &mut state);
        let id = view.canvas_texture.as_ref().unwrap().id();
        ctx.tex_manager().write().take_delta().clear();
        state.doc.layers[0].opacity = 0.5;
        state.bump_layer_properties(0);
        state.selection = Some(Selection::Rect(1, 1, 4, 4));
        assert!(CanvasViewState::delete_selection_or_floating(&mut state));
        view.sync_gpu_textures(&ctx, &mut state);
        let mut delta = ctx.tex_manager().write().take_delta();
        assert_eq!(delta.set[&id][0].pos, None);
        delta.clear();
        assert_eq!(state.composite_cache_premul, state.doc.composite());
        assert!(state.stroke_dirty_rect.is_none());
    }

    #[test]
    fn sparse_fill_undo_includes_fringe_across_tile_boundary() {
        let mut state = AppState::new();
        state.doc = Document::new(512, 512);
        let layer = &mut state.doc.layers[0];
        // An enclosed transparent seed, with the second AA ring in a different tile.
        let seed = layer.idx(62, 12);
        layer.pixels[seed..seed + 4].fill(0);
        layer.pixels[seed + 4..seed + 8].copy_from_slice(&[80, 0, 0, 100]);
        layer.pixels[seed + 8..seed + 12].copy_from_slice(&[180, 0, 0, 210]);
        state.fg = [20, 80, 200, 255];
        let original = layer.pixels.clone();
        let mut outcome = CanvasOutcome::default();
        apply_fill(&mut state, (62., 12.), &mut outcome);
        let filled = state.doc.layers[0].pixels.clone();
        assert_ne!(filled[seed + 11], original[seed + 11]);
        assert!(state.history.retained_bytes() < 3 * 64 * 64 * 4);
        assert_eq!(state.stroke_dirty_rect, Some((0, 0, 128, 64)));
        assert!(state.undo());
        assert_eq!(state.doc.layers[0].pixels, original);
        assert!(state.redo());
        assert_eq!(state.doc.layers[0].pixels, filled);

        let revision = state.save_revision;
        let snapshot = state.doc.layers[0].pixels.clone();
        apply_fill(&mut state, (62., 12.), &mut outcome);
        assert_eq!(state.save_revision, revision);
        assert!(state.undo_snapshot.is_none());
        assert_eq!(state.doc.layers[0].pixels.as_ptr(), snapshot.as_ptr());
    }

    #[test]
    fn brush_clip_shares_magic_selection_and_survives_deselect() {
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        apply_magic_select(&mut state, (8., 8.));
        begin_paint_stroke(&mut state, &mut CanvasOutcome::default());
        let Some(Selection::Region { mask, outline_segments, .. }) = state.selection.as_ref() else {
            panic!("expected magic selection");
        };
        assert_eq!(std::sync::Arc::strong_count(mask), 2);
        assert_eq!(std::sync::Arc::strong_count(outline_segments), 2);
        state.selection = None;
        assert!(state.stroke_paint_clip.as_ref().unwrap().contains_point(8., 8.));
    }

    #[test]
    fn zoom_to_fit_centers_document() {
        let mut state = AppState::new();
        state.doc = Document::new(200, 100);
        state.active_tab_needs_fit = true;
        CanvasViewState::zoom_to_fit(&mut state, viewport());
        assert!(!state.active_tab_needs_fit);
        assert!(state.zoom > 1.0);
        let dw = 200.0 * state.zoom;
        let dh = 100.0 * state.zoom;
        assert!((state.pan_x - (800.0 - dw) * 0.5).abs() < 1e-6);
        assert!((state.pan_y - (600.0 - dh) * 0.5).abs() < 1e-6);
    }

    #[test]
    fn zoom_step_clears_needs_fit_and_clamps() {
        let mut state = AppState::new();
        state.zoom = 1.0;
        state.active_tab_needs_fit = true;
        CanvasViewState::zoom_step(&mut state, viewport(), 1.25);
        assert!(!state.active_tab_needs_fit);
        assert!((state.zoom - 1.25).abs() < 1e-9);

        state.zoom = 31.0;
        CanvasViewState::zoom_step(&mut state, viewport(), 2.0);
        assert!((state.zoom - 32.0).abs() < 1e-9);

        state.zoom = 0.06;
        CanvasViewState::zoom_step(&mut state, viewport(), 0.1);
        assert!((state.zoom - 0.05).abs() < 1e-9);
    }

    #[test]
    fn zoom_at_screen_pos_keeps_doc_point_under_cursor() {
        let mut state = AppState::new();
        state.zoom = 1.0;
        state.pan_x = 0.0;
        state.pan_y = 0.0;
        let cursor = Pos2::new(100.0, 80.0);
        let before = screen_to_doc(&state, viewport(), cursor);
        CanvasViewState::zoom_at_screen_pos(&mut state, viewport(), cursor, 2.0);
        let after = screen_to_doc(&state, viewport(), cursor);
        assert!((before.0 - after.0).abs() < 1e-6);
        assert!((before.1 - after.1).abs() < 1e-6);
        assert!((state.zoom - 2.0).abs() < 1e-9);
    }

    #[test]
    fn zoom_100_sets_actual_size() {
        let mut state = AppState::new();
        state.zoom = 2.5;
        CanvasViewState::zoom_100(&mut state, viewport());
        assert!((state.zoom - 1.0).abs() < 1e-9);
    }

    #[test]
    fn snap_screen_rect_rounds_fractional_edges() {
        let rect = Rect::from_min_max(Pos2::new(10.4, 20.6), Pos2::new(110.49, 220.51));
        let snapped = snap_screen_rect(rect);
        assert_eq!(snapped.min, Pos2::new(10.0, 21.0));
        assert_eq!(snapped.max, Pos2::new(110.0, 221.0));
    }

    #[test]
    fn commit_floating_stamps_and_clears() {
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].pixels.fill(0);
        let data = vec![255u8; 4 * 4 * 4];
        state.floating = Some(FloatingSelection::new_pasted(4, 4, data, 2.0, 2.0));
        assert!(CanvasViewState::commit_floating(&mut state));
        assert!(state.floating.is_none());
        assert!(state.floating_drag.is_none());
        assert!(state.modified);
        assert!(state.history.can_undo());
        let px = state.doc.layers[0].pixel_premul(3, 3);
        assert_eq!(px, [255, 255, 255, 255]);
        assert!(state.document_visual_revision > 0);
        assert!(state.layers_stack_revision > 0);
        assert!(state.save_revision > 0);
    }

    #[test]
    fn cancel_or_finish_active_drag_commits_mid_stroke() {
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.begin_stroke_undo();
        state.brush_stroke_in_progress = true;
        state.active_drag_tool = Some(ToolKind::Brush);
        state.doc.layers[0].pixels[0..4].copy_from_slice(&[9, 8, 7, 255]);
        state.add_stroke_dirty_rect(Some((0, 0, 4, 4)));
        CanvasViewState::switch_tool(&mut state, ToolKind::Hand);
        assert!(!state.brush_stroke_in_progress);
        assert!(state.active_drag_tool.is_none());
        assert!(state.undo_snapshot.is_none());
        assert!(state.history.can_undo());
        assert_eq!(state.tool, ToolKind::Hand);
        assert!(state.undo());
        assert_eq!(&state.doc.layers[0].pixels[0..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn switch_tool_pixel_vs_brush_size_persistence() {
        let mut state = AppState::new();
        state.tool = ToolKind::Brush;
        state.brush_size = 12.0;
        state.saved_brush_size = 12.0;
        state.saved_pixel_size = 1.0;
        CanvasViewState::switch_tool(&mut state, ToolKind::Pixel);
        assert_eq!(state.tool, ToolKind::Pixel);
        assert_eq!(state.brush_size, 1.0);
        assert_eq!(state.saved_brush_size, 12.0);
        state.brush_size = 3.0;
        CanvasViewState::switch_tool(&mut state, ToolKind::Eraser);
        assert_eq!(state.tool, ToolKind::Eraser);
        assert_eq!(state.brush_size, 12.0);
        assert_eq!(state.saved_pixel_size, 3.0);
        CanvasViewState::switch_tool(&mut state, ToolKind::Pixel);
        assert_eq!(state.brush_size, 3.0);
    }

    #[test]
    fn select_all_deselect_and_delete() {
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        CanvasViewState::select_all(&mut state);
        assert!(matches!(state.selection, Some(Selection::Rect(0, 0, 8, 8))));
        CanvasViewState::deselect(&mut state);
        assert!(state.selection.is_none());

        state.selection = Some(Selection::Rect(1, 1, 2, 2));
        assert!(CanvasViewState::delete_selection_or_floating(&mut state));
        assert_eq!(state.doc.layers[0].pixel_premul(1, 1), [0, 0, 0, 0]);
        assert!(state.history.can_undo());
    }

    #[test]
    fn delete_uncommitted_paste_does_not_dirty_clean_doc() {
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.modified = false;
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            vec![1u8; 16],
            0.0,
            0.0,
        ));
        assert!(CanvasViewState::delete_selection_or_floating(&mut state));
        assert!(state.floating.is_none());
        assert!(!state.modified);
        assert!(!state.history.can_undo());
    }

    #[test]
    fn select_all_commits_floating_first() {
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.layers[0].pixels.fill(0);
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            vec![255u8; 16],
            1.0,
            1.0,
        ));
        CanvasViewState::select_all(&mut state);
        assert!(state.floating.is_none());
        assert_eq!(state.doc.layers[0].pixel_premul(1, 1), [255, 255, 255, 255]);
        assert!(matches!(state.selection, Some(Selection::Rect(0, 0, 8, 8))));
    }

    #[test]
    fn cancel_clears_shape_preview_without_committing() {
        let mut state = AppState::new();
        state.active_drag_tool = Some(ToolKind::Rect);
        state.drag_start_doc = Some((1.0, 1.0));
        state.shape_drag_preview = Some((ToolKind::Rect, 1.0, 1.0, 8.0, 8.0));
        CanvasViewState::cancel_or_finish_active_drag(&mut state);
        assert!(state.shape_drag_preview.is_none());
        assert!(state.drag_start_doc.is_none());
        assert!(state.active_drag_tool.is_none());
        assert!(!state.history.can_undo());
    }

    #[test]
    fn undo_restores_exact_pixels_across_multiple_tiles_for_all_draw_tools() {
        for tool in [
            ToolKind::Brush,
            ToolKind::Pixel,
            ToolKind::Eraser,
            ToolKind::Line,
            ToolKind::Rect,
            ToolKind::Ellipse,
        ] {
            let mut state = AppState::new();
            state.doc = Document::new(240, 200);
            state.fg = [220, 40, 80, 255];
            state.brush_size = 12.0;
            state.brush_hardness = 0.7;
            state.tool = tool;
            let original = state.doc.layers[0].pixels.clone();
            let mut out = CanvasOutcome::default();

            dispatch_press(&mut state, tool, (10.0, 10.0), false, &mut out);
            dispatch_drag(&mut state, tool, (70.0, 50.0), false, &mut out);
            dispatch_drag(&mut state, tool, (140.0, 110.0), false, &mut out);
            dispatch_release(&mut state, tool, (210.0, 175.0), false, &mut out);

            let painted = state.doc.layers[0].pixels.clone();
            assert_ne!(painted, original, "{tool:?} should mutate pixels");
            assert!(state.history.can_undo(), "{tool:?} should push undo entry");

            assert!(state.undo(), "{tool:?} undo should succeed");
            assert_eq!(
                state.doc.layers[0].pixels, original,
                "{tool:?} undo must restore canvas bit-for-bit with zero leftover pixels"
            );

            assert!(state.redo(), "{tool:?} redo should succeed");
            assert_eq!(
                state.doc.layers[0].pixels, painted,
                "{tool:?} redo must restore painted pixels bit-for-bit"
            );
        }
    }

    #[test]
    fn magic_select_delete_undo_restores_antialiased_fringe_bit_for_bit() {
        let mut state = AppState::new();
        state.doc = Document::new(100, 80);
        state.doc.layers[0].pixels.fill(255);
        state.fill_tolerance = 32;
        let mut cache = crate::tools::BrushStampCache::new();
        let corners = [
            (18.0, 12.0),
            (84.0, 13.5),
            (81.0, 68.0),
            (15.0, 62.0),
        ];
        for i in 0..4 {
            let (x0, y0) = corners[i];
            let (x1, y1) = corners[(i + 1) % 4];
            crate::tools::draw_line_capsule(
                &mut state.doc.layers[0],
                x0,
                y0,
                x1,
                y1,
                3.0,
                0.85,
                [0, 0, 0, 255],
                false,
                None,
                &mut cache,
            );
        }
        let original = state.doc.layers[0].pixels.clone();

        apply_magic_select(&mut state, (50.0, 40.0));
        assert!(state.selection.is_some());
        assert!(CanvasViewState::delete_selection_or_floating(&mut state));
        let deleted = state.doc.layers[0].pixels.clone();
        assert_ne!(deleted, original);

        assert!(state.undo(), "undo after magic select delete must succeed");
        assert_eq!(
            state.doc.layers[0].pixels, original,
            "undo must restore unmixed fringe pixels bit-for-bit"
        );
        assert!(state.redo());
        assert_eq!(state.doc.layers[0].pixels, deleted);
    }

    #[test]
    fn locked_layer_blocks_mutating_tools_and_alpha_lock_preserves_alpha() {
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.doc.layers[0].pixels.fill(0);
        state.doc.layers[0].locked = true;
        state.fg = [255, 0, 0, 255];
        let mut out = CanvasOutcome::default();
        for tool in [
            ToolKind::Brush,
            ToolKind::Pixel,
            ToolKind::Eraser,
            ToolKind::Fill,
            ToolKind::Gradient,
            ToolKind::Line,
            ToolKind::Rect,
            ToolKind::Ellipse,
            ToolKind::Curve,
            ToolKind::Polygon,
            ToolKind::Text,
        ] {
            dispatch_press(&mut state, tool, (8.0, 8.0), false, &mut out);
            dispatch_release(&mut state, tool, (16.0, 16.0), false, &mut out);
            assert!(out.locked_layer_warning, "{tool:?} should warn on locked layer");
            out.locked_layer_warning = false;
        }
        assert!(state.doc.layers[0].pixels.iter().all(|&b| b == 0));

        state.doc.layers[0].locked = false;
        state.doc.layers[0].alpha_lock = true;
        let i = state.doc.layers[0].idx(10, 10);
        state.doc.layers[0].pixels[i..i + 4].copy_from_slice(&[0, 0, 255, 128]);
        state.brush_size = 8.0;
        state.brush_hardness = 1.0;
        dispatch_press(&mut state, ToolKind::Brush, (10.0, 10.0), false, &mut out);
        dispatch_release(&mut state, ToolKind::Brush, (10.0, 10.0), false, &mut out);
        assert_eq!(state.doc.layers[0].pixel_premul(10, 10)[3], 128);
        assert_eq!(state.doc.layers[0].pixel_premul(11, 10)[3], 0);
    }

    #[test]
    fn move_tool_single_step_undo_cancel_whole_layer_and_nudge() {
        let mut state = AppState::new();
        state.doc = Document::new(24, 24);
        state.doc.layers[0].pixels.fill(0);
        let i = state.doc.layers[0].idx(4, 4);
        state.doc.layers[0].pixels[i..i + 4].copy_from_slice(&[200, 10, 20, 255]);
        let original = state.doc.layers[0].pixels.clone();
        let mut out = CanvasOutcome::default();

        // No selection: Move lifts whole-layer content bbox without pushing undo yet.
        dispatch_press(&mut state, ToolKind::Move, (4.0, 4.0), false, &mut out);
        assert!(state.floating.is_some());
        assert!(!state.history.can_undo());
        assert!(CanvasViewState::nudge_floating(&mut state, 5.0, 3.0));
        assert!(CanvasViewState::commit_floating(&mut state));
        assert_eq!(state.doc.layers[0].pixel_premul(9, 7), [200, 10, 20, 255]);
        assert_eq!(state.doc.layers[0].pixel_premul(4, 4), [0, 0, 0, 0]);
        assert!(state.undo());
        assert_eq!(state.doc.layers[0].pixels, original);
        assert!(!state.history.can_undo());

        // Cancel restores lifted pixels without adding undo history.
        dispatch_press(&mut state, ToolKind::Move, (4.0, 4.0), false, &mut out);
        assert!(CanvasViewState::cancel_floating(&mut state));
        assert_eq!(state.doc.layers[0].pixels, original);
        assert!(!state.history.can_undo());
    }

    #[test]
    fn eraser_pixel_mode_and_opacity_and_eyedropper_modes() {
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.doc.layers[0].pixels.fill(255);
        state.brush_opacity = 0.5;
        state.fg = [255, 0, 0, 255];
        state.brush_size = 4.0;
        let mut out = CanvasOutcome::default();
        dispatch_press(&mut state, ToolKind::Pixel, (8.0, 8.0), false, &mut out);
        dispatch_release(&mut state, ToolKind::Pixel, (8.0, 8.0), false, &mut out);
        let p = state.doc.layers[0].pixel_premul(8, 8);
        assert!(p[1] > 100 && p[1] < 160);

        state.eraser_pixel_mode = true;
        state.eraser_opacity = 1.0;
        dispatch_press(&mut state, ToolKind::Eraser, (8.0, 8.0), false, &mut out);
        dispatch_release(&mut state, ToolKind::Eraser, (8.0, 8.0), false, &mut out);
        assert_eq!(state.doc.layers[0].pixel_premul(8, 8)[3], 0);

        // Active-layer vs merged eyedropper
        state.doc.layers[0].pixels.fill_color([10, 20, 30, 255]);
        state.doc.add_layer();
        state.doc.layers[1].pixels.fill_color([200, 0, 0, 255]);
        state.doc.active_layer = 0;
        state.eyedropper_sample_all_layers = false;
        sample_eyedropper(&mut state, (2.0, 2.0), &mut out);
        assert_eq!(state.fg, [10, 20, 30, 255]);
        state.eyedropper_sample_all_layers = true;
        sample_eyedropper(&mut state, (2.0, 2.0), &mut out);
        assert_eq!(state.fg, [200, 0, 0, 255]);
    }

    #[test]
    fn gradient_curve_polygon_text_selection_and_crop_tools() {
        let mut state = AppState::new();
        state.doc = Document::new(40, 40);
        state.doc.layers[0].pixels.fill(0);
        state.fg = [255, 0, 0, 255];
        state.bg = [0, 0, 255, 255];
        let mut out = CanvasOutcome::default();

        // Gradient
        state.gradient_kind = GradientKind::Linear;
        state.gradient_mode = GradientColorMode::FgToBg;
        dispatch_press(&mut state, ToolKind::Gradient, (0.0, 0.0), false, &mut out);
        dispatch_release(&mut state, ToolKind::Gradient, (39.0, 0.0), false, &mut out);
        assert!(state.doc.layers[0].pixel_premul(0, 0)[0] > 230);
        assert!(state.doc.layers[0].pixel_premul(39, 0)[2] > 230);

        // Curve
        state.brush_size = 2.0;
        dispatch_press(&mut state, ToolKind::Curve, (2.0, 20.0), false, &mut out);
        dispatch_drag(&mut state, ToolKind::Curve, (30.0, 20.0), false, &mut out);
        dispatch_release(&mut state, ToolKind::Curve, (30.0, 20.0), false, &mut out);
        assert!(state.curve_draft.is_some());
        state.curve_draft.as_mut().unwrap().control = (16.0, 4.0);
        assert!(CanvasViewState::commit_curve_draft(&mut state));
        assert!(state.curve_draft.is_none());

        // Polygon
        state.shape_fill_mode = ShapeFillMode::Fill;
        press_polygon(&mut state, (5.0, 5.0), false, &mut out);
        press_polygon(&mut state, (15.0, 5.0), false, &mut out);
        press_polygon(&mut state, (10.0, 15.0), false, &mut out);
        assert!(CanvasViewState::commit_polygon_draft(&mut state));
        assert_eq!(state.doc.layers[0].pixel_premul(10, 8)[3], 255);

        // Text
        state.fg = [0, 255, 0, 255];
        dispatch_press(&mut state, ToolKind::Text, (4.0, 22.0), false, &mut out);
        state.text_draft.as_mut().unwrap().text = "Hi".into();
        assert!(CanvasViewState::commit_text_draft(&mut state));
        assert!(state.text_draft.is_none());

        // Selection ops + ellipse + lasso + invert
        state.selection_op = SelectionOp::Replace;
        dispatch_press(&mut state, ToolKind::SelectEllipse, (2.0, 2.0), false, &mut out);
        dispatch_release(&mut state, ToolKind::SelectEllipse, (20.0, 20.0), false, &mut out);
        assert!(state.selection.as_ref().unwrap().contains_point(11.0, 11.0));
        CanvasViewState::invert_selection(&mut state);
        assert!(!state.selection.as_ref().unwrap().contains_point(11.0, 11.0));
        assert!(state.selection.as_ref().unwrap().contains_point(0.0, 0.0));

        state.selection = None;
        state.selection_op = SelectionOp::Replace;
        dispatch_press(&mut state, ToolKind::SelectLasso, (10.0, 10.0), false, &mut out);
        dispatch_drag(&mut state, ToolKind::SelectLasso, (30.0, 10.0), false, &mut out);
        dispatch_drag(&mut state, ToolKind::SelectLasso, (20.0, 30.0), false, &mut out);
        dispatch_release(&mut state, ToolKind::SelectLasso, (20.0, 30.0), false, &mut out);
        assert!(state.selection.as_ref().unwrap().contains_point(20.0, 15.0));

        // Crop draft + undoable apply
        state.crop_draft = Some(CropDraft {
            x: 5,
            y: 5,
            w: 12,
            h: 10,
            drag: None,
        });
        assert!(CanvasViewState::apply_crop_draft(&mut state));
        assert_eq!((state.doc.width, state.doc.height), (12, 10));
        assert!(state.undo());
        assert_eq!((state.doc.width, state.doc.height), (40, 40));
    }

    #[test]
    fn empty_lift_is_noop_and_paste_discard_restores_clean_flag() {
        let mut state = AppState::new();
        state.doc = crate::document::Document::new(16, 16);
        state.doc.layers[0].pixels.fill(0);
        state.selection = Some(Selection::Rect(2, 2, 4, 4));
        let rev_before = state.document_visual_revision;
        lift_selection(&mut state, &Selection::Rect(2, 2, 4, 4), (3.0, 3.0));
        assert!(state.floating.is_none());
        assert_eq!(state.document_visual_revision, rev_before);

        let mut f = FloatingSelection::new_pasted(2, 2, vec![255; 16], 1.0, 1.0);
        f.was_clean_before_paste = true;
        state.floating = Some(f);
        state.modified = true;
        assert!(CanvasViewState::delete_selection_or_floating(&mut state));
        assert!(!state.modified);

        let mut f2 = FloatingSelection::new_pasted(2, 2, vec![255; 16], 1.0, 1.0);
        f2.was_clean_before_paste = true;
        state.floating = Some(f2);
        state.modified = true;
        assert!(CanvasViewState::cancel_floating(&mut state));
        assert!(!state.modified);
    }

    #[test]
    fn shift_alt_selection_modifiers_and_touch_pressure_reset() {
        let mut state = AppState::new();
        state.doc = crate::document::Document::new(20, 20);
        state.selection = None;
        let mut out = CanvasOutcome::default();

        // No selection => Shift still constrains 1:1 (Replace).
        let (op, used) = resolve_selection_op(SelectionOp::Replace, false, true, false);
        assert_eq!((op, used), (SelectionOp::Replace, false));
        // With selection => Shift=Add, Alt=Subtract, Shift+Alt=Intersect.
        assert_eq!(
            resolve_selection_op(SelectionOp::Replace, true, true, false),
            (SelectionOp::Add, true)
        );
        assert_eq!(
            resolve_selection_op(SelectionOp::Replace, true, false, true),
            (SelectionOp::Subtract, false)
        );
        assert_eq!(
            resolve_selection_op(SelectionOp::Replace, true, true, true),
            (SelectionOp::Intersect, true)
        );

        state.selection = Some(Selection::Rect(0, 0, 5, 5));
        let mut bbox_cache = None;
        dispatch_press_with_alt(&mut state, ToolKind::SelectRect, (4.0, 4.0), true, false, &mut bbox_cache, &mut out);
        dispatch_release(&mut state, ToolKind::SelectRect, (10.0, 10.0), false, &mut out);
        assert!(state.selection.as_ref().unwrap().contains_point(1.0, 1.0));
        assert!(state.selection.as_ref().unwrap().contains_point(9.0, 9.0));

        // Touch end resets pressure to 1.0.
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Touch {
            device_id: egui::TouchDeviceId(1),
            id: egui::TouchId(1),
            phase: egui::TouchPhase::Move,
            pos: Pos2::ZERO,
            force: Some(0.25),
        });
        let mut out1 = ctx.run_ui(raw, |_| update_pressure_from_events(&ctx, &mut state));
        out1.textures_delta.clear();
        assert!((state.current_pressure - 0.25).abs() < 1e-6);
        let mut raw2 = egui::RawInput::default();
        raw2.events.push(egui::Event::Touch {
            device_id: egui::TouchDeviceId(1),
            id: egui::TouchId(1),
            phase: egui::TouchPhase::End,
            pos: Pos2::ZERO,
            force: None,
        });
        let mut out2 = ctx.run_ui(raw2, |_| update_pressure_from_events(&ctx, &mut state));
        out2.textures_delta.clear();
        assert_eq!(state.current_pressure, 1.0);
    }

    #[test]
    fn in_stack_floating_composite_honors_hidden_opacity_and_upper_layers() {
        let mut state = AppState::new();
        state.doc = crate::document::Document::new(8, 8);
        state.doc.layers[0].pixels.fill_color([255, 255, 255, 255]);
        state.doc.add_layer();
        state.doc.layers[1].pixels.fill_color([0, 0, 255, 255]);
        state.doc.active_layer = 0;
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            [255, 0, 0, 255].repeat(4),
            1.0,
            1.0,
        ));
        assert!(float_needs_in_stack_composite(&state));
        let comp = composite_region_with_floating(
            &state.doc,
            0,
            (1, 1, 2, 2),
            &[255, 0, 0, 255].repeat(4),
        );
        // Upper opaque blue layer occludes the red floating selection on layer 0.
        assert_eq!(&comp[0..4], &[0, 0, 255, 255]);

        state.doc.layers[1].visible = false;
        assert!(!float_needs_in_stack_composite(&state));
        state.doc.layers[0].opacity = 0.5;
        assert!(float_needs_in_stack_composite(&state));
    }

    #[test]
    fn select_rect_add_preview_uses_selection_marker() {
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.selection = Some(Selection::Rect(0, 0, 8, 8));
        state.selection_op = SelectionOp::Replace;
        let mut out = CanvasOutcome::default();
        let mut cache = None;
        dispatch_press_with_alt(
            &mut state,
            ToolKind::SelectRect,
            (4.0, 4.0),
            true,
            false,
            &mut cache,
            &mut out,
        );
        dispatch_drag(&mut state, ToolKind::SelectRect, (20.0, 20.0), false, &mut out);
        assert_eq!(
            state.shape_drag_preview,
            Some((ToolKind::SelectRect, 4.0, 4.0, 20.0, 20.0))
        );
        dispatch_release(&mut state, ToolKind::SelectRect, (20.0, 20.0), false, &mut out);
        assert!(state.shape_drag_preview.is_none());
        assert!(state.selection.as_ref().unwrap().contains_point(15.0, 15.0));
    }

    #[test]
    fn shift_corner_resize_keeps_anchor_corner_pinned() {
        let mut state = AppState::new();
        state.doc = Document::new(400, 400);
        let mut f = FloatingSelection::new_pasted(100, 100, vec![255; 100 * 100 * 4], 0.0, 0.0);
        f.scale_x = 1.0;
        f.scale_y = 1.0;
        state.floating = Some(f);
        state.floating_drag = Some(FloatingDrag::ResizeCorner {
            dragged_corner: 2,
            anchor_doc: (0.0, 0.0),
        });
        drag_move(&mut state, (150.0, 200.0), true);
        let f = state.floating.as_ref().unwrap();
        assert!((f.scale_x - 2.0).abs() < 1e-9);
        assert!((f.scale_y - 2.0).abs() < 1e-9);
        let quad = floating::floating_quad_doc(f);
        assert!(
            quad[0].0.abs() < 1e-6 && quad[0].1.abs() < 1e-6,
            "anchor drifted: {:?}",
            quad[0]
        );
        assert!((quad[2].0 - 200.0).abs() < 1e-6 && (quad[2].1 - 200.0).abs() < 1e-6);

        let mut f = FloatingSelection::new_pasted(100, 100, vec![255; 100 * 100 * 4], 0.0, 0.0);
        f.scale_x = 1.0;
        f.scale_y = 1.0;
        state.floating = Some(f);
        state.floating_drag = Some(FloatingDrag::ResizeCorner {
            dragged_corner: 2,
            anchor_doc: (0.0, 0.0),
        });
        drag_move(&mut state, (150.0, 200.0), false);
        let f = state.floating.as_ref().unwrap();
        assert!((f.scale_x - 1.5).abs() < 1e-9);
        assert!((f.scale_y - 2.0).abs() < 1e-9);
        let quad = floating::floating_quad_doc(f);
        assert!(quad[0].0.abs() < 1e-6 && quad[0].1.abs() < 1e-6);
    }

    #[test]
    fn floating_preview_filter_follows_rotation_and_scale() {
        let ctx = egui::Context::default();
        let mut view = CanvasViewState::new();
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.floating = Some(FloatingSelection::new_pasted(
            4,
            4,
            vec![255; 4 * 4 * 4],
            1.0,
            1.0,
        ));
        view.sync_floating_texture(&ctx, &state);
        assert_eq!(view.floating_texture_filter, Some(TextureFilter::Nearest));
        let first_id = view.floating_texture_id;
        state.floating.as_mut().unwrap().angle_deg = 45.0;
        view.sync_floating_texture(&ctx, &state);
        assert_eq!(view.floating_texture_filter, Some(TextureFilter::Linear));
        assert_eq!(view.floating_texture_id, first_id);
        state.floating.as_mut().unwrap().angle_deg = 0.0;
        view.sync_floating_texture(&ctx, &state);
        assert_eq!(view.floating_texture_filter, Some(TextureFilter::Nearest));
        state.floating.as_mut().unwrap().scale_x = 1.5;
        view.sync_floating_texture(&ctx, &state);
        assert_eq!(view.floating_texture_filter, Some(TextureFilter::Linear));
        state.floating.as_mut().unwrap().scale_x = 2.0;
        view.sync_floating_texture(&ctx, &state);
        assert_eq!(view.floating_texture_filter, Some(TextureFilter::Nearest));
        state.zoom = 4.0;
        view.sync_floating_texture(&ctx, &state);
        assert_eq!(view.floating_texture_filter, Some(TextureFilter::Nearest));
    }

    #[test]
    fn lasso_sampling_threshold_is_screen_space_and_capped() {
        let mut state = AppState::new();
        state.doc = Document::new(2000, 2000);
        let mut out = CanvasOutcome::default();
        state.zoom = 32.0;
        dispatch_press(&mut state, ToolKind::SelectLasso, (10.0, 10.0), false, &mut out);
        dispatch_drag(&mut state, ToolKind::SelectLasso, (10.625, 10.0), false, &mut out);
        assert_eq!(state.lasso_points.len(), 2, "20 screen px at 32x should sample");
        dispatch_release(&mut state, ToolKind::SelectLasso, (10.625, 10.0), false, &mut out);

        state.zoom = 0.05;
        state.lasso_points.clear();
        dispatch_press(&mut state, ToolKind::SelectLasso, (0.0, 0.0), false, &mut out);
        for i in 1..=100 {
            dispatch_drag(
                &mut state,
                ToolKind::SelectLasso,
                (i as f64 * 10.0, 0.0),
                false,
                &mut out,
            );
        }
        assert!(
            state.lasso_points.len() <= 30,
            "low zoom sampled {} points",
            state.lasso_points.len()
        );
        dispatch_release(&mut state, ToolKind::SelectLasso, (1000.0, 0.0), false, &mut out);

        state.zoom = 1.0;
        state.lasso_points.clear();
        dispatch_press(&mut state, ToolKind::SelectLasso, (0.0, 0.0), false, &mut out);
        for i in 1..=5000 {
            dispatch_drag(
                &mut state,
                ToolKind::SelectLasso,
                (i as f64 * 3.0, 0.0),
                false,
                &mut out,
            );
        }
        assert!(
            state.lasso_points.len() <= MAX_LASSO_POINTS + 2,
            "lasso points not capped: {}",
            state.lasso_points.len()
        );
    }

    #[test]
    fn dashed_polyline_clips_to_viewport() {
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 100.0));
        let (t0, t1) =
            clip_segment_params(Pos2::new(-10.0, 5.0), Pos2::new(110.0, 5.0), rect).unwrap();
        assert!((t0 - 10.0 / 120.0).abs() < 1e-5);
        assert!((t1 - 110.0 / 120.0).abs() < 1e-5);
        assert!(
            clip_segment_params(Pos2::new(200.0, 200.0), Pos2::new(300.0, 300.0), rect).is_none()
        );

        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(rect),
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            let painter = ui.painter().with_clip_rect(rect);
            paint_dashed_polyline(
                &painter,
                &[Pos2::new(-1_000_000.0, 50.0), Pos2::new(1_000_000.0, 50.0)],
                0.0,
            );
        });
        let shapes = output.shapes.len();
        output.drop_without_applying_deltas();
        assert!(
            shapes > 0 && shapes <= 40,
            "clipped dashed line emitted {shapes} shapes"
        );
    }

    #[test]
    fn zoom_shortcuts_ignore_unlaid_out_viewport() {
        let mut state = AppState::new();
        state.zoom = 1.0;
        state.pan_x = 0.0;
        state.pan_y = 0.0;
        state.active_tab_needs_fit = true;
        CanvasViewState::zoom_step(&mut state, Rect::NOTHING, 1.25);
        assert_eq!(state.zoom, 1.0);
        assert_eq!((state.pan_x, state.pan_y), (0.0, 0.0));
        assert!(state.active_tab_needs_fit);
        CanvasViewState::zoom_at_screen_pos(
            &mut state,
            Rect::NOTHING,
            Pos2::new(f32::NAN, 0.0),
            2.0,
        );
        assert_eq!(state.zoom, 1.0);
        assert!(state.pan_x.is_finite() && state.pan_y.is_finite());
        CanvasViewState::zoom_100(&mut state, Rect::NOTHING);
        assert_eq!(state.zoom, 1.0);
        assert!(state.pan_x.is_finite() && state.pan_y.is_finite());
    }

    #[test]
    fn ensure_composite_cache_does_not_build_below_cache() {
        let mut state = AppState::new();
        state.doc = Document::new(64, 64);
        state.doc.add_layer();
        state.doc.add_layer();
        state.doc.layers[2].pixels.fill(80);
        state.doc.active_layer = 1;
        state.bump_stack_revision();
        assert!(!state.below_cache_valid());
        ensure_composite_cache(&mut state);
        assert!(!state.below_cache_valid());
        assert_eq!(state.composite_cache_premul, state.doc.composite());
        state.brush_stroke_in_progress = true;
        state.ensure_stroke_composite_below();
        assert!(state.below_cache_valid());
    }

    #[test]
    fn apply_fill_sample_all_layers_reuses_composite_cache() {
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.doc.layers[0].pixels.fill_color([255, 255, 255, 255]);
        state.doc.add_layer();
        state.doc.layers[1].pixels.fill_color([0, 0, 0, 255]);
        state.doc.active_layer = 1;
        state.fill_sample_all_layers = true;
        state.fg = [255, 0, 0, 255];
        let expected = state.doc.composite();
        let mut out = CanvasOutcome::default();
        apply_fill(&mut state, (4.0, 4.0), &mut out);
        assert_eq!(state.composite_cache_premul, expected);
        assert_eq!(state.doc.layers[1].pixel_premul(4, 4), [255, 0, 0, 255]);
    }

    #[test]
    fn lasso_release_appends_final_point() {
        let mut state = AppState::new();
        state.doc = Document::new(64, 64);
        state.selection = None;
        state.selection_op = SelectionOp::Replace;
        let mut out = CanvasOutcome::default();
        dispatch_press(&mut state, ToolKind::SelectLasso, (10.0, 10.0), false, &mut out);
        dispatch_drag(&mut state, ToolKind::SelectLasso, (30.0, 10.0), false, &mut out);
        dispatch_release(&mut state, ToolKind::SelectLasso, (10.0, 30.0), false, &mut out);
        let sel = state.selection.as_ref().expect("lasso selection");
        assert!(sel.contains_point(12.0, 20.0), "release point was not appended");
        assert!(!sel.contains_point(28.0, 28.0));
    }

    #[test]
    fn lift_and_drag_floating_mark_modified_and_bump_save_revision() {
        let mut state = AppState::new();
        state.doc = Document::new(24, 24);
        state.doc.layers[0].pixels.fill(0);
        let i = state.doc.layers[0].idx(4, 4);
        state.doc.layers[0].pixels[i..i + 4].copy_from_slice(&[200, 10, 20, 255]);
        state.modified = false;
        state.selection = Some(Selection::Rect(4, 4, 1, 1));
        let save_before = state.save_revision;
        let mut out = CanvasOutcome::default();
        dispatch_press(&mut state, ToolKind::Move, (4.0, 4.0), false, &mut out);
        assert!(state.floating.is_some());
        assert!(state.modified);
        assert!(state.save_revision > save_before);

        let save_before = state.save_revision;
        let rev_before = state.document_visual_revision;
        drag_move(&mut state, (9.0, 7.0), false);
        assert!(state.modified);
        assert!(state.save_revision > save_before);
        assert_eq!(state.document_visual_revision, rev_before);

        let save_before = state.save_revision;
        assert!(CanvasViewState::nudge_floating(&mut state, 1.0, 0.0));
        assert!(state.modified);
        assert!(state.save_revision > save_before);
        assert_eq!(state.document_visual_revision, rev_before);
    }

    #[test]
    fn recent_colors_keep_eight_entries() {
        let mut state = AppState::new();
        state.recent_colors = (0..8).map(|i| [i as u8, 0, 0, 255]).collect();
        let mut out = CanvasOutcome::default();
        push_recent_color(&mut state, [99, 0, 0, 255], &mut out);
        assert_eq!(state.recent_colors.len(), 8);
        assert_eq!(state.recent_colors[0], [99, 0, 0, 255]);
        assert_eq!(state.recent_colors[7], [6, 0, 0, 255]);
        assert_eq!(out.recent_color_used, Some([99, 0, 0, 255]));
    }

    #[test]
    fn checker_uv_is_anchored_to_document() {
        let doc_rect = Rect::from_min_max(Pos2::new(100.0, 50.0), Pos2::new(300.0, 250.0));
        let visible = Rect::from_min_max(Pos2::new(100.0, 50.0), Pos2::new(300.0, 250.0));
        let uv = checker_uv(visible, doc_rect);
        assert_eq!(uv.min, Pos2::ZERO);
        assert!((uv.width() - 200.0 / 16.0).abs() < 1e-5);

        let panned = Rect::from_min_max(Pos2::new(-50.0, 50.0), Pos2::new(150.0, 250.0));
        let visible = Rect::from_min_max(Pos2::new(0.0, 50.0), Pos2::new(150.0, 250.0));
        let uv = checker_uv(visible, panned);
        assert!((uv.min.x - 50.0 / 16.0).abs() < 1e-5);
        assert!(uv.min.y.abs() < 1e-5);
    }

    #[test]
    fn content_bbox_cache_reuses_and_invalidates() {
        let mut state = AppState::new();
        state.doc = Document::new(24, 24);
        state.doc.layers[0].pixels.fill(0);
        for (x, y) in [(4, 4), (10, 10)] {
            let i = state.doc.layers[0].idx(x, y);
            state.doc.layers[0].pixels[i..i + 4].copy_from_slice(&[200, 10, 20, 255]);
        }
        let rev = state.document_visual_revision;
        // A cache hit uses the stored bbox instead of rescanning the layer.
        let mut cache = Some((rev, 0, 24, 24, Some((10, 10, 1, 1))));
        press_move(&mut state, (10.0, 10.0), &mut cache);
        let f = state.floating.as_ref().expect("cached bbox lifted");
        assert_eq!((f.x, f.y, f.w, f.h), (10.0, 10.0, 1, 1));

        state.floating = None;
        state.floating_drag = None;
        let i = state.doc.layers[0].idx(10, 10);
        state.doc.layers[0].pixels[i..i + 4].copy_from_slice(&[200, 10, 20, 255]);
        state.bump_document_revision();
        press_move(&mut state, (4.0, 4.0), &mut cache);
        let f = state.floating.as_ref().expect("recomputed bbox lifted");
        assert_eq!((f.x, f.y, f.w, f.h), (4.0, 4.0, 7, 7));
        assert_eq!(cache.unwrap().4, Some((4, 4, 7, 7)));
    }

    #[test]
    fn smooth_brush_and_eraser_stroke_opacity_caps_once() {
        for tool in [ToolKind::Brush, ToolKind::Eraser] {
            let mut state = AppState::new();
            state.doc = Document::new(64, 32);
            if tool == ToolKind::Brush {
                state.doc.layers[0].pixels.fill(0);
            } else {
                state.doc.layers[0].pixels.fill_color([255, 255, 255, 255]);
            }
            state.brush_size = 8.0;
            state.brush_hardness = 0.85;
            state.brush_opacity = 0.5;
            state.eraser_opacity = 0.5;
            state.fg = [255, 0, 0, 255];
            let mut out = CanvasOutcome::default();
            dispatch_press(&mut state, tool, (8.0, 16.0), false, &mut out);
            dispatch_drag(&mut state, tool, (24.0, 16.0), false, &mut out);
            dispatch_drag(&mut state, tool, (40.0, 16.0), false, &mut out);
            dispatch_release(&mut state, tool, (56.0, 16.0), false, &mut out);
            let center = state.doc.layers[0].pixel_premul(32, 16);
            if tool == ToolKind::Brush {
                assert!(
                    (125..=131).contains(&center[3]),
                    "brush center alpha {}",
                    center[3]
                );
                assert!(center[0] > 0);
            } else {
                assert!(
                    (124..=130).contains(&center[3]),
                    "eraser center alpha {}",
                    center[3]
                );
            }
        }
    }

    #[test]
    fn mid_stroke_pixel_commit_without_dirty_rect_patches_cpu_canvas() {
        let ctx = egui::Context::default();
        let mut view = CanvasViewState::new();
        let mut state = AppState::new();
        state.doc = Document::new(256, 256);
        state.doc.layers[0].pixels.fill_color([255, 255, 255, 255]);
        view.sync_gpu_textures(&ctx, &mut state);
        let id = view.canvas_texture.as_ref().unwrap().id();
        ctx.tex_manager().write().take_delta().clear();
        let mut out = CanvasOutcome::default();
        dispatch_press(&mut state, ToolKind::Brush, (10.0, 10.0), false, &mut out);
        view.sync_gpu_textures(&ctx, &mut state);
        ctx.tex_manager().write().take_delta().clear();

        state.begin_stroke_undo();
        clear_rect(&mut state.doc.layers[0], 130, 130, 8, 8);
        assert!(state.commit_stroke_undo());
        assert!(state.stroke_dirty_rect.is_none());
        view.sync_gpu_textures(&ctx, &mut state);
        let mut delta = ctx.tex_manager().write().take_delta();
        let changes = &delta.set[&id];
        assert!(
            changes
                .iter()
                .any(|c| c.pos == Some([128, 128]) && c.image.resolution() == [64, 64]),
            "expected patch at committed tile bounds, got {:?}",
            changes
                .iter()
                .map(|c| (c.pos, c.image.resolution()))
                .collect::<Vec<_>>()
        );
        delta.clear();
        assert_eq!(state.composite_cache_premul, state.doc.composite());
    }

    #[test]
    fn delete_during_brush_stroke_finishes_stroke_first() {
        let mut state = AppState::new();
        state.doc = Document::new(32, 32);
        state.doc.layers[0].pixels.fill_color([255, 255, 255, 255]);
        state.fg = [255, 0, 0, 255];
        state.brush_size = 4.0;
        let mut out = CanvasOutcome::default();
        dispatch_press(&mut state, ToolKind::Brush, (10.0, 10.0), false, &mut out);
        assert!(state.brush_stroke_in_progress);
        state.selection = Some(Selection::Rect(0, 0, 4, 4));
        assert!(CanvasViewState::delete_selection_or_floating(&mut state));
        assert!(!state.brush_stroke_in_progress);
        assert_eq!(state.doc.layers[0].pixel_premul(10, 10), [255, 0, 0, 255]);
        assert_eq!(state.doc.layers[0].pixel_premul(1, 1)[3], 0);
        assert!(state.undo());
        assert_eq!(state.doc.layers[0].pixel_premul(1, 1)[3], 255);
        assert_eq!(state.doc.layers[0].pixel_premul(10, 10), [255, 0, 0, 255]);
        assert!(state.undo());
        assert_eq!(state.doc.layers[0].pixel_premul(10, 10), [255, 255, 255, 255]);
    }

    #[test]
    fn commit_floating_respects_alpha_lock() {
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.layers[0].pixels.fill(0);
        state.doc.layers[0].alpha_lock = true;
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            [200, 10, 10, 255].repeat(4),
            1.0,
            1.0,
        ));
        assert!(CanvasViewState::commit_floating(&mut state));
        assert_eq!(state.doc.layers[0].pixel_premul(1, 1), [0, 0, 0, 0]);

        state.doc.layers[0].alpha_lock = false;
        state.floating = Some(FloatingSelection::new_pasted(
            2,
            2,
            [200, 10, 10, 255].repeat(4),
            1.0,
            1.0,
        ));
        assert!(CanvasViewState::commit_floating(&mut state));
        assert_eq!(state.doc.layers[0].pixel_premul(1, 1), [200, 10, 10, 255]);
    }

    #[test]
    fn cancel_floating_after_save_keeps_tab_dirty() {
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.layers[0].pixels.fill(0);
        state.modified = false;
        let mut f = FloatingSelection::new_pasted(2, 2, vec![255; 16], 1.0, 1.0);
        f.was_clean_before_paste = true;
        state.floating = Some(f);
        state.modified = true;
        assert!(CanvasViewState::cancel_floating(&mut state));
        assert!(!state.modified);

        let mut f = FloatingSelection::new_pasted(2, 2, vec![255; 16], 1.0, 1.0);
        f.was_clean_before_paste = true;
        state.floating = Some(f);
        // Simulate a save completing while the float is still active.
        state.modified = false;
        assert!(CanvasViewState::cancel_floating(&mut state));
        assert!(state.modified);

        let mut f = FloatingSelection::new_pasted(2, 2, vec![255; 16], 1.0, 1.0);
        f.was_clean_before_paste = true;
        state.floating = Some(f);
        state.modified = false;
        assert!(CanvasViewState::delete_selection_or_floating(&mut state));
        assert!(state.modified);
    }

    #[test]
    fn cancel_or_finish_active_drag_clears_drafts() {
        let mut state = AppState::new();
        state.doc = Document::new(16, 16);
        state.text_draft = Some(TextDraft {
            x: 1.0,
            y: 1.0,
            text: "Hi".into(),
            color: [255, 0, 0, 255],
            focus_requested: false,
            dragging: None,
        });
        state.curve_draft = Some(CurveDraft {
            start: (0.0, 0.0),
            end: (4.0, 4.0),
            control: (2.0, 2.0),
            stage: CurveStage::AdjustingControl,
            dragging_control: true,
            color: [255, 0, 0, 255],
        });
        state.polygon_draft = Some(PolygonDraft {
            points: vec![(0.0, 0.0), (4.0, 0.0), (2.0, 4.0)],
            hover: None,
            color: [255, 0, 0, 255],
        });
        state.crop_draft = Some(CropDraft {
            x: 1,
            y: 1,
            w: 4,
            h: 4,
            drag: Some(CropDrag::Moving {
                grab_off_x: 0.0,
                grab_off_y: 0.0,
            }),
        });
        state.lasso_points = vec![(0.0, 0.0), (4.0, 0.0), (2.0, 4.0)];
        state.shape_drag_preview = Some((ToolKind::Rect, 0.0, 0.0, 4.0, 4.0));
        state.drag_start_doc = Some((0.0, 0.0));
        state.floating_drag = Some(FloatingDrag::Move {
            grab_off_x: 0.0,
            grab_off_y: 0.0,
        });
        CanvasViewState::cancel_or_finish_active_drag(&mut state);
        assert!(state.text_draft.is_none());
        assert!(state.curve_draft.is_none());
        assert!(state.polygon_draft.is_none());
        assert!(state.crop_draft.is_none());
        assert!(state.lasso_points.is_empty());
        assert!(state.shape_drag_preview.is_none());
        assert!(state.drag_start_doc.is_none());
        assert!(state.floating_drag.is_none());
    }

    #[test]
    fn text_draft_keeps_open_on_oversized_or_off_canvas() {
        let ctx = egui::Context::default();
        let mut view = CanvasViewState::new();
        let mut state = AppState::new();
        state.doc = Document::new(64, 64);
        state.tool = ToolKind::Text;
        state.text_style.size_px = 4096.0;
        state.text_draft = Some(TextDraft {
            x: 0.0,
            y: 0.0,
            text: "WWW".into(),
            color: [0, 0, 0, 255],
            focus_requested: false,
            dragging: None,
        });
        view.sync_text_preview_texture(&ctx, &state);
        assert!(view.text_preview_error.is_some());
        assert!(view.text_preview_tex.is_none());
        assert!(!CanvasViewState::commit_text_draft(&mut state));
        assert!(state.text_draft.is_some());
        assert!(!state.history.can_undo());
        CanvasViewState::switch_tool(&mut state, ToolKind::Brush);
        assert_eq!(state.tool, ToolKind::Text);
        assert!(state.text_draft.is_some());

        state.text_style.size_px = 24.0;
        state.text_draft.as_mut().unwrap().text = "Hi".into();
        state.text_draft.as_mut().unwrap().x = -10_000.0;
        state.text_draft.as_mut().unwrap().y = -10_000.0;
        view.sync_text_preview_texture(&ctx, &state);
        assert!(view.text_preview_error.is_none());
        assert!(view.text_preview_tex.is_some());
        assert!(!CanvasViewState::commit_text_draft(&mut state));
        assert!(state.text_draft.is_some());
        CanvasViewState::switch_tool(&mut state, ToolKind::Brush);
        assert_eq!(state.tool, ToolKind::Text);

        state.text_draft.as_mut().unwrap().x = 4.0;
        state.text_draft.as_mut().unwrap().y = 4.0;
        state.doc.layers[0].locked = true;
        CanvasViewState::switch_tool(&mut state, ToolKind::Brush);
        assert_eq!(state.tool, ToolKind::Brush);
        assert!(state.text_draft.is_none());
        assert!(!state.history.can_undo());

        state.doc.layers[0].locked = false;
        state.tool = ToolKind::Text;
        state.text_draft = Some(TextDraft {
            x: 4.0,
            y: 4.0,
            text: "Hi".into(),
            color: [0, 0, 0, 255],
            focus_requested: false,
            dragging: None,
        });
        CanvasViewState::switch_tool(&mut state, ToolKind::Brush);
        assert_eq!(state.tool, ToolKind::Brush);
        assert!(state.text_draft.is_none());
        assert!(state.history.can_undo());
    }
}
