//! Optional canvas compositor (`WOOLY_PAINT_GPU=1`). The document remains the
//! source of truth; only the displayed composite lives exclusively on the GPU.

use crate::document::{BlendMode, Document, Layer};
use crate::state::{AppState, VisualChange};
use crate::tools::{union_dirty, DirtyRect};
use eframe::egui_wgpu::RenderState;
use eframe::wgpu;
use egui::{TextureFilter, TextureId};
use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

// Bound the resident texture array plus its output, even on adapters that
// advertise much higher dimension limits. Only the active tab is resident.
const MAX_BYTES: u64 = 512 * 1024 * 1024;
const MAX_LAYERS: usize = 256;
// origin vec2u + extent vec2u + info vec2u + pad vec2u + packed array<vec4u, 64>.
const PARAM_BYTES: usize = 32 + MAX_LAYERS * 4;
const PARAM_WORDS: usize = PARAM_BYTES / 4;
const STRIP_ROWS: usize = 64;
const MAX_STAGING_SLOTS: usize = 8;
const STAGING_BUDGET_BYTES: usize = 8 * 1024 * 1024;

type SizeCacheKey = (u32, u32, usize, u64);

pub(super) struct Compositor {
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: Arc<eframe::egui::mutex::RwLock<eframe::egui_wgpu::Renderer>>,
    limits: wgpu::Limits,
    pipeline: wgpu::ComputePipeline,
    cache: Option<Canvas>,
    /// Size whose allocation/validation failed; a different document size retries.
    failed: Option<(u32, u32, u32)>,
    /// Document visual revision currently resident in `cache`.
    synced_revision: Option<u64>,
    /// Last `supported_size` result keyed by (width, height, layer count, revision).
    size_cache: Option<(SizeCacheKey, Option<wgpu::Extent3d>)>,
}

struct Canvas {
    layers: wgpu::Texture,
    output: wgpu::TextureView,
    params: wgpu::Buffer,
    bindings: wgpu::BindGroup,
    id: TextureId,
    filter: wgpu::FilterMode,
    strip: Vec<u8>,
    strip_rows: usize,
    staging: wgpu::Buffer,
    staging_slots: usize,
    params_words: [[u8; 4]; PARAM_WORDS],
}

// Native wgpu returns ready futures for error scopes. Never block the UI or
// install a global error handler on eframe's shared device.
fn checked<T>(device: &wgpu::Device, f: impl FnOnce() -> T) -> Option<T> {
    let oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let value = f();
    let mut error = None;
    let mut pending = false;
    for scope in [validation, internal, oom] {
        match std::pin::pin!(scope.pop()).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(None) => {}
            Poll::Ready(Some(err)) => {
                if error.is_none() {
                    error = Some(err);
                }
            }
            Poll::Pending => pending = true,
        }
    }
    if let Some(err) = error {
        eprintln!("GPU canvas unavailable; using CPU: {err}");
        return None;
    }
    if pending {
        eprintln!("GPU canvas unavailable; using CPU: error scope pending");
        return None;
    }
    Some(value)
}

fn supported_size(doc: &Document, limits: &wgpu::Limits) -> Option<wgpu::Extent3d> {
    let (w, h, n) = (doc.width, doc.height, doc.layers.len());
    if !(2..=MAX_LAYERS).contains(&n)
        || n > limits.max_texture_array_layers as usize
        || w.min(h) == 0
        || w.max(h) > limits.max_texture_dimension_2d
        || w.max(h).div_ceil(8) > limits.max_compute_workgroups_per_dimension
        || u64::from(w) * u64::from(h) > MAX_BYTES / (4 * (n as u64 + 1))
        || doc.layers.iter().any(|l| {
            l.width != w || l.height != h || l.blend != BlendMode::Normal || !l.opacity.is_finite()
        })
    {
        return None;
    }
    Some(wgpu::Extent3d {
        width: w,
        height: h,
        depth_or_array_layers: n as u32,
    })
}

fn layer_opacity_word(layer: &Layer) -> u32 {
    if layer.visible {
        (layer.opacity.clamp(0.0, 1.0) * 255.0 + 0.5) as u32
    } else {
        0
    }
}

fn staging_slots_for(slot_bytes: usize) -> usize {
    (STAGING_BUDGET_BYTES / slot_bytes.max(1)).clamp(1, MAX_STAGING_SLOTS)
}

