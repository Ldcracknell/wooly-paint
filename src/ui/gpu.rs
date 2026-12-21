//! Optional canvas compositor (`WOOLY_PAINT_GPU=1`). The document remains the
//! source of truth; only the displayed composite lives exclusively on the GPU.

use crate::document::{BlendMode, Document};
use crate::state::{AppState, VisualChange};
use crate::tools::{copy_rect, DirtyRect};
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
    failed: bool,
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
            failed: false,
        })
    }

    pub(super) fn texture_id(&self) -> Option<TextureId> {
        self.cache.as_ref().map(|c| c.id)
    }

    fn release(&mut self) {
        if let Some(cache) = self.cache.take() {
            self.rs.renderer.write().free_texture(&cache.id);
        }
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
        if self.failed {
            return false;
        }
        let Some(size) = supported_size(&state.doc, &self.rs.device.limits()) else {
            self.release();
            return false;
        };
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
            self.failed = true;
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

        let change = match previous {
            Some(old) if old == state.document_visual_revision => None,
            Some(old) => Some(state.change_since(old)),
            None => Some(VisualChange::Full),
        };
        let full = (0, 0, size.width as i32, size.height as i32);
        let region = match change {
            Some(VisualChange::Full | VisualChange::LayerProperties) => full,
            // A brush release may advance the revision with no new samples.
            _ => match dirty {
                Some(rect) => rect,
                None => return true,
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
            } else if let Some(rect @ (x, y, w, h)) = dirty {
                let i = match change {
                    Some(VisualChange::Pixels { layer, .. }) => layer,
                    _ => state.doc.active_layer,
                };
                let patch = copy_rect(&state.doc.layers[i], x, y, w, h);
                cache.upload(&self.rs.queue, i, rect, &patch);
                // A shortcut can undo a different layer in the same frame as
                // pointer-down. The dirty rectangle then covers both changes.
                if state.brush_stroke_in_progress && i != state.doc.active_layer {
                    let active = state.doc.active_layer;
                    let patch = copy_rect(&state.doc.layers[active], x, y, w, h);
                    cache.upload(&self.rs.queue, active, rect, &patch);
                }
            }
            cache.dispatch(&self.rs, &self.pipeline, &state.doc, region);
        });
        if ok.is_none() {
            self.release();
            self.failed = true;
            return false;
        }
        true
    }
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
        for (dst, value) in words.iter_mut().zip(bounds.into_iter().chain(opacity)) {
            *dst = value.to_le_bytes();
        }
        rs.queue.write_buffer(
            &self.params,
            0,
            words[..4 + doc.layers.len()].as_flattened(),
        );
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
