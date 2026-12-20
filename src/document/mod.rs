pub(crate) mod composite;
mod history;
pub mod layer;

pub use composite::{
    blend_layer_premul, composite_layers, composite_layers_from_below_into,
    composite_layers_from_below_region_into, composite_layers_into, composite_layers_prefix_into,
    premul_rgba_to_cairo_argb32, premul_rgba_to_cairo_argb32_region, premul_to_straight_rgba,
    straight_to_premul,
};
pub use history::{History, UndoTile, UNDO_TILE_SIZE};
pub use layer::{BlendMode, Layer};

use anyhow::{Context, Result};
use image::{ImageBuffer, RgbImage, RgbaImage};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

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
            .to_rgba8();
        let (width, height) = img.dimensions();
        let premul = straight_to_premul(img.as_raw());
        let mut layer = Layer::new(width, height, "Background");
        layer.pixels = premul;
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
        let comp = self.composite();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        if matches!(ext.as_deref(), Some("jpg" | "jpeg" | "jpe")) {
            // JPEG has no alpha channel; composite premultiplied RGBA over opaque white.
            let mut rgb = Vec::with_capacity((self.width * self.height * 3) as usize);
            for px in comp.chunks_exact(4) {
                let inv_a = 255u32 - px[3] as u32;
                rgb.push((px[0] as u32 + inv_a).min(255) as u8);
                rgb.push((px[1] as u32 + inv_a).min(255) as u8);
                rgb.push((px[2] as u32 + inv_a).min(255) as u8);
            }
            let buf: RgbImage = ImageBuffer::from_raw(self.width, self.height, rgb)
                .context("buffer size mismatch")?;
            buf.save(path)
                .with_context(|| format!("save {}", path.display()))?;
            return Ok(());
        }
        let straight = premul_to_straight_rgba(&comp);
        let buf: RgbaImage = ImageBuffer::from_raw(self.width, self.height, straight)
            .context("buffer size mismatch")?;
        buf.save(path)
            .with_context(|| format!("save {}", path.display()))?;
        Ok(())
    }

    pub fn save_ora(&self, path: &Path) -> Result<()> {
        use zip::write::{SimpleFileOptions, ZipWriter};
        use zip::CompressionMethod;

        let file = std::fs::File::create(path)
            .with_context(|| format!("create {}", path.display()))?;
        let mut zip = ZipWriter::new(file);
        let stored = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated);

        zip.start_file("mimetype", stored)?;
        zip.write_all(b"image/openraster")?;

        for (i, layer) in self.layers.iter().enumerate() {
            let straight = premul_to_straight_rgba(&layer.pixels);
            let img: RgbaImage =
                ImageBuffer::from_raw(layer.width, layer.height, straight)
                    .context("layer buffer mismatch")?;
            let mut buf = Cursor::new(Vec::new());
            img.write_to(&mut buf, image::ImageFormat::Png)?;
            zip.start_file(format!("data/layer{i}.png"), deflated)?;
            zip.write_all(&buf.into_inner())?;
        }

        let mut xml = format!(
            "<?xml version='1.0' encoding='UTF-8'?>\n\
             <image version=\"0.0.3\" w=\"{}\" h=\"{}\">\n  <stack>\n",
            self.width, self.height
        );
        for i in (0..self.layers.len()).rev() {
            let l = &self.layers[i];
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

        let comp = self.composite();
        let straight = premul_to_straight_rgba(&comp);
        let merged: RgbaImage =
            ImageBuffer::from_raw(self.width, self.height, straight)
                .context("merged buffer mismatch")?;
        let mut buf = Cursor::new(Vec::new());
        merged.write_to(&mut buf, image::ImageFormat::Png)?;
        zip.start_file("mergedimage.png", deflated)?;
        zip.write_all(&buf.into_inner())?;

        let thumb = make_thumbnail(&merged, 256);
        let mut buf = Cursor::new(Vec::new());
        thumb.write_to(&mut buf, image::ImageFormat::Png)?;
        zip.start_file("Thumbnails/thumbnail.png", deflated)?;
        zip.write_all(&buf.into_inner())?;

        zip.finish()?;
        Ok(())
    }

    pub fn load_ora(path: &Path) -> Result<Self> {
        use zip::ZipArchive;

        let file = std::fs::File::open(path)
            .with_context(|| format!("open {}", path.display()))?;
        let mut zip = ZipArchive::new(file).context("invalid zip/ora file")?;

        let mut stack_xml = String::new();
        zip.by_name("stack.xml")
            .context("missing stack.xml")?
            .read_to_string(&mut stack_xml)?;

        let (width, height) = parse_image_dims(&stack_xml)?;
        let entries = parse_layer_entries(&stack_xml);

        let mut layers = Vec::new();
        for entry in entries.iter().rev() {
            let mut png_data = Vec::new();
            zip.by_name(&entry.src)
                .with_context(|| format!("missing {}", entry.src))?
                .read_to_end(&mut png_data)?;
            let img = image::load_from_memory(&png_data)
                .context("decode layer png")?
                .to_rgba8();
            let (lw, lh) = img.dimensions();
            let premul = straight_to_premul(img.as_raw());

            if lw == width && lh == height && entry.x == 0 && entry.y == 0 {
                let mut layer = Layer::new(width, height, &entry.name);
                layer.pixels = premul;
                layer.opacity = entry.opacity;
                layer.visible = entry.visible;
                layer.blend = entry.blend;
                layers.push(layer);
            } else {
                let mut layer = Layer::new(width, height, &entry.name);
                layer.opacity = entry.opacity;
                layer.visible = entry.visible;
                layer.blend = entry.blend;
                for y in 0..lh {
                    let dst_y = entry.y + y as i32;
                    if dst_y < 0 || dst_y >= height as i32 {
                        continue;
                    }
                    for x in 0..lw {
                        let dst_x = entry.x + x as i32;
                        if dst_x < 0 || dst_x >= width as i32 {
                            continue;
                        }
                        let si = ((y * lw + x) * 4) as usize;
                        let di = ((dst_y as u32 * width + dst_x as u32) * 4) as usize;
                        layer.pixels[di..di + 4]
                            .copy_from_slice(&premul[si..si + 4]);
                    }
                }
                layers.push(layer);
            }
        }

        anyhow::ensure!(!layers.is_empty(), "no layers found in ORA file");

        Ok(Self {
            width,
            height,
            layers,
            active_layer: 0,
            path: Some(path.to_path_buf()),
        })
    }

    pub fn add_layer(&mut self) {
        let n = self.layers.len() + 1;
        self.layers.push(Layer::new(self.width, self.height, format!("Layer {n}")));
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
            let dst = &mut self.layers[index - 1];
            blend_layer_premul(&mut dst.pixels, &top.pixels, top.opacity, top.blend);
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

    pub fn resize_canvas(&mut self, new_w: u32, new_h: u32) {
        let copy_w = self.width.min(new_w);
        let copy_h = self.height.min(new_h);
        for layer in &mut self.layers {
            let mut new_pixels = vec![0u8; (new_w * new_h * 4) as usize];
            for y in 0..copy_h {
                let old_start = (y * self.width * 4) as usize;
                let new_start = (y * new_w * 4) as usize;
                let len = (copy_w * 4) as usize;
                new_pixels[new_start..new_start + len]
                    .copy_from_slice(&layer.pixels[old_start..old_start + len]);
            }
            layer.pixels = new_pixels;
            layer.width = new_w;
            layer.height = new_h;
        }
        self.width = new_w;
        self.height = new_h;
    }

    /// Mirror all layers horizontally (flip around the vertical center line).
    pub fn flip_x(&mut self) {
        let w = self.width as usize;
        let h = self.height as usize;
        for layer in &mut self.layers {
            for y in 0..h {
                let row = y * w * 4;
                for x in 0..w / 2 {
                    let i = row + x * 4;
                    let j = row + (w - 1 - x) * 4;
                    for k in 0..4 {
                        layer.pixels.swap(i + k, j + k);
                    }
                }
            }
        }
    }

    /// Mirror all layers vertically (flip around the horizontal center line).
    pub fn flip_y(&mut self) {
        let w = self.width as usize;
        let h = self.height as usize;
        let row_stride = w * 4;
        let mut tmp = vec![0u8; row_stride];
        for layer in &mut self.layers {
            for y in 0..h / 2 {
                let r1 = y * row_stride;
                let r2 = (h - 1 - y) * row_stride;
                tmp.copy_from_slice(&layer.pixels[r1..r1 + row_stride]);
                layer.pixels.copy_within(r2..r2 + row_stride, r1);
                layer.pixels[r2..r2 + row_stride].copy_from_slice(&tmp);
            }
        }
    }

    /// Rotate all layers 90° clockwise; canvas size becomes `(height × width)`.
    pub fn rotate_90_cw(&mut self) {
        let w = self.width as usize;
        let h = self.height as usize;
        let new_w = h as u32;
        let new_h = w as u32;
        for layer in &mut self.layers {
            let old = std::mem::take(&mut layer.pixels);
            let mut out = vec![0u8; w * h * 4];
            for y_old in 0..h {
                for x_old in 0..w {
                    let x_new = h - 1 - y_old;
                    let y_new = x_old;
                    let si = (y_old * w + x_old) * 4;
                    let di = (y_new * h + x_new) * 4;
                    out[di..di + 4].copy_from_slice(&old[si..si + 4]);
                }
            }
            layer.pixels = out;
            layer.width = new_w;
            layer.height = new_h;
        }
        self.width = new_w;
        self.height = new_h;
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

fn parse_image_dims(xml: &str) -> Result<(u32, u32)> {
    let start = xml.find("<image").context("missing <image> tag")?;
    let end = start + xml[start..].find('>').context("unterminated <image> tag")? + 1;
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

fn parse_layer_entries(xml: &str) -> Vec<OraLayerEntry> {
    let mut entries = Vec::new();
    let mut pos = 0;
    while let Some(idx) = xml[pos..].find("<layer") {
        let start = pos + idx;
        let after_name = start + 6;
        if after_name >= xml.len()
            || !xml.as_bytes()[after_name].is_ascii_whitespace()
        {
            pos = after_name;
            continue;
        }
        let Some(close) = xml[start..].find('>') else {
            break;
        };
        let tag = &xml[start..start + close + 1];

        let src = extract_attr(tag, "src").unwrap_or_default();
        let name = extract_attr(tag, "name").unwrap_or_else(|| "Layer".into());
        let opacity: f32 = extract_attr(tag, "opacity")
            .and_then(|s| s.parse().ok())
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

        entries.push(OraLayerEntry { name, src, opacity, visible, blend, x, y });
        pos = start + close + 1;
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_down_respects_hidden_layer() {
        let mut doc = Document::new(2, 2);
        doc.add_layer();
        doc.layers[1].pixels.copy_from_slice(&[0, 0, 0, 255].repeat(4));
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
            doc.layers.iter().map(|l| l.name.clone()).collect::<Vec<_>>(),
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
        doc.layers[1].pixels.copy_from_slice(&[255, 0, 0, 255].repeat(4));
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
        doc.layers[1].pixels = [200, 100, 50, 255].repeat(12);

        doc.add_layer();
        doc.layers[2].name = "Additive".to_string();
        doc.layers[2].blend = BlendMode::Add;
        doc.layers[2].pixels = [10, 20, 30, 255].repeat(12);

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
        assert!(white_px[0] >= 250 && white_px[1] >= 250 && white_px[2] >= 250 && white_px[3] == 255);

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
        assert_eq!(parse_image_dims(r#"<image w='100' h='200' />"#).unwrap(), (100, 200));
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
}
