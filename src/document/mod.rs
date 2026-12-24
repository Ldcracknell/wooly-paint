pub(crate) mod composite;
pub mod filters;
mod history;
pub mod layer;
pub mod pixels;
pub mod psd;

pub use composite::{
    blend_layer_premul, composite_layers, composite_layers_from_below_into,
    composite_layers_from_below_region_into, composite_layers_prefix_into, premul_to_straight_rgba,
    straight_to_premul,
};
pub use history::{History, HistoryRestore, LayerMetaSnapshot};
pub use layer::{BlendMode, Layer};
use pixels::{
    classify_result_tile, compact_tile, tile_has_hidden_rgb, LayerPixels, Tile, CLEAR, SIDE,
    TILE_BYTES,
};

use anyhow::{bail, Context, Result};
use image::{ImageBuffer, ImageFormat, RgbImage, RgbaImage};
use rayon::prelude::*;
use std::fs::{self, File};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ScaleFilter {
    Nearest,
    #[default]
    Bilinear,
    Bicubic,
    Lanczos3,
}

pub const MAX_CANVAS_DIMENSION: u32 = 16384;
const MAX_CANVAS_PIXELS: u64 = (MAX_CANVAS_DIMENSION as u64) * (MAX_CANVAS_DIMENSION as u64);
const MAX_CANVAS_RGBA_BYTES: u64 = MAX_CANVAS_PIXELS * 4;
static SAVE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_ORA_STACK_XML_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ORA_LAYERS: usize = 1000;
const MAX_ORA_LAYER_PNG_BYTES: u64 = MAX_CANVAS_RGBA_BYTES + 1024 * 1024;
const MAX_ORA_PARALLEL_DECODE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ORA_PARALLEL_DECODERS: usize = 4;

fn decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_CANVAS_RGBA_BYTES + 64 * 1024 * 1024);
    limits
}

fn premultiply_rows_in_place(buf: &mut [u8], row_bytes: usize) {
    if row_bytes > 0 && buf.len() >= 256 * 1024 {
        buf.par_chunks_exact_mut(row_bytes)
            .for_each(composite::premultiply_in_place);
    } else {
        composite::premultiply_in_place(buf);
    }
}

fn unpremultiply_rows_in_place(buf: &mut [u8], row_bytes: usize) {
    if row_bytes > 0 && buf.len() >= 256 * 1024 {
        buf.par_chunks_exact_mut(row_bytes)
            .for_each(composite::unpremultiply_in_place);
    } else {
        composite::unpremultiply_in_place(buf);
    }
}

#[derive(Clone)]
pub struct Document {
    pub width: u32,
    pub height: u32,
    pub layers: Vec<Layer>,
    pub active_layer: usize,
    pub path: Option<PathBuf>,
}

impl Document {
    pub fn new(width: u32, height: u32) -> Self {
        Self::new_filled(width, height, [255; 4])
    }

    pub fn new_filled(width: u32, height: u32, color: [u8; 4]) -> Self {
        let bg = Layer::from_pixels(
            width,
            height,
            "Background",
            LayerPixels::new_filled(width, height, color),
        );
        Self {
            width,
            height,
            layers: vec![bg],
            active_layer: 0,
            path: None,
        }
    }

    pub fn active_layer_mut(&mut self) -> Option<&mut Layer> {
        self.layers.get_mut(self.active_layer)
    }

    pub fn active_layer_ref(&self) -> Option<&Layer> {
        self.layers.get(self.active_layer)
    }

    pub fn composite(&self) -> Vec<u8> {
        composite_layers(self.width, self.height, &self.layers)
    }

    /// Single-layer import: any raster format enabled on the `image` dependency (not OpenRaster).
    #[cfg(test)]
    pub fn load_raster_image(path: &Path) -> Result<Self> {
        Self::load_raster_image_with_notice(path).map(|(doc, _)| doc)
    }

    /// Single-layer import that also reports user-facing notices (such as multi-frame GIF truncation).
    pub fn load_raster_image_with_notice(path: &Path) -> Result<(Self, Option<String>)> {
        use image::{AnimationDecoder, GenericImageView, ImageDecoder};

        let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let format = {
            let mut reader = image::ImageReader::new(std::io::BufReader::new(&mut file))
                .with_guessed_format()
                .with_context(|| format!("detect format {}", path.display()))?;
            reader.limits(decode_limits());
            let format = reader.format();
            let (width, height) = reader
                .into_dimensions()
                .with_context(|| format!("read dimensions {}", path.display()))?;
            validate_canvas_dimensions(width, height)?;
            format
        };
        file.seek(SeekFrom::Start(0))
            .context("rewind raster image")?;
        let (img, notice) = if format == Some(ImageFormat::Gif) {
            let mut dec = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(&mut file))
                .context("decode GIF")?;
            dec.set_limits(decode_limits())
                .context("set GIF decode limits")?;
            let (dw, dh) = dec.dimensions();
            validate_canvas_dimensions(dw, dh)?;
            let mut frames = dec.into_frames();
            let first = frames
                .next()
                .context("decode GIF")?
                .context("decode GIF frame")?;
            let notice = frames
                .next()
                .is_some()
                .then(|| "Animated GIF: loaded first frame only".to_string());
            (image::DynamicImage::ImageRgba8(first.into_buffer()), notice)
        } else {
            let mut reader = image::ImageReader::new(std::io::BufReader::new(&mut file))
                .with_guessed_format()
                .with_context(|| format!("detect format {}", path.display()))?;
            reader.limits(decode_limits());
            let img = reader
                .decode()
                .with_context(|| format!("decode {}", path.display()))?;
            (img, None)
        };
        let (width, height) = img.dimensions();
        validate_canvas_dimensions(width, height)?;
        let has_alpha = img.color().has_alpha();
        let mut premul = img.into_rgba8().into_raw();
        if has_alpha {
            premultiply_rows_in_place(&mut premul, width as usize * 4);
        }
        let layer = Layer::from_premul(width, height, "Background", &premul);

        Ok((
            Self {
                width,
                height,
                layers: vec![layer],
                active_layer: 0,
                path: Some(path.to_path_buf()),
            },
            notice,
        ))
    }

    /// Save flattened composite to PNG, JPEG (flattened onto white RGB), WebP, BMP, or GIF.
    pub fn save_raster_image(&self, path: &Path) -> Result<()> {
        self.save_raster_image_with_quality(path, 90)
    }

    pub fn save_raster_image_with_quality(&self, path: &Path, jpeg_quality: u8) -> Result<()> {
        let format = raster_format_from_path(path)?;
        let mut comp = self.composite();
        atomic_write_with(path, |tmp| {
            let file = File::create(tmp).with_context(|| format!("create {}", tmp.display()))?;
            let mut writer = std::io::BufWriter::new(file);
            if format == ImageFormat::Jpeg {
                // JPEG has no alpha channel; composite premultiplied RGBA over opaque white.
                // Pack forwards: the RGB destination never overtakes the RGBA source.
                let count = comp.len() / 4;
                for i in 0..count {
                    let white = 255 - comp[4 * i + 3];
                    for c in 0..3 {
                        comp[3 * i + c] = comp[4 * i + c].saturating_add(white);
                    }
                }
                comp.truncate(count * 3);
                let buf: RgbImage = ImageBuffer::from_raw(self.width, self.height, comp)
                    .context("buffer size mismatch")?;
                image::codecs::jpeg::JpegEncoder::new_with_quality(
                    &mut writer,
                    jpeg_quality.clamp(1, 100),
                )
                .encode_image(&buf)
                .with_context(|| format!("encode JPEG {}", path.display()))?;
            } else {
                unpremultiply_rows_in_place(&mut comp, self.width as usize * 4);
                let buf: RgbaImage = ImageBuffer::from_raw(self.width, self.height, comp)
                    .context("buffer size mismatch")?;
                buf.write_to(&mut writer, format).with_context(|| {
                    format!("encode {} {}", format_label(format), path.display())
                })?;
            }
            writer.flush().context("flush raster image")?;
            writer
                .into_inner()
                .map_err(|e| e.into_error())
                .context("finish raster image")?
                .sync_all()
                .context("sync raster image")?;
            Ok(())
        })
    }

    pub fn crop(&mut self, x: i32, y: i32, w: u32, h: u32) -> bool {
        if w == 0 || h == 0 {
            return false;
        }
        let (w, h) = (w.clamp(1, 16384), h.clamp(1, 16384));
        let changed = (w, h) != (self.width, self.height) || x != 0 || y != 0;
        self.resize_canvas_offset(w, h, -x, -y, [0; 4]);
        changed
    }

    pub fn clear_layer(&mut self, idx: usize) -> bool {
        let Some(layer) = self.layers.get_mut(idx) else {
            return false;
        };
        if layer.pixels.is_all_clear() {
            return false;
        }
        layer.pixels = LayerPixels::new(self.width, self.height);
        true
    }

    pub fn flatten_visible(&mut self) -> bool {
        if self.layers.len() == 1 {
            let l = &self.layers[0];
            if l.name == "Background"
                && l.visible
                && l.opacity == 1.0
                && l.blend == BlendMode::Normal
            {
                return false;
            }
        }
        let tiles = composite_doc_tiles(&self.layers, self.width, self.height);
        let pixels = LayerPixels::from_tiles(self.width, self.height, tiles);
        let mut l = Layer::from_pixels(self.width, self.height, "Background", pixels);
        if self.layers.len() == 1 {
            let src = &self.layers[0];
            l.locked = src.locked;
            l.alpha_lock = src.alpha_lock;
            l.visible = src.visible;
        }
        self.layers = vec![l];
        self.active_layer = 0;
        true
    }

    pub fn merge_visible(&mut self) -> bool {
        let ids: Vec<usize> = self
            .layers
            .iter()
            .enumerate()
            .filter_map(|(i, l)| l.visible.then_some(i))
            .collect();
        if ids.len() < 2 {
            return false;
        }
        let tiles = composite_doc_tiles(&self.layers, self.width, self.height);
        let pixels = LayerPixels::from_tiles(self.width, self.height, tiles);
        let low = ids[0];
        let merged = Layer::from_pixels(self.width, self.height, "Merged", pixels);
        let mut merged = Some(merged);
        let set: std::collections::HashSet<usize> = ids.into_iter().collect();
        let old_active = self.active_layer;
        let mut out = Vec::with_capacity(self.layers.len() - set.len() + 1);
        let mut merged_pos = 0usize;
        let mut kept_active_pos = 0usize;
        for (i, l) in self.layers.drain(..).enumerate() {
            if i == low {
                merged_pos = out.len();
                out.push(merged.take().expect("merged layer pushed once"));
            }
            if !set.contains(&i) {
                if i == old_active {
                    kept_active_pos = out.len();
                }
                out.push(l);
            }
        }
        self.active_layer = if set.contains(&old_active) {
            merged_pos
        } else {
            kept_active_pos.min(out.len().saturating_sub(1))
        };
        self.layers = out;
        true
    }

    pub fn flip_layer_x(&mut self, idx: usize) -> bool {
        if idx >= self.layers.len() {
            return false;
        }
        self.transform_layer(idx, true, false);
        true
    }
    pub fn flip_layer_y(&mut self, idx: usize) -> bool {
        if idx >= self.layers.len() {
            return false;
        }
        self.transform_layer(idx, false, true);
        true
    }
    pub fn rotate_layer_90_cw(&mut self, idx: usize) -> bool {
        self.rotate_layer_quarter(idx, true)
    }
    pub fn rotate_layer_90_ccw(&mut self, idx: usize) -> bool {
        self.rotate_layer_quarter(idx, false)
    }
    pub fn rotate_layer_180(&mut self, idx: usize) -> bool {
        if idx >= self.layers.len() {
            return false;
        }
        self.transform_layer(idx, true, true);
        true
    }
    fn transform_layer(&mut self, idx: usize, fx: bool, fy: bool) {
        let l = &mut self.layers[idx];
        if l.pixels.is_all_clear() {
            return;
        }
        let (w, h) = (l.width as usize, l.height as usize);
        reflect_layer(l, w, h, fx, fy);
    }
    fn rotate_layer_quarter(&mut self, idx: usize, cw: bool) -> bool {
        if idx >= self.layers.len() {
            return false;
        }
        if self.layers[idx].pixels.is_all_clear() {
            return true;
        }
        let (w, h) = (self.width as i32, self.height as i32);
        let src = self.layers[idx].pixels.clone();
        let mut out = LayerPixels::new(self.width, self.height);
        let ox = (w - h).div_euclid(2);
        let oy = (w + h - 2).div_euclid(2);
        let ox2 = (h - w).div_euclid(2);
        for i in 0..out.tile_count() {
            let (tx, ty, tw, th) = out.tile_bounds(i);
            let (src_x0, src_y0, src_w, src_h) = if cw {
                (ty + ox, oy - tx - tw + 1, th, tw)
            } else {
                (oy - ty - th + 1, tx + ox2, th, tw)
            };
            if source_rect_all_clear(&src, src_x0, src_y0, src_w, src_h, w, h) {
                continue;
            }
            let dst = out.tile_mut(i).as_chunks_mut::<4>().0;
            for col in 0..tw {
                let x = tx + col;
                let (sy, sx_start, sx_end) = if cw {
                    (oy - x, ty + ox, ty + th + ox)
                } else {
                    (x + ox2, oy - (ty + th - 1), oy - ty + 1)
                };
                if sy < 0 || sy >= h {
                    continue;
                }
                let start = sx_start.max(0);
                let end = sx_end.min(w);
                if start >= end {
                    continue;
                }
                src.row(sy as usize, start as usize..end as usize, true, |span_start, span| {
                    if span.iter().all(|&b| b == 0) {
                        return;
                    }
                    for (k, px) in span.as_chunks::<4>().0.iter().enumerate() {
                        let sx = span_start as i32 + k as i32;
                        let y = if cw { sx - ox } else { oy - sx };
                        let row = (y - ty) as usize;
                        dst[row * SIDE + col as usize] = *px;
                    }
                });
            }
            if !out.is_clear(i) {
                out.compact(i);
            }
        }
        self.layers[idx].pixels = out;
        true
    }

    pub fn scale_image(&mut self, new_w: u32, new_h: u32, filter: ScaleFilter) {
        let (nw, nh) = (
            new_w.clamp(1, MAX_CANVAS_DIMENSION),
            new_h.clamp(1, MAX_CANVAS_DIMENSION),
        );
        if (nw, nh) == (self.width, self.height) {
            return;
        }
        let ft = match filter {
            ScaleFilter::Nearest => image::imageops::FilterType::Nearest,
            ScaleFilter::Bilinear => image::imageops::FilterType::Triangle,
            ScaleFilter::Bicubic => image::imageops::FilterType::CatmullRom,
            ScaleFilter::Lanczos3 => image::imageops::FilterType::Lanczos3,
        };
        let old_w = self.width;
        let old_h = self.height;
        self.layers.par_iter_mut().for_each(|l| {
            if l.pixels.is_all_clear() {
                l.pixels = LayerPixels::new(nw, nh);
            } else if filter == ScaleFilter::Nearest {
                l.pixels = nearest_scaled_pixels(
                    &l.pixels,
                    old_w as usize,
                    old_h as usize,
                    nw as usize,
                    nh as usize,
                );
            } else {
                let mut raw = vec![0u8; l.pixels.len()];
                l.pixels.read_into(0, &mut raw);
                let img = RgbaImage::from_raw(old_w, old_h, raw).unwrap();
                let resized = image::imageops::resize(&img, nw, nh, ft);
                drop(img);
                let mut raw = resized.into_raw();
                clamp_premul_in_place(&mut raw);
                l.pixels = LayerPixels::from_dense(nw, nh, &raw);
            }
            l.width = nw;
            l.height = nh;
        });
        self.width = nw;
        self.height = nh;
    }

    pub fn save_ora(&self, path: &Path) -> Result<()> {
        atomic_write_with(path, |tmp| write_ora_archive(self, tmp, true))
    }

    pub fn save_psd(&self, path: &Path) -> Result<()> {
        atomic_write_with(path, |tmp| psd::write_psd_file(self, tmp))
    }

    pub fn load_psd(path: &Path) -> Result<Self> {
        psd::load_psd(path)
    }

    /// Save an ORA archive without the merged image and thumbnail (recovery autosave).
    #[allow(dead_code)]
    pub fn save_ora_recovery(&self, path: &Path) -> Result<()> {
        atomic_write_with(path, |tmp| write_ora_archive(self, tmp, false))
    }

    pub fn load_ora(path: &Path) -> Result<Self> {
        use zip::ZipArchive;

        let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut zip = ZipArchive::new(file).context("invalid zip/ora file")?;

        let stack_bytes = {
            let entry = zip.by_name("stack.xml").context("missing stack.xml")?;
            let hint = entry.size();
            read_zip_entry_limited(entry, "stack.xml", MAX_ORA_STACK_XML_BYTES, hint)?
        };
        let stack_xml = String::from_utf8(stack_bytes).context("stack.xml is not valid UTF-8")?;

        let (width, height) = parse_image_dims(&stack_xml)?;
        validate_canvas_dimensions(width, height)?;
        let entries = parse_layer_entries(&stack_xml, MAX_ORA_LAYERS);
        drop(stack_xml);
        anyhow::ensure!(
            entries.len() <= MAX_ORA_LAYERS,
            "ORA file has too many layers ({})",
            entries.len()
        );

        let layer_bytes = width as u64 * height as u64 * 4;
        let max_parallel = ((MAX_ORA_PARALLEL_DECODE_BYTES / layer_bytes.max(1)) as usize)
            .clamp(1, MAX_ORA_PARALLEL_DECODERS);
        let mut layers = Vec::with_capacity(entries.len());
        if entries.len() <= 1 || max_parallel <= 1 {
            for entry in entries.iter().rev() {
                layers.push(decode_ora_layer(&mut zip, entry, width, height)?);
            }
        } else {
            for chunk in entries.rchunks(max_parallel) {
                let results: Vec<Result<Layer>> = chunk
                    .par_iter()
                    .map(|entry| {
                        let file = std::fs::File::open(path)
                            .with_context(|| format!("open {}", path.display()))?;
                        let mut zip = ZipArchive::new(file).context("invalid zip/ora file")?;
                        decode_ora_layer(&mut zip, entry, width, height)
                    })
                    .collect();
                for result in results.into_iter().rev() {
                    layers.push(result?);
                }
            }
        }

        anyhow::ensure!(!layers.is_empty(), "no layers found in ORA file");

        let active_layer = layers
            .iter()
            .rposition(|layer| layer.visible)
            .unwrap_or(layers.len() - 1);

        Ok(Self {
            width,
            height,
            layers,
            active_layer,
            path: Some(path.to_path_buf()),
        })
    }

    pub fn add_layer(&mut self) {
        let n = self.layers.len() + 1;
        self.layers
            .push(Layer::new(self.width, self.height, format!("Layer {n}")));
        self.active_layer = self.layers.len() - 1;
    }

    pub fn remove_layer(&mut self, index: usize) -> bool {
        if self.layers.len() <= 1 || index >= self.layers.len() {
            return false;
        }
        self.layers.remove(index);
        if self.active_layer >= self.layers.len() {
            self.active_layer = self.layers.len() - 1;
        } else if self.active_layer > index {
            self.active_layer -= 1;
        }
        true
    }

    /// Merge the layer at `index` into the layer below, then remove it.
    /// Returns false if index is 0 (nothing below) or only one layer exists.
    pub fn merge_down(&mut self, index: usize) -> bool {
        if index == 0 || self.layers.len() <= 1 || index >= self.layers.len() {
            return false;
        }
        let top = self.layers.remove(index);
        let lower = &mut self.layers[index - 1];
        let lower_visible = lower.visible && lower.opacity > 0.0;
        let top_visible = top.visible && top.opacity > 0.0;
        let lower_opacity = lower.opacity;
        let lower_blend = lower.blend;
        let top_opacity = top.opacity;
        let top_blend = top.blend;
        let count = lower.pixels.tile_count();
        let map_tile = |i: usize| -> Tile {
            let lower_clear = lower.pixels.is_clear(i);
            let top_clear = top.pixels.is_clear(i);
            if lower_clear && top_clear {
                return CLEAR.clone();
            }
            if !lower_visible && !top_visible {
                return CLEAR.clone();
            }
            if lower_visible
                && top_clear
                && lower_opacity >= 1.0
                && lower_blend == BlendMode::Normal
            {
                let tile = lower.pixels.tile(i);
                if lower.pixels.is_white(i) || !tile_has_hidden_rgb(tile) {
                    return lower.pixels.tile_arc(i).clone();
                }
            }
            if top_visible
                && lower_clear
                && top_opacity >= 1.0
                && top_blend == BlendMode::Normal
            {
                let tile = top.pixels.tile(i);
                if top.pixels.is_white(i) || !tile_has_hidden_rgb(tile) {
                    return top.pixels.tile_arc(i).clone();
                }
            }
            let mut tile = [0u8; TILE_BYTES];
            if lower_visible && !lower_clear {
                blend_layer_premul(&mut tile, lower.pixels.tile(i), lower_opacity, lower_blend);
            }
            if top_visible && !top_clear {
                blend_layer_premul(&mut tile, top.pixels.tile(i), top_opacity, top_blend);
            }
            if lower.pixels.tile(i).as_ref() == &tile[..] {
                return lower.pixels.tile_arc(i).clone();
            }
            let (_, _, w, h) = lower.pixels.tile_bounds(i);
            classify_result_tile(tile, w as usize, h as usize)
        };
        let tiles: Vec<Tile> = if count >= 8 {
            (0..count).into_par_iter().map(map_tile).collect()
        } else {
            (0..count).map(map_tile).collect()
        };
        lower.pixels.set_tiles(tiles);
        lower.opacity = 1.0;
        lower.blend = BlendMode::Normal;
        lower.visible = true;
        if self.active_layer == index {
            self.active_layer = index - 1;
        } else if self.active_layer >= self.layers.len() {
            self.active_layer = self.layers.len() - 1;
        } else if self.active_layer > index {
            self.active_layer -= 1;
        }
        true
    }

    #[cfg(test)]
    pub fn resize_canvas(&mut self, new_w: u32, new_h: u32) {
        self.resize_canvas_offset(new_w, new_h, 0, 0, [0; 4]);
    }

    /// Translate the old canvas; only newly exposed background gets the fill.
    pub(crate) fn resize_canvas_offset(
        &mut self,
        new_w: u32,
        new_h: u32,
        dx: i32,
        dy: i32,
        fill: [u8; 4],
    ) {
        if (new_w, new_h, dx, dy) == (self.width, self.height, 0, 0) {
            return;
        }
        let (sx, x, w) = translated_span(self.width, new_w, dx);
        let (sy, y, h) = translated_span(self.height, new_h, dy);
        let old_width = self.width as usize;
        let new_width = new_w as usize;
        let new_height = new_h as usize;
        let aligned = dx % SIDE as i32 == 0 && dy % SIDE as i32 == 0;
        for (idx, layer) in self.layers.iter_mut().enumerate() {
            let mut new_pixels = LayerPixels::new(new_w, new_h);
            if idx == 0 && fill != [0, 0, 0, 0] {
                let new_w_i = new_w as i32;
                let new_h_i = new_h as i32;
                let xi = x as i32;
                let yi = y as i32;
                let wi = w as i32;
                let hi = h as i32;
                new_pixels.fill_rect(0, 0, new_w_i, yi, fill);
                new_pixels.fill_rect(0, yi + hi, new_w_i, new_h_i - (yi + hi), fill);
                new_pixels.fill_rect(0, yi, xi, hi, fill);
                new_pixels.fill_rect(xi + wi, yi, new_w_i - (xi + wi), hi, fill);
            }
            let old = std::mem::replace(&mut layer.pixels, new_pixels);
            layer.width = new_w;
            layer.height = new_h;
            if w == 0 || h == 0 {
                continue;
            }
            let mut touched = vec![false; layer.pixels.tile_count()];
            if aligned {
                let old_cols = old_width.div_ceil(SIDE);
                let new_cols = new_width.div_ceil(SIDE);
                let tx0 = x / SIDE;
                let tx1 = (x + w - 1) / SIDE;
                let ty0 = y / SIDE;
                let ty1 = (y + h - 1) / SIDE;
                for ty in ty0..=ty1 {
                    let dest_tile_y = ty * SIDE;
                    let dty0 = dest_tile_y.max(y);
                    let dty1 = (dest_tile_y + SIDE).min(y + h);
                    let src_tile_y = dty0 - y + sy;
                    for tx in tx0..=tx1 {
                        let dest_tile_x = tx * SIDE;
                        let dtx0 = dest_tile_x.max(x);
                        let dtx1 = (dest_tile_x + SIDE).min(x + w);
                        let src_tile_x = dtx0 - x + sx;
                        let full_tile = dtx0 == dest_tile_x
                            && dtx1 == dest_tile_x + SIDE
                            && dty0 == dest_tile_y
                            && dty1 == dest_tile_y + SIDE;
                        if full_tile {
                            let src_tx = src_tile_x / SIDE;
                            let src_ty = src_tile_y / SIDE;
                            let src_i = src_ty * old_cols + src_tx;
                            let dst_i = ty * new_cols + tx;
                            layer.pixels.share_tile_from(dst_i, &old, src_i);
                            continue;
                        }
                        let src_x_start = src_tile_x;
                        let width_px = dtx1 - dtx0;
                        for r in 0..(dty1 - dty0) {
                            let dest_row = dty0 + r;
                            let src_row = src_tile_y + r;
                            old.row(
                                src_row,
                                src_x_start..src_x_start + width_px,
                                true,
                                |col, span| {
                                    let dest_x = dtx0 + (col - src_x_start);
                                    write_fresh_row(
                                        &mut layer.pixels,
                                        new_width,
                                        dest_x,
                                        dest_row,
                                        span,
                                        &mut touched,
                                    );
                                },
                            );
                        }
                    }
                }
            } else {
                for row in y..y + h {
                    let src_row = sy + (row - y);
                    old.row(src_row, sx..sx + w, true, |col, span| {
                        write_fresh_row(
                            &mut layer.pixels,
                            new_width,
                            x + (col - sx),
                            row,
                            span,
                            &mut touched,
                        );
                    });
                }
            }
            let cols = new_width.div_ceil(SIDE);
            let tiles = layer.pixels.tiles_mut_all();
            for (i, &was_touched) in touched.iter().enumerate() {
                if was_touched {
                    let tx = i % cols;
                    let ty = i / cols;
                    let tw = (new_width - tx * SIDE).min(SIDE);
                    let th = (new_height - ty * SIDE).min(SIDE);
                    compact_tile(&mut tiles[i], tw, th);
                }
            }
        }
        self.width = new_w;
        self.height = new_h;
    }

    /// Mirror all layers horizontally (flip around the vertical center line).
    pub fn flip_x(&mut self) {
        self.reflect(true, false);
    }

    /// Mirror all layers vertically (flip around the horizontal center line).
    pub fn flip_y(&mut self) {
        self.reflect(false, true);
    }

    /// Rotate all layers 90° clockwise; canvas size becomes `(height × width)`.
    pub fn rotate_90_cw(&mut self) {
        self.rotate_quarter::<true>();
    }

    /// Rotate all layers 90° counter-clockwise; canvas size becomes `(height × width)`.
    pub fn rotate_90_ccw(&mut self) {
        self.rotate_quarter::<false>();
    }

    fn rotate_quarter<const CW: bool>(&mut self) {
        let (w, h) = (self.width as usize, self.height as usize);
        let (wi, hi) = (w as i32, h as i32);
        for layer in &mut self.layers {
            if layer.pixels.is_all_clear() {
                layer.pixels = LayerPixels::new(self.height, self.width);
                std::mem::swap(&mut layer.width, &mut layer.height);
                continue;
            }
            let mut out = LayerPixels::new(self.height, self.width);
            // Transpose one destination tile at a time. Its source rectangle
            // spans at most two tiles, even when the reversed axis is unaligned.
            for i in 0..out.tile_count() {
                let (x, y, tw, th) = out.tile_bounds(i);
                let (x, y, tw, th) = (x as usize, y as usize, tw as usize, th as usize);
                let sx = if CW { y } else { w - y - th };
                let (src_x0, src_y0, src_w, src_h) = if CW {
                    (sx as i32, (h - x - tw) as i32, th as i32, tw as i32)
                } else {
                    (sx as i32, x as i32, th as i32, tw as i32)
                };
                if source_rect_all_clear(&layer.pixels, src_x0, src_y0, src_w, src_h, wi, hi) {
                    continue;
                }
                let dst = out.tile_mut(i).as_chunks_mut::<4>().0;
                for col in 0..tw {
                    let sy = if CW { h - 1 - (x + col) } else { x + col };
                    layer.pixels.row(sy, sx..sx + th, true, |start, span| {
                        if span.iter().all(|&b| b == 0) {
                            return;
                        }
                        for (k, px) in span.as_chunks::<4>().0.iter().enumerate() {
                            let row = start - sx + k;
                            let row = if CW { row } else { th - 1 - row };
                            dst[row * SIDE + col] = *px;
                        }
                    });
                }
                if !out.is_clear(i) {
                    out.compact(i);
                }
            }
            layer.pixels = out;
            std::mem::swap(&mut layer.width, &mut layer.height);
        }
        std::mem::swap(&mut self.width, &mut self.height);
    }

    /// Rotate all layers 180° by swapping opposite spans in place.
    pub fn rotate_180(&mut self) {
        self.reflect(true, true);
    }

    fn reflect(&mut self, flip_x: bool, flip_y: bool) {
        let (w, h) = (self.width as usize, self.height as usize);
        self.layers
            .par_iter_mut()
            .for_each(|layer| reflect_layer(layer, w, h, flip_x, flip_y));
    }

    pub fn move_layer(&mut self, from: usize, to: usize) {
        if from >= self.layers.len() || to >= self.layers.len() || from == to {
            return;
        }
        let layer = self.layers.remove(from);
        self.layers.insert(to, layer);
        self.active_layer = if self.active_layer == from {
            to
        } else if from < self.active_layer && to >= self.active_layer {
            self.active_layer - 1
        } else if from > self.active_layer && to <= self.active_layer {
            self.active_layer + 1
        } else {
            self.active_layer
        };
    }
}