impl Compositor {
    pub(super) fn new(rs: &RenderState) -> Option<Self> {
        let limits = rs.device.limits();
        if !rs
            .adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
            || limits.max_compute_workgroup_size_x < 8
            || limits.max_compute_workgroup_size_y < 8
            || limits.max_compute_invocations_per_workgroup < 64
            || limits.max_storage_textures_per_shader_stage == 0
            || limits.max_uniform_buffer_binding_size < PARAM_BYTES as u64
        {
            return None;
        }
        let pipeline = checked(&rs.device, || {
            // SAFETY: composite.wgsl is a fixed, trusted shader compiled into the binary.
            // Invariants: every loop is bounded by `params.info.x` (the host writes at most
            // MAX_LAYERS = 256) or by constant trip counts; the shader performs no integer
            // division or modulo (only shifts and masks); texture loads/stores stay within
            // `params.extent` and the host guarantees every packed layer index is less than
            // `textureNumLayers(layers)`. `bounds_checks` remains enabled.
            let module = unsafe {
                rs.device.create_shader_module_trusted(
                    wgpu::include_wgsl!("composite.wgsl"),
                    wgpu::ShaderRuntimeChecks {
                        force_loop_bounding: false,
                        int_div_checks: false,
                        ..wgpu::ShaderRuntimeChecks::checked()
                    },
                )
            };
            rs.device
                .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("Wooly Paint source-over"),
                    layout: None,
                    module: &module,
                    entry_point: None,
                    compilation_options: Default::default(),
                    cache: None,
                })
        })?;
        Some(Self {
            device: rs.device.clone(),
            queue: rs.queue.clone(),
            renderer: Arc::clone(&rs.renderer),
            limits,
            pipeline,
            cache: None,
            failed: None,
            synced_revision: None,
            size_cache: None,
        })
    }

    pub(super) fn texture_id(&self) -> Option<TextureId> {
        self.cache.as_ref().map(|c| c.id)
    }

    fn release(&mut self) {
        if let Some(cache) = self.cache.take() {
            self.renderer.write().free_texture(&cache.id);
        }
        self.synced_revision = None;
    }

    fn supported_size_for(&mut self, doc: &Document, revision: u64) -> Option<wgpu::Extent3d> {
        let key = (doc.width, doc.height, doc.layers.len(), revision);
        if let Some((cached_key, extent)) = self.size_cache {
            if cached_key == key {
                return extent;
            }
        }
        let extent = supported_size(doc, &self.limits);
        self.size_cache = Some((key, extent));
        extent
    }

    /// A missing previous revision means a tab switch, resize or explicit
    /// invalidation. Retire old registrations here, not during invalidation:
    /// the previous image may still be referenced by the current egui frame.
    pub(super) fn sync(
        &mut self,
        state: &AppState,
        previous: Option<u64>,
        dirty: Option<DirtyRect>,
        filter: TextureFilter,
    ) -> bool {
        let doc = &state.doc;
        let size_key = (doc.width, doc.height, doc.layers.len() as u32);
        if let Some(failed) = self.failed {
            if failed == size_key {
                return false;
            }
            self.failed = None;
        }
        let filter = match filter {
            TextureFilter::Nearest => wgpu::FilterMode::Nearest,
            TextureFilter::Linear => wgpu::FilterMode::Linear,
        };
        let revision = state.document_visual_revision;
        let change = sync_change(previous, self.synced_revision, revision, |old| {
            state.change_since(old)
        });
        let full = (0, 0, doc.width as i32, doc.height as i32);
        let dirty = dirty.and_then(|rect| clip_dirty_rect(full.2, full.3, rect));
        let cached_size = wgpu::Extent3d {
            width: doc.width,
            height: doc.height,
            depth_or_array_layers: doc.layers.len() as u32,
        };
        // Visual mutations always advance `document_visual_revision`, so an
        // unchanged revision with no dirty rect cannot change eligibility,
        // pixels, opacity or layer metadata.
        if change.is_none()
            && dirty.is_none()
            && self
                .cache
                .as_ref()
                .is_some_and(|c| c.layers.size() == cached_size && c.filter == filter)
        {
            self.synced_revision = Some(revision);
            return true;
        }
        let Some(size) = self.supported_size_for(doc, revision) else {
            self.release();
            return false;
        };
        let size_key = (size.width, size.height, size.depth_or_array_layers);
        if let Some(failed) = self.failed {
            if failed == size_key {
                return false;
            }
            self.failed = None;
        }
        let mut previous = previous;
        if self.cache.as_ref().is_none_or(|c| c.layers.size() != size) {
            self.release();
            self.cache = Canvas::new(&self.device, &self.renderer, &self.pipeline, size, filter);
            previous = None;
        }
        let Some(cache) = &mut self.cache else {
            self.failed = Some(size_key);
            return false;
        };
        if cache.filter != filter {
            self.renderer.write().update_egui_texture_from_wgpu_texture(
                &self.device,
                &cache.output,
                filter,
                cache.id,
            );
            cache.filter = filter;
        }

        let change = sync_change(previous, self.synced_revision, revision, |old| {
            state.change_since(old)
        });
        let full = (0, 0, size.width as i32, size.height as i32);
        let dirty = dirty.and_then(|rect| clip_dirty_rect(full.2, full.3, rect));
        let upload_rect = upload_rect_for_change(
            change,
            dirty,
            full.2,
            full.3,
            state.brush_stroke_in_progress,
        );
        let region = match change {
            Some(VisualChange::Full | VisualChange::LayerProperties) => full,
            Some(VisualChange::Pixels { .. }) => match upload_rect {
                Some(rect) => rect,
                None => {
                    self.synced_revision = Some(revision);
                    return true;
                }
            },
            // A brush release may advance the revision with no new samples.
            None => match dirty {
                Some(rect) => rect,
                None => {
                    self.synced_revision = Some(revision);
                    return true;
                }
            },
        };
        let ok = checked(&self.device, || {
            let cache = self.cache.as_mut().unwrap();
            let mut batch = UploadBatch::new(
                &self.device,
                &self.queue,
                cache.staging.clone(),
                cache.strip.len() as u64,
                cache.staging_slots,
            );
            if change == Some(VisualChange::Full) {
                // Pack tiled sources in bounded strips, not a second full canvas.
                for (i, layer) in state.doc.layers.iter().enumerate() {
                    upload_layer_rect(
                        &mut cache.strip,
                        cache.strip_rows,
                        &mut batch,
                        &cache.layers,
                        i,
                        layer,
                        full,
                    );
                }
            } else if let Some(rect) = upload_rect {
                let active = state.doc.active_layer;
                match change {
                    Some(VisualChange::Pixels { layer, .. }) => {
                        upload_layer_rect(
                            &mut cache.strip,
                            cache.strip_rows,
                            &mut batch,
                            &cache.layers,
                            layer,
                            &state.doc.layers[layer],
                            rect,
                        );
                        // A shortcut can commit another layer mid-stroke; upload the
                        // active layer's live samples over the same union rectangle too.
                        if state.brush_stroke_in_progress && layer != active {
                            upload_layer_rect(
                                &mut cache.strip,
                                cache.strip_rows,
                                &mut batch,
                                &cache.layers,
                                active,
                                &state.doc.layers[active],
                                rect,
                            );
                        }
                    }
                    _ => {
                        upload_layer_rect(
                            &mut cache.strip,
                            cache.strip_rows,
                            &mut batch,
                            &cache.layers,
                            active,
                            &state.doc.layers[active],
                            rect,
                        );
                    }
                }
            }
            let encoder = batch.finish();
            cache.dispatch(
                &self.device,
                &self.queue,
                &self.pipeline,
                &state.doc,
                region,
                encoder,
            );
        });
        if ok.is_none() {
            self.release();
            self.failed = Some(size_key);
            return false;
        }
        self.synced_revision = Some(revision);
        true
    }
}

