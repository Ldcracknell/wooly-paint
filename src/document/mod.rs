pub(crate) mod composite;
mod history;
pub mod layer;
pub mod pixels;

pub use composite::{
    blend_layer_premul, composite_layers, composite_layers_from_below_into,
    composite_layers_from_below_region_into, composite_layers_prefix_into,
    premul_to_straight_rgba, straight_to_premul,
};
pub use history::History;
pub use layer::{BlendMode, Layer};
use pixels::{LayerPixels, SIDE};

use anyhow::{bail, Context, Result};
use image::{ImageBuffer, ImageEncoder, ImageFormat, RgbImage, RgbaImage};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_ORA_DIMENSION: u32 = 16384;
static SAVE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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
        let mut bg = Layer::new(width, height, "Background");
        bg.pixels.fill(255);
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
    pub fn load_raster_image(path: &Path) -> Result<Self> {
        let img = image::open(path)
            .with_context(|| format!("open {}", path.display()))?
            .into_rgba8();
        let (width, height) = img.dimensions();
        let mut premul = img.into_raw();
        composite::premultiply_in_place(&mut premul);
        let layer = Layer::from_premul(width, height, "Background", premul);
        Ok(Self {
            width,
            height,
            layers: vec![layer],
            active_layer: 0,
            path: Some(path.to_path_buf()),
        })
    }

    /// Save flattened composite to PNG, JPEG (flattened onto white RGB), WebP, BMP, or GIF.
    pub fn save_raster_image(&self, path: &Path) -> Result<()> {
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
                buf.write_to(&mut writer, ImageFormat::Jpeg)
                    .with_context(|| format!("encode JPEG {}", path.display()))?;
            } else {
                composite::unpremultiply_in_place(&mut comp);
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

    pub fn save_ora(&self, path: &Path) -> Result<()> {
        atomic_write_with(path, |tmp| write_ora_archive(self, tmp))
    }

    pub fn load_ora(path: &Path) -> Result<Self> {
        use zip::ZipArchive;

        let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut zip = ZipArchive::new(file).context("invalid zip/ora file")?;

        let mut stack_xml = String::new();
        zip.by_name("stack.xml")
            .context("missing stack.xml")?
            .read_to_string(&mut stack_xml)?;

        let (width, height) = parse_image_dims(&stack_xml)?;
        validate_ora_dimensions(width, height)?;
        let entries = parse_layer_entries(&stack_xml);

        let mut layers = Vec::new();
        let mut png_data = Vec::new();
        for entry in entries.iter().rev() {
            png_data.clear();
            zip.by_name(&entry.src)
                .with_context(|| format!("missing {}", entry.src))?
                .read_to_end(&mut png_data)?;
            let img = image::load_from_memory(&png_data)
                .context("decode layer png")?
                .into_rgba8();
            let (lw, lh) = img.dimensions();
            let mut premul = img.into_raw();
            composite::premultiply_in_place(&mut premul);

            let mut layer = Layer::new(width, height, &entry.name);
            layer.opacity = entry.opacity;
            layer.visible = entry.visible;
            layer.blend = entry.blend;
            if lw == width && lh == height && entry.x == 0 && entry.y == 0 {
                layer.pixels.copy_from_slice(&premul);
            } else {
                let (sx, dx, w) = translated_span(lw, width, entry.x);
                let (sy, dy, h) = translated_span(lh, height, entry.y);
                for row in 0..h {
                    if w == 0 {
                        break;
                    }
                    let start = ((sy + row) * lw as usize + sx) * 4;
                    copy_sparse_row(&mut layer, dx, dy + row, &premul[start..start + w * 4]);
                }
            }
            layers.push(layer);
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
        if top.visible && top.opacity > 0.0 {
            let dst = &mut self.layers[index - 1].pixels;
            for i in 0..top.pixels.tile_count() {
                if top.pixels.is_clear(i) {
                    continue;
                }
                let src = top.pixels.tile(i);
                if src.as_chunks::<4>().0.iter().all(|p| p[3] == 0) {
                    continue;
                }
                blend_layer_premul(dst.tile_mut(i), src, top.opacity, top.blend);
                dst.compact(i);
            }
        }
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
        &mut self, new_w: u32, new_h: u32, dx: i32, dy: i32, fill: [u8; 4],
    ) {
        if (new_w, new_h, dx, dy) == (self.width, self.height, 0, 0) {
            return;
        }
        let (sx, x, w) = translated_span(self.width, new_w, dx);
        let (sy, y, h) = translated_span(self.height, new_h, dy);
        let width = new_w as usize;
        for (idx, layer) in self.layers.iter_mut().enumerate() {
            let old = std::mem::replace(&mut layer.pixels, LayerPixels::new(new_w, new_h));
            layer.width = new_w;
            layer.height = new_h;
            for row in 0..new_h as usize {
                let inside = (y..y + h).contains(&row);
                if idx == 0 && fill != [0; 4] {
                    let start = row * width * 4;
                    let mut paint = |a, b| {
                        layer.pixels.edit(start + a * 4..start + b * 4, |_, span| {
                            span.as_chunks_mut::<4>().0.fill(fill);
                        });
                    };
                    if inside {
                        paint(0, x);
                        paint(x + w, width);
                    } else {
                        paint(0, width);
                    }
                }
                if inside && w != 0 {
                    old.row(sy + (row - y), sx..sx + w, true, |col, span| {
                        copy_sparse_row(layer, x + (col - sx), row, span);
                    });
                }
                // Re-share solid white tiles before moving to the next band.
                if (row + 1) % SIDE == 0 || row + 1 == new_h as usize {
                    let cols = width.div_ceil(SIDE);
                    let start = row / SIDE * cols;
                    for i in start..start + cols {
                        if !layer.pixels.is_clear(i) {
                            layer.pixels.compact(i);
                        }
                    }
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
        for layer in &mut self.layers {
            let mut out = LayerPixels::new(self.height, self.width);
            // Transpose one destination tile at a time. Its source rectangle
            // spans at most two tiles, even when the reversed axis is unaligned.
            for i in 0..out.tile_count() {
                let (x, y, tw, th) = out.tile_bounds(i);
                let (x, y, tw, th) = (x as usize, y as usize, tw as usize, th as usize);
                let sx = if CW { y } else { w - y - th };
                for col in 0..tw {
                    let sy = if CW { h - 1 - (x + col) } else { x + col };
                    layer.pixels.row(sy, sx..sx + th, true, |start, span| {
                        if out.is_clear(i) && span.iter().all(|&b| b == 0) {
                            return;
                        }
                        let dst = out.tile_mut(i).as_chunks_mut::<4>().0;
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
        let cols = w.div_ceil(SIDE);
        let rows = if flip_y { h.div_ceil(2) } else { h };
        let mut scratch = [[0; 4]; SIDE];
        for layer in &mut self.layers {
            let pixels = &mut layer.pixels;
            for y in 0..rows {
                let other_y = if flip_y { h - 1 - y } else { y };
                // On the middle row only exchange the left and right halves.
                let end = if y != other_y { w } else if flip_x { w / 2 } else { 0 };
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
                    if !pixels.is_clear(a) || !pixels.is_clear(b) {
                        let ai = (y % SIDE * SIDE + x % SIDE) * 4;
                        let bi = (other_y % SIDE * SIDE + other_x % SIDE) * 4;
                        let tmp = &mut scratch[..n];
                        tmp.as_flattened_mut().copy_from_slice(&pixels.tile(a)[ai..ai + n * 4]);
                        if flip_x {
                            tmp.reverse();
                        }
                        if tmp.as_flattened() != &pixels.tile(b)[bi..bi + n * 4] {
                            tmp.as_flattened_mut().swap_with_slice(&mut pixels.tile_mut(b)[bi..bi + n * 4]);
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
                if !pixels.is_clear(i) {
                    pixels.compact(i);
                }
            }
        }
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
    (from as usize, to as usize, (src - from).min(dst - to) as usize)
}

/// Write a previously clear part of a row. A translated fragment may cross
/// destination tile boundaries; check each part before detaching a tile.
fn copy_sparse_row(layer: &mut Layer, mut x: usize, y: usize, mut src: &[u8]) {
    let cols = (layer.width as usize).div_ceil(SIDE);
    while !src.is_empty() {
        let n = src.len().min((SIDE - x % SIDE) * 4);
        let i = y / SIDE * cols + x / SIDE;
        if !layer.pixels.is_clear(i) || src[..n].iter().any(|&b| b != 0) {
            let start = (y % SIDE * SIDE + x % SIDE) * 4;
            layer.pixels.tile_mut(i)[start..start + n].copy_from_slice(&src[..n]);
        }
        x += n / 4;
        src = &src[n..];
    }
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

fn atomic_rename_replace(tmp: &Path, dest: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        if dest.exists() {
            let backup = sibling_temp_path(dest)?;
            fs::rename(dest, &backup).with_context(|| {
                format!("move existing {} aside before replace", dest.display())
            })?;
            match fs::rename(tmp, dest) {
                Ok(()) => {
                    let _ = fs::remove_file(&backup);
                    Ok(())
                }
                Err(err) => {
                    let _ = fs::rename(&backup, dest);
                    Err(err).with_context(|| format!("replace {}", dest.display()))
                }
            }
        } else {
            fs::rename(tmp, dest).with_context(|| format!("rename onto {}", dest.display()))
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp, dest).with_context(|| format!("rename onto {}", dest.display()))
    }
}

fn atomic_write_with<F>(path: &Path, write_tmp: F) -> Result<()>
where
    F: FnOnce(&Path) -> Result<()>,
{
    let tmp = sibling_temp_path(path)?;
    let result = (|| {
        write_tmp(&tmp)?;
        if let Ok(file) = File::open(&tmp) {
            file.sync_all()
                .with_context(|| format!("sync {}", tmp.display()))?;
        }
        atomic_rename_replace(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn write_ora_archive(doc: &Document, path: &Path) -> Result<()> {
    use zip::write::{SimpleFileOptions, ZipWriter};
    use zip::CompressionMethod;

    let file = File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut zip = ZipWriter::new(file);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    zip.start_file("mimetype", stored)?;
    zip.write_all(b"image/openraster")?;

    // Stream PNGs directly into the archive, reusing one RGBA buffer for
    // every layer and then the merged image.
    let mut rgba = vec![0; doc.width as usize * doc.height as usize * 4];
    for (i, layer) in doc.layers.iter().enumerate() {
        anyhow::ensure!(layer.pixels.len() == rgba.len(), "layer buffer mismatch");
        rgba.fill(0);
        for (y, dst) in rgba.chunks_exact_mut(doc.width as usize * 4).enumerate() {
            layer.pixels.row(y, 0..doc.width as usize, true, |x, src| {
                composite::premul_to_straight_rgba_into(&mut dst[x * 4..x * 4 + src.len()], src);
            });
        }
        zip.start_file(format!("data/layer{i}.png"), deflated)?;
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
        xml.push_str(&format!(
            "    <layer name=\"{}\" src=\"data/layer{}.png\" \
             opacity=\"{}\" visibility=\"{}\" composite-op=\"{}\"/>\n",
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

    composite::composite_layers_into(&mut rgba, doc.width, doc.height, &doc.layers);
    composite::unpremultiply_in_place(&mut rgba);
    zip.start_file("mergedimage.png", deflated)?;
    write_png(&mut zip, doc.width, doc.height, &rgba)?;

    let merged: RgbaImage =
        ImageBuffer::from_raw(doc.width, doc.height, rgba).context("merged buffer mismatch")?;
    let thumb = make_thumbnail(&merged, 256);
    zip.start_file("Thumbnails/thumbnail.png", deflated)?;
    write_png(&mut zip, thumb.width(), thumb.height(), thumb.as_raw())?;

    let mut file = zip.finish().context("finish ORA zip")?;
    file.flush().context("flush ORA zip")?;
    file.sync_all().context("sync ORA zip")?;
    Ok(())
}

fn write_png(writer: impl Write, w: u32, h: u32, rgba: &[u8]) -> Result<()> {
    image::codecs::png::PngEncoder::new(writer)
        .write_image(rgba, w, h, image::ExtendedColorType::Rgba8)?;
    Ok(())
}

fn validate_ora_dimensions(width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("ORA image dimensions must be non-zero (got {width}x{height})");
    }
    if width > MAX_ORA_DIMENSION || height > MAX_ORA_DIMENSION {
        bail!(
            "ORA image dimensions {width}x{height} exceed maximum {MAX_ORA_DIMENSION}x{MAX_ORA_DIMENSION}"
        );
    }
    let pixels = (width as u64).saturating_mul(height as u64);
    let max_pixels = (MAX_ORA_DIMENSION as u64) * (MAX_ORA_DIMENSION as u64);
    if pixels > max_pixels {
        bail!("ORA image pixel count {pixels} exceeds maximum {max_pixels}");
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

fn make_thumbnail(img: &RgbaImage, max_size: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w <= max_size && h <= max_size {
        return img.clone();
    }
    let scale = (max_size as f64 / w as f64).min(max_size as f64 / h as f64);
    let tw = (w as f64 * scale).round().max(1.0) as u32;
    let th = (h as f64 * scale).round().max(1.0) as u32;
    image::imageops::resize(img, tw, th, image::imageops::FilterType::Triangle)
}

struct OraLayerEntry {
    name: String,
    src: String,
    opacity: f32,
    visible: bool,
    blend: BlendMode,
    x: i32,
    y: i32,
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
    tag.trim_end().ends_with("/>")
}

fn parse_image_dims(xml: &str) -> Result<(u32, u32)> {
    let start = xml.find("<image").context("missing <image> tag")?;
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

fn extract_attr(tag_region: &str, attr: &str) -> Option<String> {
    let bytes = tag_region.as_bytes();
    let attr_bytes = attr.as_bytes();
    let mut i = 0usize;
    while i + attr_bytes.len() + 2 <= bytes.len() {
        let preceded_by_ws = i == 0 || bytes[i - 1].is_ascii_whitespace();
        if preceded_by_ws
            && &bytes[i..i + attr_bytes.len()] == attr_bytes
            && bytes[i + attr_bytes.len()] == b'='
        {
            let q = bytes[i + attr_bytes.len() + 1];
            if q == b'"' || q == b'\'' {
                let start = i + attr_bytes.len() + 2;
                if let Some(rel_end) = tag_region[start..].find(q as char) {
                    return Some(xml_unescape(&tag_region[start..start + rel_end]));
                }
            }
        }
        i += 1;
    }
    None
}

#[derive(Clone, Copy)]
struct OraGroupCtx {
    x: i32,
    y: i32,
    opacity: f32,
    visible: bool,
}

impl OraGroupCtx {
    fn identity() -> Self {
        Self {
            x: 0,
            y: 0,
            opacity: 1.0,
            visible: true,
        }
    }

    fn push_stack(self, tag: &str) -> Self {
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
            .map(|s| s != "hidden")
            .unwrap_or(true);
        Self {
            x: self.x.saturating_add(x),
            y: self.y.saturating_add(y),
            opacity: clamp_opacity(self.opacity * opacity),
            visible: self.visible && visible,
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
    let src = extract_attr(tag, "src").unwrap_or_default();
    let name = extract_attr(tag, "name").unwrap_or_else(|| "Layer".into());
    let opacity = extract_attr(tag, "opacity")
        .and_then(|s| s.parse().ok())
        .map(clamp_opacity)
        .unwrap_or(1.0);
    let visible = extract_attr(tag, "visibility")
        .map(|s| s != "hidden")
        .unwrap_or(true);
    let blend = extract_attr(tag, "composite-op")
        .map(|s| BlendMode::from_ora(&s))
        .unwrap_or(BlendMode::Normal);
    let x: i32 = extract_attr(tag, "x")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let y: i32 = extract_attr(tag, "y")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    OraLayerEntry {
        name,
        src,
        opacity: clamp_opacity(opacity * group.opacity),
        visible: visible && group.visible,
        blend,
        x: group.x.saturating_add(x),
        y: group.y.saturating_add(y),
    }
}

fn parse_layer_entries(xml: &str) -> Vec<OraLayerEntry> {
    let mut entries = Vec::new();
    let mut groups = vec![OraGroupCtx::identity()];
    let mut pos = 0;
    let bytes = xml.as_bytes();

    while pos < xml.len() {
        let Some(rel) = xml[pos..].find('<') else {
            break;
        };
        let start = pos + rel;
        if xml[start..].starts_with("</stack") {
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
            let parent = *groups.last().unwrap_or(&OraGroupCtx::identity());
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
            let group = *groups.last().unwrap_or(&OraGroupCtx::identity());
            entries.push(parse_layer_tag(tag, group));
            pos = end + 1;
            continue;
        }
        pos = start + 1;
        let _ = bytes;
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
        let entries = parse_layer_entries(xml);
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
                        assert_eq!(doc.layers[0].pixel_premul(dx, dy), bytes[offset..offset + 4]);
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
        use zip::write::{SimpleFileOptions, ZipWriter};
        use zip::CompressionMethod;

        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t16_ora_off_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let path = temp_dir.join("offset.ora");

        let img: RgbaImage =
            ImageBuffer::from_raw(2, 2, [255, 0, 0, 255].repeat(4)).expect("2x2 img");
        let mut png_buf = Cursor::new(Vec::new());
        img.write_to(&mut png_buf, image::ImageFormat::Png).unwrap();
        let png_bytes = png_buf.into_inner();

        let xml = r#"<?xml version='1.0' encoding='UTF-8'?>
<image version="0.0.3" w="4" h="4">
  <stack>
    <layer name="Pos" src="data/l.png" x="3" y="2" opacity="1.0" visibility="visible" composite-op="svg:src-over"/>
    <layer name="Neg" src="data/l.png" x="-1" y="-1" opacity="1.0" visibility="visible" composite-op="svg:src-over"/>
  </stack>
</image>"#;

        let file = std::fs::File::create(&path).unwrap();
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file("stack.xml", opts).unwrap();
        zip.write_all(xml.as_bytes()).unwrap();
        zip.start_file("data/l.png", opts).unwrap();
        zip.write_all(&png_bytes).unwrap();
        zip.finish().unwrap();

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
        let entries = parse_layer_entries(xml);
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
        let nested = png_dest.join("not-a-file");
        // Saving onto an existing regular file succeeds and replaces contents.
        doc.save_raster_image(&png_dest).unwrap();
        let saved = std::fs::read(&png_dest).unwrap();
        assert_ne!(saved, b"ORIGINAL_PNG_BYTES");
        assert!(saved.starts_with(&[0x89, b'P', b'N', b'G']));
        let _ = nested;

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
        let entries = parse_layer_entries(xml);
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
}
