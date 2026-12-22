use crate::document::composite::div255;
use crate::document::Layer;
use crate::selection::Selection;
use crate::tools::DirtyRect;
use ab_glyph::{point, Font, FontVec, OutlinedGlyph, PxScale, ScaleFont};
use fontdb::{Database, Family, Query, Stretch, Style, Weight};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

const BUILTIN_SANS: &str = "Adwaita Sans";
const BUILTIN_MONO: &str = "Adwaita Mono";
const FONT_SANS: &[u8] = include_bytes!("../assets/fonts/AdwaitaSans-Regular.ttf");
const FONT_MONO: &[u8] = include_bytes!("../assets/fonts/AdwaitaMono-Regular.ttf");
const MAX_TEXT_DIM: i32 = 8192;
const MAX_TEXT_PIXELS: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextRasterError {
    Empty,
    InvalidSize,
    TransparentColor,
    TooLarge,
    NoInk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextStampError {
    Raster(TextRasterError),
    OutsideCanvas,
}

impl From<TextRasterError> for TextStampError {
    fn from(err: TextRasterError) -> Self {
        Self::Raster(err)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextStyle {
    pub font_name: String,
    pub size_px: f32,
    pub bold: bool,
    pub anti_alias: bool,
    pub align: TextAlign,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            font_name: BUILTIN_SANS.to_string(),
            size_px: 24.0,
            bold: false,
            anti_alias: true,
            align: TextAlign::Left,
        }
    }
}

struct FontStore {
    db: Database,
    names: Vec<String>,
    fonts: Mutex<HashMap<(String, bool), LoadedFont>>,
}

#[derive(Clone)]
struct LoadedFont {
    font: Arc<FontVec>,
    native_bold: bool,
}

fn font_store() -> &'static FontStore {
    static STORE: OnceLock<FontStore> = OnceLock::new();
    STORE.get_or_init(|| {
        let mut db = Database::new();
        db.load_system_fonts();
        let mut names = vec![BUILTIN_SANS.to_string(), BUILTIN_MONO.to_string()];
        let mut extras: Vec<String> = db
            .faces()
            .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
            .filter(|name| name != BUILTIN_SANS && name != BUILTIN_MONO)
            .collect();
        extras.sort();
        extras.dedup();
        names.extend(extras);
        FontStore {
            db,
            names,
            fonts: Mutex::new(HashMap::new()),
        }
    })
}

pub fn available_font_names() -> &'static [String] {
    &font_store().names
}

fn builtin_bytes(name: &str) -> Option<&'static [u8]> {
    match name {
        BUILTIN_SANS => Some(FONT_SANS),
        BUILTIN_MONO => Some(FONT_MONO),
        _ => None,
    }
}

fn load_system_face(name: &str, bold: bool) -> Option<(Arc<[u8]>, u32, bool)> {
    let store = font_store();
    let families = [Family::Name(name)];
    let query = Query {
        families: &families,
        weight: if bold { Weight::BOLD } else { Weight::NORMAL },
        stretch: Stretch::Normal,
        style: Style::Normal,
    };
    let id = store.db.query(&query)?;
    let face = store.db.face(id)?;
    let native_bold = face.weight.0 >= Weight::BOLD.0;
    let index = face.index;
    let bytes = store.db.with_face_data(id, |data, _| Arc::<[u8]>::from(data))?;
    Some((bytes, index, native_bold))
}

fn load_font(name: &str, bold: bool) -> LoadedFont {
    let store = font_store();
    let key = (name.to_string(), bold);
    if let Some(cached) = store.fonts.lock().unwrap().get(&key) {
        return cached.clone();
    }

    let loaded = (|| {
        if let Some(bytes) = builtin_bytes(name) {
            let font = FontVec::try_from_vec(bytes.to_vec()).ok()?;
            return Some(LoadedFont {
                font: Arc::new(font),
                native_bold: false,
            });
        }
        if let Some((bytes, index, native_bold)) = load_system_face(name, bold) {
            let font = FontVec::try_from_vec_and_index(bytes.to_vec(), index).ok()?;
            return Some(LoadedFont {
                font: Arc::new(font),
                native_bold,
            });
        }
        None
    })()
    .unwrap_or_else(|| {
        let font = FontVec::try_from_vec(FONT_SANS.to_vec()).expect("built-in Adwaita Sans");
        LoadedFont {
            font: Arc::new(font),
            native_bold: false,
        }
    });

    store.fonts.lock().unwrap().insert(key, loaded.clone());
    loaded
}

