//! Optional canvas compositor (`WOOLY_PAINT_GPU=1`). The document remains the
//! source of truth; only the displayed composite lives exclusively on the GPU.

use crate::document::{BlendMode, Document};
use crate::state::{AppState, VisualChange};
use crate::tools::{copy_rect, union_dirty, DirtyRect};
use eframe::{egui_wgpu::RenderState, wgpu};
use egui::{TextureFilter, TextureId};
use std::future::Future;
use std::task::{Context, Poll, Waker};

// Bound the resident texture array plus its output, even on adapters that
// advertise much higher dimension limits. Only the active tab is resident.
const MAX_BYTES: u64 = 512 * 1024 * 1024;
const MAX_LAYERS: usize = 256;
const PARAM_BYTES: usize = 16 + MAX_LAYERS * 4;

pub(super) struct Compositor {
    rs: RenderState,
    pipeline: wgpu::ComputePipeline,
    cache: Option<Canvas>,
    /// Size whose allocation/validation failed; a different document size retries.
    failed: Option<(u32, u32, u32)>,
    /// Document visual revision currently resident in `cache`.
    synced_revision: Option<u64>,
}

struct Canvas {
    layers: wgpu::Texture,
    output: wgpu::TextureView,
    params: wgpu::Buffer,
    bindings: wgpu::BindGroup,
    id: TextureId,
    filter: wgpu::FilterMode,
}

// Native wgpu returns ready futures for error scopes. Never block the UI or
// install a global error handler on eframe's shared device.
fn checked<T>(device: &wgpu::Device, f: impl FnOnce() -> T) -> Option<T> {
    let oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let value = f();
    for scope in [validation, internal, oom] {
        match std::pin::pin!(scope.pop()).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(None) => {}
            Poll::Ready(Some(err)) => {
                eprintln!("GPU canvas unavailable; using CPU: {err}");
                return None;
            }
            Poll::Pending => return None,
        }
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
            let module = rs
                .device
                .create_shader_module(wgpu::include_wgsl!("composite.wgsl"));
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
            rs: rs.clone(),
            pipeline,
            cache: None,
            failed: None,
            synced_revision: None,
        })
    }

    pub(super) fn texture_id(&self) -> Option<TextureId> {
        self.cache.as_ref().map(|c| c.id)
    }

    fn release(&mut self) {
        if let Some(cache) = self.cache.take() {
            self.rs.renderer.write().free_texture(&cache.id);
        }
        self.synced_revision = None;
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
        let Some(size) = supported_size(&state.doc, &self.rs.device.limits()) else {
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
        let filter = match filter {
            TextureFilter::Nearest => wgpu::FilterMode::Nearest,
            TextureFilter::Linear => wgpu::FilterMode::Linear,
        };
        let mut previous = previous;
        if self.cache.as_ref().is_none_or(|c| c.layers.size() != size) {
            self.release();
            self.cache = Canvas::new(&self.rs, &self.pipeline, size, filter);
            previous = None;
        }
        let Some(cache) = &mut self.cache else {
            self.failed = Some(size_key);
            return false;
        };
        if cache.filter != filter {
            self.rs
                .renderer
                .write()
                .update_egui_texture_from_wgpu_texture(
                    &self.rs.device,
                    &cache.output,
                    filter,
                    cache.id,
                );
            cache.filter = filter;
        }

        let revision = state.document_visual_revision;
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
        let ok = checked(&self.rs.device, || {
            if change == Some(VisualChange::Full) {
                // Pack tiled sources in bounded strips, not a second full canvas.
                let rows = size.height.min(64);
                let stride = size.width as usize * 4;
                let mut strip = vec![0; stride * rows as usize];
                for (i, layer) in state.doc.layers.iter().enumerate() {
                    for y in (0..size.height).step_by(rows as usize) {
                        let h = rows.min(size.height - y);
                        let bytes = &mut strip[..stride * h as usize];
                        layer.pixels.read_into(y as usize * stride, bytes);
                        cache.upload(&self.rs.queue, i, (0, y as i32, full.2, h as i32), bytes);
                    }
                }
            } else if let Some(rect @ (x, y, w, h)) = upload_rect {
                let active = state.doc.active_layer;
                match change {
                    Some(VisualChange::Pixels { layer, .. }) => {
                        let patch = copy_rect(&state.doc.layers[layer], x, y, w, h);
                        cache.upload(&self.rs.queue, layer, rect, &patch);
                        // A shortcut can commit another layer mid-stroke; upload the
                        // active layer's live samples over the same union rectangle too.
                        if state.brush_stroke_in_progress && layer != active {
                            let patch = copy_rect(&state.doc.layers[active], x, y, w, h);
                            cache.upload(&self.rs.queue, active, rect, &patch);
                        }
                    }
                    _ => {
                        let patch = copy_rect(&state.doc.layers[active], x, y, w, h);
                        cache.upload(&self.rs.queue, active, rect, &patch);
                    }
                }
            }
            cache.dispatch(&self.rs, &self.pipeline, &state.doc, region);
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
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + rw).min(w);
    let y1 = (y + rh).min(h);
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some((x0, y0, x1 - x0, y1 - y0))
    }
}

fn upload_rect_for_change(
    change: Option<VisualChange>,
    dirty: Option<DirtyRect>,
    doc_w: i32,
    doc_h: i32,
    include_bounds: bool,
) -> Option<DirtyRect> {
    let dirty = dirty.and_then(|rect| clip_dirty_rect(doc_w, doc_h, rect));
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

/// Pack the bounds and per-layer opacity words uploaded to the params uniform.
/// Each row is one little-endian u32, so the returned length is in words.
fn pack_params(
    words: &mut [[u8; 4]; 4 + MAX_LAYERS],
    bounds: [u32; 4],
    opacity: impl Iterator<Item = u32>,
) -> usize {
    let mut len = 0;
    for (dst, value) in words.iter_mut().zip(bounds.into_iter().chain(opacity)) {
        *dst = value.to_le_bytes();
        len += 1;
    }
    len
}

impl Drop for Compositor {
    fn drop(&mut self) {
        self.release();
    }
}

impl Canvas {
    fn new(
        rs: &RenderState,
        pipeline: &wgpu::ComputePipeline,
        size: wgpu::Extent3d,
        filter: wgpu::FilterMode,
    ) -> Option<Self> {
        use wgpu::TextureUsages as Usage;
        let device = &rs.device;
        let (layers, output, params, bindings) = checked(device, || {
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
            (layers, output, params, bindings)
        })?;
        let id = rs
            .renderer
            .write()
            .register_native_texture(device, &output, filter);
        Some(Self {
            layers,
            output,
            params,
            bindings,
            id,
            filter,
        })
    }

    fn upload(&self, queue: &wgpu::Queue, layer: usize, rect: DirtyRect, bytes: &[u8]) {
        let (x, y, w, h) = rect;
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                origin: wgpu::Origin3d {
                    x: x as u32,
                    y: y as u32,
                    z: layer as u32,
                },
                ..self.layers.as_image_copy()
            },
            bytes,
            wgpu::TexelCopyBufferLayout {
                bytes_per_row: Some(w as u32 * 4),
                ..Default::default()
            },
            wgpu::Extent3d {
                width: w as u32,
                height: h as u32,
                depth_or_array_layers: 1,
            },
        );
    }

    fn dispatch(
        &self,
        rs: &RenderState,
        pipeline: &wgpu::ComputePipeline,
        doc: &Document,
        rect: DirtyRect,
    ) {
        let (x, y, w, h) = rect;
        let mut words = [[0; 4]; 4 + MAX_LAYERS];
        let opacity = doc.layers.iter().map(|layer| {
            if layer.visible {
                (layer.opacity.clamp(0.0, 1.0) * 255.0 + 0.5) as u32
            } else {
                0
            }
        });
        let bounds = [x as u32, y as u32, w as u32, h as u32];
        let len = pack_params(&mut words, bounds, opacity);
        rs.queue.write_buffer(&self.params, 0, words[..len].as_flattened());
        let mut encoder = rs.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &self.bindings, &[]);
            pass.dispatch_workgroups((w as u32).div_ceil(8), (h as u32).div_ceil(8), 1);
        }
        rs.queue.submit([encoder.finish()]);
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
        let device = &self.rs.device;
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
        let submission = self.rs.queue.submit([encoder.finish()]);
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
    // composite.wgsl: origin vec2u + extent vec2u + opacity array<vec4u, 64>.
    assert_eq!(MAX_LAYERS, 64 * 4);
    assert_eq!(PARAM_BYTES, 16 + 64 * 16);
}