fn clip_dirty_rect(w: i32, h: i32, rect: DirtyRect) -> Option<DirtyRect> {
    let (x, y, rw, rh) = rect;
    let x0 = i64::from(x).clamp(0, i64::from(w));
    let y0 = i64::from(y).clamp(0, i64::from(h));
    let x1 = (i64::from(x) + i64::from(rw)).clamp(0, i64::from(w));
    let y1 = (i64::from(y) + i64::from(rh)).clamp(0, i64::from(h));
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some((x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32))
    }
}

fn upload_rect_for_change(
    change: Option<VisualChange>,
    dirty: Option<DirtyRect>,
    doc_w: i32,
    doc_h: i32,
    include_bounds: bool,
) -> Option<DirtyRect> {
    let bounds = match change {
        Some(VisualChange::Pixels { bounds, .. }) if include_bounds => {
            clip_dirty_rect(doc_w, doc_h, bounds)
        }
        _ => None,
    };
    union_dirty(bounds, dirty)
}

fn sync_change(
    previous: Option<u64>,
    synced_revision: Option<u64>,
    revision: u64,
    change_since: impl FnOnce(u64) -> VisualChange,
) -> Option<VisualChange> {
    let Some(previous) = previous else {
        // Tab switch, resize or explicit invalidation: never reuse another tab's texture.
        return Some(VisualChange::Full);
    };
    if previous == revision && synced_revision == Some(revision) {
        return None;
    }
    if previous == revision.wrapping_sub(1) && synced_revision == Some(previous) {
        return Some(change_since(previous));
    }
    Some(VisualChange::Full)
}