/// Source start, destination start and length of a clipped, translated axis.
fn translated_span(src: u32, dst: u32, offset: i32) -> (usize, usize, usize) {
    let from = offset.min(0).unsigned_abs().min(src);
    let to = (offset.max(0) as u32).min(dst);
    (
        from as usize,
        to as usize,
        (src - from).min(dst - to) as usize,
    )
}

/// Write a previously clear part of a row. A translated fragment may cross
/// destination tile boundaries; skip all-zero spans since the destination is
/// already zeroed.
fn copy_sparse_row(layer: &mut Layer, mut x: usize, y: usize, mut src: &[u8]) {
    let cols = (layer.width as usize).div_ceil(SIDE);
    while !src.is_empty() {
        let n = src.len().min((SIDE - x % SIDE) * 4);
        if src[..n].iter().any(|&b| b != 0) {
            let i = y / SIDE * cols + x / SIDE;
            let start = (y % SIDE * SIDE + x % SIDE) * 4;
            layer.pixels.tile_mut(i)[start..start + n].copy_from_slice(&src[..n]);
        }
        x += n / 4;
        src = &src[n..];
    }
}

fn write_fresh_row(
    pixels: &mut LayerPixels,
    width: usize,
    mut x: usize,
    y: usize,
    mut src: &[u8],
    touched: &mut [bool],
) {
    let cols = width.div_ceil(SIDE);
    while !src.is_empty() {
        let n = src.len().min((SIDE - x % SIDE) * 4);
        if src[..n].iter().any(|&b| b != 0) {
            let i = y / SIDE * cols + x / SIDE;
            let start = (y % SIDE * SIDE + x % SIDE) * 4;
            pixels.tile_mut(i)[start..start + n].copy_from_slice(&src[..n]);
            touched[i] = true;
        }
        x += n / 4;
        src = &src[n..];
    }
}

fn composite_doc_tiles(layers: &[Layer], width: u32, height: u32) -> Vec<Tile> {
    let cols = (width as usize).div_ceil(SIDE);
    let rows = (height as usize).div_ceil(SIDE);
    let count = cols * rows;
    let row_bytes = width as usize * 4;
    let active = composite::ActiveLayers::new(layers);
    let make = |i: usize, row_buf: &mut Vec<u8>| -> Tile {
        let tx = i % cols;
        let ty = i / cols;
        let tile_w = (width as usize - tx * SIDE).min(SIDE);
        let tile_h = (height as usize - ty * SIDE).min(SIDE);
        let mut single: Option<&Layer> = None;
        let mut contributors = 0usize;
        for layer in layers {
            if !layer.visible || layer.opacity <= 0.0 || layer.pixels.is_clear(i) {
                continue;
            }
            contributors += 1;
            single = Some(layer);
            if contributors > 1 {
                break;
            }
        }
        if contributors == 0 {
            return CLEAR.clone();
        }
        if contributors == 1 {
            let layer = single.expect("single contributor");
            if layer.opacity >= 1.0 && layer.blend == BlendMode::Normal {
                let tile = layer.pixels.tile(i);
                if layer.pixels.is_white(i) || !tile_has_hidden_rgb(tile) {
                    return layer.pixels.tile_arc(i).clone();
                }
            }
        }
        let mut tile = [0u8; TILE_BYTES];
        active.composite_tile_band_into(
            &mut tile,
            row_buf,
            width,
            height,
            tx * SIDE,
            ty * SIDE,
            tile_h,
            tile_w,
        );
        classify_result_tile(tile, tile_w, tile_h)
    };
    if count >= 8 {
        (0..count)
            .into_par_iter()
            .map_init(|| vec![0u8; row_bytes], |row_buf, i| make(i, row_buf))
            .collect()
    } else {
        let mut row_buf = vec![0u8; row_bytes];
        (0..count).map(|i| make(i, &mut row_buf)).collect()
    }
}

fn reflect_layer(layer: &mut Layer, w: usize, h: usize, flip_x: bool, flip_y: bool) {
    let cols = w.div_ceil(SIDE);
    let rows = if flip_y { h.div_ceil(2) } else { h };
    let mut scratch = [[0u8; 4]; SIDE];
    let pixels = &mut layer.pixels;
    for y in 0..rows {
        let other_y = if flip_y { h - 1 - y } else { y };
        // On the middle row only exchange the left and right halves.
        let end = if y != other_y {
            w
        } else if flip_x {
            w / 2
        } else {
            0
        };
        let mut x = 0;
        while x < end {
            // Neither span may cross a tile edge. The two tile grids
            // may be offset by the short tile at the right edge.
            let mut n = (SIDE - x % SIDE).min(end - x);
            if flip_x {
                n = n.min((w - 1 - x) % SIDE + 1);
            }
            let other_x = if flip_x { w - x - n } else { x };
            let a = y / SIDE * cols + x / SIDE;
            let b = other_y / SIDE * cols + other_x / SIDE;
            if !((pixels.is_clear(a) && pixels.is_clear(b))
                || (pixels.is_white(a) && pixels.is_white(b)))
            {
                let ai = (y % SIDE * SIDE + x % SIDE) * 4;
                let bi = (other_y % SIDE * SIDE + other_x % SIDE) * 4;
                let tmp = &mut scratch[..n];
                tmp.as_flattened_mut()
                    .copy_from_slice(&pixels.tile(a)[ai..ai + n * 4]);
                if flip_x {
                    tmp.reverse();
                }
                if tmp.as_flattened() != &pixels.tile(b)[bi..bi + n * 4] {
                    tmp.as_flattened_mut()
                        .swap_with_slice(&mut pixels.tile_mut(b)[bi..bi + n * 4]);
                    if flip_x {
                        tmp.reverse();
                    }
                    pixels.tile_mut(a)[ai..ai + n * 4].copy_from_slice(tmp.as_flattened());
                }
            }
            x += n;
        }
    }
    for i in 0..pixels.tile_count() {
        if !pixels.is_clear(i) && !pixels.is_white(i) {
            pixels.compact(i);
        }
    }
}

fn source_rect_all_clear(
    pixels: &LayerPixels,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    canvas_w: i32,
    canvas_h: i32,
) -> bool {
    let x0 = rx.max(0).min(canvas_w);
    let y0 = ry.max(0).min(canvas_h);
    let x1 = rx.saturating_add(rw).max(0).min(canvas_w);
    let y1 = ry.saturating_add(rh).max(0).min(canvas_h);
    if x1 <= x0 || y1 <= y0 {
        return true;
    }
    let cols = (canvas_w as usize).div_ceil(SIDE);
    let tx0 = x0 as usize / SIDE;
    let tx1 = (x1 as usize - 1) / SIDE;
    let ty0 = y0 as usize / SIDE;
    let ty1 = (y1 as usize - 1) / SIDE;
    for ty in ty0..=ty1 {
        for tx in tx0..=tx1 {
            if !pixels.is_clear(ty * cols + tx) {
                return false;
            }
        }
    }
    true
}

fn clamp_premul_in_place(raw: &mut [u8]) {
    let clamp = |chunk: &mut [u8]| {
        for px in chunk.as_chunks_mut::<4>().0 {
            let a = px[3];
            px[0] = px[0].min(a);
            px[1] = px[1].min(a);
            px[2] = px[2].min(a);
        }
    };
    if raw.len() >= 64 * 1024 {
        raw.par_chunks_mut(4096).for_each(clamp);
    } else {
        clamp(raw);
    }
}

fn nearest_scaled_pixels(
    src: &LayerPixels,
    old_w: usize,
    old_h: usize,
    new_w: usize,
    new_h: usize,
) -> LayerPixels {
    let ratio_x = old_w as f32 / new_w as f32;
    let ratio_y = old_h as f32 / new_h as f32;
    let src_cols: Vec<usize> = (0..new_w)
        .map(|x| {
            let inputx = (x as f32 + 0.5) * ratio_x;
            (inputx.floor() as i64).clamp(0, old_w as i64 - 1) as usize
        })
        .collect();
    let cols = new_w.div_ceil(SIDE);
    let tile_rows = new_h.div_ceil(SIDE);
    let mut tiles = Vec::with_capacity(cols * tile_rows);
    for ty in 0..tile_rows {
        let tile_y = ty * SIDE;
        let th = (new_h - tile_y).min(SIDE);
        let mut band = vec![0u8; th * old_w * 4];
        for r in 0..th {
            let outy = tile_y + r;
            let inputy = (outy as f32 + 0.5) * ratio_y;
            let sy = (inputy.floor() as i64).clamp(0, old_h as i64 - 1) as usize;
            let dst = &mut band[r * old_w * 4..(r + 1) * old_w * 4];
            src.row(sy, 0..old_w, false, |col, span| {
                let start = col * 4;
                dst[start..start + span.len()].copy_from_slice(span);
            });
        }
        for tx in 0..cols {
            let tile_x = tx * SIDE;
            let tw = (new_w - tile_x).min(SIDE);
            let mut tile = [0u8; TILE_BYTES];
            for r in 0..th {
                let row_src = &band[r * old_w * 4..(r + 1) * old_w * 4];
                let dst_start = r * SIDE * 4;
                for c in 0..tw {
                    let sx = src_cols[tile_x + c];
                    let px = &row_src[sx * 4..sx * 4 + 4];
                    let a = px[3];
                    let out = [px[0].min(a), px[1].min(a), px[2].min(a), a];
                    tile[dst_start + c * 4..dst_start + c * 4 + 4].copy_from_slice(&out);
                }
            }
            tiles.push(classify_result_tile(tile, tw, th));
        }
    }
    LayerPixels::from_tiles(new_w as u32, new_h as u32, tiles)
}

