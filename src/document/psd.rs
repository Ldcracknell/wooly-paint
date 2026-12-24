//! Native Adobe Photoshop (.psd v1) layered document reader and writer.
//!
//! Supports:
//! - Reading PSD v1 files: 8-bit and 16-bit channels; RGB, Grayscale, Indexed, and CMYK
//!   color modes; Raw, PackBits RLE, ZIP, and ZIP-with-prediction compression; multi-layer
//!   stacks with Unicode names (`luni`), opacity, visibility, blend modes, alpha/layer lock
//!   flags (`lspf`), layer masks (`-2`), folder markers (`lsct`/`lsdk`), and fallback to
//!   Section 5 merged image data for flattened PSDs.
//! - Writing PSD v1 files: 8-bit RGBA layered documents with tight per-layer bounding boxes,
//!   PackBits RLE compression, Unicode layer names (`luni`), protection flags (`lspf`),
//!   exact blend mode keys, and a PackBits-compressed merged composite preview (Section 5).

use super::{
    composite, premultiply_rows_in_place, unpremultiply_rows_in_place, validate_canvas_dimensions,
    BlendMode, Document, Layer, MAX_CANVAS_DIMENSION,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use flate2::read::ZlibDecoder;
use std::io::{BufWriter, Read, Write};
use std::path::Path;

const MAX_PSD_LAYERS: usize = 1000;
const MAX_PSD_LAYER_DIM: u64 = (MAX_CANVAS_DIMENSION as u64) * 2;
const MAX_PSD_LAYER_PIXELS: u64 = (MAX_CANVAS_DIMENSION as u64) * (MAX_CANVAS_DIMENSION as u64) * 2;
const MAX_PSD_FILE_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB safety cap

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColorMode {
    Grayscale,
    Indexed,
    Rgb,
    Cmyk,
}

impl ColorMode {
    fn from_u16(v: u16) -> Result<Self> {
        match v {
            1 => Ok(Self::Grayscale),
            2 => Ok(Self::Indexed),
            3 => Ok(Self::Rgb),
            4 => Ok(Self::Cmyk),
            0 => bail!("Bitmap (1-bit) PSD color mode is not supported"),
            7 => bail!("Multichannel PSD color mode is not supported"),
            8 => bail!("Duotone PSD color mode is not supported"),
            9 => bail!("Lab PSD color mode is not supported"),
            other => bail!("unsupported PSD color mode ({other})"),
        }
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| anyhow!("PSD offset overflow"))?;
        ensure!(end <= self.data.len(), "unexpected end of PSD file");
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let slice = self.read_bytes(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.read_array::<1>()?[0])
    }

    fn read_u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.read_array::<2>()?))
    }

    fn read_i16(&mut self) -> Result<i16> {
        Ok(i16::from_be_bytes(self.read_array::<2>()?))
    }

    fn read_u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.read_array::<4>()?))
    }

    fn read_i32(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.read_array::<4>()?))
    }

    fn skip(&mut self, len: usize) -> Result<()> {
        let _ = self.read_bytes(len)?;
        Ok(())
    }
}

struct MaskMeta {
    top: i32,
    left: i32,
    bottom: i32,
    right: i32,
    default_color: u8,
    disabled: bool,
    inverted: bool,
}

struct LayerRecord {
    top: i32,
    left: i32,
    bottom: i32,
    right: i32,
    channels: Vec<(i16, u32)>,
    blend: BlendMode,
    opacity: u8,
    visible: bool,
    alpha_lock: bool,
    locked: bool,
    name: String,
    mask: Option<MaskMeta>,
    is_section_divider: bool,
}

/// Load a PSD file from disk into a layered `Document`.
pub(crate) fn load_psd(path: &Path) -> Result<Document> {
    let meta = std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    ensure!(
        meta.len() <= MAX_PSD_FILE_BYTES,
        "PSD file exceeds 1 GiB safety limit"
    );
    let data = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut doc = decode_psd_bytes(&data)?;
    doc.path = Some(path.to_path_buf());
    Ok(doc)
}

/// Decode PSD v1 bytes into a layered `Document`.
pub(crate) fn decode_psd_bytes(data: &[u8]) -> Result<Document> {
    let mut r = Reader::new(data);

    // Section 1: File Header (26 bytes)
    let sig = r.read_array::<4>().context("invalid PSD header")?;
    ensure!(&sig == b"8BPS", "not a valid PSD file (missing 8BPS signature)");
    let version = r.read_u16()?;
    if version == 2 {
        bail!("PSB (Large Document Format) is not supported yet; please save as standard PSD");
    }
    ensure!(version == 1, "unsupported PSD version ({version})");
    r.skip(6)?; // reserved
    let file_channels = r.read_u16()?;
    ensure!(
        (1..=56).contains(&file_channels),
        "invalid PSD channel count ({file_channels})"
    );
    let height = r.read_u32()?;
    let width = r.read_u32()?;
    validate_canvas_dimensions(width, height)?;
    let depth = r.read_u16()?;
    ensure!(
        depth == 8 || depth == 16,
        "unsupported PSD bit depth ({depth}-bit; only 8-bit and 16-bit are supported)"
    );
    let color_mode = ColorMode::from_u16(r.read_u16()?)?;

    // Section 2: Color Mode Data
    let color_mode_len = r.read_u32()? as usize;
    let color_mode_data = r.read_bytes(color_mode_len)?;
    let indexed_palette = if color_mode == ColorMode::Indexed {
        ensure!(
            color_mode_data.len() >= 768,
            "Indexed PSD missing 768-byte color palette"
        );
        Some(color_mode_data)
    } else {
        None
    };

    // Section 3: Image Resources
    let resources_len = r.read_u32()? as usize;
    r.skip(resources_len)?;

    // Section 4: Layer and Mask Information
    let layer_mask_len = r.read_u32()? as usize;
    let layer_mask_start = r.pos;
    let layer_mask_end = layer_mask_start
        .checked_add(layer_mask_len)
        .ok_or_else(|| anyhow!("PSD layer section overflow"))?;
    ensure!(
        layer_mask_end <= data.len(),
        "truncated PSD layer and mask section"
    );

    let mut layers = Vec::new();
    let mut has_merged_alpha = false;
    if layer_mask_len >= 4 {
        let layer_info_len = r.read_u32()? as usize;
        if layer_info_len > 0 {
            let layer_info_end = r
                .pos
                .checked_add(layer_info_len)
                .ok_or_else(|| anyhow!("PSD layer info overflow"))?;
            ensure!(
                layer_info_end <= layer_mask_end,
                "truncated PSD layer info section"
            );
            let raw_count = r.read_i16()?;
            if raw_count < 0 {
                has_merged_alpha = true;
            }
            let layer_count = raw_count.unsigned_abs() as usize;
            ensure!(
                layer_count <= MAX_PSD_LAYERS,
                "PSD file has too many layers ({layer_count})"
            );
            let mut records = Vec::with_capacity(layer_count);
            for _ in 0..layer_count {
                records.push(read_layer_record(&mut r, layer_info_end)?);
            }
            for rec in &records {
                let decoded = decode_layer_channels(
                    &mut r,
                    rec,
                    width,
                    height,
                    depth,
                    color_mode,
                    indexed_palette,
                )?;
                if !rec.is_section_divider {
                    layers.push(decoded);
                }
            }
        }
    }
    r.pos = layer_mask_end;

    // Fallback to Section 5 (Merged Image Data) when there are no drawable layers.
    if layers.is_empty() {
        let merged = decode_merged_image(
            &mut r,
            width,
            height,
            file_channels,
            depth,
            color_mode,
            indexed_palette,
            has_merged_alpha,
        )?;
        layers.push(merged);
    }

    let active_layer = layers
        .iter()
        .rposition(|l| l.visible)
        .unwrap_or(layers.len() - 1);

    Ok(Document {
        width,
        height,
        layers,
        active_layer,
        path: None,
    })
}