/// Pack the bounds, visible-layer count and compacted visible layers into the
/// params uniform words. Each visible layer becomes one word:
/// `layer_index | (opacity << 8)`. Returns the number of words written.
fn pack_params(
    words: &mut [[u8; 4]; PARAM_WORDS],
    bounds: [u32; 4],
    layers: impl Iterator<Item = (usize, u32)>,
) -> usize {
    let mut count = 0usize;
    for (layer_index, opacity) in layers {
        if opacity == 0 {
            continue;
        }
        if count >= MAX_LAYERS {
            break;
        }
        debug_assert!(layer_index < MAX_LAYERS);
        debug_assert!(opacity <= 255);
        let entry = (layer_index as u32 & 0xFF) | ((opacity & 0xFF) << 8);
        words[8 + count] = entry.to_le_bytes();
        count += 1;
    }
    let used = count.next_multiple_of(4);
    for word in &mut words[8 + count..8 + used] {
        *word = [0; 4];
    }
    words[0] = bounds[0].to_le_bytes();
    words[1] = bounds[1].to_le_bytes();
    words[2] = bounds[2].to_le_bytes();
    words[3] = bounds[3].to_le_bytes();
    words[4] = (count as u32).to_le_bytes();
    words[5] = [0; 4];
    words[6] = [0; 4];
    words[7] = [0; 4];
    8 + used
}

impl Drop for Compositor {
    fn drop(&mut self) {
        self.release();
    }
}

struct UploadBatch<'a> {
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    staging: wgpu::Buffer,
    slot_bytes: u64,
    slots: usize,
    next_slot: usize,
    encoder: Option<wgpu::CommandEncoder>,
}

impl<'a> UploadBatch<'a> {
    fn new(
        device: &'a wgpu::Device,
        queue: &'a wgpu::Queue,
        staging: wgpu::Buffer,
        slot_bytes: u64,
        slots: usize,
    ) -> Self {
        Self {
            device,
            queue,
            staging,
            slot_bytes,
            slots,
            next_slot: 0,
            encoder: None,
        }
    }

    fn upload(
        &mut self,
        texture: &wgpu::Texture,
        layer: usize,
        rect: DirtyRect,
        bytes: &[u8],
        stride: usize,
    ) {
        let (x, y, w, h) = rect;
        let size = stride * h as usize;
        debug_assert!(self.next_slot < self.slots);
        debug_assert!(size <= self.slot_bytes as usize);
        let offset = self.next_slot as u64 * self.slot_bytes;
        self.queue
            .write_buffer(&self.staging, offset, &bytes[..size]);
        let encoder = self
            .encoder
            .get_or_insert_with(|| self.device.create_command_encoder(&Default::default()));
        encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &self.staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset,
                    bytes_per_row: Some(stride as u32),
                    rows_per_image: None,
                },
            },
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: x as u32,
                    y: y as u32,
                    z: layer as u32,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width: w as u32,
                height: h as u32,
                depth_or_array_layers: 1,
            },
        );
        self.next_slot += 1;
        if self.next_slot == self.slots {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if let Some(encoder) = self.encoder.take() {
            self.queue.submit([encoder.finish()]);
        }
        self.next_slot = 0;
    }

    fn finish(mut self) -> Option<wgpu::CommandEncoder> {
        self.encoder.take()
    }
}

fn fill_strip_rows(
    layer: &Layer,
    x: i32,
    y: i32,
    w: i32,
    h: usize,
    stride: usize,
    bytes: &mut [u8],
) {
    let row_bytes = w as usize * 4;
    for row in 0..h {
        let src = ((y as usize + row) * layer.width as usize + x as usize) * 4;
        let dst = row * stride;
        layer
            .pixels
            .read_into(src, &mut bytes[dst..dst + row_bytes]);
    }
}

#[allow(clippy::too_many_arguments)]
fn upload_layer_rect(
    strip: &mut [u8],
    strip_rows: usize,
    batch: &mut UploadBatch<'_>,
    texture: &wgpu::Texture,
    layer_index: usize,
    layer: &Layer,
    rect: DirtyRect,
) {
    let (x, y, w, h) = rect;
    if w <= 0 || h <= 0 {
        return;
    }
    let row_bytes = w as usize * 4;
    let stride = row_bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
    let mut by = 0;
    while by < h {
        let band_h = (h - by).min(strip_rows as i32) as usize;
        let bytes = &mut strip[..stride * band_h];
        fill_strip_rows(layer, x, y + by, w, band_h, stride, bytes);
        batch.upload(
            texture,
            layer_index,
            (x, y + by, w, band_h as i32),
            bytes,
            stride,
        );
        by += band_h as i32;
    }
}