fn decode_ora_layer<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    entry: &OraLayerEntry,
    width: u32,
    height: u32,
) -> Result<Layer> {
    let png_data = {
        let zip_entry = zip
            .by_name(&entry.src)
            .with_context(|| format!("missing {}", entry.src))?;
        let hint = zip_entry.size();
        read_zip_entry_limited(zip_entry, &entry.src, MAX_ORA_LAYER_PNG_BYTES, hint)?
    };
    let (lw, lh) = {
        let mut reader = image::ImageReader::new(Cursor::new(&png_data))
            .with_guessed_format()
            .context("detect layer png format")?;
        reader.limits(decode_limits());
        let (lw, lh) = reader
            .into_dimensions()
            .context("read layer png dimensions")?;
        validate_canvas_dimensions(lw, lh).context("layer png dimensions")?;
        (lw, lh)
    };
    let decoded = {
        let mut reader = image::ImageReader::new(Cursor::new(&png_data))
            .with_guessed_format()
            .context("detect layer png format")?;
        reader.limits(decode_limits());
        reader.decode().context("decode layer png")?
    };
    drop(png_data);
    let (sx, dx, w) = translated_span(lw, width, entry.x);
    let (sy, dy, h) = translated_span(lh, height, entry.y);
    let mut layer = Layer::new(width, height, &entry.name);
    layer.opacity = entry.opacity;
    layer.visible = entry.visible;
    layer.blend = entry.blend;
    layer.alpha_lock = entry.alpha_lock;
    layer.locked = entry.locked;
    if w == 0 || h == 0 {
        return Ok(layer);
    }
    let has_alpha = decoded.color().has_alpha();
    let img = decoded.into_rgba8();
    let mut premul = img.into_raw();
    if has_alpha {
        let lw_us = lw as usize;
        if sx == 0 && w == lw_us {
            premultiply_rows_in_place(&mut premul, lw_us * 4);
        } else {
            premul
                .par_chunks_exact_mut(lw_us * 4)
                .skip(sy)
                .take(h)
                .for_each(|row| {
                    composite::premultiply_in_place(&mut row[sx * 4..(sx + w) * 4]);
                });
        }
    }
    if lw == width && lh == height && entry.x == 0 && entry.y == 0 {
        layer.pixels.copy_from_slice(&premul);
    } else {
        for row in 0..h {
            let start = ((sy + row) * lw as usize + sx) * 4;
            copy_sparse_row(&mut layer, dx, dy + row, &premul[start..start + w * 4]);
        }
    }
    Ok(layer)
}

fn raster_format_from_path(path: &Path) -> Result<ImageFormat> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => Ok(ImageFormat::Png),
        Some("jpg" | "jpeg" | "jpe") => Ok(ImageFormat::Jpeg),
        Some("webp") => Ok(ImageFormat::WebP),
        Some("bmp") => Ok(ImageFormat::Bmp),
        Some("gif") => Ok(ImageFormat::Gif),
        other => bail!(
            "unsupported raster export extension {:?}; expected png, jpeg, webp, bmp, or gif",
            other
        ),
    }
}

fn format_label(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "PNG",
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::WebP => "WebP",
        ImageFormat::Bmp => "BMP",
        ImageFormat::Gif => "GIF",
        _ => "image",
    }
}

fn sibling_temp_path(path: &Path) -> Result<PathBuf> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let filename = path
        .file_name()
        .context("save path has no file name")?
        .to_string_lossy();
    let n = SAVE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    Ok(dir.join(format!(".{filename}.wooly-tmp-{}-{n}", std::process::id())))
}

#[cfg(windows)]
fn replace_file(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let from: Vec<u16> = tmp
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let to: Vec<u16> = dest
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let ok = unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn atomic_rename_replace(tmp: &Path, dest: &Path) -> Result<()> {
    if dest.exists() && !dest.is_file() {
        bail!("refusing to replace non-file destination {}", dest.display());
    }
    #[cfg(windows)]
    {
        replace_file(tmp, dest).with_context(|| format!("replace {}", dest.display()))
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp, dest).with_context(|| format!("rename onto {}", dest.display()))
    }
}