fn read_layer_record(r: &mut Reader<'_>, limit: usize) -> Result<LayerRecord> {
    ensure!(r.pos + 18 <= limit, "truncated PSD layer record");
    let top = r.read_i32()?;
    let left = r.read_i32()?;
    let bottom = r.read_i32()?;
    let right = r.read_i32()?;
    ensure!(
        bottom >= top && right >= left,
        "invalid PSD layer bounds ({left},{top}..{right},{bottom})"
    );
    let lw = (right as i64 - left as i64) as u64;
    let lh = (bottom as i64 - top as i64) as u64;
    ensure!(
        lw <= MAX_PSD_LAYER_DIM && lh <= MAX_PSD_LAYER_DIM && lw * lh <= MAX_PSD_LAYER_PIXELS,
        "PSD layer dimensions exceed safety limits ({lw}x{lh})"
    );

    let num_channels = r.read_u16()? as usize;
    ensure!(num_channels <= 56, "too many channels in PSD layer ({num_channels})");
    ensure!(r.pos + num_channels * 6 + 16 <= limit, "truncated PSD layer channels");
    let mut channels = Vec::with_capacity(num_channels);
    for _ in 0..num_channels {
        let id = r.read_i16()?;
        let len = r.read_u32()?;
        channels.push((id, len));
    }

    let blend_sig = r.read_array::<4>()?;
    ensure!(&blend_sig == b"8BIM", "invalid PSD blend mode signature");
    let blend_key = r.read_array::<4>()?;
    let blend = BlendMode::from_psd_key(blend_key);
    let opacity = r.read_u8()?;
    let _clipping = r.read_u8()?;
    let flags = r.read_u8()?;
    let _filler = r.read_u8()?;
    let mut alpha_lock = (flags & 0x01) != 0;
    let visible = (flags & 0x02) == 0;
    let mut locked = false;

    let extra_len = r.read_u32()? as usize;
    let extra_end = r
        .pos
        .checked_add(extra_len)
        .ok_or_else(|| anyhow!("PSD layer extra data overflow"))?;
    ensure!(extra_end <= limit, "truncated PSD layer extra data");

    // 1. Layer Mask Data
    let mut mask = None;
    ensure!(r.pos + 4 <= extra_end, "truncated PSD layer mask length");
    let mask_len = r.read_u32()? as usize;
    let mask_end = r
        .pos
        .checked_add(mask_len)
        .ok_or_else(|| anyhow!("PSD layer mask overflow"))?;
    ensure!(mask_end <= extra_end, "truncated PSD layer mask data");
    if mask_len >= 20 {
        let m_top = r.read_i32()?;
        let m_left = r.read_i32()?;
        let m_bottom = r.read_i32()?;
        let m_right = r.read_i32()?;
        let default_color = r.read_u8()?;
        let m_flags = r.read_u8()?;
        if m_bottom >= m_top && m_right >= m_left {
            let mw = (m_right as i64 - m_left as i64) as u64;
            let mh = (m_bottom as i64 - m_top as i64) as u64;
            if mw <= MAX_PSD_LAYER_DIM
                && mh <= MAX_PSD_LAYER_DIM
                && mw * mh <= MAX_PSD_LAYER_PIXELS
            {
                mask = Some(MaskMeta {
                    top: m_top,
                    left: m_left,
                    bottom: m_bottom,
                    right: m_right,
                    default_color,
                    disabled: (m_flags & 0x02) != 0,
                    inverted: (m_flags & 0x04) != 0,
                });
            }
        }
    }
    r.pos = mask_end;

    // 2. Layer Blending Ranges
    ensure!(r.pos + 4 <= extra_end, "truncated PSD blending ranges");
    let ranges_len = r.read_u32()? as usize;
    let ranges_end = r
        .pos
        .checked_add(ranges_len)
        .ok_or_else(|| anyhow!("PSD blending ranges overflow"))?;
    ensure!(ranges_end <= extra_end, "truncated PSD blending ranges data");
    r.pos = ranges_end;

    // 3. Pascal layer name (padded to multiple of 4 bytes)
    ensure!(r.pos < extra_end, "truncated PSD layer name");
    let name_len = r.read_u8()? as usize;
    let padded_total = (1 + name_len + 3) & !3;
    let name_end = (r.pos - 1)
        .checked_add(padded_total)
        .ok_or_else(|| anyhow!("PSD layer name overflow"))?;
    ensure!(name_end <= extra_end, "truncated PSD layer name bytes");
    let raw_name = r.read_bytes(name_len)?;
    let mut name = String::from_utf8_lossy(raw_name).into_owned();
    r.pos = name_end;

    // 4. Additional Layer Information tagged blocks
    let mut is_section_divider = false;
    while r.pos + 12 <= extra_end {
        let sig = r.read_array::<4>()?;
        if &sig != b"8BIM" && &sig != b"8B64" {
            break;
        }
        let key = r.read_array::<4>()?;
        let block_len = r.read_u32()? as usize;
        let padded_len = (block_len + 1) & !1;
        let Some(block_end) = r.pos.checked_add(block_len) else {
            break;
        };
        if block_end > extra_end {
            break;
        }
        let block_data = &r.data[r.pos..block_end];
        match &key {
            b"luni" if block_data.len() >= 4 => {
                let char_count =
                    u32::from_be_bytes(block_data[0..4].try_into().unwrap()) as usize;
                let max_chars = (block_data.len() - 4) / 2;
                let count = char_count.min(max_chars);
                let mut u16s = Vec::with_capacity(count);
                for i in 0..count {
                    let off = 4 + i * 2;
                    u16s.push(u16::from_be_bytes([block_data[off], block_data[off + 1]]));
                }
                while u16s.last() == Some(&0) {
                    u16s.pop();
                }
                let uni = String::from_utf16_lossy(&u16s);
                if !uni.is_empty() {
                    name = uni;
                }
            }
            b"lsct" | b"lsdk" if block_data.len() >= 4 => {
                let divider_type = u32::from_be_bytes(block_data[0..4].try_into().unwrap());
                if matches!(divider_type, 1 | 2 | 3) {
                    is_section_divider = true;
                }
            }
            b"lspf" if block_data.len() >= 4 => {
                let pflags = u32::from_be_bytes(block_data[0..4].try_into().unwrap());
                if (pflags & 0x01) != 0 {
                    alpha_lock = true;
                }
                if (pflags & 0x8000_0006) != 0 {
                    locked = true;
                }
            }
            _ => {}
        }
        r.pos = (r.pos + padded_len).min(extra_end);
    }
    r.pos = extra_end;

    if name.is_empty() {
        name = "Layer".to_string();
    }

    Ok(LayerRecord {
        top,
        left,
        bottom,
        right,
        channels,
        blend,
        opacity,
        visible,
        alpha_lock,
        locked,
        name,
        mask,
        is_section_divider,
    })
}