impl Canvas {
    fn new(
        device: &wgpu::Device,
        renderer: &Arc<eframe::egui::mutex::RwLock<eframe::egui_wgpu::Renderer>>,
        pipeline: &wgpu::ComputePipeline,
        size: wgpu::Extent3d,
        filter: wgpu::FilterMode,
    ) -> Option<Self> {
        use wgpu::TextureUsages as Usage;
        let row_bytes = size.width as usize * 4;
        let row_stride = row_bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
        let strip_rows = (size.height as usize).min(STRIP_ROWS);
        let slot_bytes = row_stride * strip_rows;
        let staging_slots = staging_slots_for(slot_bytes);
        let (layers, output, params, bindings, staging) = checked(device, || {
            let desc = wgpu::TextureDescriptor {
                label: Some("Canvas layers"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Uint,
                usage: Usage::TEXTURE_BINDING | Usage::COPY_DST,
                view_formats: &[],
            };
            let layers = device.create_texture(&desc);
            let output = device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some("Canvas composite"),
                    size: wgpu::Extent3d {
                        depth_or_array_layers: 1,
                        ..size
                    },
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: Usage::TEXTURE_BINDING
                        | Usage::STORAGE_BINDING
                        | if cfg!(test) {
                            Usage::COPY_SRC
                        } else {
                            Usage::empty()
                        },
                    ..desc
                })
                .create_view(&Default::default());
            let params = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("Canvas bounds and opacity"),
                size: PARAM_BYTES as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Canvas composite"),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(
                            &layers.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&output),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: params.as_entire_binding(),
                    },
                ],
            });
            let staging = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("Canvas upload staging"),
                size: (slot_bytes * staging_slots) as u64,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            (layers, output, params, bindings, staging)
        })?;
        let id = renderer
            .write()
            .register_native_texture(device, &output, filter);
        Some(Self {
            layers,
            output,
            params,
            bindings,
            id,
            filter,
            strip: vec![0u8; slot_bytes],
            strip_rows,
            staging,
            staging_slots,
            params_words: [[0u8; 4]; PARAM_WORDS],
        })
    }

    fn dispatch(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipeline: &wgpu::ComputePipeline,
        doc: &Document,
        rect: DirtyRect,
        encoder: Option<wgpu::CommandEncoder>,
    ) {
        let (x, y, w, h) = rect;
        let bounds = [x as u32, y as u32, w as u32, h as u32];
        let layers = doc
            .layers
            .iter()
            .enumerate()
            .map(|(i, layer)| (i, layer_opacity_word(layer)));
        let len = pack_params(&mut self.params_words, bounds, layers);
        queue.write_buffer(&self.params, 0, self.params_words[..len].as_flattened());
        let mut encoder =
            encoder.unwrap_or_else(|| device.create_command_encoder(&Default::default()));
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &self.bindings, &[]);
            pass.dispatch_workgroups((w as u32).div_ceil(8), (h as u32).div_ceil(8), 1);
        }
        queue.submit([encoder.finish()]);
    }
}

#[cfg(test)]
impl Compositor {
    /// Only tests read the composite back. Check all four channels, including
    /// low-alpha pixels that would disappear over the checkerboard in a screenshot.
    pub(super) fn assert_matches(&self, doc: &Document) {
        let texture = self.cache.as_ref().unwrap().output.texture();
        let row = doc.width * 4;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let stride = row.next_multiple_of(align);
        let device = &self.device;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(stride) * u64::from(doc.height),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    bytes_per_row: Some(stride),
                    ..Default::default()
                },
            },
            texture.size(),
        );
        let submission = self.queue.submit([encoder.finish()]);
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, |result| result.unwrap());
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(std::time::Duration::from_secs(10)),
            })
            .unwrap();
        let data = buffer.slice(..).get_mapped_range().unwrap();
        let expected = doc.composite();
        for (y, pixels) in expected.chunks_exact(row as usize).enumerate() {
            let start = y * stride as usize;
            assert_eq!(&data[start..start + row as usize], pixels, "row {y}");
        }
    }
}

#[test]
fn unsupported_stacks_stay_on_cpu() {
    let mut limits = wgpu::Limits::default();
    let mut doc = Document::new(64, 64);
    assert!(supported_size(&doc, &limits).is_none());
    doc.add_layer();
    assert!(supported_size(&doc, &limits).is_some());
    for mode in [BlendMode::Add, BlendMode::Multiply] {
        doc.layers[0].blend = mode;
        assert!(supported_size(&doc, &limits).is_none());
    }
    doc.layers[0].blend = BlendMode::Normal;
    limits.max_texture_dimension_2d = 32;
    assert!(supported_size(&doc, &limits).is_none());
    limits.max_texture_dimension_2d = 128;
    limits.max_texture_array_layers = 1;
    assert!(supported_size(&doc, &limits).is_none());
}