fn coverage_u8(coverage: f32, anti_alias: bool) -> u8 {
    if anti_alias {
        (coverage.clamp(0.0, 1.0) * 255.0).round() as u8
    } else if coverage >= 0.5 {
        255
    } else {
        0
    }
}

fn stamp_coverage(buf: &mut [u8], width: i32, height: i32, x: i32, y: i32, cov: u8) {
    if cov == 0 || x < 0 || y < 0 || x >= width || y >= height {
        return;
    }
    let i = (y * width + x) as usize;
    buf[i] = buf[i].max(cov);
}

fn line_width(font: &FontVec, size: f32, line: &str) -> f32 {
    let scaled = font.as_scaled(PxScale::from(size));
    let mut width = 0.0;
    let mut prev = None;
    for c in line.chars() {
        let id = scaled.glyph_id(c);
        if let Some(prev_id) = prev {
            width += scaled.kern(prev_id, id);
        }
        width += scaled.h_advance(id);
        prev = Some(id);
    }
    width
}

fn is_blank(text: &str) -> bool {
    text.chars().all(char::is_whitespace)
}

pub fn rasterize_text_to_premul_checked(
    text: &str,
    style: &TextStyle,
    color: [u8; 4],
) -> Result<(i32, i32, Vec<u8>), TextRasterError> {
    if is_blank(text) {
        return Err(TextRasterError::Empty);
    }
    if !style.size_px.is_finite() || style.size_px <= 0.0 {
        return Err(TextRasterError::InvalidSize);
    }
    if color[3] == 0 {
        return Err(TextRasterError::TransparentColor);
    }

    let loaded = load_font(&style.font_name, style.bold);
    let font = loaded.font.as_ref();
    let size = style.size_px;
    let scaled = font.as_scaled(PxScale::from(size));
    let ascent = scaled.ascent();
    let descent = scaled.descent();
    let line_gap = scaled.line_gap();
    let line_height = (ascent - descent + line_gap).max(size);

    let lines: Vec<&str> = text.split('\n').collect();
    let mut max_line_w = 0.0f32;
    let widths: Vec<f32> = lines
        .iter()
        .map(|line| {
            let w = line_width(font, size, line);
            max_line_w = max_line_w.max(w);
            w
        })
        .collect();

    let synthetic_bold = style.bold && !loaded.native_bold;
    let bold_shift = if synthetic_bold { 1 } else { 0 };

    // First pass: lay out every glyph and take the union of its ink bounds so
    // overhanging glyphs, accents, and combining marks are never clipped.
    let mut outlined_lines: Vec<Vec<OutlinedGlyph>> = Vec::with_capacity(lines.len());
    let mut ink_min_x = i32::MAX;
    let mut ink_min_y = i32::MAX;
    let mut ink_max_x = i32::MIN;
    let mut ink_max_y = i32::MIN;
    for (line_i, line) in lines.iter().enumerate() {
        let line_w = widths[line_i];
        let origin_x = match style.align {
            TextAlign::Left => 0.0,
            TextAlign::Center => (max_line_w - line_w) * 0.5,
            TextAlign::Right => max_line_w - line_w,
        };
        let baseline = ascent + line_i as f32 * line_height;
        let mut caret = origin_x;
        let mut prev = None;
        let mut glyphs = Vec::new();
        for c in line.chars() {
            let id = scaled.glyph_id(c);
            if let Some(prev_id) = prev {
                caret += scaled.kern(prev_id, id);
            }
            let glyph = id.with_scale_and_position(PxScale::from(size), point(caret, baseline));
            if let Some(outlined) = font.outline_glyph(glyph) {
                let bounds = outlined.px_bounds();
                let w = bounds.width() as i32;
                let h = bounds.height() as i32;
                if w > 0 && h > 0 {
                    let x0 = bounds.min.x.floor() as i32;
                    let y0 = bounds.min.y.floor() as i32;
                    ink_min_x = ink_min_x.min(x0);
                    ink_min_y = ink_min_y.min(y0);
                    ink_max_x = ink_max_x.max(x0 + w - 1 + bold_shift);
                    ink_max_y = ink_max_y.max(y0 + h - 1);
                }
                glyphs.push(outlined);
            }
            caret += scaled.h_advance(id);
            prev = Some(id);
        }
        outlined_lines.push(glyphs);
    }
    if ink_max_x < ink_min_x || ink_max_y < ink_min_y {
        return Err(TextRasterError::NoInk);
    }
    let width = ink_max_x - ink_min_x + 1;
    let height = ink_max_y - ink_min_y + 1;
    if width > MAX_TEXT_DIM || height > MAX_TEXT_DIM {
        return Err(TextRasterError::TooLarge);
    }
    let total_pixels = (width as u64).saturating_mul(height as u64);
    if total_pixels > MAX_TEXT_PIXELS {
        return Err(TextRasterError::TooLarge);
    }

    let mut coverage = vec![0u8; total_pixels as usize];
    for glyphs in &outlined_lines {
        for outlined in glyphs {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, cov| {
                let cov_u8 = coverage_u8(cov, style.anti_alias);
                let x = bounds.min.x.floor() as i32 + gx as i32 - ink_min_x;
                let y = bounds.min.y.floor() as i32 + gy as i32 - ink_min_y;
                stamp_coverage(&mut coverage, width, height, x, y, cov_u8);
                if synthetic_bold {
                    stamp_coverage(&mut coverage, width, height, x + 1, y, cov_u8);
                }
            });
        }
    }

    if coverage.iter().all(|&c| c == 0) {
        return Err(TextRasterError::NoInk);
    }

    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = -1;
    let mut max_y = -1;
    for y in 0..height {
        for x in 0..width {
            if coverage[(y * width + x) as usize] != 0 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if max_x < min_x {
        return Err(TextRasterError::NoInk);
    }

    let out_w = max_x - min_x + 1;
    let out_h = max_y - min_y + 1;
    let mut pixels = vec![0u8; (out_w * out_h * 4) as usize];
    for y in 0..out_h {
        for x in 0..out_w {
            let cov = coverage[((y + min_y) * width + (x + min_x)) as usize] as u32;
            if cov == 0 {
                continue;
            }
            let a = div255(cov * color[3] as u32) as u8;
            if a == 0 {
                continue;
            }
            let i = ((y * out_w + x) * 4) as usize;
            pixels[i] = div255(color[0] as u32 * a as u32) as u8;
            pixels[i + 1] = div255(color[1] as u32 * a as u32) as u8;
            pixels[i + 2] = div255(color[2] as u32 * a as u32) as u8;
            pixels[i + 3] = a;
        }
    }
    Ok((out_w, out_h, pixels))
}

pub fn rasterize_text_to_premul(
    text: &str,
    style: &TextStyle,
    color: [u8; 4],
) -> Option<(i32, i32, Vec<u8>)> {
    rasterize_text_to_premul_checked(text, style, color).ok()
}

fn blend_premul(dst: &mut [u8], src: [u8; 4]) {
    let sa = src[3] as u32;
    if sa == 0 {
        return;
    }
    if sa == 255 {
        dst.copy_from_slice(&src);
        return;
    }
    let inv = 255 - sa;
    dst[0] = (src[0] as u32 + div255(dst[0] as u32 * inv)).min(255) as u8;
    dst[1] = (src[1] as u32 + div255(dst[1] as u32 * inv)).min(255) as u8;
    dst[2] = (src[2] as u32 + div255(dst[2] as u32 * inv)).min(255) as u8;
    dst[3] = (sa + div255(dst[3] as u32 * inv)).min(255) as u8;
}

fn unpremul(p: [u8; 4]) -> [u8; 4] {
    let a = p[3];
    if a == 0 {
        [0, 0, 0, 0]
    } else if a == 255 {
        p
    } else {
        [
            ((p[0] as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8,
            ((p[1] as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8,
            ((p[2] as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8,
            a,
        ]
    }
}

fn blend_alpha_lock(dst: &mut [u8], src: [u8; 4]) {
    if dst[3] == 0 || src[3] == 0 {
        return;
    }
    let straight = unpremul([dst[0], dst[1], dst[2], dst[3]]);
    let src_s = unpremul(src);
    let sa = src[3] as u32;
    let inv = 255 - sa;
    let r = div255(src_s[0] as u32 * sa + straight[0] as u32 * inv) as u8;
    let g = div255(src_s[1] as u32 * sa + straight[1] as u32 * inv) as u8;
    let b = div255(src_s[2] as u32 * sa + straight[2] as u32 * inv) as u8;
    let a = dst[3] as u32;
    dst[0] = div255(r as u32 * a) as u8;
    dst[1] = div255(g as u32 * a) as u8;
    dst[2] = div255(b as u32 * a) as u8;
}

#[allow(clippy::too_many_arguments)]
pub fn stamp_text_onto_layer_checked(
    layer: &mut Layer,
    x: i32,
    y: i32,
    text: &str,
    style: &TextStyle,
    color: [u8; 4],
    clip: Option<&Selection>,
    alpha_lock: bool,
) -> Result<DirtyRect, TextStampError> {
    let (rw, rh, data) = rasterize_text_to_premul_checked(text, style, color)?;
    let mut min_x = layer.width as i32;
    let mut min_y = layer.height as i32;
    let mut max_x = -1;
    let mut max_y = -1;
    let lw = layer.width as i32;
    let lh = layer.height as i32;
    for row in 0..rh {
        let dy = y + row;
        if dy < 0 || dy >= lh {
            continue;
        }
        let col_start = (-x).max(0);
        let col_end = (lw - x).min(rw);
        if col_end <= col_start {
            continue;
        }
        let spans: Vec<(i32, i32)> = match clip {
            None => vec![(col_start, col_end)],
            Some(Selection::Rect(sx, sy, sw, sh)) => {
                if dy < *sy || dy >= sy.saturating_add(*sh) {
                    Vec::new()
                } else {
                    let a = col_start.max(*sx - x);
                    let b = col_end.min(sx.saturating_add(*sw) - x);
                    if a < b {
                        vec![(a, b)]
                    } else {
                        Vec::new()
                    }
                }
            }
            Some(Selection::Region {
                width,
                height,
                mask,
                ..
            }) => {
                if !mask.matches_size(*width as usize, *height as usize) {
                    Vec::new()
                } else {
                    let dx0 = (x + col_start).max(0) as usize;
                    let dx1 = (x + col_end).max(0) as usize;
                    mask.spans(dy as usize, dx0, dx1)
                        .map(|(a, b, _)| (a as i32 - x, b as i32 - x))
                        .collect()
                }
            }
        };
        for (a, b) in spans {
            let a = a.max(col_start);
            let b = b.min(col_end);
            if a >= b {
                continue;
            }
            let mut first = None;
            let mut last = None;
            for col in a..b {
                let si = ((row * rw + col) * 4) as usize;
                if data[si + 3] != 0 {
                    first.get_or_insert(col);
                    last = Some(col);
                }
            }
            let (Some(first), Some(last)) = (first, last) else {
                continue;
            };
            let dx0 = x + first;
            let dx1 = x + last;
            let di = layer.idx(dx0 as u32, dy as u32);
            let range = di..di + (dx1 - dx0 + 1) as usize * 4;
            let base_si = ((row * rw + first) * 4) as usize;
            layer.pixels.edit(range, |at, dst| {
                let mut si = base_si + (at - di);
                for px in dst.as_chunks_mut::<4>().0.iter_mut() {
                    let src = [data[si], data[si + 1], data[si + 2], data[si + 3]];
                    si += 4;
                    if src[3] == 0 {
                        continue;
                    }
                    if alpha_lock {
                        blend_alpha_lock(px, src);
                    } else {
                        blend_premul(px, src);
                    }
                }
            });
            min_x = min_x.min(dx0);
            min_y = min_y.min(dy);
            max_x = max_x.max(dx1);
            max_y = max_y.max(dy);
        }
    }
    if max_x >= min_x {
        Ok((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
    } else {
        Err(TextStampError::OutsideCanvas)
    }
}

pub fn stamp_text_onto_layer(
    layer: &mut Layer,
    x: i32,
    y: i32,
    text: &str,
    style: &TextStyle,
    color: [u8; 4],
    clip: Option<&Selection>,
    alpha_lock: bool,
) -> Option<DirtyRect> {
    stamp_text_onto_layer_checked(layer, x, y, text, style, color, clip, alpha_lock).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Layer;

    fn ink_bbox(pixels: &[u8], w: i32, h: i32) -> (i32, i32, i32, i32) {
        let mut min_x = w;
        let mut min_y = h;
        let mut max_x = -1;
        let mut max_y = -1;
        for y in 0..h {
            for x in 0..w {
                if pixels[((y * w + x) * 4 + 3) as usize] != 0 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        (min_x, min_y, max_x, max_y)
    }

    fn ink_mass(pixels: &[u8]) -> u32 {
        pixels.chunks_exact(4).map(|px| px[3] as u32).sum()
    }

    #[test]
    fn available_fonts_start_with_builtins() {
        let names = available_font_names();
        assert!(names.len() >= 2);
        assert_eq!(names[0], "Adwaita Sans");
        assert_eq!(names[1], "Adwaita Mono");
        let mut rest = names[2..].to_vec();
        rest.sort();
        rest.dedup();
        assert_eq!(&names[2..], rest.as_slice());
    }

    #[test]
    fn rasterize_rejects_empty_whitespace_and_zero_size() {
        let style = TextStyle::default();
        assert!(rasterize_text_to_premul("", &style, [0, 0, 0, 255]).is_none());
        assert!(rasterize_text_to_premul("   \n\t", &style, [0, 0, 0, 255]).is_none());
        let mut tiny = style.clone();
        tiny.size_px = 0.0;
        assert!(rasterize_text_to_premul("A", &tiny, [0, 0, 0, 255]).is_none());
        assert!(rasterize_text_to_premul("A", &style, [0, 0, 0, 0]).is_none());
    }

    #[test]
    fn rasterize_premul_and_unknown_font_falls_back() {
        let mut style = TextStyle::default();
        style.font_name = "Definitely Missing Face 123".into();
        let (w, h, px) = rasterize_text_to_premul("Hi", &style, [255, 0, 0, 255]).unwrap();
        assert!(w > 0 && h > 0);
        assert_eq!(px.len(), (w * h * 4) as usize);
        let mut saw = false;
        for chunk in px.chunks_exact(4) {
            if chunk[3] == 255 {
                assert_eq!(&chunk[..3], &[255, 0, 0]);
                saw = true;
            } else if chunk[3] > 0 {
                assert!(chunk[0] <= chunk[3]);
                saw = true;
            }
        }
        assert!(saw);
    }

    #[test]
    fn rasterize_alignment_and_multiline() {
        let mut left = TextStyle::default();
        left.align = TextAlign::Left;
        let mut center = left.clone();
        center.align = TextAlign::Center;
        let mut right = left.clone();
        right.align = TextAlign::Right;
        let text = "I\nWWWW";
        let (lw, lh, lp) = rasterize_text_to_premul(text, &left, [0, 0, 0, 255]).unwrap();
        let (cw, ch, cp) = rasterize_text_to_premul(text, &center, [0, 0, 0, 255]).unwrap();
        let (rw, rh, rp) = rasterize_text_to_premul(text, &right, [0, 0, 0, 255]).unwrap();
        assert_eq!((lw, lh), (cw, ch));
        assert_eq!((lw, lh), (rw, rh));
        let (l0, _, _, _) = ink_bbox(&lp, lw, lh);
        let (c0, _, _, _) = ink_bbox(&cp, cw, ch);
        let (r0, _, _, _) = ink_bbox(&rp, rw, rh);
        assert!(l0 <= c0 && c0 <= r0);
        assert!(lh > left.size_px as i32);
    }

    #[test]
    fn rasterize_non_aa_is_binary_and_bold_is_heavier() {
        let mut aa = TextStyle::default();
        aa.size_px = 28.0;
        let mut no_aa = aa.clone();
        no_aa.anti_alias = false;
        let (_, _, aa_px) = rasterize_text_to_premul("Ag", &aa, [10, 20, 30, 255]).unwrap();
        let (_, _, bin_px) = rasterize_text_to_premul("Ag", &no_aa, [10, 20, 30, 255]).unwrap();
        assert!(aa_px.chunks_exact(4).any(|px| px[3] > 0 && px[3] < 255));
        assert!(bin_px.chunks_exact(4).all(|px| px[3] == 0 || px[3] == 255));

        let mut bold = aa.clone();
        bold.bold = true;
        let (_, _, bold_px) = rasterize_text_to_premul("Ag", &bold, [10, 20, 30, 255]).unwrap();
        assert!(ink_mass(&bold_px) > ink_mass(&aa_px));
    }

    #[test]
    fn stamp_text_respects_clip_and_alpha_lock() {
        let style = TextStyle::default();
        let mut layer = Layer::new(64, 32, "text");
        let clip = Selection::Rect(0, 0, 8, 32);
        let dirty = stamp_text_onto_layer(
            &mut layer,
            2,
            2,
            "Hello",
            &style,
            [0, 0, 255, 255],
            Some(&clip),
            false,
        )
        .unwrap();
        assert!(dirty.0 + dirty.2 <= 8);
        assert_eq!(layer.pixel_premul(20, 10)[3], 0);

        let mut locked = Layer::new(64, 32, "lock");
        stamp_text_onto_layer(
            &mut locked,
            2,
            2,
            "Hello",
            &style,
            [0, 255, 0, 255],
            None,
            true,
        );
        assert!(locked.pixels.iter().all(|&b| b == 0));

        for y in 0..32 {
            for x in 0..64 {
                let i = locked.idx(x, y);
                locked.pixels.edit(i..i + 4, |_, px| {
                    px.copy_from_slice(&[40, 40, 40, 128]);
                });
            }
        }
        stamp_text_onto_layer(
            &mut locked,
            2,
            2,
            "Hello",
            &style,
            [0, 255, 0, 255],
            None,
            true,
        )
        .unwrap();
        let mut changed = false;
        for y in 0..32 {
            for x in 0..64 {
                let p = locked.pixel_premul(x, y);
                assert_eq!(p[3], 128);
                if p[1] > 40 {
                    changed = true;
                }
            }
        }
        assert!(changed);
    }

    fn expected_glyph_mass(ch: char, size: f32) -> u32 {
        let loaded = load_font(BUILTIN_SANS, false);
        let font = loaded.font.as_ref();
        let scaled = font.as_scaled(PxScale::from(size));
        let ascent = scaled.ascent();
        let id = scaled.glyph_id(ch);
        let glyph = id.with_scale_and_position(PxScale::from(size), point(0.0, ascent));
        let Some(outlined) = font.outline_glyph(glyph) else {
            return 0;
        };
        let mut mass = 0u32;
        outlined.draw(|_, _, cov| {
            mass += coverage_u8(cov, true) as u32;
        });
        mass
    }

    #[test]
    fn rasterize_overhanging_glyphs_are_not_clipped() {
        let style = TextStyle {
            size_px: 24.0,
            ..TextStyle::default()
        };
        for ch in ['Ǻ', '⁄', '\u{0488}', 'Ǚ'] {
            let text = ch.to_string();
            let (w, h, px) = rasterize_text_to_premul(&text, &style, [0, 0, 0, 255])
                .unwrap_or_else(|| panic!("{ch:?} should rasterize"));
            assert!(w > 0 && h > 0);
            let expected = expected_glyph_mass(ch, style.size_px);
            assert!(expected > 0, "{ch:?} should have ink");
            assert_eq!(
                ink_mass(&px),
                expected,
                "{ch:?} ink mass differs (clipped glyph?)"
            );
        }
        let (_, h_a, _) = rasterize_text_to_premul("A", &style, [0, 0, 0, 255]).unwrap();
        let (_, h_mark, _) =
            rasterize_text_to_premul("A\u{0488}", &style, [0, 0, 0, 255]).unwrap();
        assert!(h_mark > h_a, "combining mark should extend the ink bounds");
    }

    #[test]
    fn rasterize_oversized_text_reports_too_large() {
        let style = TextStyle {
            size_px: 256.0,
            ..TextStyle::default()
        };
        let huge = "W".repeat(64);
        assert_eq!(
            rasterize_text_to_premul_checked(&huge, &style, [0, 0, 0, 255]),
            Err(TextRasterError::TooLarge)
        );
        assert!(rasterize_text_to_premul(&huge, &style, [0, 0, 0, 255]).is_none());
        assert_eq!(
            rasterize_text_to_premul_checked("", &style, [0, 0, 0, 255]),
            Err(TextRasterError::Empty)
        );
        assert_eq!(
            rasterize_text_to_premul_checked("A", &style, [0, 0, 0, 0]),
            Err(TextRasterError::TransparentColor)
        );
    }

    #[test]
    fn stamp_text_checked_reports_outside_canvas_and_respects_region_clip() {
        let style = TextStyle::default();
        let mut layer = Layer::new(32, 32, "text");
        assert_eq!(
            stamp_text_onto_layer_checked(
                &mut layer,
                100,
                100,
                "Hi",
                &style,
                [0, 0, 0, 255],
                None,
                false
            ),
            Err(TextStampError::OutsideCanvas)
        );
        let mut mask = crate::selection::RegionMask::new(32, 32);
        mask.insert(10, 4, 12, 1);
        let clip = Selection::Region {
            width: 32,
            height: 32,
            tight_bbox: mask.tight_bbox(),
            mask: mask.into(),
            outline_segments: Default::default(),
            seed_color: None,
        };
        let dirty = stamp_text_onto_layer(
            &mut layer,
            2,
            2,
            "Hello",
            &style,
            [0, 0, 255, 255],
            Some(&clip),
            false,
        )
        .unwrap();
        assert!(dirty.0 >= 4 && dirty.0 + dirty.2 <= 12);
        assert_eq!(layer.pixel_premul(2, 10)[3], 0);
        assert!(layer.pixel_premul(5, 10)[3] > 0);
    }

    #[test]
    fn stamp_text_across_tile_boundary_matches_per_pixel_reference() {
        let style = TextStyle::default();
        let text = "Tile boundary corruption";
        let color = [255, 200, 0, 255];
        let bg = [20, 40, 60, 128];
        let (rw, rh, data) = rasterize_text_to_premul(text, &style, color).unwrap();
        let (ink_x0, _, ink_x1, _) = ink_bbox(&data, rw, rh);
        assert!(
            ink_x1 - ink_x0 >= 64,
            "test text must span a 64 px tile boundary"
        );

        for alpha_lock in [false, true] {
            let mut layer = Layer::new(200, 64, "stamped");
            layer.pixels.fill_color(bg);
            let dirty = stamp_text_onto_layer_checked(
                &mut layer,
                10,
                4,
                text,
                &style,
                color,
                None,
                alpha_lock,
            )
            .unwrap();
            assert!(dirty.0 < 64 && dirty.0 + dirty.2 > 64);
            assert!(dirty.0 + dirty.2 > 128);

            let mut reference = Layer::new(200, 64, "reference");
            reference.pixels.fill_color(bg);
            for row in 0..rh {
                let dy = 4 + row;
                if !(0..64).contains(&dy) {
                    continue;
                }
                for col in 0..rw {
                    let dx = 10 + col;
                    if !(0..200).contains(&dx) {
                        continue;
                    }
                    let si = ((row * rw + col) * 4) as usize;
                    let src = [data[si], data[si + 1], data[si + 2], data[si + 3]];
                    if src[3] == 0 {
                        continue;
                    }
                    let di = reference.idx(dx as u32, dy as u32);
                    reference.pixels.edit(di..di + 4, |_, px| {
                        if alpha_lock {
                            blend_alpha_lock(px, src);
                        } else {
                            blend_premul(px, src);
                        }
                    });
                }
            }

            for y in 0..64 {
                for x in 0..200 {
                    assert_eq!(
                        layer.pixel_premul(x, y),
                        reference.pixel_premul(x, y),
                        "pixel ({x}, {y}) differs (alpha_lock={alpha_lock})"
                    );
                }
            }
        }
    }
}