#[allow(clippy::too_many_arguments)]
fn decode_layer_channels(
    r: &mut Reader<'_>,
    rec: &LayerRecord,
    doc_w: u32,
    doc_h: u32,
    depth: u16,
    color_mode: ColorMode,
    indexed_palette: Option<&[u8]>,
) -> Result<Layer> {
    let lw = (rec.right - rec.left) as usize;
    let lh = (rec.bottom - rec.top) as usize;

    let mut ch_r: Option<Vec<u8>> = None;
    let mut ch_g: Option<Vec<u8>> = None;
    let mut ch_b: Option<Vec<u8>> = None;
    let mut ch_k: Option<Vec<u8>> = None;
    let mut ch_a: Option<Vec<u8>> = None;
    let mut ch_mask: Option<Vec<u8>> = None;

    for &(ch_id, ch_len) in &rec.channels {
        let ch_bytes = r.read_bytes(ch_len as usize)?;
        if rec.is_section_divider {
            continue;
        }
        match ch_id {
            0 | 1 | 2 | 3 | -1 => {
                if lw == 0 || lh == 0 {
                    continue;
                }
                let decoded = decode_channel_data(ch_bytes, lw, lh, depth)?;
                match ch_id {
                    0 => ch_r = Some(decoded),
                    1 => ch_g = Some(decoded),
                    2 => ch_b = Some(decoded),
                    3 => ch_k = Some(decoded),
                    -1 => ch_a = Some(decoded),
                    _ => {}
                }
            }
            -2 => {
                if let Some(m) = rec.mask.as_ref() {
                    if !m.disabled {
                        let mw = (m.right - m.left) as usize;
                        let mh = (m.bottom - m.top) as usize;
                        if mw > 0 && mh > 0 {
                            ch_mask = Some(decode_channel_data(ch_bytes, mw, mh, depth)?);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut layer = Layer::new(doc_w, doc_h, rec.name.clone());
    layer.opacity = rec.opacity as f32 / 255.0;
    layer.visible = rec.visible;
    layer.blend = rec.blend;
    layer.alpha_lock = rec.alpha_lock;
    layer.locked = rec.locked;

    if rec.is_section_divider || lw == 0 || lh == 0 {
        return Ok(layer);
    }

    // Clip layer rect to document bounds.
    let x0 = rec.left.max(0);
    let y0 = rec.top.max(0);
    let x1 = rec.right.min(doc_w as i32);
    let y1 = rec.bottom.min(doc_h as i32);
    if x1 <= x0 || y1 <= y0 {
        return Ok(layer);
    }

    let mut dense = vec![0u8; (doc_w as usize) * (doc_h as usize) * 4];
    for dy in y0..y1 {
        let sy = (dy - rec.top) as usize;
        let src_row = sy * lw;
        let dst_row = (dy as usize) * (doc_w as usize) * 4;
        for dx in x0..x1 {
            let sx = (dx - rec.left) as usize;
            let si = src_row + sx;
            let (rr, gg, bb) = sample_color_mode(
                color_mode,
                ch_r.as_deref(),
                ch_g.as_deref(),
                ch_b.as_deref(),
                ch_k.as_deref(),
                indexed_palette,
                si,
            );
            let mut aa = ch_a.as_deref().map_or(255u8, |a| a[si]);
            if let Some(m) = rec.mask.as_ref() {
                if !m.disabled {
                    let mut mv = if dx >= m.left && dx < m.right && dy >= m.top && dy < m.bottom {
                        let mw = (m.right - m.left) as usize;
                        let mi = (dy - m.top) as usize * mw + (dx - m.left) as usize;
                        ch_mask.as_deref().map_or(m.default_color, |buf| buf[mi])
                    } else {
                        m.default_color
                    };
                    if m.inverted {
                        mv = 255 - mv;
                    }
                    aa = ((aa as u32 * mv as u32 + 127) / 255) as u8;
                }
            }
            let di = dst_row + (dx as usize) * 4;
            dense[di] = rr;
            dense[di + 1] = gg;
            dense[di + 2] = bb;
            dense[di + 3] = aa;
        }
    }

    premultiply_rows_in_place(&mut dense, (doc_w as usize) * 4);
    layer.pixels = super::pixels::LayerPixels::from_dense(doc_w, doc_h, &dense);
    Ok(layer)
}

#[allow(clippy::too_many_arguments)]
fn decode_merged_image(
    r: &mut Reader<'_>,
    width: u32,
    height: u32,
    file_channels: u16,
    depth: u16,
    color_mode: ColorMode,
    indexed_palette: Option<&[u8]>,
    has_merged_alpha: bool,
) -> Result<Layer> {
    let w = width as usize;
    let h = height as usize;
    let ch_count = file_channels as usize;
    let bytes_per_sample = (depth / 8) as usize;
    let row_bytes = w
        .checked_mul(bytes_per_sample)
        .ok_or_else(|| anyhow!("PSD row size overflow"))?;
    let plane_bytes = row_bytes
        .checked_mul(h)
        .ok_or_else(|| anyhow!("PSD plane size overflow"))?;

    let compression = r.read_u16().context("missing PSD image data section")?;
    let planes: Vec<Vec<u8>> = match compression {
        0 => {
            let mut out = Vec::with_capacity(ch_count);
            for _ in 0..ch_count {
                let raw = r.read_bytes(plane_bytes)?;
                out.push(downsample_plane_to_u8(raw, w * h, depth));
            }
            out
        }
        1 => {
            let total_rows = ch_count
                .checked_mul(h)
                .ok_or_else(|| anyhow!("PSD scanline count overflow"))?;
            let mut counts = Vec::with_capacity(total_rows);
            for _ in 0..total_rows {
                counts.push(r.read_u16()? as usize);
            }
            let mut out = Vec::with_capacity(ch_count);
            let mut row_buf = vec![0u8; row_bytes];
            for ch in 0..ch_count {
                let mut plane = Vec::with_capacity(w * h);
                for y in 0..h {
                    let count = counts[ch * h + y];
                    let packed = r.read_bytes(count)?;
                    row_buf.fill(0);
                    decode_packbits_row(packed, &mut row_buf)?;
                    append_row_as_u8(&mut plane, &row_buf, w, depth);
                }
                out.push(plane);
            }
            out
        }
        2 | 3 => {
            let total_bytes = plane_bytes
                .checked_mul(ch_count)
                .ok_or_else(|| anyhow!("PSD ZIP image overflow"))?;
            let mut raw = inflate_limited(&r.data[r.pos..], total_bytes)?;
            if compression == 3 {
                for ch in 0..ch_count {
                    let off = ch * plane_bytes;
                    unpredict_plane(&mut raw[off..off + plane_bytes], w, h, depth);
                }
            }
            let mut out = Vec::with_capacity(ch_count);
            for ch in 0..ch_count {
                let off = ch * plane_bytes;
                out.push(downsample_plane_to_u8(
                    &raw[off..off + plane_bytes],
                    w * h,
                    depth,
                ));
            }
            out
        }
        other => bail!("unsupported PSD image compression ({other})"),
    };

    let (c0, c1, c2, c3, alpha_plane) = match color_mode {
        ColorMode::Grayscale => (
            planes.first().map(Vec::as_slice),
            None,
            None,
            None,
            if has_merged_alpha || ch_count >= 2 {
                planes.get(1).map(Vec::as_slice)
            } else {
                None
            },
        ),
        ColorMode::Indexed => (
            planes.first().map(Vec::as_slice),
            None,
            None,
            None,
            if has_merged_alpha {
                planes.get(1).map(Vec::as_slice)
            } else {
                None
            },
        ),
        ColorMode::Rgb => (
            planes.first().map(Vec::as_slice),
            planes.get(1).map(Vec::as_slice),
            planes.get(2).map(Vec::as_slice),
            None,
            if has_merged_alpha || ch_count >= 4 {
                planes.get(3).map(Vec::as_slice)
            } else {
                None
            },
        ),
        ColorMode::Cmyk => (
            planes.first().map(Vec::as_slice),
            planes.get(1).map(Vec::as_slice),
            planes.get(2).map(Vec::as_slice),
            planes.get(3).map(Vec::as_slice),
            if has_merged_alpha || ch_count >= 5 {
                planes.get(4).map(Vec::as_slice)
            } else {
                None
            },
        ),
    };

    let mut dense = vec![0u8; w * h * 4];
    for i in 0..(w * h) {
        let (rr, gg, bb) = sample_color_mode(color_mode, c0, c1, c2, c3, indexed_palette, i);
        let aa = alpha_plane.map_or(255u8, |a| a[i]);
        let off = i * 4;
        dense[off] = rr;
        dense[off + 1] = gg;
        dense[off + 2] = bb;
        dense[off + 3] = aa;
    }
    premultiply_rows_in_place(&mut dense, w * 4);
    Ok(Layer::from_premul(width, height, "Background", &dense))
}

#[inline(always)]
fn sample_color_mode(
    color_mode: ColorMode,
    c0: Option<&[u8]>,
    c1: Option<&[u8]>,
    c2: Option<&[u8]>,
    c3: Option<&[u8]>,
    indexed_palette: Option<&[u8]>,
    idx: usize,
) -> (u8, u8, u8) {
    match color_mode {
        ColorMode::Rgb => (
            c0.map_or(0, |v| v[idx]),
            c1.map_or(0, |v| v[idx]),
            c2.map_or(0, |v| v[idx]),
        ),
        ColorMode::Grayscale => {
            let g = c0.map_or(0, |v| v[idx]);
            (g, g, g)
        }
        ColorMode::Indexed => {
            let i = c0.map_or(0, |v| v[idx]) as usize;
            if let Some(pal) = indexed_palette {
                (pal[i], pal[256 + i], pal[512 + i])
            } else {
                (i as u8, i as u8, i as u8)
            }
        }
        ColorMode::Cmyk => {
            // In PSD CMYK, 255 = 0% ink (white) and 0 = 100% ink (black).
            let c = c0.map_or(255, |v| v[idx]) as u32;
            let m = c1.map_or(255, |v| v[idx]) as u32;
            let y = c2.map_or(255, |v| v[idx]) as u32;
            let k = c3.map_or(255, |v| v[idx]) as u32;
            (
                ((c * k + 127) / 255) as u8,
                ((m * k + 127) / 255) as u8,
                ((y * k + 127) / 255) as u8,
            )
        }
    }
}

fn decode_channel_data(data: &[u8], w: usize, h: usize, depth: u16) -> Result<Vec<u8>> {
    ensure!(data.len() >= 2, "truncated PSD channel header");
    let compression = u16::from_be_bytes([data[0], data[1]]);
    let body = &data[2..];
    let bytes_per_sample = (depth / 8) as usize;
    let row_bytes = w
        .checked_mul(bytes_per_sample)
        .ok_or_else(|| anyhow!("PSD channel row overflow"))?;
    let plane_bytes = row_bytes
        .checked_mul(h)
        .ok_or_else(|| anyhow!("PSD channel plane overflow"))?;

    match compression {
        0 => {
            ensure!(body.len() >= plane_bytes, "truncated raw PSD channel data");
            Ok(downsample_plane_to_u8(&body[..plane_bytes], w * h, depth))
        }
        1 => {
            let header_bytes = h
                .checked_mul(2)
                .ok_or_else(|| anyhow!("PSD RLE header overflow"))?;
            ensure!(body.len() >= header_bytes, "truncated PSD RLE byte counts");
            let mut pos = header_bytes;
            let mut out = Vec::with_capacity(w * h);
            let mut row_buf = vec![0u8; row_bytes];
            for y in 0..h {
                let count = u16::from_be_bytes([body[y * 2], body[y * 2 + 1]]) as usize;
                let end = pos
                    .checked_add(count)
                    .ok_or_else(|| anyhow!("PSD RLE scanline overflow"))?;
                ensure!(end <= body.len(), "truncated PSD RLE scanline");
                row_buf.fill(0);
                decode_packbits_row(&body[pos..end], &mut row_buf)?;
                append_row_as_u8(&mut out, &row_buf, w, depth);
                pos = end;
            }
            Ok(out)
        }
        2 | 3 => {
            let mut raw = inflate_limited(body, plane_bytes)?;
            if compression == 3 {
                unpredict_plane(&mut raw, w, h, depth);
            }
            Ok(downsample_plane_to_u8(&raw, w * h, depth))
        }
        other => bail!("unsupported PSD channel compression ({other})"),
    }
}

fn inflate_limited(src: &[u8], expected_bytes: usize) -> Result<Vec<u8>> {
    let mut decoder = ZlibDecoder::new(src);
    let mut out = Vec::with_capacity(expected_bytes.min(16 * 1024 * 1024));
    let mut limited = (&mut decoder).take((expected_bytes as u64).saturating_add(1));
    limited
        .read_to_end(&mut out)
        .context("invalid ZIP-compressed PSD channel")?;
    ensure!(
        out.len() >= expected_bytes,
        "truncated ZIP-compressed PSD channel (expected {expected_bytes}, got {})",
        out.len()
    );
    out.truncate(expected_bytes);
    Ok(out)
}

fn unpredict_plane(buf: &mut [u8], w: usize, h: usize, depth: u16) {
    if depth == 8 {
        for row in buf.chunks_exact_mut(w).take(h) {
            for i in 1..w {
                row[i] = row[i].wrapping_add(row[i - 1]);
            }
        }
    } else if depth == 16 {
        let row_bytes = w * 2;
        for row in buf.chunks_exact_mut(row_bytes).take(h) {
            let mut prev = u16::from_be_bytes([row[0], row[1]]);
            for x in 1..w {
                let off = x * 2;
                let cur = u16::from_be_bytes([row[off], row[off + 1]]).wrapping_add(prev);
                let be = cur.to_be_bytes();
                row[off] = be[0];
                row[off + 1] = be[1];
                prev = cur;
            }
        }
    }
}

fn downsample_plane_to_u8(src: &[u8], pixels: usize, depth: u16) -> Vec<u8> {
    if depth == 8 {
        src[..pixels].to_vec()
    } else {
        let mut out = Vec::with_capacity(pixels);
        for i in 0..pixels {
            // High byte of 16-bit big-endian sample.
            out.push(src[i * 2]);
        }
        out
    }
}

fn append_row_as_u8(dst: &mut Vec<u8>, row: &[u8], w: usize, depth: u16) {
    if depth == 8 {
        dst.extend_from_slice(&row[..w]);
    } else {
        for i in 0..w {
            dst.push(row[i * 2]);
        }
    }
}

fn decode_packbits_row(src: &[u8], dst: &mut [u8]) -> Result<()> {
    let mut si = 0usize;
    let mut di = 0usize;
    let dlen = dst.len();
    while di < dlen && si < src.len() {
        let h = src[si] as i8;
        si += 1;
        if h == -128 {
            continue;
        }
        if h >= 0 {
            let count = (h as usize) + 1;
            ensure!(si + count <= src.len(), "truncated PackBits literal run");
            let take = count.min(dlen - di);
            dst[di..di + take].copy_from_slice(&src[si..si + take]);
            si += count;
            di += take;
        } else {
            let count = (1i32 - h as i32) as usize;
            ensure!(si < src.len(), "truncated PackBits repeat run");
            let val = src[si];
            si += 1;
            let take = count.min(dlen - di);
            dst[di..di + take].fill(val);
            di += take;
        }
    }
    Ok(())
}

fn encode_packbits_row(src: &[u8], out: &mut Vec<u8>) {
    let len = src.len();
    let mut i = 0usize;
    while i < len {
        // Check for a repeat run of at least 3 identical bytes.
        let mut run = 1usize;
        while i + run < len && run < 128 && src[i + run] == src[i] {
            run += 1;
        }
        if run >= 3 {
            out.push((1i32 - run as i32) as i8 as u8);
            out.push(src[i]);
            i += run;
            continue;
        }
        // Accumulate literals until a repeat run of >= 3 or 128 bytes.
        let lit_start = i;
        i += 1;
        while i < len && (i - lit_start) < 128 {
            if i + 2 < len && src[i] == src[i + 1] && src[i] == src[i + 2] {
                break;
            }
            i += 1;
        }
        let lit_len = i - lit_start;
        out.push((lit_len - 1) as u8);
        out.extend_from_slice(&src[lit_start..i]);
    }
}

/// Write a `Document` as a layered PSD v1 file to `path`.
pub(crate) fn write_psd_file(doc: &Document, path: &Path) -> Result<()> {
    let file = std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    encode_psd(doc, &mut writer)?;
    writer.flush()?;
    writer.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    Ok(())
}

/// Encode a `Document` as a standard layered PSD v1 stream.
pub(crate) fn encode_psd<W: Write>(doc: &Document, w: &mut W) -> Result<()> {
    validate_canvas_dimensions(doc.width, doc.height)?;
    ensure!(!doc.layers.is_empty(), "cannot save PSD with zero layers");
    ensure!(
        doc.layers.len() <= MAX_PSD_LAYERS,
        "document has too many layers for PSD ({})",
        doc.layers.len()
    );

    // Prepare encoded per-layer records and channel blobs.
    struct EncodedLayer {
        top: i32,
        left: i32,
        bottom: i32,
        right: i32,
        channel_ids: [i16; 4],
        channel_blobs: [Vec<u8>; 4],
        blend: BlendMode,
        opacity: u8,
        flags: u8,
        name: String,
        alpha_lock: bool,
        locked: bool,
    }

    let mut encoded_layers = Vec::with_capacity(doc.layers.len());
    for layer in &doc.layers {
        let bbox = crate::tools::layer_content_bbox(layer);
        let (top, left, bottom, right, channel_blobs) = if let Some((x0, y0, rw, rh)) = bbox {
            let x0 = x0 as u32;
            let y0 = y0 as u32;
            let lw = rw as usize;
            let lh = rh as usize;
            let mut straight = vec![0u8; lw * lh * 4];
            let layer_stride = layer.width as usize * 4;
            for row in 0..lh {
                let src_off = (y0 as usize + row) * layer_stride + x0 as usize * 4;
                let dst_off = row * lw * 4;
                layer
                    .pixels
                    .read_into(src_off, &mut straight[dst_off..dst_off + lw * 4]);
            }
            unpremultiply_rows_in_place(&mut straight, lw * 4);
            let mut ch_a = vec![0u8; lw * lh];
            let mut ch_r = vec![0u8; lw * lh];
            let mut ch_g = vec![0u8; lw * lh];
            let mut ch_b = vec![0u8; lw * lh];
            for i in 0..(lw * lh) {
                let off = i * 4;
                ch_r[i] = straight[off];
                ch_g[i] = straight[off + 1];
                ch_b[i] = straight[off + 2];
                ch_a[i] = straight[off + 3];
            }
            (
                y0 as i32,
                x0 as i32,
                y0 as i32 + rh,
                x0 as i32 + rw,
                [
                    encode_channel_blob(&ch_a, lw, lh),
                    encode_channel_blob(&ch_r, lw, lh),
                    encode_channel_blob(&ch_g, lw, lh),
                    encode_channel_blob(&ch_b, lw, lh),
                ],
            )
        } else {
            let empty = vec![0u8, 0u8]; // Raw compression, 0 bytes
            (0, 0, 0, 0, [empty.clone(), empty.clone(), empty.clone(), empty])
        };

        let opacity = (layer.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        let mut flags = 0u8;
        if layer.alpha_lock {
            flags |= 0x01;
        }
        if !layer.visible {
            flags |= 0x02;
        }
        encoded_layers.push(EncodedLayer {
            top,
            left,
            bottom,
            right,
            channel_ids: [-1, 0, 1, 2],
            channel_blobs,
            blend: layer.blend,
            opacity,
            flags,
            name: layer.name.clone(),
            alpha_lock: layer.alpha_lock,
            locked: layer.locked,
        });
    }

    // Build Layer Info section into a buffer so we have exact lengths.
    let mut layer_info = Vec::new();
    // Negative layer count tells Photoshop/Krita/GIMP that channel 4 of merged image is alpha.
    let neg_count = -(encoded_layers.len() as i16);
    layer_info.extend_from_slice(&neg_count.to_be_bytes());

    for l in &encoded_layers {
        layer_info.extend_from_slice(&l.top.to_be_bytes());
        layer_info.extend_from_slice(&l.left.to_be_bytes());
        layer_info.extend_from_slice(&l.bottom.to_be_bytes());
        layer_info.extend_from_slice(&l.right.to_be_bytes());
        layer_info.extend_from_slice(&4u16.to_be_bytes());
        for (cid, blob) in l.channel_ids.iter().zip(l.channel_blobs.iter()) {
            layer_info.extend_from_slice(&cid.to_be_bytes());
            let blen = u32::try_from(blob.len()).context("PSD channel exceeds 4 GiB")?;
            layer_info.extend_from_slice(&blen.to_be_bytes());
        }
        layer_info.extend_from_slice(b"8BIM");
        layer_info.extend_from_slice(&l.blend.psd_key());
        layer_info.push(l.opacity);
        layer_info.push(0); // clipping: base
        layer_info.push(l.flags);
        layer_info.push(0); // filler

        // Extra data field
        let mut extra = Vec::new();
        extra.extend_from_slice(&0u32.to_be_bytes()); // Layer mask data len = 0
        extra.extend_from_slice(&0u32.to_be_bytes()); // Layer blending ranges len = 0

        // Pascal name (ASCII fallback, padded to multiple of 4 bytes)
        let ascii_name: Vec<u8> = l
            .name
            .chars()
            .take(255)
            .map(|c| if c.is_ascii() && c != '\0' { c as u8 } else { b'?' })
            .collect();
        let name_start = extra.len();
        extra.push(ascii_name.len() as u8);
        extra.extend_from_slice(&ascii_name);
        while (extra.len() - name_start) % 4 != 0 {
            extra.push(0);
        }

        // Additional Layer Information: `luni` (UTF-16BE Unicode name)
        let utf16: Vec<u16> = l.name.encode_utf16().collect();
        let mut luni = Vec::with_capacity(4 + utf16.len() * 2 + 2);
        luni.extend_from_slice(&(utf16.len() as u32).to_be_bytes());
        for unit in &utf16 {
            luni.extend_from_slice(&unit.to_be_bytes());
        }
        while luni.len() % 4 != 0 {
            luni.push(0);
        }
        extra.extend_from_slice(b"8BIMluni");
        extra.extend_from_slice(&(luni.len() as u32).to_be_bytes());
        extra.extend_from_slice(&luni);

        // Additional Layer Information: `lspf` (Layer protection flags)
        let mut pflags = 0u32;
        if l.alpha_lock {
            pflags |= 0x01;
        }
        if l.locked {
            pflags |= 0x8000_0007; // all lock bits
        }
        extra.extend_from_slice(b"8BIMlspf");
        extra.extend_from_slice(&4u32.to_be_bytes());
        extra.extend_from_slice(&pflags.to_be_bytes());

        layer_info.extend_from_slice(&(extra.len() as u32).to_be_bytes());
        layer_info.extend_from_slice(&extra);
    }

    for l in &encoded_layers {
        for blob in &l.channel_blobs {
            layer_info.extend_from_slice(blob);
        }
    }
    // PSD spec requires Layer Info length to be rounded to an even byte boundary.
    if layer_info.len() % 2 != 0 {
        layer_info.push(0);
    }

    let layer_info_len = u32::try_from(layer_info.len()).context("PSD layer info exceeds 4 GiB")?;
    let global_mask_len = 0u32;
    let layer_mask_section_len = layer_info_len
        .checked_add(8)
        .ok_or_else(|| anyhow!("PSD layer section exceeds 4 GiB"))?;

    // Section 1: File Header (26 bytes)
    w.write_all(b"8BPS")?;
    w.write_all(&1u16.to_be_bytes())?; // version 1
    w.write_all(&[0u8; 6])?; // reserved
    w.write_all(&4u16.to_be_bytes())?; // channels: RGBA
    w.write_all(&doc.height.to_be_bytes())?;
    w.write_all(&doc.width.to_be_bytes())?;
    w.write_all(&8u16.to_be_bytes())?; // depth: 8-bit
    w.write_all(&3u16.to_be_bytes())?; // color mode: RGB

    // Section 2: Color Mode Data (empty)
    w.write_all(&0u32.to_be_bytes())?;

    // Section 3: Image Resources (empty)
    w.write_all(&0u32.to_be_bytes())?;

    // Section 4: Layer and Mask Information
    w.write_all(&layer_mask_section_len.to_be_bytes())?;
    w.write_all(&layer_info_len.to_be_bytes())?;
    w.write_all(&layer_info)?;
    w.write_all(&global_mask_len.to_be_bytes())?;

    // Section 5: Merged Image Data (PackBits RLE planar RGBA)
    let mut merged = composite::composite_layers(doc.width, doc.height, &doc.layers);
    let doc_w = doc.width as usize;
    let doc_h = doc.height as usize;
    unpremultiply_rows_in_place(&mut merged, doc_w * 4);

    let mut row_scratch = vec![0u8; doc_w];
    let mut row_counts: Vec<u16> = Vec::with_capacity(4 * doc_h);
    let mut packed_data: Vec<u8> = Vec::new();
    let mut rle_ok = true;
    'outer: for ch in 0..4usize {
        for y in 0..doc_h {
            let row_off = y * doc_w * 4;
            for x in 0..doc_w {
                row_scratch[x] = merged[row_off + x * 4 + ch];
            }
            let start = packed_data.len();
            encode_packbits_row(&row_scratch, &mut packed_data);
            let row_len = packed_data.len() - start;
            if row_len > u16::MAX as usize {
                rle_ok = false;
                break 'outer;
            }
            row_counts.push(row_len as u16);
        }
    }

    if rle_ok {
        w.write_all(&1u16.to_be_bytes())?; // RLE compression
        for c in &row_counts {
            w.write_all(&c.to_be_bytes())?;
        }
        w.write_all(&packed_data)?;
    } else {
        w.write_all(&0u16.to_be_bytes())?; // Raw fallback
        for ch in 0..4usize {
            for y in 0..doc_h {
                let row_off = y * doc_w * 4;
                for x in 0..doc_w {
                    row_scratch[x] = merged[row_off + x * 4 + ch];
                }
                w.write_all(&row_scratch)?;
            }
        }
    }

    Ok(())
}

fn encode_channel_blob(plane: &[u8], w: usize, h: usize) -> Vec<u8> {
    let raw_len = 2 + plane.len();
    let mut rle_counts = Vec::with_capacity(h);
    let mut rle_body = Vec::new();
    let mut rle_ok = true;
    for y in 0..h {
        let row = &plane[y * w..(y + 1) * w];
        let start = rle_body.len();
        encode_packbits_row(row, &mut rle_body);
        let len = rle_body.len() - start;
        if len > u16::MAX as usize {
            rle_ok = false;
            break;
        }
        rle_counts.push(len as u16);
    }
    let rle_total = 2 + h * 2 + rle_body.len();
    if rle_ok && rle_total < raw_len {
        let mut out = Vec::with_capacity(rle_total);
        out.extend_from_slice(&1u16.to_be_bytes());
        for c in rle_counts {
            out.extend_from_slice(&c.to_be_bytes());
        }
        out.extend_from_slice(&rle_body);
        out
    } else {
        let mut out = Vec::with_capacity(raw_len);
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(plane);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;

    #[test]
    fn packbits_roundtrips_mixed_patterns() {
        let patterns: &[Vec<u8>] = &[
            vec![],
            vec![42],
            vec![7; 128],
            vec![7; 300],
            (0u8..=255).collect(),
            vec![1, 1, 2, 3, 3, 3, 3, 4, 5, 5, 6, 6, 6, 7],
        ];
        for src in patterns {
            let mut encoded = Vec::new();
            encode_packbits_row(src, &mut encoded);
            let mut decoded = vec![0u8; src.len()];
            decode_packbits_row(&encoded, &mut decoded).unwrap();
            assert_eq!(&decoded, src);
        }
    }

    #[test]
    fn psd_layered_roundtrip_preserves_pixels_metadata_unicode_and_locks() {
        let mut doc = Document::new_filled(48, 32, [20, 40, 80, 255]);
        doc.layers[0].name = "Background ★".to_string();
        doc.layers[0].locked = true;

        // Second layer with partial transparent content, blend mode, opacity, alpha lock.
        let mut top = Layer::new(48, 32, "Shading — 日本語 Layer Name That Is Quite Long");
        top.blend = BlendMode::Multiply;
        top.opacity = 0.6;
        top.visible = false;
        top.alpha_lock = true;
        for y in 6..22u32 {
            for x in 10..34u32 {
                let idx = top.idx(x, y);
                // Premultiplied semi-transparent red (a=128 -> r=100)
                top.pixels[idx..idx + 4].copy_from_slice(&[100, 20, 10, 128]);
            }
        }
        doc.layers.push(top);

        // Third completely empty layer.
        let mut empty = Layer::new(48, 32, "Empty Overlay");
        empty.blend = BlendMode::Add;
        doc.layers.push(empty);

        let mut bytes = Vec::new();
        encode_psd(&doc, &mut bytes).unwrap();

        let loaded = decode_psd_bytes(&bytes).unwrap();
        assert_eq!((loaded.width, loaded.height), (48, 32));
        assert_eq!(loaded.layers.len(), 3);

        assert_eq!(loaded.layers[0].name, "Background ★");
        assert!(loaded.layers[0].locked);
        assert!(loaded.layers[0].visible);
        assert_eq!(loaded.layers[0].pixel_premul(0, 0), [20, 40, 80, 255]);

        assert_eq!(
            loaded.layers[1].name,
            "Shading — 日本語 Layer Name That Is Quite Long"
        );
        assert_eq!(loaded.layers[1].blend, BlendMode::Multiply);
        assert!((loaded.layers[1].opacity - (153.0 / 255.0)).abs() < 1e-4);
        assert!(!loaded.layers[1].visible);
        assert!(loaded.layers[1].alpha_lock);
        assert!(!loaded.layers[1].locked);
        assert_eq!(loaded.layers[1].pixel_premul(0, 0), [0, 0, 0, 0]);
        let px = loaded.layers[1].pixel_premul(15, 12);
        assert_eq!(px[3], 128);
        assert!((px[0] as i32 - 100).abs() <= 1);

        assert_eq!(loaded.layers[2].name, "Empty Overlay");
        assert_eq!(loaded.layers[2].blend, BlendMode::Add);
        assert_eq!(loaded.layers[2].pixel_premul(10, 10), [0, 0, 0, 0]);
    }

    #[test]
    fn psd_decodes_flattened_section5_and_zip_predicted_and_16bit_and_cmyk() {
        // 1. Flattened RGB PSD with ZIP + horizontal prediction in Section 5.
        let (w, h) = (4u32, 2u32);
        let mut raw = Vec::new();
        let planes = [
            vec![10u8, 20, 40, 80, 5, 15, 35, 75],   // R
            vec![100u8, 110, 120, 130, 50, 60, 70, 80], // G
            vec![200u8, 190, 180, 170, 10, 20, 30, 40], // B
        ];
        for p in &planes {
            for row in p.chunks_exact(w as usize) {
                raw.push(row[0]);
                for i in 1..row.len() {
                    raw.push(row[i].wrapping_sub(row[i - 1]));
                }
            }
        }
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&raw).unwrap();
        let compressed = enc.finish().unwrap();

        let mut psd = Vec::new();
        psd.extend_from_slice(b"8BPS");
        psd.extend_from_slice(&1u16.to_be_bytes());
        psd.extend_from_slice(&[0u8; 6]);
        psd.extend_from_slice(&3u16.to_be_bytes()); // RGB
        psd.extend_from_slice(&h.to_be_bytes());
        psd.extend_from_slice(&w.to_be_bytes());
        psd.extend_from_slice(&8u16.to_be_bytes());
        psd.extend_from_slice(&3u16.to_be_bytes()); // RGB mode
        psd.extend_from_slice(&0u32.to_be_bytes()); // color mode data
        psd.extend_from_slice(&0u32.to_be_bytes()); // resources
        psd.extend_from_slice(&0u32.to_be_bytes()); // no layers
        psd.extend_from_slice(&3u16.to_be_bytes()); // ZIP + prediction
        psd.extend_from_slice(&compressed);

        let doc = decode_psd_bytes(&psd).unwrap();
        assert_eq!(doc.layers.len(), 1);
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [10, 100, 200, 255]);
        assert_eq!(doc.layers[0].pixel_premul(3, 1), [75, 80, 40, 255]);

        // 2. 16-bit Grayscale flattened PSD.
        let mut gray16 = Vec::new();
        gray16.extend_from_slice(b"8BPS");
        gray16.extend_from_slice(&1u16.to_be_bytes());
        gray16.extend_from_slice(&[0u8; 6]);
        gray16.extend_from_slice(&1u16.to_be_bytes());
        gray16.extend_from_slice(&1u32.to_be_bytes());
        gray16.extend_from_slice(&2u32.to_be_bytes());
        gray16.extend_from_slice(&16u16.to_be_bytes());
        gray16.extend_from_slice(&1u16.to_be_bytes()); // Grayscale
        gray16.extend_from_slice(&0u32.to_be_bytes());
        gray16.extend_from_slice(&0u32.to_be_bytes());
        gray16.extend_from_slice(&0u32.to_be_bytes());
        gray16.extend_from_slice(&0u16.to_be_bytes()); // Raw
        gray16.extend_from_slice(&0x8000u16.to_be_bytes());
        gray16.extend_from_slice(&0xFF00u16.to_be_bytes());
        let gdoc = decode_psd_bytes(&gray16).unwrap();
        assert_eq!(gdoc.layers[0].pixel_premul(0, 0), [0x80, 0x80, 0x80, 255]);
        assert_eq!(gdoc.layers[0].pixel_premul(1, 0), [0xFF, 0xFF, 0xFF, 255]);

        // 3. Rejects invalid / PSB / truncated inputs cleanly without panicking.
        assert!(decode_psd_bytes(b"NOT_PSD").is_err());
        let mut psb = psd.clone();
        psb[5] = 2; // version = 2 (PSB)
        assert!(decode_psd_bytes(&psb).is_err());
        assert!(decode_psd_bytes(&psd[..18]).is_err());
    }

    #[test]
    fn psd_all_blend_modes_disk_roundtrip_and_section5_composite_parity() {
        let mut doc = Document::new_filled(16, 16, [30, 60, 90, 255]);
        for (i, mode) in BlendMode::ALL.into_iter().enumerate() {
            assert_eq!(BlendMode::from_psd_key(mode.psd_key()), mode);
            if i == 0 {
                doc.layers[0].blend = mode;
            } else {
                let mut l = Layer::new(16, 16, format!("Mode {i}"));
                l.blend = mode;
                let idx = l.idx(i as u32, i as u32);
                l.pixels[idx..idx + 4].copy_from_slice(&[200, 100, 50, 255]);
                doc.layers.push(l);
            }
        }

        let dir = std::env::temp_dir().join(format!("wooly_psd_rt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.psd");

        doc.save_psd(&path).unwrap();
        let loaded = Document::load_psd(&path).unwrap();
        assert_eq!(loaded.layers.len(), BlendMode::ALL.len());
        for (i, mode) in BlendMode::ALL.into_iter().enumerate() {
            assert_eq!(loaded.layers[i].blend, mode);
        }

        // Verify Section 5 merged image data matches Document composite when Section 4 is stripped.
        let bytes = std::fs::read(&path).unwrap();
        let layer_mask_len = u32::from_be_bytes(bytes[34..38].try_into().unwrap()) as usize;
        let sec5_offset = 38 + layer_mask_len;
        let mut stripped = Vec::new();
        stripped.extend_from_slice(&bytes[..34]);
        stripped.extend_from_slice(&0u32.to_be_bytes());
        stripped.extend_from_slice(&bytes[sec5_offset..]);
        let flat = decode_psd_bytes(&stripped).unwrap();
        let expected_comp = composite::composite_layers(doc.width, doc.height, &doc.layers);
        let mut flat_dense = vec![0u8; 16 * 16 * 4];
        flat.layers[0].pixels.read_into(0, &mut flat_dense);
        assert_eq!(flat_dense, expected_comp);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn psd_decodes_cmyk_indexed_negative_offset_layer_mask_and_skips_folders() {
        // 1. Indexed 2x1 PSD (palette index 1 -> [250, 120, 30])
        let mut pal = vec![0u8; 768];
        pal[1] = 250; // R
        pal[256 + 1] = 120; // G
        pal[512 + 1] = 30; // B
        let mut idx_psd = Vec::new();
        idx_psd.extend_from_slice(b"8BPS");
        idx_psd.extend_from_slice(&1u16.to_be_bytes());
        idx_psd.extend_from_slice(&[0u8; 6]);
        idx_psd.extend_from_slice(&1u16.to_be_bytes()); // 1 channel
        idx_psd.extend_from_slice(&1u32.to_be_bytes()); // h=1
        idx_psd.extend_from_slice(&2u32.to_be_bytes()); // w=2
        idx_psd.extend_from_slice(&8u16.to_be_bytes());
        idx_psd.extend_from_slice(&2u16.to_be_bytes()); // Indexed
        idx_psd.extend_from_slice(&768u32.to_be_bytes());
        idx_psd.extend_from_slice(&pal);
        idx_psd.extend_from_slice(&0u32.to_be_bytes()); // resources
        idx_psd.extend_from_slice(&0u32.to_be_bytes()); // layers
        idx_psd.extend_from_slice(&0u16.to_be_bytes()); // Raw
        idx_psd.extend_from_slice(&[0u8, 1u8]);
        let idoc = decode_psd_bytes(&idx_psd).unwrap();
        assert_eq!(idoc.layers[0].pixel_premul(0, 0), [0, 0, 0, 255]);
        assert_eq!(idoc.layers[0].pixel_premul(1, 0), [250, 120, 30, 255]);

        // 2. CMYK 1x1 PSD: C=255, M=0, Y=0, K=255 -> R=255, G=0, B=0
        let mut cmyk_psd = Vec::new();
        cmyk_psd.extend_from_slice(b"8BPS");
        cmyk_psd.extend_from_slice(&1u16.to_be_bytes());
        cmyk_psd.extend_from_slice(&[0u8; 6]);
        cmyk_psd.extend_from_slice(&4u16.to_be_bytes());
        cmyk_psd.extend_from_slice(&1u32.to_be_bytes());
        cmyk_psd.extend_from_slice(&1u32.to_be_bytes());
        cmyk_psd.extend_from_slice(&8u16.to_be_bytes());
        cmyk_psd.extend_from_slice(&4u16.to_be_bytes()); // CMYK
        cmyk_psd.extend_from_slice(&0u32.to_be_bytes());
        cmyk_psd.extend_from_slice(&0u32.to_be_bytes());
        cmyk_psd.extend_from_slice(&0u32.to_be_bytes());
        cmyk_psd.extend_from_slice(&0u16.to_be_bytes()); // Raw
        cmyk_psd.extend_from_slice(&[255u8, 0, 0, 255]);
        let cdoc = decode_psd_bytes(&cmyk_psd).unwrap();
        assert_eq!(cdoc.layers[0].pixel_premul(0, 0), [255, 0, 0, 255]);

        // 3. Layered PSD with a folder section divider (`lsct` type 1), negative layer offset,
        //    and a user layer mask (`-2`) that hides pixel (0,0) and keeps pixel (1,0).
        let mut layer_info = Vec::new();
        layer_info.extend_from_slice(&2i16.to_be_bytes()); // 2 records: 1 folder + 1 real layer

        // Record 0: folder divider (0x0, 0 channels, `lsct` type 1)
        layer_info.extend_from_slice(&[0u8; 16]); // bounds 0,0,0,0
        layer_info.extend_from_slice(&0u16.to_be_bytes());
        layer_info.extend_from_slice(b"8BIMnorm");
        layer_info.extend_from_slice(&[255u8, 0, 0, 0]);
        let mut folder_extra = Vec::new();
        folder_extra.extend_from_slice(&0u32.to_be_bytes()); // mask
        folder_extra.extend_from_slice(&0u32.to_be_bytes()); // ranges
        folder_extra.extend_from_slice(&[3u8, b'G', b'r', b'p']); // pascal name len 3 -> 4 bytes
        folder_extra.extend_from_slice(b"8BIMlsct");
        folder_extra.extend_from_slice(&4u32.to_be_bytes());
        folder_extra.extend_from_slice(&1u32.to_be_bytes()); // open folder
        layer_info.extend_from_slice(&(folder_extra.len() as u32).to_be_bytes());
        layer_info.extend_from_slice(&folder_extra);

        // Record 1: real layer at (-1, 0)..(3, 1) -> 4x1, channels R/G/B + mask(-2) at (1,0)..(2,1)
        layer_info.extend_from_slice(&0i32.to_be_bytes()); // top
        layer_info.extend_from_slice(&(-1i32).to_be_bytes()); // left
        layer_info.extend_from_slice(&1i32.to_be_bytes()); // bottom
        layer_info.extend_from_slice(&3i32.to_be_bytes()); // right
        layer_info.extend_from_slice(&4u16.to_be_bytes()); // R, G, B, -2
        for (cid, clen) in [(0i16, 6u32), (1, 6), (2, 6), (-2, 3)] {
            layer_info.extend_from_slice(&cid.to_be_bytes());
            layer_info.extend_from_slice(&clen.to_be_bytes());
        }
        layer_info.extend_from_slice(b"8BIMnorm");
        layer_info.extend_from_slice(&[255u8, 0, 0, 0]);
        let mut real_extra = Vec::new();
        // Mask metadata (20 bytes): rect (1,0)..(2,1), default_color=0 (hidden outside), flags=0
        real_extra.extend_from_slice(&20u32.to_be_bytes());
        real_extra.extend_from_slice(&0i32.to_be_bytes()); // m_top
        real_extra.extend_from_slice(&1i32.to_be_bytes()); // m_left
        real_extra.extend_from_slice(&1i32.to_be_bytes()); // m_bottom
        real_extra.extend_from_slice(&2i32.to_be_bytes()); // m_right
        real_extra.push(0); // default_color = 0
        real_extra.push(0); // flags = enabled, not inverted
        real_extra.extend_from_slice(&0u16.to_be_bytes()); // pad
        real_extra.extend_from_slice(&0u32.to_be_bytes()); // ranges
        real_extra.extend_from_slice(&[3u8, b'M', b's', b'k']); // pascal name
        layer_info.extend_from_slice(&(real_extra.len() as u32).to_be_bytes());
        layer_info.extend_from_slice(&real_extra);

        // Channel payloads for Record 1: R=200, G=100, B=50 (4 bytes each), mask=255 (1 byte)
        layer_info.extend_from_slice(&0u16.to_be_bytes());
        layer_info.extend_from_slice(&[200u8; 4]);
        layer_info.extend_from_slice(&0u16.to_be_bytes());
        layer_info.extend_from_slice(&[100u8; 4]);
        layer_info.extend_from_slice(&0u16.to_be_bytes());
        layer_info.extend_from_slice(&[50u8; 4]);
        layer_info.extend_from_slice(&0u16.to_be_bytes());
        layer_info.push(255u8);
        if layer_info.len() % 2 != 0 {
            layer_info.push(0);
        }

        let mut masked_psd = Vec::new();
        masked_psd.extend_from_slice(b"8BPS");
        masked_psd.extend_from_slice(&1u16.to_be_bytes());
        masked_psd.extend_from_slice(&[0u8; 6]);
        masked_psd.extend_from_slice(&3u16.to_be_bytes());
        masked_psd.extend_from_slice(&1u32.to_be_bytes()); // h=1
        masked_psd.extend_from_slice(&2u32.to_be_bytes()); // w=2
        masked_psd.extend_from_slice(&8u16.to_be_bytes());
        masked_psd.extend_from_slice(&3u16.to_be_bytes()); // RGB
        masked_psd.extend_from_slice(&0u32.to_be_bytes());
        masked_psd.extend_from_slice(&0u32.to_be_bytes());
        masked_psd.extend_from_slice(&((layer_info.len() + 8) as u32).to_be_bytes());
        masked_psd.extend_from_slice(&(layer_info.len() as u32).to_be_bytes());
        masked_psd.extend_from_slice(&layer_info);
        masked_psd.extend_from_slice(&0u32.to_be_bytes()); // global mask
        // Minimal section 5
        masked_psd.extend_from_slice(&0u16.to_be_bytes());
        masked_psd.extend_from_slice(&[0u8; 6]);

        let mdoc = decode_psd_bytes(&masked_psd).unwrap();
        assert_eq!(mdoc.layers.len(), 1, "folder divider must be skipped");
        assert_eq!(mdoc.layers[0].name, "Msk");
        assert_eq!(mdoc.layers[0].pixel_premul(0, 0), [0, 0, 0, 0]);
        assert_eq!(mdoc.layers[0].pixel_premul(1, 0), [200, 100, 50, 255]);
    }
}