#[test]
fn shader_params_layout_matches_wgsl() {
    // composite.wgsl: origin vec2u + extent vec2u + info vec2u + pad vec2u +
    // packed array<vec4u, 64>.
    let wgsl = include_str!("composite.wgsl");
    assert!(wgsl.contains("packed: array<vec4u, 64>"));
    assert_eq!(MAX_LAYERS, 64 * 4);
    assert_eq!(PARAM_BYTES, 32 + 64 * 16);
    assert_eq!(PARAM_WORDS, PARAM_BYTES / 4);
}

#[test]
fn param_upload_writes_only_used_words() {
    let mut words = [[0u8; 4]; PARAM_WORDS];
    for n in 2..=MAX_LAYERS {
        let layers = (0..n).map(|i| (i, (i % 256) as u32));
        let len = pack_params(&mut words, [1, 2, 3, 4], layers);
        let visible = (0..n).filter(|i| i % 256 != 0).count();
        let written = words[..len].as_flattened();
        assert_eq!(written.len(), 32 + 16 * visible.div_ceil(4));
        assert!(written.len() <= PARAM_BYTES);
        assert_eq!(&written[..4], &1u32.to_le_bytes()[..]);
        assert_eq!(&written[4..8], &2u32.to_le_bytes()[..]);
        assert_eq!(&written[8..12], &3u32.to_le_bytes()[..]);
        assert_eq!(&written[12..16], &4u32.to_le_bytes()[..]);
        assert_eq!(&written[16..20], &(visible as u32).to_le_bytes()[..]);
        let mut k = 0;
        for i in 0..n {
            let op = (i % 256) as u32;
            if op == 0 {
                continue;
            }
            let at = 32 + 4 * k;
            let expected = i as u32 | (op << 8);
            assert_eq!(&written[at..at + 4], &expected.to_le_bytes()[..]);
            k += 1;
        }
        for j in k..visible.next_multiple_of(4) {
            let at = 32 + 4 * j;
            assert_eq!(&written[at..at + 4], &0u32.to_le_bytes()[..]);
        }
    }
}

#[test]
fn upload_row_stride_is_256_aligned() {
    for width in [1u32, 7, 63, 64, 65, 70, 800, 1000, 4096, 16384] {
        let row_bytes = width as usize * 4;
        let stride = row_bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
        assert_eq!(stride % wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize, 0);
        assert!(stride >= row_bytes);
        assert!(stride - row_bytes < wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
        let strip = width as usize * 4;
        let strip_stride = strip.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
        let strip_rows = 64usize;
        let slot_bytes = strip_stride * strip_rows;
        let slots = staging_slots_for(slot_bytes);
        assert!((1..=MAX_STAGING_SLOTS).contains(&slots));
        assert!(slot_bytes * slots <= STAGING_BUDGET_BYTES.max(slot_bytes));
        // Any dirty rect within the document fits in one staging slot.
        assert!(stride * 64 <= slot_bytes);
    }
}

#[test]
fn fill_strip_rows_respects_aligned_stride_and_clears_tiles() {
    let w = 70usize;
    let h = 5usize;
    let mut layer = Layer::new(w as u32, h as u32, "strip");
    let mut data = vec![0u8; w * h * 4];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i * 37 + 11) as u8;
    }
    layer.pixels.copy_from_slice(&data);
    // A rect starting mid-scanline and crossing the 64-pixel tile boundary.
    let x = 3i32;
    let y = 1i32;
    let rw = 66usize;
    let rh = 3usize;
    let row_bytes = rw * 4;
    let stride = row_bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
    let mut strip = vec![0xAAu8; stride * rh];
    fill_strip_rows(&layer, x, y, rw as i32, rh, stride, &mut strip);
    for row in 0..rh {
        let expected_start = ((y as usize + row) * w + x as usize) * 4;
        let dst = row * stride;
        assert_eq!(
            &strip[dst..dst + row_bytes],
            &data[expected_start..expected_start + row_bytes],
            "row {row}"
        );
        assert!(strip[dst + row_bytes..dst + stride]
            .iter()
            .all(|&b| b == 0xAA));
    }
}

#[test]
fn clip_dirty_rect_clips_negative_origin_and_oversize_rects() {
    assert_eq!(clip_dirty_rect(64, 64, (-3, -2, 5, 5)), Some((0, 0, 2, 3)));
    assert_eq!(
        clip_dirty_rect(64, 64, (60, 60, 10, 10)),
        Some((60, 60, 4, 4))
    );
    assert_eq!(clip_dirty_rect(64, 64, (-10, 0, 5, 5)), None);
    assert_eq!(clip_dirty_rect(64, 64, (70, 0, 5, 5)), None);
}