pub(crate) fn atomic_write_with<F>(path: &Path, write_tmp: F) -> Result<()>
where
    F: FnOnce(&Path) -> Result<()>,
{
    if path.exists() && !path.is_file() {
        bail!("refusing to replace non-file destination {}", path.display());
    }
    let tmp = sibling_temp_path(path)?;
    let result = (|| {
        write_tmp(&tmp)?;
        atomic_rename_replace(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn read_zip_entry_limited<R: Read>(
    reader: R,
    name: &str,
    limit: u64,
    size_hint: u64,
) -> Result<Vec<u8>> {
    let capacity = size_hint.min(limit).min(64 * 1024 * 1024) as usize;
    let mut buf = Vec::with_capacity(capacity);
    reader.take(limit + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        bail!("ORA entry {name} exceeds {limit} bytes");
    }
    Ok(buf)
}

fn write_ora_archive(doc: &Document, path: &Path, include_preview: bool) -> Result<()> {
    use zip::write::{SimpleFileOptions, ZipWriter};
    use zip::CompressionMethod;

    let file = File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut zip = ZipWriter::new(file);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    zip.start_file("mimetype", stored)?;
    zip.write_all(b"image/openraster")?;

    // Stream PNGs directly into the archive, reusing one RGBA buffer for
    // every layer and then the merged image. PNG payloads are already
    // compressed, so store them instead of deflating a second time.
    let row_bytes = doc.width as usize * 4;
    let mut rgba = vec![0; doc.width as usize * doc.height as usize * 4];
    for (i, layer) in doc.layers.iter().enumerate() {
        anyhow::ensure!(layer.pixels.len() == rgba.len(), "layer buffer mismatch");
        if (0..layer.pixels.tile_count()).any(|t| layer.pixels.is_clear(t)) {
            rgba.fill(0);
        }
        rgba.par_chunks_exact_mut(row_bytes)
            .enumerate()
            .for_each(|(y, dst)| {
                layer.pixels.row(y, 0..doc.width as usize, true, |x, src| {
                    composite::premul_to_straight_rgba_into(&mut dst[x * 4..x * 4 + src.len()], src);
                });
            });
        zip.start_file(format!("data/layer{i}.png"), stored)?;
        write_png(&mut zip, doc.width, doc.height, &rgba)?;
    }

    let mut xml = format!(
        "<?xml version='1.0' encoding='UTF-8'?>\n\
         <image version=\"0.0.3\" w=\"{}\" h=\"{}\">\n  <stack>\n",
        doc.width, doc.height
    );
    for i in (0..doc.layers.len()).rev() {
        let l = &doc.layers[i];
        let vis = if l.visible { "visible" } else { "hidden" };
        let alpha_lock_attr = if l.alpha_lock {
            " wooly-alpha-lock=\"true\""
        } else {
            ""
        };
        let locked_attr = if l.locked {
            " wooly-locked=\"true\""
        } else {
            ""
        };
        xml.push_str(&format!(
            "    <layer name=\"{}\" src=\"data/layer{}.png\" \
             opacity=\"{}\" visibility=\"{}\" composite-op=\"{}\"{alpha_lock_attr}{locked_attr}/>\n",
            xml_escape(&l.name),
            i,
            l.opacity,
            vis,
            l.blend.ora_composite_op(),
        ));
    }
    xml.push_str("  </stack>\n</image>\n");
    zip.start_file("stack.xml", deflated)?;
    zip.write_all(xml.as_bytes())?;

    if include_preview {
        composite::composite_layers_into(&mut rgba, doc.width, doc.height, &doc.layers);
        unpremultiply_rows_in_place(&mut rgba, row_bytes);
        zip.start_file("mergedimage.png", stored)?;
        write_png(&mut zip, doc.width, doc.height, &rgba)?;

        let merged: RgbaImage =
            ImageBuffer::from_raw(doc.width, doc.height, rgba).context("merged buffer mismatch")?;
        let thumb = make_thumbnail(&merged, 256);
        zip.start_file("Thumbnails/thumbnail.png", stored)?;
        write_png(&mut zip, thumb.width(), thumb.height(), thumb.as_raw())?;
    }

    let mut file = zip.finish().context("finish ORA zip")?;
    file.flush().context("flush ORA zip")?;
    file.sync_all().context("sync ORA zip")?;
    Ok(())
}

const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const IDAT_CHUNK_SIZE: usize = 64 * 1024;

fn write_png_chunk<W: Write>(writer: &mut W, kind: &[u8; 4], data: &[u8]) -> std::io::Result<()> {
    writer.write_all(&(data.len() as u32).to_be_bytes())?;
    writer.write_all(kind)?;
    let mut crc = flate2::Crc::new();
    crc.update(kind);
    crc.update(data);
    writer.write_all(data)?;
    writer.write_all(&crc.sum().to_be_bytes())
}

struct IdatWriter<W: Write> {
    writer: W,
    buf: Vec<u8>,
}

impl<W: Write> IdatWriter<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            buf: Vec::with_capacity(IDAT_CHUNK_SIZE),
        }
    }

    fn flush_chunk(&mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            write_png_chunk(&mut self.writer, b"IDAT", &self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    fn finish(mut self) -> std::io::Result<W> {
        self.flush_chunk()?;
        Ok(self.writer)
    }
}

impl<W: Write> Write for IdatWriter<W> {
    fn write(&mut self, mut data: &[u8]) -> std::io::Result<usize> {
        let total = data.len();
        while !data.is_empty() {
            let room = IDAT_CHUNK_SIZE - self.buf.len();
            let take = room.min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == IDAT_CHUNK_SIZE {
                self.flush_chunk()?;
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_chunk()?;
        self.writer.flush()
    }
}

#[inline]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let pa = b.max(c) - c.min(b);
    let pb = a.max(c) - c.min(a);
    let pc = if (a < c) == (c < b) {
        pa.max(pb) - pa.min(pb)
    } else {
        255
    };
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

const PNG_FILTER_CHUNK: usize = 32;

fn filter_png_row(kind: u8, cur: &[u8], prev: &[u8], out: &mut [u8]) {
    let n = cur.len();
    match kind {
        0 => out.copy_from_slice(cur),
        1 => {
            out[..4].copy_from_slice(&cur[..4]);
            let mut pos = 4usize;
            while pos + PNG_FILTER_CHUNK <= n {
                let o = &mut out[pos..pos + PNG_FILTER_CHUNK];
                let c = &cur[pos..pos + PNG_FILTER_CHUNK];
                let l = &cur[pos - 4..pos - 4 + PNG_FILTER_CHUNK];
                for i in 0..PNG_FILTER_CHUNK {
                    o[i] = c[i].wrapping_sub(l[i]);
                }
                pos += PNG_FILTER_CHUNK;
            }
            while pos < n {
                out[pos] = cur[pos].wrapping_sub(cur[pos - 4]);
                pos += 1;
            }
        }
        2 => {
            let mut pos = 0usize;
            while pos + PNG_FILTER_CHUNK <= n {
                let o = &mut out[pos..pos + PNG_FILTER_CHUNK];
                let c = &cur[pos..pos + PNG_FILTER_CHUNK];
                let p = &prev[pos..pos + PNG_FILTER_CHUNK];
                for i in 0..PNG_FILTER_CHUNK {
                    o[i] = c[i].wrapping_sub(p[i]);
                }
                pos += PNG_FILTER_CHUNK;
            }
            while pos < n {
                out[pos] = cur[pos].wrapping_sub(prev[pos]);
                pos += 1;
            }
        }
        _ => {
            for i in 0..4 {
                out[i] = cur[i].wrapping_sub(prev[i]);
            }
            let mut pos = 4usize;
            while pos + PNG_FILTER_CHUNK <= n {
                let o = &mut out[pos..pos + PNG_FILTER_CHUNK];
                let c = &cur[pos..pos + PNG_FILTER_CHUNK];
                let a = &cur[pos - 4..pos - 4 + PNG_FILTER_CHUNK];
                let b = &prev[pos..pos + PNG_FILTER_CHUNK];
                let cc = &prev[pos - 4..pos - 4 + PNG_FILTER_CHUNK];
                for i in 0..PNG_FILTER_CHUNK {
                    o[i] = c[i].wrapping_sub(paeth(a[i], b[i], cc[i]));
                }
                pos += PNG_FILTER_CHUNK;
            }
            while pos < n {
                out[pos] = cur[pos].wrapping_sub(paeth(cur[pos - 4], prev[pos], prev[pos - 4]));
                pos += 1;
            }
        }
    }
}

fn filter_score(bytes: &[u8]) -> u64 {
    let mut total = 0u64;
    let (chunks, remainder) = bytes.as_chunks::<PNG_FILTER_CHUNK>();
    for chunk in chunks {
        let mut acc = 0u64;
        for &b in chunk {
            acc += u64::from((b as i8).unsigned_abs());
        }
        total += acc;
    }
    for &b in remainder {
        total += u64::from((b as i8).unsigned_abs());
    }
    total
}

const PNG_COMPRESSION_LEVEL: u32 = 4;

fn write_png(writer: impl Write, w: u32, h: u32, rgba: &[u8]) -> Result<()> {
    let row_bytes = w as usize * 4;
    anyhow::ensure!(
        rgba.len() == row_bytes * h as usize,
        "PNG buffer size mismatch"
    );
    let mut out = writer;
    out.write_all(&PNG_SIGNATURE)?;
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&h.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 6;
    write_png_chunk(&mut out, b"IHDR", &ihdr)?;
    let idat = IdatWriter::new(out);
    let mut zlib =
        flate2::write::ZlibEncoder::new(idat, flate2::Compression::new(PNG_COMPRESSION_LEVEL));
    let mut prev = vec![0u8; row_bytes];
    let mut best = vec![0u8; row_bytes];
    let mut candidate = vec![0u8; row_bytes];
    let zero_row = vec![0u8; row_bytes];
    for y in 0..h as usize {
        let row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        if row == prev.as_slice() {
            zlib.write_all(&[2u8])?;
            zlib.write_all(&zero_row)?;
            continue;
        }
        let mut best_kind = 0u8;
        let mut best_score = u64::MAX;
        let mut candidate_kind = 0u8;
        for kind in [2u8, 1, 4, 0] {
            filter_png_row(kind, row, &prev, &mut candidate);
            candidate_kind = kind;
            let score = filter_score(&candidate);
            if score < best_score {
                best_score = score;
                best_kind = kind;
            }
            if score == 0 {
                break;
            }
        }
        zlib.write_all(&[best_kind])?;
        if best_score == 0 || best_kind == candidate_kind {
            zlib.write_all(&candidate)?;
        } else {
            filter_png_row(best_kind, row, &prev, &mut best);
            zlib.write_all(&best)?;
        }
        prev.copy_from_slice(row);
    }
    let idat = zlib.finish()?;
    let mut out = idat.finish()?;
    write_png_chunk(&mut out, b"IEND", &[])?;
    out.flush()?;
    Ok(())
}

pub fn validate_canvas_dimensions(width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("image dimensions must be non-zero (got {width}x{height})");
    }
    if width > MAX_CANVAS_DIMENSION || height > MAX_CANVAS_DIMENSION {
        bail!(
            "image dimensions {width}x{height} exceed maximum {MAX_CANVAS_DIMENSION}x{MAX_CANVAS_DIMENSION}"
        );
    }
    Ok(())
}

fn clamp_opacity(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn xml_unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn make_thumbnail(img: &RgbaImage, max_size: u32) -> std::borrow::Cow<'_, RgbaImage> {
    let (w, h) = img.dimensions();
    if w <= max_size && h <= max_size {
        return std::borrow::Cow::Borrowed(img);
    }
    let scale = (max_size as f64 / w as f64).min(max_size as f64 / h as f64);
    let tw = (w as f64 * scale).round().max(1.0) as u32;
    let th = (h as f64 * scale).round().max(1.0) as u32;
    std::borrow::Cow::Owned(image::imageops::resize(
        img,
        tw,
        th,
        image::imageops::FilterType::Triangle,
    ))
}

struct OraLayerEntry {
    name: String,
    src: String,
    opacity: f32,
    visible: bool,
    blend: BlendMode,
    x: i32,
    y: i32,
    alpha_lock: bool,
    locked: bool,
}

fn find_tag_end(xml: &str, start: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn tag_is_self_closing(tag: &str) -> bool {
    tag.ends_with("/>")
}

fn skip_xml_markup(xml: &str, start: usize) -> Option<usize> {
    let rest = &xml[start..];
    if rest.starts_with("<!--") {
        Some(rest.find("-->").map(|e| start + e + 3).unwrap_or(xml.len()))
    } else if rest.starts_with("<?") {
        Some(rest.find("?>").map(|e| start + e + 2).unwrap_or(xml.len()))
    } else if rest.starts_with("<![CDATA[") {
        Some(rest.find("]]>").map(|e| start + e + 3).unwrap_or(xml.len()))
    } else {
        None
    }
}

fn parse_image_dims(xml: &str) -> Result<(u32, u32)> {
    let mut pos = 0;
    let start = loop {
        let rel = xml[pos..].find('<').context("missing <image> tag")?;
        let start = pos + rel;
        if let Some(next) = skip_xml_markup(xml, start) {
            pos = next;
            continue;
        }
        if xml[start..].starts_with("<image") && tag_name_boundary(xml, start, 5) {
            break start;
        }
        pos = start + 1;
    };
    let end = find_tag_end(xml, start).context("unterminated <image> tag")? + 1;
    let tag = &xml[start..end];
    let w: u32 = extract_attr(tag, "w")
        .context("missing image width")?
        .parse()
        .context("invalid image width")?;
    let h: u32 = extract_attr(tag, "h")
        .context("missing image height")?
        .parse()
        .context("invalid image height")?;
    Ok((w, h))
}

fn extract_attr<'a>(tag_region: &'a str, attr: &str) -> Option<std::borrow::Cow<'a, str>> {
    let bytes = tag_region.as_bytes();
    let attr_bytes = attr.as_bytes();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
            i += 1;
            continue;
        }
        let preceded_by_ws = i == 0 || bytes[i - 1].is_ascii_whitespace();
        if preceded_by_ws
            && i + attr_bytes.len() + 1 < bytes.len()
            && &bytes[i..i + attr_bytes.len()] == attr_bytes
            && bytes[i + attr_bytes.len()] == b'='
        {
            let q = bytes[i + attr_bytes.len() + 1];
            if q == b'"' || q == b'\'' {
                let start = i + attr_bytes.len() + 2;
                if let Some(rel_end) = tag_region[start..].find(q as char) {
                    let value = &tag_region[start..start + rel_end];
                    return Some(if value.contains('&') {
                        std::borrow::Cow::Owned(xml_unescape(value))
                    } else {
                        std::borrow::Cow::Borrowed(value)
                    });
                }
            }
        }
        i += 1;
    }
    None
}

fn parse_common_attrs(tag: &str) -> (i32, i32, f32, bool, Option<BlendMode>) {
    let x: i32 = extract_attr(tag, "x")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let y: i32 = extract_attr(tag, "y")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let opacity = extract_attr(tag, "opacity")
        .and_then(|s| s.parse().ok())
        .map(clamp_opacity)
        .unwrap_or(1.0);
    let visible = extract_attr(tag, "visibility")
        .map(|s| s.as_ref() != "hidden")
        .unwrap_or(true);
    let blend = extract_attr(tag, "composite-op")
        .map(|s| BlendMode::from_ora(s.as_ref()))
        .filter(|b| *b != BlendMode::Normal);
    (x, y, opacity, visible, blend)
}

#[derive(Clone, Copy)]
struct OraGroupCtx {
    x: i32,
    y: i32,
    opacity: f32,
    visible: bool,
    blend: BlendMode,
}

impl OraGroupCtx {
    fn identity() -> Self {
        Self {
            x: 0,
            y: 0,
            opacity: 1.0,
            visible: true,
            blend: BlendMode::Normal,
        }
    }

    fn push_stack(self, tag: &str) -> Self {
        let (x, y, opacity, visible, blend) = parse_common_attrs(tag);
        Self {
            x: self.x.saturating_add(x),
            y: self.y.saturating_add(y),
            opacity: clamp_opacity(self.opacity * opacity),
            visible: self.visible && visible,
            blend: blend.unwrap_or(self.blend),
        }
    }
}

fn tag_name_boundary(xml: &str, start: usize, name_len: usize) -> bool {
    let after = start + 1 + name_len;
    after >= xml.len() || {
        let b = xml.as_bytes()[after];
        b.is_ascii_whitespace() || b == b'>' || b == b'/'
    }
}

fn parse_layer_tag(tag: &str, group: OraGroupCtx) -> OraLayerEntry {
    let src = extract_attr(tag, "src")
        .map(|s| s.into_owned())
        .unwrap_or_default();
    let name = extract_attr(tag, "name")
        .map(|s| s.into_owned())
        .unwrap_or_else(|| "Layer".into());
    let (x, y, opacity, visible, blend) = parse_common_attrs(tag);
    let alpha_lock = extract_attr(tag, "wooly-alpha-lock").as_deref() == Some("true");
    let locked = extract_attr(tag, "wooly-locked").as_deref() == Some("true");
    OraLayerEntry {
        name,
        src,
        opacity: clamp_opacity(opacity * group.opacity),
        visible: visible && group.visible,
        blend: blend.unwrap_or(group.blend),
        x: group.x.saturating_add(x),
        y: group.y.saturating_add(y),
        alpha_lock,
        locked,
    }
}

fn parse_layer_entries(xml: &str, max_layers: usize) -> Vec<OraLayerEntry> {
    let mut entries = Vec::new();
    let mut groups = vec![OraGroupCtx::identity()];
    let mut pos = 0;

    while pos < xml.len() {
        let Some(rel) = xml[pos..].find('<') else {
            break;
        };
        let start = pos + rel;
        if let Some(next) = skip_xml_markup(xml, start) {
            pos = next;
            continue;
        }
        if xml[start..].starts_with("</stack") && tag_name_boundary(xml, start + 1, 5) {
            if groups.len() > 1 {
                groups.pop();
            }
            pos = find_tag_end(xml, start).map(|e| e + 1).unwrap_or(xml.len());
            continue;
        }
        if xml[start..].starts_with("<stack") && tag_name_boundary(xml, start, 5) {
            let Some(end) = find_tag_end(xml, start) else {
                break;
            };
            let tag = &xml[start..=end];
            let parent = *groups.last().unwrap();
            let next = parent.push_stack(tag);
            if !tag_is_self_closing(tag) {
                groups.push(next);
            }
            pos = end + 1;
            continue;
        }
        if xml[start..].starts_with("<layer") && tag_name_boundary(xml, start, 5) {
            let Some(end) = find_tag_end(xml, start) else {
                break;
            };
            let tag = &xml[start..=end];
            let group = *groups.last().unwrap();
            entries.push(parse_layer_tag(tag, group));
            if entries.len() > max_layers {
                break;
            }
            pos = end + 1;
            continue;
        }
        pos = start + 1;
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn merge_down_respects_hidden_layer() {
        let mut doc = Document::new(2, 2);
        doc.add_layer();
        doc.layers[1]
            .pixels
            .copy_from_slice(&[0, 0, 0, 255].repeat(4));
        doc.layers[1].visible = false;
        assert!(doc.merge_down(1));
        assert_eq!(doc.layers.len(), 1);
        assert_eq!(&doc.layers[0].pixels[0..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn ora_attr_parsing_handles_entities_and_word_boundaries() {
        let xml = r#"<image version="0.0.3" max="999" w="320" h="240"><stack><layer name="A &amp; &quot;B&quot;" src="data/layer0.png" x="12" y="34" opacity="0.5" visibility="visible" composite-op="svg:multiply"/></stack></image>"#;
        assert_eq!(parse_image_dims(xml).unwrap(), (320, 240));
        let entries = parse_layer_entries(xml, MAX_ORA_LAYERS);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "A & \"B\"");
        assert_eq!(entries[0].x, 12);
        assert_eq!(entries[0].y, 34);
        assert_eq!(entries[0].blend, BlendMode::Multiply);
    }

    #[test]
    fn t14_add_layer_appends_and_selects() {
        let mut doc = Document::new(10, 10);
        assert_eq!(doc.layers.len(), 1);
        assert_eq!(doc.active_layer, 0);
        doc.add_layer();
        assert_eq!(doc.layers.len(), 2);
        assert_eq!(doc.layers[1].name, "Layer 2");
        assert_eq!(doc.active_layer, 1);
    }

    #[test]
    fn t14_remove_layer_bounds_and_active_clamping() {
        let mut doc = Document::new(10, 10);
        assert!(!doc.remove_layer(0));
        doc.add_layer();
        doc.add_layer();
        assert!(!doc.remove_layer(10));

        // Active is 2; removing index 0 shifts active to 1
        assert!(doc.remove_layer(0));
        assert_eq!(doc.layers.len(), 2);
        assert_eq!(doc.active_layer, 1);

        // Removing active last layer clamps active to 0
        assert!(doc.remove_layer(1));
        assert_eq!(doc.layers.len(), 1);
        assert_eq!(doc.active_layer, 0);
    }

    #[test]
    fn t14_move_layer_noop_bounds_and_active_crossing() {
        let mut doc = Document::new(10, 10);
        doc.add_layer();
        doc.add_layer();
        let ids: Vec<String> = doc.layers.iter().map(|l| l.name.clone()).collect();
        doc.move_layer(0, 0);
        doc.move_layer(5, 0);
        doc.move_layer(0, 5);
        assert_eq!(
            doc.layers
                .iter()
                .map(|l| l.name.clone())
                .collect::<Vec<_>>(),
            ids
        );

        // Track active layer when moving active itself
        doc.active_layer = 2;
        doc.move_layer(2, 0);
        assert_eq!(doc.active_layer, 0);

        // Crossing active layer from below -> active decrements
        doc.active_layer = 1;
        doc.move_layer(0, 2);
        assert_eq!(doc.active_layer, 0);

        // Crossing active layer from above -> active increments
        doc.active_layer = 1;
        doc.move_layer(2, 0);
        assert_eq!(doc.active_layer, 2);
    }

    #[test]
    fn t14_merge_down_validation_and_active_update() {
        let mut doc = Document::new(2, 2);
        assert!(!doc.merge_down(0));
        assert!(!doc.merge_down(1));

        doc.add_layer();
        doc.layers[1]
            .pixels
            .copy_from_slice(&[255, 0, 0, 255].repeat(4));
        doc.active_layer = 1;
        assert!(doc.merge_down(1));
        assert_eq!(doc.layers.len(), 1);
        assert_eq!(doc.active_layer, 0);
        assert_eq!(&doc.layers[0].pixels[0..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn t15_resize_grow_and_shrink_top_left() {
        let mut doc = Document::new(2, 2);
        for y in 0..2 {
            for x in 0..2 {
                let i = (y * 2 + x) * 4;
                doc.layers[0].pixels[i..i + 4].copy_from_slice(&[x as u8 + 1, y as u8 + 1, 9, 255]);
            }
        }
        doc.resize_canvas(4, 3);
        assert_eq!((doc.width, doc.height), (4, 3));
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [1, 1, 9, 255]);
        assert_eq!(doc.layers[0].pixel_premul(1, 1), [2, 2, 9, 255]);
        assert_eq!(doc.layers[0].pixel_premul(2, 0), [0, 0, 0, 0]);
        assert_eq!(doc.layers[0].pixel_premul(0, 2), [0, 0, 0, 0]);

        doc.resize_canvas(1, 2);
        assert_eq!((doc.width, doc.height), (1, 2));
        assert_eq!(doc.layers[0].pixels.len(), 8);
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [1, 1, 9, 255]);
        assert_eq!(doc.layers[0].pixel_premul(0, 1), [1, 2, 9, 255]);
    }

    #[test]
    fn t15_flip_x_and_flip_y_asymmetric() {
        let mut doc = Document::new(3, 2);
        for y in 0..2u32 {
            for x in 0..3u32 {
                let i = doc.layers[0].idx(x, y);
                doc.layers[0].pixels[i..i + 4].copy_from_slice(&[x as u8, y as u8, 50, 255]);
            }
        }
        doc.flip_x();
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [2, 0, 50, 255]);
        assert_eq!(doc.layers[0].pixel_premul(1, 0), [1, 0, 50, 255]);
        assert_eq!(doc.layers[0].pixel_premul(2, 0), [0, 0, 50, 255]);

        doc.flip_y();
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [2, 1, 50, 255]);
        assert_eq!(doc.layers[0].pixel_premul(2, 1), [0, 0, 50, 255]);
    }

    #[test]
    fn t15_rotate_90cw_exact_and_four_rotations_identity() {
        let mut doc = Document::new(3, 2);
        for y in 0..2u32 {
            for x in 0..3u32 {
                let i = doc.layers[0].idx(x, y);
                doc.layers[0].pixels[i..i + 4].copy_from_slice(&[x as u8, y as u8, 77, 255]);
            }
        }
        let orig = doc.layers[0].pixels.clone();

        doc.rotate_90_cw();
        assert_eq!((doc.width, doc.height), (2, 3));
        assert_eq!(doc.layers[0].pixel_premul(1, 0), [0, 0, 77, 255]);
        assert_eq!(doc.layers[0].pixel_premul(1, 2), [2, 0, 77, 255]);
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [0, 1, 77, 255]);
        assert_eq!(doc.layers[0].pixel_premul(0, 2), [2, 1, 77, 255]);

        doc.rotate_90_cw();
        doc.rotate_90_cw();
        doc.rotate_90_cw();
        assert_eq!((doc.width, doc.height), (3, 2));
        assert_eq!(doc.layers[0].pixels, orig);
    }

    #[test]
    fn tiled_transforms_match_reference_coordinates_on_odd_edges() {
        for (w, h) in [(131, 69), (64, 129), (1, 65), (66, 1), (128, 128)] {
            let mut original = Document::new(w, h);
            let bytes: Vec<_> = (0..w * h)
                .flat_map(|i| [i as u8, (i >> 8) as u8, (i % 73) as u8, 255])
                .collect();
            original.layers[0].pixels.copy_from_slice(&bytes);
            original.add_layer();
            for op in 0..5 {
                let mut doc = original.clone();
                match op {
                    0 => doc.rotate_90_cw(),
                    1 => doc.rotate_90_ccw(),
                    2 => doc.rotate_180(),
                    3 => doc.flip_x(),
                    _ => doc.flip_y(),
                }
                for y in 0..h {
                    for x in 0..w {
                        let (dx, dy) = match op {
                            0 => (h - 1 - y, x),
                            1 => (y, w - 1 - x),
                            2 => (w - 1 - x, h - 1 - y),
                            3 => (w - 1 - x, y),
                            _ => (x, h - 1 - y),
                        };
                        let offset = ((y * w + x) * 4) as usize;
                        assert_eq!(
                            doc.layers[0].pixel_premul(dx, dy),
                            bytes[offset..offset + 4]
                        );
                    }
                }
                let blank = &doc.layers[1].pixels;
                assert!((0..blank.tile_count()).all(|i| blank.is_clear(i)));
            }
        }
    }

    #[test]
    fn t16_ora_roundtrip() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t16_ora_rt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let path = temp_dir.join("test.ora");

        let mut doc = Document::new(4, 3);
        doc.add_layer();
        doc.layers[1].name = "A & <B> \"1\"".to_string();
        doc.layers[1].opacity = 0.5;
        doc.layers[1].visible = false;
        doc.layers[1].blend = BlendMode::Multiply;
        doc.layers[1].pixels.fill_color([200, 100, 50, 255]);

        doc.add_layer();
        doc.layers[2].name = "Additive".to_string();
        doc.layers[2].blend = BlendMode::Add;
        doc.layers[2].pixels.fill_color([10, 20, 30, 255]);

        doc.save_ora(&path).expect("save ora");
        let loaded = Document::load_ora(&path).expect("load ora");

        assert_eq!((loaded.width, loaded.height), (4, 3));
        assert_eq!(loaded.layers.len(), 3);
        assert_eq!(loaded.layers[1].name, "A & <B> \"1\"");
        assert!((loaded.layers[1].opacity - 0.5).abs() < 1e-6);
        assert!(!loaded.layers[1].visible);
        assert_eq!(loaded.layers[1].blend, BlendMode::Multiply);
        assert_eq!(loaded.layers[1].pixels, doc.layers[1].pixels);
        assert_eq!(loaded.layers[2].blend, BlendMode::Add);
        assert_eq!(loaded.layers[2].pixels, doc.layers[2].pixels);
        // Topmost visible layer is index 2 ("Additive"); index 1 is hidden.
        assert_eq!(loaded.active_layer, 2);

        let leftovers: Vec<_> = std::fs::read_dir(&temp_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".wooly-tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "atomic save left temp files");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t16_ora_offset_clipping() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t16_ora_off_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let path = temp_dir.join("offset.ora");

        let png_bytes = solid_png(2, 2, [255, 0, 0, 255]);
        let xml = r#"<?xml version='1.0' encoding='UTF-8'?>
<image version="0.0.3" w="4" h="4">
  <stack>
    <layer name="Pos" src="data/l.png" x="3" y="2" opacity="1.0" visibility="visible" composite-op="svg:src-over"/>
    <layer name="Neg" src="data/l.png" x="-1" y="-1" opacity="1.0" visibility="visible" composite-op="svg:src-over"/>
  </stack>
</image>"#;
        write_minimal_ora(&path, xml, &png_bytes);

        let loaded = Document::load_ora(&path).expect("load offset ora");
        assert_eq!(loaded.layers.len(), 2);
        // Bottom layer in stack.xml is reversed to index 0 ("Neg" at -1,-1 -> only (0,0) visible)
        assert_eq!(loaded.layers[0].pixel_premul(0, 0), [255, 0, 0, 255]);
        assert_eq!(loaded.layers[0].pixel_premul(1, 0), [0, 0, 0, 0]);
        assert_eq!(loaded.layers[0].pixel_premul(0, 1), [0, 0, 0, 0]);
        // Top layer ("Pos" at 3,2 -> only (3,2) and (3,3) visible)
        assert_eq!(loaded.layers[1].pixel_premul(3, 2), [255, 0, 0, 255]);
        assert_eq!(loaded.layers[1].pixel_premul(3, 3), [255, 0, 0, 255]);
        assert_eq!(loaded.layers[1].pixel_premul(2, 2), [0, 0, 0, 0]);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t16_raster_png_and_jpeg_io() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t16_raster_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut doc = Document::new(16, 16);
        doc.layers[0].pixels.fill(0);
        let i = doc.layers[0].idx(0, 0);
        doc.layers[0].pixels[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);

        let png_path = temp_dir.join("out.png");
        doc.save_raster_image(&png_path).unwrap();
        let loaded_png = Document::load_raster_image(&png_path).unwrap();
        assert_eq!(loaded_png.layers[0].pixel_premul(0, 0), [255, 0, 0, 255]);
        assert_eq!(loaded_png.layers[0].pixel_premul(15, 15), [0, 0, 0, 0]);

        let jpg_path = temp_dir.join("out.jpg");
        doc.save_raster_image(&jpg_path).unwrap();
        let loaded_jpg = Document::load_raster_image(&jpg_path).unwrap();
        let white_px = loaded_jpg.layers[0].pixel_premul(15, 15);
        assert!(
            white_px[0] >= 250 && white_px[1] >= 250 && white_px[2] >= 250 && white_px[3] == 255
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t17_xml_escape_unescape_roundtrip() {
        assert_eq!(xml_escape("&<>\"'"), "&amp;&lt;&gt;&quot;'");
        assert_eq!(xml_unescape("&amp;&lt;&gt;&quot;&apos;"), "&<>\"'");
        let raw = "Layer & <1> \"test\"";
        assert_eq!(xml_unescape(&xml_escape(raw)), raw);
    }

    #[test]
    fn t17_make_thumbnail_sizes() {
        let small = RgbaImage::from_fn(80, 60, |_x, _y| image::Rgba([255, 0, 0, 255]));
        assert_eq!(make_thumbnail(&small, 100).dimensions(), (80, 60));

        let large = RgbaImage::from_fn(400, 200, |_x, _y| image::Rgba([0, 255, 0, 255]));
        assert_eq!(make_thumbnail(&large, 100).dimensions(), (100, 50));
    }

    #[test]
    fn t17_parse_image_dims_cases() {
        assert_eq!(
            parse_image_dims(r#"<image w='100' h='200' />"#).unwrap(),
            (100, 200)
        );
        assert!(parse_image_dims(r#"<other>content</other>"#).is_err());
        assert!(parse_image_dims(r#"<image h='200' />"#).is_err());
        assert!(parse_image_dims(r#"<image w='abc' h='200' />"#).is_err());
    }

    #[test]
    fn t17_parse_layer_entries_defaults_hidden_and_word_boundary() {
        let xml = r#"<layer src="img.png" /><layerfoo name="bad"/><layer src="h.png" visibility="hidden" composite-op="svg:plus"/>"#;
        let entries = parse_layer_entries(xml, MAX_ORA_LAYERS);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "Layer");
        assert_eq!(entries[0].opacity, 1.0);
        assert!(entries[0].visible);
        assert_eq!(entries[0].blend, BlendMode::Normal);
        assert_eq!((entries[0].x, entries[0].y), (0, 0));
        assert!(!entries[1].visible);
        assert_eq!(entries[1].blend, BlendMode::Add);
    }

    fn write_minimal_ora(path: &Path, xml: &str, png_bytes: &[u8]) {
        use zip::write::{SimpleFileOptions, ZipWriter};
        use zip::CompressionMethod;

        let file = std::fs::File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file("stack.xml", opts).unwrap();
        zip.write_all(xml.as_bytes()).unwrap();
        zip.start_file("data/l.png", opts).unwrap();
        zip.write_all(png_bytes).unwrap();
        zip.finish().unwrap();
    }

    fn solid_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img: RgbaImage = ImageBuffer::from_raw(w, h, rgba.repeat((w * h) as usize)).unwrap();
        let mut png_buf = Cursor::new(Vec::new());
        img.write_to(&mut png_buf, image::ImageFormat::Png).unwrap();
        png_buf.into_inner()
    }

    fn write_ora_bomb(path: &Path, png_bytes: &[u8]) {
        use zip::write::{SimpleFileOptions, ZipWriter};
        use zip::CompressionMethod;

        let file = std::fs::File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.start_file("stack.xml", stored).unwrap();
        let chunk = [b' '; 64 * 1024];
        let mut remaining = MAX_ORA_STACK_XML_BYTES + 1;
        while remaining > 0 {
            let n = remaining.min(chunk.len() as u64) as usize;
            zip.write_all(&chunk[..n]).unwrap();
            remaining -= n as u64;
        }
        zip.start_file("data/l.png", stored).unwrap();
        zip.write_all(png_bytes).unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn t18_atomic_save_does_not_truncate_destination_on_failure() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t18_atomic_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dest = temp_dir.join("keep.ora");
        std::fs::create_dir(&dest).unwrap();
        let doc = Document::new(2, 2);
        assert!(doc.save_ora(&dest).is_err());
        assert!(
            dest.is_dir(),
            "failed save must leave the original destination intact"
        );

        let png_dest = temp_dir.join("keep.png");
        std::fs::write(&png_dest, b"ORIGINAL_PNG_BYTES").unwrap();
        // Saving onto an existing regular file succeeds and replaces contents.
        doc.save_raster_image(&png_dest).unwrap();
        let saved = std::fs::read(&png_dest).unwrap();
        assert_ne!(saved, b"ORIGINAL_PNG_BYTES");
        assert!(saved.starts_with(&[0x89, b'P', b'N', b'G']));

        let leftovers: Vec<_> = std::fs::read_dir(&temp_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".wooly-tmp-"))
            .collect();
        assert!(leftovers.is_empty());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t18_ora_rejects_invalid_dimensions() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t18_dims_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let png = solid_png(1, 1, [255, 0, 0, 255]);

        for (name, w, h) in [
            ("zero_w.ora", 0, 8),
            ("zero_h.ora", 8, 0),
            ("too_wide.ora", 16385, 1),
            ("too_tall.ora", 1, 16385),
        ] {
            let path = temp_dir.join(name);
            let xml = format!(
                r#"<image w="{w}" h="{h}"><stack><layer name="L" src="data/l.png"/></stack></image>"#
            );
            write_minimal_ora(&path, &xml, &png);
            let err = match Document::load_ora(&path) {
                Ok(_) => panic!("expected dimension error for {name}"),
                Err(e) => e.to_string(),
            };
            assert!(
                err.contains("non-zero") || err.contains("exceed"),
                "unexpected error for {name}: {err}"
            );
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t18_ora_clamps_opacity_and_activates_top_visible() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t18_opacity_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let path = temp_dir.join("opacity.ora");
        let png = solid_png(2, 2, [0, 255, 0, 255]);
        let xml = r#"<image w="2" h="2"><stack>
            <layer name="TopHidden" src="data/l.png" opacity="4.2" visibility="hidden"/>
            <layer name="Mid" src="data/l.png" opacity="-3" visibility="visible"/>
            <layer name="Bottom" src="data/l.png" opacity="nan" visibility="visible"/>
        </stack></image>"#;
        write_minimal_ora(&path, xml, &png);
        let loaded = Document::load_ora(&path).unwrap();
        assert_eq!(loaded.layers.len(), 3);
        assert_eq!(loaded.layers[2].opacity, 1.0);
        assert!(!loaded.layers[2].visible);
        assert_eq!(loaded.layers[1].opacity, 0.0);
        assert_eq!(loaded.layers[0].opacity, 1.0);
        assert_eq!(loaded.active_layer, 1);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t18_ora_nested_stack_propagates_offset_visibility_opacity() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t18_nested_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let path = temp_dir.join("nested.ora");
        let png = solid_png(1, 1, [255, 0, 0, 255]);
        let xml = r#"<image w="4" h="4"><stack>
            <stack name="Group" x="2" y="1" opacity="0.5" visibility="visible">
                <layer name="Child" src="data/l.png" x="1" y="1" opacity="0.5" visibility="visible"/>
            </stack>
            <stack name="HiddenGroup" visibility="hidden">
                <layer name="HiddenChild" src="data/l.png" x="0" y="0"/>
            </stack>
        </stack></image>"#;
        write_minimal_ora(&path, xml, &png);
        let loaded = Document::load_ora(&path).unwrap();
        assert_eq!(loaded.layers.len(), 2);
        // XML order is top-first; after reverse, HiddenChild is bottom (index 0).
        assert_eq!(loaded.layers[0].name, "HiddenChild");
        assert!(!loaded.layers[0].visible);
        assert_eq!(loaded.layers[1].name, "Child");
        assert!((loaded.layers[1].opacity - 0.25).abs() < 1e-6);
        assert!(loaded.layers[1].visible);
        // Group (2,1) + child (1,1) => pixel at (3,2)
        assert_eq!(loaded.layers[1].pixel_premul(3, 2), [255, 0, 0, 255]);
        assert_eq!(loaded.layers[1].pixel_premul(0, 0), [0, 0, 0, 0]);
        assert_eq!(loaded.active_layer, 1);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t18_xml_tag_scan_allows_gt_inside_quotes() {
        let xml = r#"<image w="8" h="6" note="a>b"><stack><layer name="A>B" src="data/l.png" opacity="0.5"/></stack></image>"#;
        assert_eq!(parse_image_dims(xml).unwrap(), (8, 6));
        let entries = parse_layer_entries(xml, MAX_ORA_LAYERS);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "A>B");
        assert!((entries[0].opacity - 0.5).abs() < 1e-6);
    }

    #[test]
    fn t18_raster_webp_bmp_gif_roundtrip() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t18_raster_fmt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut doc = Document::new(8, 8);
        doc.layers[0].pixels.fill(0);
        let i = doc.layers[0].idx(1, 1);
        doc.layers[0].pixels[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);

        for name in ["out.webp", "out.bmp", "out.gif"] {
            let path = temp_dir.join(name);
            doc.save_raster_image(&path).unwrap();
            let loaded = Document::load_raster_image(&path).unwrap();
            assert_eq!(loaded.layers[0].pixel_premul(1, 1)[3], 255, "{name}");
            assert!(loaded.layers[0].pixel_premul(1, 1)[2] >= 250, "{name}");
        }

        let bad = temp_dir.join("out.tiff");
        assert!(doc.save_raster_image(&bad).is_err());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn ora_persists_locks_and_all_blend_modes() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_ora_locks_blends_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let path = temp_dir.join("locks.ora");

        let mut doc = Document::new(4, 4);
        doc.layers[0].alpha_lock = true;
        doc.layers[0].locked = false;
        for (i, mode) in BlendMode::ALL.into_iter().enumerate() {
            doc.add_layer();
            let l = doc.layers.last_mut().unwrap();
            l.name = format!("Mode {i}");
            l.blend = mode;
            l.alpha_lock = i % 2 == 0;
            l.locked = i % 3 == 0;
            l.pixels.fill_color([100, 120, 140, 255]);
        }

        doc.save_ora(&path).unwrap();
        let loaded = Document::load_ora(&path).unwrap();
        assert_eq!(loaded.layers.len(), 1 + BlendMode::ALL.len());
        assert!(loaded.layers[0].alpha_lock);
        assert!(!loaded.layers[0].locked);
        for (i, mode) in BlendMode::ALL.into_iter().enumerate() {
            let l = &loaded.layers[i + 1];
            assert_eq!(l.blend, mode);
            assert_eq!(l.alpha_lock, i % 2 == 0);
            assert_eq!(l.locked, i % 3 == 0);
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn jpeg_quality_affects_encoded_file_size() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_jpeg_q_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut doc = Document::new(128, 128);
        for y in 0..128u32 {
            for x in 0..128u32 {
                let i = doc.layers[0].idx(x, y);
                let v = ((x.wrapping_mul(37) ^ y.wrapping_mul(91)) & 0xff) as u8;
                doc.layers[0].pixels[i..i + 4].copy_from_slice(&[
                    (x * 2) as u8,
                    (y * 2) as u8,
                    v,
                    255,
                ]);
            }
        }
        let low = temp_dir.join("low.jpg");
        let high = temp_dir.join("high.jpg");
        doc.save_raster_image_with_quality(&low, 20).unwrap();
        doc.save_raster_image_with_quality(&high, 95).unwrap();
        assert!(std::fs::metadata(&high).unwrap().len() > std::fs::metadata(&low).unwrap().len());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn scale_image_filters_and_premul_invariant() {
        for filter in [
            ScaleFilter::Nearest,
            ScaleFilter::Bilinear,
            ScaleFilter::Bicubic,
            ScaleFilter::Lanczos3,
        ] {
            let mut doc = Document::new(8, 8);
            doc.layers[0].pixels.fill(0);
            for y in 2..6u32 {
                for x in 2..6u32 {
                    let i = doc.layers[0].idx(x, y);
                    doc.layers[0].pixels[i..i + 4].copy_from_slice(&[200, 100, 50, 200]);
                }
            }
            doc.add_layer();
            doc.scale_image(20, 12, filter);
            assert_eq!((doc.width, doc.height), (20, 12));
            assert_eq!((doc.layers[0].width, doc.layers[0].height), (20, 12));
            assert!((0..doc.layers[1].pixels.tile_count()).all(|i| doc.layers[1].pixels.is_clear(i)));
            for y in 0..12u32 {
                for x in 0..20u32 {
                    let p = doc.layers[0].pixel_premul(x, y);
                    assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
                }
            }
        }
    }

    #[test]
    fn crop_clear_flatten_and_merge_visible() {
        let mut doc = Document::new(6, 6);
        doc.layers[0].pixels.fill_color([255, 255, 255, 255]);
        let p = doc.layers[0].idx(3, 4);
        doc.layers[0].pixels[p..p + 4].copy_from_slice(&[10, 20, 30, 255]);
        assert!(doc.crop(2, 3, 3, 2));
        assert_eq!((doc.width, doc.height), (3, 2));
        assert_eq!(doc.layers[0].pixel_premul(1, 1), [10, 20, 30, 255]);
        assert!(!doc.crop(0, 0, 0, 2));

        doc.add_layer();
        doc.layers[1].name = "HiddenMid".into();
        doc.layers[1].visible = false;
        doc.layers[1].pixels.fill_color([0, 255, 0, 255]);

        doc.add_layer();
        doc.layers[2].name = "TopVis".into();
        doc.layers[2].pixels.fill_color([255, 0, 0, 255]);

        // Active on hidden layer should stay pointing at HiddenMid after merge_visible.
        doc.active_layer = 1;
        assert!(doc.merge_visible());
        assert_eq!(doc.layers.len(), 2);
        assert_eq!(doc.layers[0].name, "Merged");
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [255, 0, 0, 255]);
        assert_eq!(doc.layers[1].name, "HiddenMid");
        assert_eq!(doc.active_layer, 1);

        assert!(doc.clear_layer(0));
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [0, 0, 0, 0]);
        assert!(!doc.clear_layer(0));

        assert!(doc.flatten_visible());
        assert_eq!(doc.layers.len(), 1);
        assert_eq!(doc.layers[0].name, "Background");
        assert_eq!(doc.active_layer, 0);
        assert!(!doc.flatten_visible());
    }

    #[test]
    fn per_layer_flips_and_rotations_odd_dimensions() {
        let mut doc = Document::new(3, 3);
        doc.layers[0].pixels.fill(0);
        for y in 0..3u32 {
            for x in 0..3u32 {
                let i = doc.layers[0].idx(x, y);
                doc.layers[0].pixels[i..i + 4].copy_from_slice(&[x as u8, y as u8, 5, 255]);
            }
        }
        doc.add_layer();
        doc.layers[1].pixels.fill_color([99, 99, 99, 255]);
        let untouched = doc.layers[1].pixels.clone();
        let orig = doc.layers[0].pixels.clone();

        assert!(doc.flip_layer_x(0));
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [2, 0, 5, 255]);
        assert!(doc.flip_layer_x(0));
        assert_eq!(doc.layers[0].pixels, orig);

        assert!(doc.flip_layer_y(0));
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [0, 2, 5, 255]);
        assert!(doc.flip_layer_y(0));
        assert_eq!(doc.layers[0].pixels, orig);

        assert!(doc.rotate_layer_90_cw(0));
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [0, 2, 5, 255]);
        assert_eq!(doc.layers[0].pixel_premul(2, 0), [0, 0, 5, 255]);
        assert_eq!(doc.layers[0].pixel_premul(1, 1), [1, 1, 5, 255]);
        assert!(doc.rotate_layer_90_ccw(0));
        assert_eq!(doc.layers[0].pixels, orig);

        for _ in 0..4 {
            assert!(doc.rotate_layer_90_cw(0));
        }
        assert_eq!(doc.layers[0].pixels, orig);
        assert!(doc.rotate_layer_180(0));
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [2, 2, 5, 255]);
        assert!(doc.rotate_layer_180(0));
        assert_eq!(doc.layers[0].pixels, orig);
        assert_eq!(doc.layers[1].pixels, untouched);
        assert!(!doc.flip_layer_x(99));
    }

    #[test]
    fn raster_load_rejects_oversized_dimensions_and_try_new_handles_overflow() {
        assert!(LayerPixels::try_new(u32::MAX, u32::MAX).is_err());

        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_raster_cap_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        // Craft a minimal valid BMP header claiming 20000x1 (rejected before pixel allocation).
        let bmp_path = temp_dir.join("huge.bmp");
        let mut bmp = vec![0u8; 54];
        bmp[0..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&58u32.to_le_bytes());
        bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp[18..22].copy_from_slice(&20000i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&1i32.to_le_bytes());
        bmp[26..28].copy_from_slice(&1u16.to_le_bytes());
        bmp[28..30].copy_from_slice(&24u16.to_le_bytes());
        std::fs::write(&bmp_path, bmp).unwrap();

        let err = match Document::load_raster_image(&bmp_path) {
            Ok(_) => panic!("expected oversized raster image to fail"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("exceed"), "unexpected error: {err}");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn animated_gif_load_reports_first_frame_notice() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_anim_gif_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let gif_path = temp_dir.join("anim.gif");
        {
            let file = File::create(&gif_path).unwrap();
            let mut enc = image::codecs::gif::GifEncoder::new(file);
            let f1 = image::Frame::new(RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255])));
            let f2 = image::Frame::new(RgbaImage::from_pixel(2, 2, image::Rgba([0, 0, 255, 255])));
            enc.encode_frames([f1, f2]).unwrap();
        }
        let (doc, notice) = Document::load_raster_image_with_notice(&gif_path).unwrap();
        assert_eq!((doc.width, doc.height), (2, 2));
        assert!(
            notice.as_deref().is_some_and(|n| n.contains("first frame")),
            "expected animated GIF notice, got {notice:?}"
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn merge_down_preserves_composite_for_lower_opacity_hidden_and_blend() {
        let mut doc = Document::new(2, 2);
        doc.layers[0].pixels.fill_color([255, 0, 0, 255]);
        doc.layers[0].opacity = 0.5;
        doc.layers[0].locked = true;
        doc.layers[0].alpha_lock = true;
        doc.add_layer();
        doc.layers[1].pixels.fill_color([0, 0, 255, 255]);
        let before = doc.composite();
        assert!(doc.merge_down(1));
        assert_eq!(doc.layers.len(), 1);
        assert_eq!(doc.layers[0].opacity, 1.0);
        assert_eq!(doc.layers[0].blend, BlendMode::Normal);
        assert!(doc.layers[0].visible);
        assert!(doc.layers[0].locked && doc.layers[0].alpha_lock);
        assert_eq!(doc.composite(), before);
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [0, 0, 255, 255]);

        let mut doc = Document::new(2, 2);
        doc.layers[0].pixels.fill_color([255, 0, 0, 255]);
        doc.layers[0].visible = false;
        doc.add_layer();
        doc.layers[1].pixels.fill_color([0, 0, 255, 255]);
        let before = doc.composite();
        assert!(doc.merge_down(1));
        assert!(doc.layers[0].visible);
        assert_eq!(doc.composite(), before);
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [0, 0, 255, 255]);

        let mut doc = Document::new(2, 2);
        doc.layers[0].pixels.fill_color([0, 0, 0, 255]);
        doc.add_layer();
        doc.layers[1].pixels.fill_color([255, 0, 0, 255]);
        doc.layers[1].blend = BlendMode::Multiply;
        doc.add_layer();
        doc.layers[2].pixels.fill_color([0, 0, 255, 255]);
        doc.layers[2].opacity = 0.5;
        assert!(doc.merge_down(2));
        assert_eq!(doc.layers.len(), 2);
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [0, 0, 0, 255]);
        assert_eq!(doc.layers[1].blend, BlendMode::Normal);
        assert_eq!(doc.layers[1].opacity, 1.0);
        assert!(doc.layers[1].visible);
        assert_eq!(doc.layers[1].pixel_premul(0, 0), [127, 0, 128, 255]);
    }

    #[test]
    fn flatten_visible_preserves_single_layer_locks_and_visibility() {
        let mut doc = Document::new(4, 4);
        doc.layers[0].locked = true;
        assert!(!doc.flatten_visible());
        assert!(doc.layers[0].locked);

        let mut doc = Document::new(4, 4);
        doc.layers[0].alpha_lock = true;
        assert!(!doc.flatten_visible());
        assert!(doc.layers[0].alpha_lock);

        let mut doc = Document::new(4, 4);
        doc.layers[0].visible = false;
        assert!(doc.flatten_visible());
        assert!(!doc.layers[0].visible);
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [0, 0, 0, 0]);

        let mut doc = Document::new(4, 4);
        doc.layers[0].opacity = 0.5;
        let before = doc.composite();
        assert!(doc.flatten_visible());
        assert_eq!(doc.layers[0].opacity, 1.0);
        assert!(doc.layers[0].visible);
        assert_eq!(doc.composite(), before);
    }

    #[test]
    fn xml_parser_handles_quotes_comments_pis_and_tag_boundaries() {
        let tag = r#"<layer name="a x='10'" src="data/l.png" x="5"/>"#;
        assert_eq!(extract_attr(tag, "x").as_deref(), Some("5"));
        assert_eq!(extract_attr(tag, "src").as_deref(), Some("data/l.png"));
        let tag2 = r#"<layer name='a x="10"' x="7"/>"#;
        assert_eq!(extract_attr(tag2, "x").as_deref(), Some("7"));

        let xml = r#"<?xml version="1.0"?><!-- <image w="1" h="1"> --><image w="100" h="100"><stack><!-- <layer src="data/old.png"/> --><layer name="Real" src="data/real.png"/></stack></image>"#;
        assert_eq!(parse_image_dims(xml).unwrap(), (100, 100));
        let entries = parse_layer_entries(xml, MAX_ORA_LAYERS);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "Real");

        let xml = r#"<stack x="2"><layer name="A" src="a.png"/></stackfoo><layer name="B" src="b.png"/></stack>"#;
        let entries = parse_layer_entries(xml, MAX_ORA_LAYERS);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].x, 2);
        assert_eq!(entries[1].x, 2);
    }

    #[test]
    fn ora_group_composite_op_propagates_to_children() {
        let xml = r#"<stack composite-op="svg:multiply"><layer name="Inherited" src="a.png"/><layer name="Override" src="b.png" composite-op="svg:screen"/><layer name="ExplicitNormal" src="c.png" composite-op="svg:src-over"/></stack>"#;
        let entries = parse_layer_entries(xml, MAX_ORA_LAYERS);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].blend, BlendMode::Multiply);
        assert_eq!(entries[1].blend, BlendMode::Screen);
        assert_eq!(entries[2].blend, BlendMode::Multiply);
    }

    #[test]
    fn ora_rejects_oversized_stack_xml_too_many_layers_and_oversized_layer_png() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_ora_limits_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let png = solid_png(1, 1, [255, 0, 0, 255]);

        let path = temp_dir.join("bomb.ora");
        write_ora_bomb(&path, &png);
        let err = match Document::load_ora(&path) {
            Ok(_) => panic!("expected oversized stack.xml to fail"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("exceeds"), "unexpected error: {err}");

        let path = temp_dir.join("many.ora");
        let mut xml = String::from(r#"<image w="1" h="1"><stack>"#);
        for _ in 0..=MAX_ORA_LAYERS {
            xml.push_str(r#"<layer name="L" src="data/l.png"/>"#);
        }
        xml.push_str("</stack></image>");
        write_minimal_ora(&path, &xml, &png);
        let err = match Document::load_ora(&path) {
            Ok(_) => panic!("expected too many layers to fail"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("too many layers"), "unexpected error: {err}");

        let path = temp_dir.join("wide.ora");
        let wide_png = solid_png(MAX_CANVAS_DIMENSION + 1, 1, [255, 0, 0, 255]);
        let xml = r#"<image w="4" h="4"><stack><layer name="L" src="data/l.png"/></stack></image>"#;
        write_minimal_ora(&path, xml, &wide_png);
        let err = match Document::load_ora(&path) {
            Ok(_) => panic!("expected oversized layer png to fail"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("exceed"), "unexpected error: {err}");

        let mut data = Cursor::new(vec![0u8; 100]);
        assert!(read_zip_entry_limited(&mut data, "data", 10, 0).is_err());
        let mut data = Cursor::new(vec![7u8; 100]);
        assert_eq!(
            read_zip_entry_limited(&mut data, "data", 100, 0).unwrap(),
            vec![7u8; 100]
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn decode_limits_cover_max_canvas_rgba() {
        let limits = decode_limits();
        let max_canvas_bytes = MAX_CANVAS_DIMENSION as u64 * MAX_CANVAS_DIMENSION as u64 * 4;
        assert!(limits.max_alloc.unwrap() >= max_canvas_bytes);
        assert!(limits.max_alloc.unwrap() > 512 * 1024 * 1024);
    }

    #[test]
    fn raster_load_uses_content_sniffing_for_jpe_extensionless_and_misnamed() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_raster_sniff_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut doc = Document::new(8, 8);
        doc.layers[0].pixels.fill(0);
        let i = doc.layers[0].idx(2, 2);
        doc.layers[0].pixels[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);

        let jpe = temp_dir.join("photo.jpe");
        doc.save_raster_image(&jpe).unwrap();
        let loaded = Document::load_raster_image(&jpe).unwrap();
        let p = loaded.layers[0].pixel_premul(2, 2);
        assert_eq!(p[3], 255);
        assert!(p[0] >= 200, "jpeg red channel: {p:?}");

        let png = temp_dir.join("source.png");
        doc.save_raster_image(&png).unwrap();
        let no_ext = temp_dir.join("noext");
        std::fs::copy(&png, &no_ext).unwrap();
        let loaded = Document::load_raster_image(&no_ext).unwrap();
        assert_eq!(loaded.layers[0].pixel_premul(2, 2), [255, 0, 0, 255]);
        let misnamed = temp_dir.join("actually_png.jpg");
        std::fs::copy(&png, &misnamed).unwrap();
        let loaded = Document::load_raster_image(&misnamed).unwrap();
        assert_eq!(loaded.layers[0].pixel_premul(2, 2), [255, 0, 0, 255]);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn atomic_write_with_syncs_writable_handle_and_rejects_non_file_destinations() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_atomic_write_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dest = temp_dir.join("out.bin");
        atomic_write_with(&dest, |tmp| {
            let mut file = File::create(tmp)?;
            file.write_all(b"hello")?;
            file.sync_all()?;
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello");

        let dir_dest = temp_dir.join("dir");
        std::fs::create_dir(&dir_dest).unwrap();
        std::fs::write(dir_dest.join("keep.txt"), b"keep").unwrap();
        let err = atomic_write_with(&dir_dest, |tmp| {
            let mut file = File::create(tmp)?;
            file.write_all(b"nope")?;
            file.sync_all()?;
            Ok(())
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains("non-file"), "unexpected error: {err}");
        assert!(dir_dest.is_dir());
        assert_eq!(std::fs::read(dir_dest.join("keep.txt")).unwrap(), b"keep");

        let leftovers: Vec<_> = std::fs::read_dir(&temp_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".wooly-tmp-"))
            .collect();
        assert!(leftovers.is_empty());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn per_layer_rotation_matches_reference_on_non_square_canvas() {
        for (w, h) in [(5, 3), (3, 5), (65, 33), (65, 65)] {
            let mut doc = Document::new(w, h);
            let bytes: Vec<u8> = (0..w * h)
                .flat_map(|i| [i as u8, (i >> 8) as u8, (i % 73) as u8, 255])
                .collect();
            doc.layers[0].pixels.copy_from_slice(&bytes);
            let orig = doc.layers[0].pixels.clone();
            let mut cw = doc.clone();
            assert!(cw.rotate_layer_90_cw(0));
            let mut ccw = doc.clone();
            assert!(ccw.rotate_layer_90_ccw(0));
            let (wi, hi) = (w as i32, h as i32);
            for y in 0..hi {
                for x in 0..wi {
                    let (sx, sy) = (
                        y + (wi - hi).div_euclid(2),
                        (wi + hi - 2).div_euclid(2) - x,
                    );
                    let expected = if sx >= 0 && sy >= 0 && sx < wi && sy < hi {
                        let si = ((sy * wi + sx) * 4) as usize;
                        [bytes[si], bytes[si + 1], bytes[si + 2], bytes[si + 3]]
                    } else {
                        [0; 4]
                    };
                    assert_eq!(cw.layers[0].pixel_premul(x as u32, y as u32), expected);
                    let (sx, sy) = (
                        (wi + hi - 2).div_euclid(2) - y,
                        x + (hi - wi).div_euclid(2),
                    );
                    let expected = if sx >= 0 && sy >= 0 && sx < wi && sy < hi {
                        let si = ((sy * wi + sx) * 4) as usize;
                        [bytes[si], bytes[si + 1], bytes[si + 2], bytes[si + 3]]
                    } else {
                        [0; 4]
                    };
                    assert_eq!(ccw.layers[0].pixel_premul(x as u32, y as u32), expected);
                }
            }
            if w == h {
                assert!(cw.rotate_layer_90_ccw(0));
                assert_eq!(cw.layers[0].pixels, orig);
            }
        }
    }

    #[test]
    fn rotate_layer_on_white_edge_tiles_pushes_no_undo_entry() {
        let mut doc = Document::new(65, 65);
        let mut history = History::new();
        let before = doc.layers[0].pixels.clone();
        assert!(doc.rotate_layer_90_cw(0));
        assert_eq!(doc.layers[0].pixels, before);
        assert_eq!(
            history.commit_pixels(0, &before, &mut doc.layers[0].pixels),
            None
        );
        assert!(!history.can_undo());
        assert!((0..before.tile_count()).all(|i| before.same_tile(&doc.layers[0].pixels, i)));

        let mut blank = Document::new(65, 65);
        blank.layers[0].pixels.fill(0);
        assert!(blank.rotate_layer_90_cw(0));
        assert!(blank.layers[0].pixels.is_all_clear());
    }

    #[test]
    fn ora_save_stores_png_entries_and_recovery_skips_preview() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_b9_ora_stored_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let full_path = temp_dir.join("full.ora");
        let recovery_path = temp_dir.join("recovery.ora");

        let mut doc = Document::new(9, 7);
        let raw0: Vec<u8> = (0..9 * 7)
            .flat_map(|i| [((i * 7) & 0xff) as u8, ((i * 3) & 0xff) as u8, ((i * 5) & 0xff) as u8, 255])
            .collect();
        doc.layers[0].pixels.copy_from_slice(&raw0);
        doc.layers[0].name = "Bg & <0>".into();
        doc.add_layer();
        let mut raw1 = vec![0u8; 9 * 7 * 4];
        for i in 0..9 * 7 {
            let straight = [
                ((i * 17) & 0xff) as u8,
                ((i * 9) & 0xff) as u8,
                ((i * 5) & 0xff) as u8,
                128,
            ];
            let p = crate::document::straight_to_premul(&straight);
            raw1[i * 4..i * 4 + 4].copy_from_slice(&p);
        }
        doc.layers[1].pixels.copy_from_slice(&raw1);
        doc.layers[1].name = "Top".into();
        doc.layers[1].opacity = 0.6;
        doc.layers[1].blend = BlendMode::Multiply;
        doc.layers[1].alpha_lock = true;
        doc.layers[1].locked = true;

        doc.save_ora(&full_path).unwrap();
        {
            let file = File::open(&full_path).unwrap();
            let mut zip = zip::ZipArchive::new(file).unwrap();
            for name in [
                "mimetype",
                "data/layer0.png",
                "data/layer1.png",
                "mergedimage.png",
                "Thumbnails/thumbnail.png",
            ] {
                let entry = zip.by_name(name).unwrap();
                assert_eq!(
                    entry.compression(),
                    zip::CompressionMethod::Stored,
                    "{name} should be stored"
                );
            }
            {
                let stack = zip.by_name("stack.xml").unwrap();
                assert_eq!(stack.compression(), zip::CompressionMethod::Deflated);
            }
            let mut merged_bytes = Vec::new();
            zip.by_name("mergedimage.png")
                .unwrap()
                .read_to_end(&mut merged_bytes)
                .unwrap();
            let merged_img = image::load_from_memory(&merged_bytes).unwrap().to_rgba8();
            assert_eq!(merged_img.dimensions(), (9, 7));
        }

        doc.save_ora_recovery(&recovery_path).unwrap();
        {
            let file = File::open(&recovery_path).unwrap();
            let mut zip = zip::ZipArchive::new(file).unwrap();
            for name in ["mimetype", "data/layer0.png", "data/layer1.png", "stack.xml"] {
                assert!(zip.by_name(name).is_ok(), "missing {name}");
            }
            assert!(zip.by_name("mergedimage.png").is_err());
            assert!(zip.by_name("Thumbnails/thumbnail.png").is_err());
        }
        assert!(
            std::fs::metadata(&recovery_path).unwrap().len()
                < std::fs::metadata(&full_path).unwrap().len()
        );

        let loaded = Document::load_ora(&full_path).unwrap();
        let recovered = Document::load_ora(&recovery_path).unwrap();
        let expected1 = crate::document::straight_to_premul(
            &crate::document::premul_to_straight_rgba(&raw1),
        );
        for other in [&loaded, &recovered] {
            assert_eq!((other.width, other.height), (9, 7));
            assert_eq!(other.layers.len(), 2);
            assert_eq!(other.layers[0].name, "Bg & <0>");
            assert_eq!(other.layers[1].name, "Top");
            assert!((other.layers[1].opacity - 0.6).abs() < 1e-6);
            assert_eq!(other.layers[1].blend, BlendMode::Multiply);
            assert!(other.layers[1].alpha_lock && other.layers[1].locked);
            assert_eq!(other.active_layer, 1);
            let mut actual0 = vec![0u8; raw0.len()];
            other.layers[0].pixels.read_into(0, &mut actual0);
            assert_eq!(actual0, raw0);
            let mut actual1 = vec![0u8; raw1.len()];
            other.layers[1].pixels.read_into(0, &mut actual1);
            assert_eq!(actual1, expected1);
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn write_png_roundtrips_rgba_and_streams_multiple_idat_chunks() {
        let mut mismatch = Vec::new();
        assert!(write_png(&mut mismatch, 2, 2, &[0u8; 8]).is_err());

        let cases = [
            (1u32, 1u32, vec![10, 20, 30, 40]),
            (
                65,
                33,
                (0..65 * 33 * 4)
                    .map(|i| ((i * 29 + i / 7 * 13) & 0xff) as u8)
                    .collect::<Vec<_>>(),
            ),
        ];
        for (w, h, raw) in cases {
            let mut png = Vec::new();
            write_png(&mut png, w, h, &raw).unwrap();
            assert!(png.starts_with(&PNG_SIGNATURE));
            let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
            assert_eq!(decoded.dimensions(), (w, h));
            assert_eq!(decoded.as_raw(), &raw);
        }

        let mut state = 0x1234_5678u32;
        let mut raw = vec![0u8; 300 * 300 * 4];
        for (i, b) in raw.iter_mut().enumerate() {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *b = ((state >> (i % 24)) & 0xff) as u8;
        }
        let mut png = Vec::new();
        write_png(&mut png, 300, 300, &raw).unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.as_raw(), &raw);
        let mut idat_count = 0usize;
        let mut pos = 8usize;
        while pos + 12 <= png.len() {
            let len = u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap()) as usize;
            if &png[pos + 4..pos + 8] == b"IDAT" {
                idat_count += 1;
            }
            pos += 12 + len;
        }
        assert!(idat_count > 1, "expected IDAT streaming chunks, got {idat_count}");
    }

    #[test]
    fn read_zip_entry_limited_accepts_hints_and_enforces_limit() {
        let data: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
        for hint in [0u64, 10, 1000, u64::MAX] {
            let out = read_zip_entry_limited(Cursor::new(data.as_slice()), "x", 1000, hint).unwrap();
            assert_eq!(out, data);
        }
        let mut too_big = data.clone();
        too_big.push(9);
        let err = read_zip_entry_limited(Cursor::new(too_big.as_slice()), "big", 1000, u64::MAX)
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeds"), "unexpected error: {err}");
    }

    #[test]
    fn parse_layer_entries_stops_early_at_layer_cap() {
        let mut xml = String::from("<image w=\"1\" h=\"1\"><stack>");
        for i in 0..6 {
            xml.push_str(&format!("<layer name=\"L{i}\" src=\"data/l{i}.png\"/>"));
        }
        xml.push_str("</stack></image>");
        let all = parse_layer_entries(&xml, MAX_ORA_LAYERS);
        assert_eq!(all.len(), 6);
        let capped = parse_layer_entries(&xml, 2);
        assert_eq!(capped.len(), 3);
        assert_eq!(capped[2].name, "L2");
        let zero = parse_layer_entries(&xml, 0);
        assert_eq!(zero.len(), 1);
        assert_eq!(zero[0].name, "L0");
    }

    #[test]
    fn single_frame_gif_load_has_no_truncation_notice() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_b9_static_gif_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let gif_path = temp_dir.join("static.gif");
        {
            let file = File::create(&gif_path).unwrap();
            let mut enc = image::codecs::gif::GifEncoder::new(file);
            let frame = image::Frame::new(RgbaImage::from_pixel(3, 2, image::Rgba([255, 0, 0, 255])));
            enc.encode_frames([frame]).unwrap();
        }
        let (doc, notice) = Document::load_raster_image_with_notice(&gif_path).unwrap();
        assert_eq!((doc.width, doc.height), (3, 2));
        assert_eq!(notice, None);
        let px = doc.layers[0].pixel_premul(1, 1);
        assert!(px[0] > 200 && px[1] < 40 && px[2] < 40 && px[3] == 255, "{px:?}");
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn resize_canvas_offset_matches_dense_reference_and_shares_aligned_tiles() {
        let dense = |layer: &Layer| {
            let mut raw = vec![0u8; layer.pixels.len()];
            layer.pixels.read_into(0, &mut raw);
            raw
        };
        let reference = |doc: &Document,
                         new_w: u32,
                         new_h: u32,
                         dx: i32,
                         dy: i32,
                         fill: [u8; 4]|
         -> Vec<Vec<u8>> {
            let old_w = doc.width as i32;
            let old_h = doc.height as i32;
            let new_w_i = new_w as i32;
            let new_h_i = new_h as i32;
            let from_x = (-dx).max(0).min(old_w);
            let to_x = dx.max(0).min(new_w_i);
            let w = (old_w - from_x).min(new_w_i - to_x);
            let from_y = (-dy).max(0).min(old_h);
            let to_y = dy.max(0).min(new_h_i);
            let h = (old_h - from_y).min(new_h_i - to_y);
            doc.layers
                .iter()
                .enumerate()
                .map(|(idx, layer)| {
                    let old = dense(layer);
                    let mut out = vec![0u8; (new_w as usize) * (new_h as usize) * 4];
                    if idx == 0 && fill != [0, 0, 0, 0] {
                        for row in 0..new_h_i {
                            for col in 0..new_w_i {
                                let inside = row >= to_y
                                    && row < to_y + h
                                    && col >= to_x
                                    && col < to_x + w;
                                if !inside {
                                    let i = ((row * new_w_i + col) * 4) as usize;
                                    out[i..i + 4].copy_from_slice(&fill);
                                }
                            }
                        }
                    }
                    for row in 0..h {
                        for col in 0..w {
                            let src = (((from_y + row) * old_w + (from_x + col)) * 4) as usize;
                            let dst = (((to_y + row) * new_w_i + (to_x + col)) * 4) as usize;
                            out[dst..dst + 4].copy_from_slice(&old[src..src + 4]);
                        }
                    }
                    out
                })
                .collect()
        };
        let pattern = |w: u32, h: u32, seed: usize| -> Vec<u8> {
            let mut raw = vec![0u8; (w as usize) * (h as usize) * 4];
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let i = (y * w as usize + x) * 4;
                    let a = if (x + y + seed).is_multiple_of(5) {
                        0
                    } else if (x * 3 + y + seed).is_multiple_of(4) {
                        128
                    } else {
                        255
                    };
                    let a_us = a as usize;
                    raw[i] = ((x * 7 + y * 3 + seed) % (a_us + 1).max(1)) as u8;
                    raw[i + 1] = ((x * 3 + y * 11 + seed) % (a_us + 1).max(1)) as u8;
                    raw[i + 2] = (((x ^ y) + seed) % (a_us + 1).max(1)) as u8;
                    raw[i + 3] = a;
                }
            }
            raw
        };
        let mut base = Document::new(130, 70);
        base.layers[0].pixels.copy_from_slice(&pattern(130, 70, 1));
        base.add_layer();
        base.layers[1].pixels.copy_from_slice(&pattern(130, 70, 2));
        let cases = [
            (150u32, 80u32, 10i32, 5i32, [255, 255, 255, 255]),
            (100, 60, -20, -7, [10, 20, 30, 255]),
            (150, 90, -30, 12, [255, 255, 255, 255]),
            (130, 70, 0, 0, [255, 255, 255, 255]),
        ];
        for (nw, nh, dx, dy, fill) in cases {
            let mut doc = base.clone();
            let expected = reference(&base, nw, nh, dx, dy, fill);
            doc.resize_canvas_offset(nw, nh, dx, dy, fill);
            assert_eq!((doc.width, doc.height), (nw, nh));
            for (i, layer) in doc.layers.iter().enumerate() {
                assert_eq!((layer.width, layer.height), (nw, nh));
                assert_eq!(
                    dense(layer),
                    expected[i],
                    "case {nw}x{nh} offset {dx},{dy} layer {i}"
                );
                for t in 0..layer.pixels.tile_count() {
                    let (_, _, tw, th) = layer.pixels.tile_bounds(t);
                    let (tw, th) = (tw as usize, th as usize);
                    let tile = layer.pixels.tile(t);
                    for y in 0..SIDE {
                        for x in 0..SIDE {
                            if x >= tw || y >= th {
                                assert_eq!(tile[(y * SIDE + x) * 4], 0, "padding tile {t}");
                            }
                        }
                    }
                }
            }
        }

        let mut aligned = base.clone();
        let old_pixels = aligned.layers[0].pixels.clone();
        assert!(!old_pixels.is_clear(0) && !old_pixels.is_white(0));
        let expected = reference(&aligned, 200, 140, 64, 64, [255, 255, 255, 255]);
        aligned.resize_canvas_offset(200, 140, 64, 64, [255, 255, 255, 255]);
        for (i, layer) in aligned.layers.iter().enumerate() {
            assert_eq!(dense(layer), expected[i]);
        }
        let new_cols = 200usize.div_ceil(SIDE);
        assert!(std::sync::Arc::ptr_eq(
            old_pixels.tile_arc(0),
            aligned.layers[0].pixels.tile_arc(new_cols + 1)
        ));

        let mut tall = Document::new(130, 140);
        tall.layers[0].pixels.copy_from_slice(&pattern(130, 140, 3));
        let old_tall = tall.layers[0].pixels.clone();
        let expected = reference(&tall, 200, 200, -64, -64, [255, 255, 255, 255]);
        tall.resize_canvas_offset(200, 200, -64, -64, [255, 255, 255, 255]);
        assert_eq!(dense(&tall.layers[0]), expected[0]);
        assert!(std::sync::Arc::ptr_eq(
            old_tall.tile_arc(3 + 1),
            tall.layers[0].pixels.tile_arc(0)
        ));
    }

    #[test]
    fn nearest_scale_matches_image_reference() {
        let (w, h) = (17u32, 11u32);
        let mut raw = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                raw[i] = ((x * 17 + y * 5) % 256) as u8;
                raw[i + 1] = ((x * 3 + y * 19) % 256) as u8;
                raw[i + 2] = (((x ^ y) * 11) % 256) as u8;
                raw[i + 3] = ((x * 13 + y * 7) % 256) as u8;
            }
        }
        let mut base = Document::new(w, h);
        base.layers[0].pixels.copy_from_slice(&raw);
        base.add_layer();
        for (nw, nh) in [(34u32, 22u32), (9, 5), (40, 7), (1, 1)] {
            let mut doc = base.clone();
            doc.scale_image(nw, nh, ScaleFilter::Nearest);
            let img = RgbaImage::from_raw(w, h, raw.clone()).unwrap();
            let resized =
                image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Nearest);
            let mut expected = resized.into_raw();
            for px in expected.as_chunks_mut::<4>().0 {
                let a = px[3];
                px[0] = px[0].min(a);
                px[1] = px[1].min(a);
                px[2] = px[2].min(a);
            }
            let mut actual = vec![0u8; doc.layers[0].pixels.len()];
            doc.layers[0].pixels.read_into(0, &mut actual);
            assert_eq!(actual, expected, "size {nw}x{nh}");
            assert_eq!(
                (doc.width, doc.height, doc.layers[0].width, doc.layers[0].height),
                (nw, nh, nw, nh)
            );
            assert!(doc.layers[1].pixels.is_all_clear());
        }
    }

    #[test]
    fn scale_image_normalizes_edge_tiles_and_shares_clear_white() {
        let mut doc = Document::new(65, 65);
        doc.layers[0].pixels.fill_color([255, 255, 255, 255]);
        doc.add_layer();
        doc.layers[1].pixels.fill_color([0, 0, 0, 0]);
        doc.scale_image(130, 130, ScaleFilter::Nearest);
        assert_eq!((doc.width, doc.height), (130, 130));
        let white = &doc.layers[0].pixels;
        let clear = &doc.layers[1].pixels;
        assert!(clear.is_all_clear());
        for i in 0..white.tile_count() {
            let (_, _, w, h) = white.tile_bounds(i);
            let (w, h) = (w as usize, h as usize);
            let tile = white.tile(i);
            if w == SIDE && h == SIDE {
                assert!(tile.iter().all(|&v| v == 255));
            } else {
                for y in 0..SIDE {
                    for x in 0..SIDE {
                        let v = tile[(y * SIDE + x) * 4];
                        if y < h && x < w {
                            assert_eq!(v, 255);
                        } else {
                            assert_eq!(v, 0, "padding must be zero at tile {i} ({x},{y})");
                        }
                    }
                }
            }
        }
        let mut doc2 = Document::new(65, 65);
        doc2.layers[0].pixels.fill_color([255, 255, 255, 255]);
        doc2.scale_image(130, 130, ScaleFilter::Bilinear);
        for i in 0..doc2.layers[0].pixels.tile_count() {
            let (_, _, w, h) = doc2.layers[0].pixels.tile_bounds(i);
            let (w, h) = (w as usize, h as usize);
            if w < SIDE || h < SIDE {
                let tile = doc2.layers[0].pixels.tile(i);
                for y in 0..SIDE {
                    for x in 0..SIDE {
                        if y >= h || x >= w {
                            assert_eq!(tile[(y * SIDE + x) * 4 + 3], 0);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn multi_layer_ora_parallel_decode_preserves_order_offsets_and_premultiply() {
        use zip::write::{SimpleFileOptions, ZipWriter};
        use zip::CompressionMethod;

        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_b9_ora_parallel_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let path = temp_dir.join("parallel.ora");
        let (cw, ch) = (12u32, 10u32);
        let (lw, lh) = (5u32, 4u32);
        let file = File::create(&path).unwrap();
        let mut zip = ZipWriter::new(file);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.start_file("mimetype", stored).unwrap();
        zip.write_all(b"image/openraster").unwrap();
        let mut xml = String::from(
            "<?xml version='1.0' encoding='UTF-8'?>\n<image version=\"0.0.3\" w=\"12\" h=\"10\">\n  <stack>\n",
        );
        let mut expected = Vec::new();
        for i in 0..6usize {
            let name = format!("L{i}");
            let x = (i as i32 - 2) * 2;
            let y = (i as i32 % 3) - 1;
            let opacity = 0.4 + 0.1 * i as f32;
            let visible = i != 1;
            let blend = match i % 3 {
                0 => BlendMode::Normal,
                1 => BlendMode::Multiply,
                _ => BlendMode::Add,
            };
            let alpha_lock = i % 2 == 0;
            let locked = i % 3 == 0;
            let png = if i == 5 {
                let img: image::RgbImage = ImageBuffer::from_pixel(lw, lh, image::Rgb([30, 120, 210]));
                let mut buf = Cursor::new(Vec::new());
                img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
                buf.into_inner()
            } else {
                let mut img = RgbaImage::new(lw, lh);
                for yy in 0..lh {
                    for xx in 0..lw {
                        let straight = [
                            ((i * 30 + xx as usize * 17) % 256) as u8,
                            ((i * 20 + yy as usize * 23) % 256) as u8,
                            ((i * 10 + xx as usize * 7 + yy as usize * 5) % 256) as u8,
                            160u8,
                        ];
                        img.put_pixel(xx, yy, image::Rgba(straight));
                    }
                }
                let mut buf = Cursor::new(Vec::new());
                img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
                buf.into_inner()
            };
            zip.start_file(format!("data/l{i}.png"), stored).unwrap();
            zip.write_all(&png).unwrap();
            xml.push_str(&format!(
                "    <layer name=\"{name}\" src=\"data/l{i}.png\" x=\"{x}\" y=\"{y}\" opacity=\"{opacity}\" visibility=\"{}\" composite-op=\"{}\"{}{}/>\n",
                if visible { "visible" } else { "hidden" },
                blend.ora_composite_op(),
                if alpha_lock { " wooly-alpha-lock=\"true\"" } else { "" },
                if locked { " wooly-locked=\"true\"" } else { "" },
            ));
            expected.push((name, x, y, opacity, visible, blend, alpha_lock, locked, i));
        }
        xml.push_str("  </stack>\n</image>\n");
        zip.start_file("stack.xml", stored).unwrap();
        zip.write_all(xml.as_bytes()).unwrap();
        zip.finish().unwrap();

        let loaded = Document::load_ora(&path).unwrap();
        assert_eq!((loaded.width, loaded.height), (cw, ch));
        assert_eq!(loaded.layers.len(), 6);
        for (j, layer) in loaded.layers.iter().enumerate() {
            let (name, x, y, opacity, visible, blend, alpha_lock, locked, i) = &expected[5 - j];
            let i = *i;
            assert_eq!(&layer.name, name);
            assert!((layer.opacity - opacity).abs() < 1e-6);
            assert_eq!(layer.visible, *visible);
            assert_eq!(layer.blend, *blend);
            assert_eq!(layer.alpha_lock, *alpha_lock);
            assert_eq!(layer.locked, *locked);
            let mut raw = vec![0u8; (cw * ch * 4) as usize];
            layer.pixels.read_into(0, &mut raw);
            for yy in 0..ch {
                for xx in 0..cw {
                    let sx = xx as i32 - x;
                    let sy = yy as i32 - y;
                    let expected_px = if sx >= 0 && sy >= 0 && sx < lw as i32 && sy < lh as i32 {
                        if i == 5 {
                            [30, 120, 210, 255]
                        } else {
                            let straight = [
                                ((i * 30 + sx as usize * 17) % 256) as u8,
                                ((i * 20 + sy as usize * 23) % 256) as u8,
                                ((i * 10 + sx as usize * 7 + sy as usize * 5) % 256) as u8,
                                160u8,
                            ];
                            let p = crate::document::straight_to_premul(&straight);
                            [p[0], p[1], p[2], p[3]]
                        }
                    } else {
                        [0, 0, 0, 0]
                    };
                    let off = ((yy * cw + xx) * 4) as usize;
                    assert_eq!(&raw[off..off + 4], &expected_px, "layer {name} at {xx},{yy}");
                }
            }
        }
        assert_eq!(loaded.active_layer, 5);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn reflect_preserves_hidden_rgb_and_shares_static_white_tiles() {
        let white = Document::new(130, 130);
        let full_tiles: Vec<usize> = (0..white.layers[0].pixels.tile_count())
            .filter(|&i| {
                let (_, _, w, h) = white.layers[0].pixels.tile_bounds(i);
                w as usize == SIDE && h as usize == SIDE
            })
            .collect();
        assert!(!full_tiles.is_empty());
        for op in 0..3 {
            let mut doc = white.clone();
            match op {
                0 => doc.flip_x(),
                1 => doc.flip_y(),
                _ => doc.rotate_180(),
            }
            for &i in &full_tiles {
                assert!(doc.layers[0].pixels.is_white(i));
            }
            for y in 0..130 {
                for x in 0..130 {
                    assert_eq!(doc.layers[0].pixel_premul(x, y), [255, 255, 255, 255]);
                }
            }
        }

        let mut doc = Document::new(70, 130);
        doc.layers[0].pixels.fill_color([0, 0, 0, 0]);
        let i = doc.layers[0].idx(3, 4);
        doc.layers[0].pixels[i..i + 4].copy_from_slice(&[90, 80, 70, 0]);
        let j = doc.layers[0].idx(5, 6);
        doc.layers[0].pixels[j..j + 4].copy_from_slice(&[10, 20, 30, 255]);
        let mut fx = doc.clone();
        assert!(fx.flip_layer_x(0));
        assert_eq!(fx.layers[0].pixel_premul(70 - 1 - 3, 4), [90, 80, 70, 0]);
        assert_eq!(fx.layers[0].pixel_premul(70 - 1 - 5, 6), [10, 20, 30, 255]);
        let mut fy = doc.clone();
        assert!(fy.flip_layer_y(0));
        assert_eq!(fy.layers[0].pixel_premul(3, 130 - 1 - 4), [90, 80, 70, 0]);
        assert_eq!(fy.layers[0].pixel_premul(5, 130 - 1 - 6), [10, 20, 30, 255]);
        let mut r180 = doc.clone();
        assert!(r180.rotate_layer_180(0));
        assert_eq!(r180.layers[0].pixel_premul(70 - 1 - 3, 130 - 1 - 4), [90, 80, 70, 0]);
        assert_eq!(r180.layers[0].pixel_premul(70 - 1 - 5, 130 - 1 - 6), [10, 20, 30, 255]);
    }

    #[test]
    fn merge_flatten_fast_paths_match_composite_and_drop_hidden_rgb() {
        let make_pattern = |w: u32, h: u32, seed: usize| -> Layer {
            let mut l = Layer::new(w, h, "P");
            let mut raw = vec![0u8; (w as usize) * (h as usize) * 4];
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let i = (y * w as usize + x) * 4;
                    let a = if (x + y + seed).is_multiple_of(7) {
                        0
                    } else if (x * 3 + y + seed).is_multiple_of(5) {
                        160
                    } else {
                        255
                    };
                    let a_us = a as usize;
                    raw[i] = ((x * 7 + y * 3 + seed) % (a_us + 1).max(1)) as u8;
                    raw[i + 1] = ((x * 3 + y * 11 + seed) % (a_us + 1).max(1)) as u8;
                    raw[i + 2] = (((x ^ y) + seed) % (a_us + 1).max(1)) as u8;
                    raw[i + 3] = a;
                }
            }
            l.pixels.copy_from_slice(&raw);
            l
        };

        let mut doc = Document::new(130, 130);
        doc.layers[0].pixels.fill_color([0, 0, 0, 0]);
        doc.layers.push(make_pattern(130, 130, 1));
        let top_pixels = doc.layers[1].pixels.clone();
        let before = doc.composite();
        assert!(doc.merge_down(1));
        assert_eq!(doc.composite(), before);
        for i in 0..doc.layers[0].pixels.tile_count() {
            assert!(doc.layers[0].pixels.same_tile(&top_pixels, i));
        }

        let mut doc = Document::new(130, 130);
        doc.layers[0].pixels = make_pattern(130, 130, 2).pixels;
        doc.add_layer();
        let lower_pixels = doc.layers[0].pixels.clone();
        let before = doc.composite();
        assert!(doc.merge_down(1));
        assert_eq!(doc.composite(), before);
        for i in 0..doc.layers[0].pixels.tile_count() {
            assert!(doc.layers[0].pixels.same_tile(&lower_pixels, i));
        }

        let mut doc = Document::new(4, 4);
        doc.layers[0].pixels.fill_color([0, 0, 0, 0]);
        doc.add_layer();
        let i = doc.layers[1].idx(0, 0);
        doc.layers[1].pixels[i..i + 4].copy_from_slice(&[90, 80, 70, 0]);
        let j = doc.layers[1].idx(1, 1);
        doc.layers[1].pixels[j..j + 4].copy_from_slice(&[10, 20, 30, 255]);
        let before = doc.composite();
        assert!(doc.merge_down(1));
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [0, 0, 0, 0]);
        assert_eq!(doc.layers[0].pixel_premul(1, 1), [10, 20, 30, 255]);
        assert_eq!(doc.composite(), before);

        let mut doc = Document::new(4, 4);
        doc.layers[0].pixels.fill_color([0, 0, 0, 0]);
        let i = doc.layers[0].idx(0, 0);
        doc.layers[0].pixels[i..i + 4].copy_from_slice(&[90, 80, 70, 0]);
        let j = doc.layers[0].idx(1, 1);
        doc.layers[0].pixels[j..j + 4].copy_from_slice(&[10, 20, 30, 255]);
        doc.add_layer();
        assert!(doc.merge_down(1));
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [0, 0, 0, 0]);
        assert_eq!(doc.layers[0].pixel_premul(1, 1), [10, 20, 30, 255]);

        let mut doc = Document::new(4, 4);
        doc.layers[0].name = "Painted".into();
        doc.layers[0].pixels.fill_color([0, 0, 0, 0]);
        let i = doc.layers[0].idx(0, 0);
        doc.layers[0].pixels[i..i + 4].copy_from_slice(&[90, 80, 70, 0]);
        let j = doc.layers[0].idx(1, 1);
        doc.layers[0].pixels[j..j + 4].copy_from_slice(&[10, 20, 30, 255]);
        let before = doc.composite();
        assert!(doc.flatten_visible());
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [0, 0, 0, 0]);
        assert_eq!(doc.layers[0].pixel_premul(1, 1), [10, 20, 30, 255]);
        assert_eq!(doc.composite(), before);

        let mut doc = Document::new(130, 130);
        doc.layers[0].pixels.fill_color([0, 0, 0, 0]);
        doc.add_layer();
        doc.layers[1].pixels.fill_color([0, 0, 0, 0]);
        doc.add_layer();
        doc.layers[2].name = "Hidden".into();
        doc.layers[2].visible = false;
        doc.layers[2].pixels.fill_color([0, 255, 0, 255]);
        doc.add_layer();
        doc.layers[3].pixels.fill_color([0, 0, 0, 0]);
        let i = doc.layers[3].idx(5, 5);
        doc.layers[3].pixels[i..i + 4].copy_from_slice(&[90, 80, 70, 0]);
        let j = doc.layers[3].idx(6, 6);
        doc.layers[3].pixels[j..j + 4].copy_from_slice(&[10, 20, 30, 255]);
        let before = doc.composite();
        assert!(doc.merge_visible());
        assert_eq!(doc.layers.len(), 2);
        assert_eq!(doc.layers[0].name, "Merged");
        assert_eq!(doc.layers[1].name, "Hidden");
        assert_eq!(doc.layers[0].pixel_premul(5, 5), [0, 0, 0, 0]);
        assert_eq!(doc.layers[0].pixel_premul(6, 6), [10, 20, 30, 255]);
        assert_eq!(doc.composite(), before);

        let mut doc = Document::new(130, 130);
        doc.layers[0].pixels = make_pattern(130, 130, 3).pixels;
        doc.layers[0].opacity = 0.7;
        doc.layers[0].blend = BlendMode::Multiply;
        doc.add_layer();
        doc.layers[1].pixels = make_pattern(130, 130, 4).pixels;
        doc.layers[1].opacity = 0.6;
        doc.layers[1].blend = BlendMode::Screen;
        let before = doc.composite();
        assert!(doc.flatten_visible());
        let mut raw = vec![0u8; doc.layers[0].pixels.len()];
        doc.layers[0].pixels.read_into(0, &mut raw);
        assert_eq!(raw, before);
        assert_eq!(doc.composite(), before);
    }

    fn c4_pattern_layer(w: u32, h: u32, seed: usize) -> Layer {
        let mut layer = Layer::new(w, h, format!("P{seed}"));
        c4_fill_pattern(&mut layer.pixels, w, h, seed);
        layer
    }

    #[test]
    fn flatten_visible_banded_matches_composite_reference() {
        for (w, h) in [
            (1u32, 1u32),
            (7, 5),
            (64, 64),
            (65, 65),
            (130, 130),
            (200, 200),
            (300, 300),
        ] {
            let mut doc = Document::new(w, h);
            doc.layers[0] = c4_pattern_layer(w, h, 1);
            doc.layers[0].opacity = 0.8;
            doc.add_layer();
            doc.layers[1] = c4_pattern_layer(w, h, 2);
            doc.layers[1].blend = BlendMode::Multiply;
            doc.layers[1].opacity = 0.6;
            doc.add_layer();
            doc.layers[2] = c4_pattern_layer(w, h, 3);
            doc.layers[2].blend = BlendMode::Screen;
            doc.layers[2].opacity = 0.5;
            doc.add_layer();
            doc.layers[3] = c4_pattern_layer(w, h, 4);
            doc.layers[3].visible = false;
            doc.active_layer = 2;
            let before = doc.composite();
            assert!(doc.flatten_visible());
            assert_eq!(doc.layers.len(), 1);
            assert_eq!(doc.layers[0].name, "Background");
            assert_eq!(doc.active_layer, 0);
            assert_eq!(doc.layers[0].opacity, 1.0);
            assert_eq!(doc.layers[0].blend, BlendMode::Normal);
            assert!(doc.layers[0].visible);
            let mut raw = vec![0u8; doc.layers[0].pixels.len()];
            doc.layers[0].pixels.read_into(0, &mut raw);
            assert_eq!(raw, before, "flatten w={w} h={h}");
            assert_eq!(doc.composite(), before, "flatten composite w={w} h={h}");
        }
    }

    #[test]
    fn merge_visible_banded_matches_composite_reference() {
        for (w, h) in [
            (1u32, 1u32),
            (7, 5),
            (64, 64),
            (65, 65),
            (130, 130),
            (200, 200),
            (300, 300),
        ] {
            let mut doc = Document::new(w, h);
            doc.layers[0] = c4_pattern_layer(w, h, 1);
            doc.layers[0].opacity = 0.9;
            doc.add_layer();
            doc.layers[1] = c4_pattern_layer(w, h, 2);
            doc.layers[1].visible = false;
            doc.layers[1].name = "HiddenA".into();
            doc.add_layer();
            doc.layers[2] = c4_pattern_layer(w, h, 3);
            doc.layers[2].blend = BlendMode::Overlay;
            doc.layers[2].opacity = 0.7;
            doc.add_layer();
            doc.layers[3] = c4_pattern_layer(w, h, 4);
            doc.layers[3].blend = BlendMode::Add;
            doc.layers[3].opacity = 0.4;
            doc.add_layer();
            doc.layers[4] = c4_pattern_layer(w, h, 5);
            doc.layers[4].visible = false;
            doc.layers[4].name = "HiddenB".into();
            doc.active_layer = 2;
            let before = doc.composite();
            assert!(doc.merge_visible());
            assert_eq!(doc.layers.len(), 3);
            assert_eq!(doc.layers[0].name, "Merged");
            assert_eq!(doc.layers[1].name, "HiddenA");
            assert_eq!(doc.layers[2].name, "HiddenB");
            assert_eq!(doc.active_layer, 0);
            let mut raw = vec![0u8; doc.layers[0].pixels.len()];
            doc.layers[0].pixels.read_into(0, &mut raw);
            assert_eq!(raw, before, "merge_visible w={w} h={h}");
            assert_eq!(
                doc.composite(),
                before,
                "merge_visible composite w={w} h={h}"
            );
        }
    }

    #[test]
    fn flatten_merge_banded_all_blend_modes_match_composite() {
        let (w, h) = (70u32, 70u32);
        for (idx, mode) in BlendMode::ALL.into_iter().enumerate() {
            let mut doc = Document::new(w, h);
            doc.layers[0] = c4_pattern_layer(w, h, idx + 1);
            doc.layers[0].opacity = 0.85;
            doc.add_layer();
            doc.layers[1] = c4_pattern_layer(w, h, idx + 11);
            doc.layers[1].blend = mode;
            doc.layers[1].opacity = 0.65;
            let before = doc.composite();
            let mut flat = doc.clone();
            assert!(flat.flatten_visible());
            let mut raw = vec![0u8; flat.layers[0].pixels.len()];
            flat.layers[0].pixels.read_into(0, &mut raw);
            assert_eq!(raw, before, "flatten mode={mode:?}");
            let mut merged = doc.clone();
            assert!(merged.merge_visible());
            let mut raw = vec![0u8; merged.layers[0].pixels.len()];
            merged.layers[0].pixels.read_into(0, &mut raw);
            assert_eq!(raw, before, "merge_visible mode={mode:?}");
        }
    }

    #[test]
    fn composite_doc_tiles_matches_composite_and_tile_level_reference() {
        for (w, h) in [
            (1u32, 1u32),
            (7, 5),
            (64, 64),
            (65, 65),
            (130, 130),
            (300, 300),
        ] {
            let mut layers = vec![
                c4_pattern_layer(w, h, 1),
                c4_pattern_layer(w, h, 2),
                c4_pattern_layer(w, h, 3),
            ];
            layers[0].opacity = 0.8;
            layers[1].blend = BlendMode::Multiply;
            layers[1].opacity = 0.6;
            layers[2].blend = BlendMode::SoftLight;
            layers[2].opacity = 0.5;
            let expected = composite_layers(w, h, &layers);
            let new_pixels = LayerPixels::from_tiles(w, h, composite_doc_tiles(&layers, w, h));
            let old_pixels =
                LayerPixels::from_tiles(w, h, composite_doc_tiles_tile_level(&layers, w, h));
            let mut new_raw = vec![0u8; new_pixels.len()];
            new_pixels.read_into(0, &mut new_raw);
            let mut old_raw = vec![0u8; old_pixels.len()];
            old_pixels.read_into(0, &mut old_raw);
            assert_eq!(new_raw, expected, "w={w} h={h}");
            assert_eq!(old_raw, expected, "w={w} h={h}");
            for i in 0..new_pixels.tile_count() {
                assert_eq!(
                    new_pixels.is_clear(i),
                    old_pixels.is_clear(i),
                    "clear sharing w={w} h={h} tile={i}"
                );
                assert_eq!(
                    new_pixels.is_white(i),
                    old_pixels.is_white(i),
                    "white sharing w={w} h={h} tile={i}"
                );
                for layer in &layers {
                    assert_eq!(
                        new_pixels.same_tile(&layer.pixels, i),
                        old_pixels.same_tile(&layer.pixels, i),
                        "source sharing w={w} h={h} tile={i}"
                    );
                }
            }
        }
    }

    #[test]
    fn flatten_merge_banded_preserves_tile_sharing_and_drops_hidden_rgb() {
        // White background + clear top layer: every tile shares the background tile.
        let mut doc = Document::new(130, 130);
        doc.add_layer();
        let bg_pixels = doc.layers[0].pixels.clone();
        let before = doc.composite();
        assert!(doc.flatten_visible());
        for i in 0..doc.layers[0].pixels.tile_count() {
            assert!(
                doc.layers[0].pixels.same_tile(&bg_pixels, i),
                "tile {i} should share the background tile"
            );
        }
        assert!(doc.layers[0].pixels.is_white(0));
        assert_eq!(doc.composite(), before);

        // Clear background + opaque Normal top layer: tiles share the top layer's tiles.
        let mut doc = Document::new(130, 130);
        doc.layers[0].pixels.fill_color([0, 0, 0, 0]);
        doc.add_layer();
        doc.layers[1].pixels.fill_color([10, 20, 30, 255]);
        let top_pixels = doc.layers[1].pixels.clone();
        let before = doc.composite();
        assert!(doc.flatten_visible());
        for i in 0..doc.layers[0].pixels.tile_count() {
            assert!(
                doc.layers[0].pixels.same_tile(&top_pixels, i),
                "tile {i} should share the top layer tile"
            );
        }
        assert_eq!(doc.composite(), before);

        // Sparse content across bands: bands without blended tiles skip compositing,
        // and untouched tiles keep sharing the white background tile.
        let mut doc = Document::new(130, 130);
        doc.add_layer();
        let i = doc.layers[1].idx(5, 5);
        doc.layers[1].pixels[i..i + 4].copy_from_slice(&[10, 20, 30, 255]);
        let j = doc.layers[1].idx(129, 129);
        doc.layers[1].pixels[j..j + 4].copy_from_slice(&[40, 50, 60, 128]);
        let before = doc.composite();
        assert!(doc.flatten_visible());
        assert!(doc.layers[0].pixels.is_white(1), "middle band stays shared");
        assert_eq!(doc.composite(), before);

        // Hidden RGB is dropped rather than shared from the single contributor.
        let mut doc = Document::new(130, 130);
        doc.layers[0].pixels.fill_color([0, 0, 0, 0]);
        doc.add_layer();
        doc.layers[1] = c4_pattern_layer(130, 130, 9);
        let top_pixels = doc.layers[1].pixels.clone();
        let before = doc.composite();
        assert!(doc.flatten_visible());
        let mut raw = vec![0u8; doc.layers[0].pixels.len()];
        doc.layers[0].pixels.read_into(0, &mut raw);
        assert_eq!(raw, before);
        assert!(
            !doc.layers[0].pixels.same_tile(&top_pixels, 0),
            "hidden-RGB tile must not be shared"
        );
        let hidden_rgb_px = (37 * 4) as usize;
        assert_eq!(&raw[hidden_rgb_px..hidden_rgb_px + 4], &[0, 0, 0, 0]);
    }

    #[test]
    fn flatten_merge_banded_handles_empty_and_hidden_documents() {
        let mut doc = Document::new(130, 130);
        doc.layers[0].visible = false;
        doc.add_layer();
        doc.layers[1].visible = false;
        doc.layers[1].pixels.fill_color([1, 2, 3, 255]);
        assert!(!doc.merge_visible());
        assert!(doc.flatten_visible());
        assert_eq!(doc.layers.len(), 1);
        assert!(doc.layers[0].visible);
        assert!(doc.layers[0].pixels.is_all_clear());
        assert!(doc.composite().iter().all(|&b| b == 0));

        let mut doc = Document::new(130, 130);
        doc.layers[0].pixels.fill_color([0, 0, 0, 0]);
        doc.add_layer();
        doc.layers[1].pixels.fill_color([0, 0, 0, 0]);
        assert!(doc.merge_visible());
        assert_eq!(doc.layers.len(), 1);
        assert_eq!(doc.layers[0].name, "Merged");
        assert!(doc.layers[0].pixels.is_all_clear());
    }

    #[test]
    fn large_semi_transparent_png_save_roundtrips_parallel_unpremultiply() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_b9_large_png_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let png_path = temp_dir.join("large.png");
        let (w, h) = (300u32, 220u32);
        let mut raw = vec![0u8; (w * h * 4) as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let i = (y * w as usize + x) * 4;
                let a = ((x * 13 + y * 7) % 256) as u8;
                let straight = [
                    ((x * 5 + y * 3) % 256) as u8,
                    ((x * 3 + y * 11) % 256) as u8,
                    ((x ^ y) % 256) as u8,
                    a,
                ];
                let p = crate::document::straight_to_premul(&straight);
                raw[i..i + 4].copy_from_slice(&p);
            }
        }
        let mut doc = Document::new(w, h);
        doc.layers[0].pixels.copy_from_slice(&raw);
        doc.save_raster_image(&png_path).unwrap();
        let loaded = Document::load_raster_image(&png_path).unwrap();
        let mut actual = vec![0u8; raw.len()];
        loaded.layers[0].pixels.read_into(0, &mut actual);
        let expected = crate::document::straight_to_premul(
            &crate::document::premul_to_straight_rgba(&raw),
        );
        assert_eq!(actual, expected);
        assert_eq!((loaded.width, loaded.height), (w, h));
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    fn bench_pattern_rgba(w: u32, h: u32) -> Vec<u8> {
        let mut raw = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let i = (y * w as usize + x) * 4;
                let a = if (x / 37 + y / 41) % 5 == 0 { 0 } else { 255 };
                raw[i] = ((x * 7 + y * 3) & 0xff) as u8;
                raw[i + 1] = ((x * 3 + y * 11) & 0xff) as u8;
                raw[i + 2] = ((x ^ y) & 0xff) as u8;
                raw[i + 3] = a;
            }
        }
        raw
    }

    fn bench_doc_with_pattern(w: u32, h: u32) -> Document {
        let mut doc = Document::new(w, h);
        let raw = bench_pattern_rgba(w, h);
        doc.layers[0].pixels.copy_from_slice(&raw);
        doc
    }

    #[test]
    #[ignore]
    fn bench_doc_core_blur_4096() {
        for radius in [10.0f32, 32.0] {
            let mut doc = bench_doc_with_pattern(4096, 4096);
            let t = std::time::Instant::now();
            let dirty = crate::document::filters::gaussian_blur(&mut doc.layers[0], radius, None);
            println!("bench blur 4096 radius {radius}: {:?} dirty={dirty:?}", t.elapsed());
        }
    }

    #[test]
    #[ignore]
    fn bench_doc_core_filters_4096() {
        let mut doc = bench_doc_with_pattern(4096, 4096);
        let layer = &mut doc.layers[0];
        let t = std::time::Instant::now();
        let d = crate::document::filters::invert_colors(layer, None);
        println!("bench invert 4096: {:?} dirty={d:?}", t.elapsed());
        let t = std::time::Instant::now();
        let d = crate::document::filters::adjust_brightness_contrast(layer, 20.0, 15.0, None);
        println!("bench brightness_contrast 4096: {:?} dirty={d:?}", t.elapsed());
        let t = std::time::Instant::now();
        let d = crate::document::filters::desaturate(layer, None);
        println!("bench desaturate 4096: {:?} dirty={d:?}", t.elapsed());
        let t = std::time::Instant::now();
        let d = crate::document::filters::adjust_hsl(layer, 30.0, 10.0, -5.0, None);
        println!("bench hsl 4096: {:?} dirty={d:?}", t.elapsed());
    }

    #[test]
    #[ignore]
    fn bench_doc_core_ora_save_4096() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_bench_ora_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let path = temp_dir.join("bench.ora");
        let mut doc = bench_doc_with_pattern(4096, 4096);
        doc.add_layer();
        doc.layers[1].pixels.fill_color([10, 120, 200, 255]);
        let t = std::time::Instant::now();
        doc.save_ora(&path).unwrap();
        let elapsed = t.elapsed();
        let size = std::fs::metadata(&path).unwrap().len();
        println!("bench ora save 4096 2 layers: {elapsed:?} size={size}");
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    #[ignore]
    fn bench_doc_core_transform_4096() {
        let mut doc = bench_doc_with_pattern(4096, 4096);
        let t = std::time::Instant::now();
        assert!(doc.flip_layer_x(0));
        println!("bench flip_layer_x 4096 pattern: {:?}", t.elapsed());
        let t = std::time::Instant::now();
        assert!(doc.rotate_layer_180(0));
        println!("bench rotate_layer_180 4096 pattern: {:?}", t.elapsed());
        let mut white = Document::new(4096, 4096);
        let t = std::time::Instant::now();
        white.flip_x();
        println!("bench flip_x 4096 white: {:?}", t.elapsed());
        let t = std::time::Instant::now();
        white.rotate_180();
        println!("bench rotate_180 4096 white: {:?}", t.elapsed());
    }

    #[test]
    #[ignore]
    fn bench_doc_core_resize_scale() {
        let mut doc = Document::new(4096, 4096);
        let t = std::time::Instant::now();
        doc.resize_canvas_offset(4096, 4096, 64, 64, [255, 255, 255, 255]);
        println!(
            "bench resize_canvas_offset 4096 shift64 white fill: {:?}",
            t.elapsed()
        );
        let mut doc = bench_doc_with_pattern(4096, 4096);
        let t = std::time::Instant::now();
        doc.crop(500, 500, 2048, 2048);
        println!("bench crop 4096->2048: {:?}", t.elapsed());
        let mut doc = bench_doc_with_pattern(2048, 2048);
        let t = std::time::Instant::now();
        doc.scale_image(4096, 4096, ScaleFilter::Bilinear);
        println!("bench scale 2048->4096 bilinear: {:?}", t.elapsed());
        let mut doc = bench_doc_with_pattern(4096, 4096);
        let t = std::time::Instant::now();
        doc.scale_image(2048, 2048, ScaleFilter::Nearest);
        println!("bench scale 4096->2048 nearest: {:?}", t.elapsed());
        let mut doc = bench_doc_with_pattern(4096, 4096);
        let t = std::time::Instant::now();
        doc.scale_image(2048, 2048, ScaleFilter::Lanczos3);
        println!("bench scale 4096->2048 lanczos3: {:?}", t.elapsed());
    }

    #[test]
    #[ignore]
    fn bench_doc_core_merge_flatten_4096() {
        let raw = bench_pattern_rgba(4096, 4096);
        let mut doc = Document::new(4096, 4096);
        doc.add_layer();
        doc.layers[1].pixels.copy_from_slice(&raw);
        let t = std::time::Instant::now();
        assert!(doc.merge_down(1));
        println!("bench merge_down 4096 white+pattern: {:?}", t.elapsed());
        let mut doc = Document::new(4096, 4096);
        doc.add_layer();
        doc.layers[1].pixels.copy_from_slice(&raw);
        let t = std::time::Instant::now();
        assert!(doc.flatten_visible());
        println!("bench flatten_visible 4096 white+pattern: {:?}", t.elapsed());
        let mut doc = Document::new(4096, 4096);
        doc.add_layer();
        doc.layers[1].pixels.copy_from_slice(&raw);
        let t = std::time::Instant::now();
        assert!(doc.merge_visible());
        println!("bench merge_visible 4096 white+pattern: {:?}", t.elapsed());
    }

    #[test]
    #[ignore]
    fn bench_doc_core_heap_bytes() {
        let mut pixels = LayerPixels::new(8192, 8192);
        println!("heap clear 8192: {}", pixels.heap_bytes());
        pixels.fill_color([10, 20, 30, 255]);
        println!("heap filled 8192: {}", pixels.heap_bytes());
        let doc = Document::new(8192, 8192);
        println!("heap doc bg white 8192: {}", doc.layers[0].pixels.heap_bytes());
    }

    #[test]
    #[ignore]
    fn bench_doc_core_ora_recovery_4096() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_bench_ora_recovery_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let path = temp_dir.join("bench_recovery.ora");
        let mut doc = bench_doc_with_pattern(4096, 4096);
        doc.add_layer();
        doc.layers[1].pixels.fill_color([10, 120, 200, 255]);
        let t = std::time::Instant::now();
        doc.save_ora_recovery(&path).unwrap();
        let elapsed = t.elapsed();
        let size = std::fs::metadata(&path).unwrap().len();
        println!("bench ora recovery save 4096 2 layers: {elapsed:?} size={size}");
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    fn c4_fill_pattern(pixels: &mut LayerPixels, w: u32, h: u32, seed: usize) {
        let width = w as usize;
        let height = h as usize;
        let len = pixels.len();
        let mut x = 0usize;
        let mut y = 0usize;
        pixels.edit(0..len, |_, slice| {
            for px in slice.as_chunks_mut::<4>().0 {
                let a = match (x / 37 + y / 41 + seed) % 5 {
                    0 => 0,
                    1 => 128,
                    _ => 255,
                };
                px[0] = ((x * 7 + y * 3 + seed) & 0xff) as u8;
                px[1] = ((x * 3 + y * 11 + seed) & 0xff) as u8;
                px[2] = ((x ^ y) + seed) as u8;
                px[3] = a;
                x += 1;
                if x == width {
                    x = 0;
                    y += 1;
                }
            }
        });
        debug_assert_eq!(y, height);
    }

    fn c4_bench_doc(w: u32, h: u32) -> Document {
        let mut doc = Document::new(w, h);
        doc.add_layer();
        c4_fill_pattern(&mut doc.layers[1].pixels, w, h, 0);
        doc.add_layer();
        doc.layers[2].pixels.fill_color([10, 120, 200, 128]);
        doc.layers[2].opacity = 0.6;
        doc.layers[2].blend = BlendMode::Multiply;
        doc.add_layer();
        c4_fill_pattern(&mut doc.layers[3].pixels, w, h, 3);
        doc.layers[3].opacity = 0.5;
        doc.layers[3].blend = BlendMode::Screen;
        doc
    }

    fn c4_print_mem(label: &str) {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if line.starts_with("VmHWM:") || line.starts_with("VmRSS:") {
                    println!("C4 mem[{label}] {line}");
                }
            }
        }
    }

    #[test]
    #[ignore]
    fn bench_c4_flatten_visible_4096() {
        let doc = c4_bench_doc(4096, 4096);
        c4_print_mem("after build");
        for run in 0..3 {
            let mut d = doc.clone();
            let t = std::time::Instant::now();
            assert!(d.flatten_visible());
            println!(
                "bench flatten_visible 4096 4-layer run {run}: {:?}",
                t.elapsed()
            );
            std::hint::black_box(&d);
            c4_print_mem("after flatten");
        }
    }

    #[test]
    #[ignore]
    fn bench_c4_merge_visible_4096() {
        let doc = c4_bench_doc(4096, 4096);
        c4_print_mem("after build");
        for run in 0..3 {
            let mut d = doc.clone();
            let t = std::time::Instant::now();
            assert!(d.merge_visible());
            println!(
                "bench merge_visible 4096 4-layer run {run}: {:?}",
                t.elapsed()
            );
            std::hint::black_box(&d);
            c4_print_mem("after merge_visible");
        }
    }

    fn composite_doc_tiles_tile_level(layers: &[Layer], width: u32, height: u32) -> Vec<Tile> {
        let cols = (width as usize).div_ceil(SIDE);
        let rows = (height as usize).div_ceil(SIDE);
        let count = cols * rows;
        let make = |i: usize| -> Tile {
            let tx = i % cols;
            let ty = i / cols;
            let tile_w = (width as usize - tx * SIDE).min(SIDE);
            let tile_h = (height as usize - ty * SIDE).min(SIDE);
            let mut single: Option<&Layer> = None;
            let mut contributors = 0usize;
            for layer in layers {
                if !layer.visible || layer.opacity <= 0.0 || layer.pixels.is_clear(i) {
                    continue;
                }
                contributors += 1;
                single = Some(layer);
                if contributors > 1 {
                    break;
                }
            }
            if contributors == 0 {
                return CLEAR.clone();
            }
            if contributors == 1 {
                let layer = single.expect("single contributor");
                if layer.opacity >= 1.0 && layer.blend == BlendMode::Normal {
                    let tile = layer.pixels.tile(i);
                    if layer.pixels.is_white(i) || !tile_has_hidden_rgb(tile) {
                        return layer.pixels.tile_arc(i).clone();
                    }
                }
            }
            let mut tile = [0u8; TILE_BYTES];
            for layer in layers {
                if !layer.visible || layer.opacity <= 0.0 || layer.pixels.is_clear(i) {
                    continue;
                }
                blend_layer_premul(&mut tile, layer.pixels.tile(i), layer.opacity, layer.blend);
            }
            classify_result_tile(tile, tile_w, tile_h)
        };
        if count >= 8 {
            (0..count).into_par_iter().map(make).collect()
        } else {
            (0..count).map(make).collect()
        }
    }

    #[test]
    #[ignore]
    fn bench_c4_compare_4096() {
        let doc = c4_bench_doc(4096, 4096);
        c4_print_mem("after build");
        let time = |label: &str, f: &dyn Fn() -> usize| {
            let mut best = f64::MAX;
            for _ in 0..3 {
                let t = std::time::Instant::now();
                let n = f();
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                std::hint::black_box(n);
                if ms < best {
                    best = ms;
                }
            }
            println!("bench compare {label}: {best:.2} ms");
        };
        time("composite_layers", &|| {
            composite_layers(doc.width, doc.height, &doc.layers).len()
        });
        time("tile_level", &|| {
            composite_doc_tiles_tile_level(&doc.layers, doc.width, doc.height).len()
        });
        time("composite_doc_tiles", &|| {
            composite_doc_tiles(&doc.layers, doc.width, doc.height).len()
        });
        time("flatten_visible", &|| {
            let mut d = doc.clone();
            d.flatten_visible();
            d.layers.len()
        });
    }
}