#[test]
fn param_upload_writes_only_used_words() {
    let mut words = [[0u8; 4]; 4 + MAX_LAYERS];
    for n in 2..=MAX_LAYERS {
        let opacity = (0..n as u32).map(|i| i % 256);
        let len = pack_params(&mut words, [1, 2, 3, 4], opacity);
        let written = words[..len].as_flattened();
        assert_eq!(written.len(), 16 + 4 * n);
        assert!(written.len() <= PARAM_BYTES);
        assert_eq!(&written[..4], &1u32.to_le_bytes()[..]);
        assert_eq!(&written[4..8], &2u32.to_le_bytes()[..]);
        assert_eq!(&written[8..12], &3u32.to_le_bytes()[..]);
        assert_eq!(&written[12..16], &4u32.to_le_bytes()[..]);
        for i in 0..n {
            let at = 16 + 4 * i;
            assert_eq!(&written[at..at + 4], &((i % 256) as u32).to_le_bytes()[..]);
        }
    }
}

#[test]
fn sync_change_requires_contiguous_synced_revision() {
    let pixels = VisualChange::Pixels {
        layer: 1,
        bounds: (2, 3, 4, 5),
    };
    assert_eq!(sync_change(Some(10), Some(10), 10, |_| pixels), None);
    assert_eq!(
        sync_change(Some(9), Some(9), 10, |_| pixels),
        Some(pixels)
    );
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
    let pixels = |bounds| {
        Some(VisualChange::Pixels {
            layer: 0,
            bounds,
        })
    };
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
        upload_rect_for_change(pixels((0, 0, 2, 2)), Some((100, 100, 5, 5)), 64, 64, true),
        Some((0, 0, 2, 2))
    );
    assert_eq!(
        upload_rect_for_change(None, Some((100, 100, 5, 5)), 64, 64, true),
        None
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
        }
        assert!(compositor.sync(&state, None, None, TextureFilter::Nearest));
        assert!(compositor.failed.is_none());
        compositor.assert_matches(&state.doc);
    }
}