#[test]
fn sync_change_requires_contiguous_synced_revision() {
    let pixels = VisualChange::Pixels {
        layer: 1,
        bounds: (2, 3, 4, 5),
    };
    assert_eq!(sync_change(Some(10), Some(10), 10, |_| pixels), None);
    assert_eq!(sync_change(Some(9), Some(9), 10, |_| pixels), Some(pixels));
    // A tab switch with the same revision number must still refresh fully.
    assert_eq!(
        sync_change(None, Some(10), 10, |_| pixels),
        Some(VisualChange::Full)
    );
    // The GPU skipped a revision (in-stack float bypass): force a full refresh.
    assert_eq!(
        sync_change(Some(10), Some(9), 10, |_| pixels),
        Some(VisualChange::Full)
    );
    assert_eq!(
        sync_change(Some(9), Some(8), 10, |_| pixels),
        Some(VisualChange::Full)
    );
    assert_eq!(
        sync_change(None, Some(9), 10, |_| pixels),
        Some(VisualChange::Full)
    );
    assert_eq!(
        sync_change(Some(8), Some(8), 10, |_| pixels),
        Some(VisualChange::Full)
    );
}

#[test]
fn upload_rect_unions_pixel_bounds_and_dirty_rect() {
    let pixels = |bounds| Some(VisualChange::Pixels { layer: 0, bounds });
    assert_eq!(
        upload_rect_for_change(pixels((10, 10, 5, 5)), None, 64, 64, true),
        Some((10, 10, 5, 5))
    );
    assert_eq!(
        upload_rect_for_change(pixels((10, 10, 5, 5)), Some((12, 12, 5, 5)), 64, 64, true),
        Some((10, 10, 7, 7))
    );
    assert_eq!(
        upload_rect_for_change(pixels((70, 70, 5, 5)), None, 64, 64, true),
        None
    );
    assert_eq!(
        upload_rect_for_change(
            pixels((0, 0, 2, 2)),
            clip_dirty_rect(64, 64, (100, 100, 5, 5)),
            64,
            64,
            true
        ),
        Some((0, 0, 2, 2))
    );
    // `dirty` is already clipped by `sync`; bounds still clip here.
    assert_eq!(
        upload_rect_for_change(
            None,
            clip_dirty_rect(64, 64, (100, 100, 5, 5)),
            64,
            64,
            true
        ),
        None
    );
    assert_eq!(
        upload_rect_for_change(pixels((-3, -2, 5, 5)), None, 64, 64, true),
        Some((0, 0, 2, 3))
    );
    assert_eq!(
        upload_rect_for_change(None, Some((4, 4, 3, 3)), 64, 64, true),
        Some((4, 4, 3, 3))
    );
    // Outside a stroke the tail dirty rect is enough; bounds would re-upload the whole stroke.
    assert_eq!(
        upload_rect_for_change(pixels((10, 10, 5, 5)), Some((12, 12, 2, 2)), 64, 64, false),
        Some((12, 12, 2, 2))
    );
}

#[test]
#[ignore = "requires a compute-capable wgpu adapter"]
fn gpu_compositor_handles_many_layers_without_latching_failure() {
    use eframe::egui_wgpu::{RendererOptions, WgpuSetup};

    let rs = egui_kittest::wgpu::create_render_state(
        WgpuSetup::without_display_handle(),
        RendererOptions::default(),
    );
    eprintln!("GPU test adapter: {:?}", rs.adapter.get_info());
    let mut compositor = Compositor::new(&rs).expect("compute-capable adapter");
    for layers in [62, MAX_LAYERS] {
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        for _ in 1..layers {
            state.doc.add_layer();
        }
        for (i, layer) in state.doc.layers.iter_mut().enumerate() {
            let mut pixels = Vec::with_capacity(8 * 8 * 4);
            for p in 0..8 * 8 {
                let a = (p * 31 + i * 17) as u8;
                pixels.extend_from_slice(&[a / 5, a / 3, a, a]);
            }
            crate::tools::clear_rect(layer, 0, 0, 8, 8);
            crate::tools::paste_rect(layer, 0, 0, 8, 8, &pixels);
            layer.opacity = 1.0 - (i % 5) as f32 * 0.2;
            layer.visible = i % 7 != 3;
        }
        assert!(compositor.sync(&state, None, None, TextureFilter::Nearest));
        assert!(compositor.failed.is_none());
        compositor.assert_matches(&state.doc);
    }
}

#[test]
#[ignore = "requires a compute-capable wgpu adapter"]
fn gpu_compositor_staged_strips_match_cpu_for_unaligned_canvas() {
    use eframe::egui_wgpu::{RendererOptions, WgpuSetup};

    let rs = egui_kittest::wgpu::create_render_state(
        WgpuSetup::without_display_handle(),
        RendererOptions::default(),
    );
    let mut compositor = Compositor::new(&rs).expect("compute-capable adapter");
    // Width 70 is not a 64-pixel / 256-byte copy alignment; height 130 spans
    // multiple 64-row strips and a partial final strip.
    let mut state = AppState::new();
    state.doc = Document::new(70, 130);
    for _ in 1..4 {
        state.doc.add_layer();
    }
    for (i, layer) in state.doc.layers.iter_mut().enumerate() {
        let mut pixels = Vec::with_capacity(70 * 130 * 4);
        for p in 0..70 * 130usize {
            let a = ((p * 17 + i * 53) % 256) as u8;
            pixels.extend_from_slice(&[a / 4, a / 2, a, a]);
        }
        crate::tools::clear_rect(layer, 0, 0, 70, 130);
        crate::tools::paste_rect(layer, 0, 0, 70, 130, &pixels);
        layer.opacity = [1.0f32, 0.5, 0.0, 0.86][i];
        layer.visible = i != 2;
    }
    assert!(compositor.sync(&state, None, None, TextureFilter::Nearest));
    assert!(compositor.failed.is_none());
    compositor.assert_matches(&state.doc);

    // Incremental dirty-rect upload across the strip boundary.
    let previous_revision = state.document_visual_revision;
    let layer = &mut state.doc.layers[1];
    let mut patch = Vec::with_capacity(17 * 23 * 4);
    for p in 0..17 * 23usize {
        let a = ((p * 29 + 7) % 256) as u8;
        patch.extend_from_slice(&[a, a / 3, a / 2, a]);
    }
    crate::tools::clear_rect(layer, 61, 70, 17, 23);
    crate::tools::paste_rect(layer, 61, 70, 17, 23, &patch);
    state.bump_layer_pixels_bounds(1, (61, 70, 17, 23));
    assert!(compositor.sync(
        &state,
        Some(previous_revision),
        Some((61, 70, 17, 23)),
        TextureFilter::Nearest,
    ));
    assert!(compositor.failed.is_none());
    compositor.assert_matches(&state.doc);

    // Visibility/opacity changes reuse params/bindings and re-dispatch the full canvas.
    let previous_revision = state.document_visual_revision;
    state.doc.layers[1].visible = false;
    state.doc.layers[3].opacity = 0.25;
    state.bump_layer_properties(1);
    assert!(compositor.sync(&state, Some(previous_revision), None, TextureFilter::Linear,));
    assert!(compositor.failed.is_none());
    compositor.assert_matches(&state.doc);
}

#[test]
#[ignore = "requires a compute-capable wgpu adapter; timing + peak RSS harness"]
fn gpu_full_upload_peak_rss_harness() {
    use eframe::egui_wgpu::{RendererOptions, WgpuSetup};
    use std::time::Instant;

    let rs = egui_kittest::wgpu::create_render_state(
        WgpuSetup::without_display_handle(),
        RendererOptions::default(),
    );
    let mut compositor = Compositor::new(&rs).expect("compute-capable adapter");
    let w = 2048u32;
    let h = 2048u32;
    let len = (w * h * 4) as usize;
    let mut pixels = vec![0u8; len];
    let mut seed = 0x1234_5678u32;
    for px in pixels.as_chunks_mut::<4>().0 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let a = (seed >> 24) as u8;
        px[0] = a / 2;
        px[1] = a / 3;
        px[2] = a;
        px[3] = a;
    }
    let mut state = AppState::new();
    state.doc = Document::new(w, h);
    for _ in 1..4 {
        state.doc.add_layer();
    }
    for (i, layer) in state.doc.layers.iter_mut().enumerate() {
        layer.pixels.copy_from_slice(&pixels);
        layer.opacity = [1.0f32, 0.75, 0.5, 0.25][i];
        layer.visible = i != 2;
    }
    drop(pixels);
    let t = Instant::now();
    assert!(compositor.sync(&state, None, None, TextureFilter::Nearest));
    let full_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert!(compositor.failed.is_none());
    let prev = state.document_visual_revision;
    let mut best = f64::MAX;
    for _ in 0..3 {
        let t = Instant::now();
        assert!(compositor.sync(&state, Some(prev), None, TextureFilter::Nearest));
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        if ms < best {
            best = ms;
        }
    }
    println!("bench gpu full upload {w}x{h} 4 layers: first={full_ms:.2} ms idle={best:.3} ms");
}
