use crate::document::composite::div255;
use crate::document::Layer;
use crate::selection::Selection;
use crate::tools::DirtyRect;
use ab_glyph::{point, Font, FontArc, FontVec, OutlinedGlyph, PxScale, PxScaleFont, ScaleFont};
use fontdb::{Database, Family, Query, Stretch, Style, Weight};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

const BUILTIN_SANS: &str = "Adwaita Sans";
const BUILTIN_MONO: &str = "Adwaita Mono";
use crate::assets_embed::{FONT_SANS, FONT_MONO};
const MAX_TEXT_DIM: i32 = 8192;
const MAX_TEXT_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_CACHED_SYSTEM_FONTS: usize = 8;
const MAX_CACHED_FONT_RESOLUTIONS: usize = 64;
const MAX_CACHED_FONT_NAME: usize = 256;
const MAX_CACHED_RASTER_BYTES: usize = 2 * 1024 * 1024;
const MAX_CACHED_RASTER_TEXT: usize = 64 * 1024;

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

type FaceResolution = Option<(fontdb::ID, bool)>;

struct FontStore {
    db: Database,
    names: Vec<String>,
    builtin_sans: OnceLock<FontArc>,
    builtin_mono: OnceLock<FontArc>,
    resolved: Mutex<HashMap<String, [FaceResolution; 2]>>,
    system: Mutex<SystemFontCache>,
}

struct SystemFontCache {
    fonts: HashMap<fontdb::ID, LoadedFont>,
    order: VecDeque<fontdb::ID>,
}

impl SystemFontCache {
    fn new() -> Self {
        Self {
            fonts: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, id: fontdb::ID) -> Option<LoadedFont> {
        let loaded = self.fonts.get(&id)?.clone();
        if self.order.back() != Some(&id) {
            if let Some(pos) = self.order.iter().position(|&key| key == id) {
                self.order.remove(pos);
            }
            self.order.push_back(id);
        }
        Some(loaded)
    }

    fn insert(&mut self, id: fontdb::ID, loaded: LoadedFont) {
        if self.order.back() == Some(&id) {
            self.fonts.insert(id, loaded);
            return;
        }
        if let Some(pos) = self.order.iter().position(|&key| key == id) {
            self.order.remove(pos);
        }
        self.order.push_back(id);
        self.fonts.insert(id, loaded);
        while self.fonts.len() > MAX_CACHED_SYSTEM_FONTS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.fonts.remove(&oldest);
        }
    }
}

#[derive(Clone)]
struct LoadedFont {
    font: FontArc,
    native_bold: bool,
}

#[cfg(test)]
static SYSTEM_FONT_LOADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static RASTER_CACHE_HITS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn font_store() -> &'static FontStore {
    static STORE: OnceLock<FontStore> = OnceLock::new();
    STORE.get_or_init(|| {
        let mut db = Database::new();
        db.load_system_fonts();
        let mut extras: Vec<&str> = db
            .faces()
            .flat_map(|face| face.families.iter().map(|(name, _)| name.as_str()))
            .filter(|name| *name != BUILTIN_SANS && *name != BUILTIN_MONO)
            .collect();
        extras.sort_unstable();
        extras.dedup();
        let mut names = Vec::with_capacity(extras.len() + 2);
        names.push(BUILTIN_SANS.to_string());
        names.push(BUILTIN_MONO.to_string());
        names.extend(extras.into_iter().map(str::to_string));
        FontStore {
            db,
            names,
            builtin_sans: OnceLock::new(),
            builtin_mono: OnceLock::new(),
            resolved: Mutex::new(HashMap::new()),
            system: Mutex::new(SystemFontCache::new()),
        }
    })
}

pub fn available_font_names() -> &'static [String] {
    &font_store().names
}

fn builtin_font(store: &FontStore, name: &str) -> Option<FontArc> {
    let (bytes, slot) = match name {
        BUILTIN_SANS => (FONT_SANS, &store.builtin_sans),
        BUILTIN_MONO => (FONT_MONO, &store.builtin_mono),
        _ => return None,
    };
    Some(
        slot.get_or_init(|| FontArc::try_from_slice(bytes).expect("built-in Adwaita font"))
            .clone(),
    )
}

fn resolve_system_face(store: &FontStore, name: &str, bold: bool) -> FaceResolution {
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
    Some((id, native_bold))
}

fn resolve_cached(store: &FontStore, name: &str, bold: bool) -> FaceResolution {
    let mut guard = store.resolved.lock().unwrap();
    if let Some(entry) = guard.get(name) {
        return entry[bold as usize];
    }
    let entry = [
        resolve_system_face(store, name, false),
        resolve_system_face(store, name, true),
    ];
    if name.len() <= MAX_CACHED_FONT_NAME {
        if guard.len() >= MAX_CACHED_FONT_RESOLUTIONS {
            guard.clear();
        }
        guard.insert(name.to_string(), entry);
    }
    entry[bold as usize]
}

fn load_font(name: &str, bold: bool) -> LoadedFont {
    let store = font_store();
    if let Some(font) = builtin_font(store, name) {
        return LoadedFont {
            font,
            native_bold: false,
        };
    }
    if let Some((id, native_bold)) = resolve_cached(store, name, bold) {
        if let Some(cached) = store.system.lock().unwrap().get(id) {
            return cached;
        }
        #[cfg(test)]
        SYSTEM_FONT_LOADS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let parsed = store.db.with_face_data(id, |data, index| {
            FontVec::try_from_vec_and_index(data.to_vec(), index).ok()
        });
        let loaded = match parsed {
            Some(Some(font)) => LoadedFont {
                font: FontArc::new(font),
                native_bold,
            },
            _ => LoadedFont {
                font: builtin_font(store, BUILTIN_SANS).expect("built-in Adwaita Sans"),
                native_bold: false,
            },
        };
        store.system.lock().unwrap().insert(id, loaded.clone());
        return loaded;
    }
    LoadedFont {
        font: builtin_font(store, BUILTIN_SANS).expect("built-in Adwaita Sans"),
        native_bold: false,
    }
}

fn coverage_u8(coverage: f32, anti_alias: bool) -> u8 {
    if coverage <= 0.0 {
        return 0;
    }
    if anti_alias {
        let v = coverage.clamp(0.0, 1.0) * 255.0;
        let t = v as u8;
        t + (v - t as f32 >= 0.5) as u8
    } else if coverage >= 0.5 {
        255
    } else {
        0
    }
}

fn line_width(scaled: &PxScaleFont<&FontArc>, line: &str) -> f32 {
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

struct CachedRaster {
    text: String,
    font_name: String,
    size_bits: u32,
    bold: bool,
    anti_alias: bool,
    align: TextAlign,
    color: [u8; 4],
    width: i32,
    height: i32,
    pixels: Vec<u8>,
}

fn raster_cache() -> &'static Mutex<Option<CachedRaster>> {
    static CACHE: OnceLock<Mutex<Option<CachedRaster>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn cached_raster_matches(entry: &CachedRaster, text: &str, style: &TextStyle, color: [u8; 4]) -> bool {
    entry.text == text
        && entry.font_name == style.font_name
        && entry.size_bits == style.size_px.to_bits()
        && entry.bold == style.bold
        && entry.anti_alias == style.anti_alias
        && entry.align == style.align
        && entry.color == color
}

fn raster_cache_get(
    text: &str,
    style: &TextStyle,
    color: [u8; 4],
) -> Option<(i32, i32, Vec<u8>)> {
    let guard = raster_cache().lock().unwrap();
    let entry = guard.as_ref()?;
    if cached_raster_matches(entry, text, style, color) {
        #[cfg(test)]
        RASTER_CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some((entry.width, entry.height, entry.pixels.clone()))
    } else {
        None
    }
}

fn raster_cache_put(
    text: &str,
    style: &TextStyle,
    color: [u8; 4],
    result: &Result<(i32, i32, Vec<u8>), TextRasterError>,
) {
    let mut guard = raster_cache().lock().unwrap();
    let Ok((width, height, pixels)) = result else {
        *guard = None;
        return;
    };
    if text.len() > MAX_CACHED_RASTER_TEXT
        || style.font_name.len() > MAX_CACHED_FONT_NAME
        || pixels.len() > MAX_CACHED_RASTER_BYTES
    {
        *guard = None;
        return;
    }
    *guard = Some(CachedRaster {
        text: text.to_string(),
        font_name: style.font_name.clone(),
        size_bits: style.size_px.to_bits(),
        bold: style.bold,
        anti_alias: style.anti_alias,
        align: style.align,
        color,
        width: *width,
        height: *height,
        pixels: pixels.clone(),
    });
}

#[cfg(test)]
fn cached_raster_bytes() -> usize {
    raster_cache()
        .lock()
        .unwrap()
        .as_ref()
        .map_or(0, |entry| entry.pixels.len())
}

fn rasterize_text_to_premul_uncached(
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
    let font = &loaded.font;
    let size = style.size_px;
    let px_scale = PxScale::from(size);
    let scaled = font.as_scaled(px_scale);
    let ascent = scaled.ascent();
    let descent = scaled.descent();
    let line_gap = scaled.line_gap();
    let line_height = (ascent - descent + line_gap).max(size);

    let widths: Vec<f32> = if style.align == TextAlign::Left {
        Vec::new()
    } else {
        text.split('\n')
            .map(|line| line_width(&scaled, line))
            .collect()
    };
    let max_line_w = widths.iter().copied().fold(0.0f32, f32::max);

    let synthetic_bold = style.bold && !loaded.native_bold;
    let bold_shift = if synthetic_bold { 1 } else { 0 };

    // First pass: lay out every glyph and take the union of its ink bounds so
    // overhanging glyphs, accents, and combining marks are never clipped.
    let mut outlined_glyphs: Vec<OutlinedGlyph> = Vec::new();
    let mut ink_min_x = i32::MAX;
    let mut ink_min_y = i32::MAX;
    let mut ink_max_x = i32::MIN;
    let mut ink_max_y = i32::MIN;
    for (line_i, line) in text.split('\n').enumerate() {
        let origin_x = match style.align {
            TextAlign::Left => 0.0,
            TextAlign::Center => (max_line_w - widths[line_i]) * 0.5,
            TextAlign::Right => max_line_w - widths[line_i],
        };
        let baseline = ascent + line_i as f32 * line_height;
        let mut caret = origin_x;
        let mut prev = None;
        for c in line.chars() {
            let id = scaled.glyph_id(c);
            if let Some(prev_id) = prev {
                caret += scaled.kern(prev_id, id);
            }
            let glyph = id.with_scale_and_position(px_scale, point(caret, baseline));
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
                    outlined_glyphs.push(outlined);
                }
            }
            caret += scaled.h_advance(id);
            prev = Some(id);
        }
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
    let cov_w = width as usize;
    let cov_h = height as usize;
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = -1;
    let mut max_y = -1;
    let anti_alias = style.anti_alias;
    for outlined_glyph in &outlined_glyphs {
        let bounds = outlined_glyph.px_bounds();
        let ox = bounds.min.x.floor() as i32 - ink_min_x;
        let oy = bounds.min.y.floor() as i32 - ink_min_y;
        outlined_glyph.draw(|gx, gy, cov| {
            if cov <= 0.0 {
                return;
            }
            let cov_u8 = coverage_u8(cov, anti_alias);
            if cov_u8 == 0 {
                return;
            }
            let x = ox + gx as i32;
            let y = oy + gy as i32;
            debug_assert!(x >= 0 && y >= 0 && (x as usize) < cov_w && (y as usize) < cov_h);
            let i = y as usize * cov_w + x as usize;
            if cov_u8 > coverage[i] {
                coverage[i] = cov_u8;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
            if synthetic_bold {
                let x1 = x + 1;
                debug_assert!((x1 as usize) < cov_w);
                let i1 = i + 1;
                if cov_u8 > coverage[i1] {
                    coverage[i1] = cov_u8;
                    max_x = max_x.max(x1);
                }
            }
        });
    }
    drop(outlined_glyphs);

    if max_x < min_x {
        return Err(TextRasterError::NoInk);
    }

    let out_w = max_x - min_x + 1;
    let out_h = max_y - min_y + 1;
    let mut lut = [[0u8; 4]; 256];
    for (cov, entry) in lut.iter_mut().enumerate() {
        let a = div255(cov as u32 * color[3] as u32) as u8;
        if a != 0 {
            *entry = [
                div255(color[0] as u32 * a as u32) as u8,
                div255(color[1] as u32 * a as u32) as u8,
                div255(color[2] as u32 * a as u32) as u8,
                a,
            ];
        }
    }
    let out_w_us = out_w as usize;
    let out_h_us = out_h as usize;
    let mut pixels = vec![0u8; out_w_us * out_h_us * 4];
    let min_x_us = min_x as usize;
    let min_y_us = min_y as usize;
    for y in 0..out_h_us {
        let cov_start = (y + min_y_us) * cov_w + min_x_us;
        let cov_row = &coverage[cov_start..cov_start + out_w_us];
        let px_row = &mut pixels[y * out_w_us * 4..(y + 1) * out_w_us * 4];
        for (px, &cov) in px_row.as_chunks_mut::<4>().0.iter_mut().zip(cov_row) {
            if cov != 0 {
                px.copy_from_slice(&lut[cov as usize]);
            }
        }
    }
    Ok((out_w, out_h, pixels))
}

pub fn rasterize_text_to_premul_checked(
    text: &str,
    style: &TextStyle,
    color: [u8; 4],
) -> Result<(i32, i32, Vec<u8>), TextRasterError> {
    if let Some(cached) = raster_cache_get(text, style, color) {
        return Ok(cached);
    }
    let result = rasterize_text_to_premul_uncached(text, style, color);
    raster_cache_put(text, style, color, &result);
    result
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

struct StampBounds {
    min_x: i32,
    min_y: i32,
    max_x: i32,
    max_y: i32,
}

struct TextStampCtx<'a> {
    data: &'a [u8],
    rw: i32,
    x: i32,
    alpha_lock: bool,
}

impl TextStampCtx<'_> {
    fn stamp_span(
        &self,
        layer: &mut Layer,
        dy: i32,
        row: i32,
        a: i32,
        b: i32,
        bounds: &mut StampBounds,
    ) {
        let mut first = None;
        let mut last = None;
        for col in a..b {
            let si = ((row * self.rw + col) * 4) as usize;
            if self.data[si + 3] != 0 {
                first.get_or_insert(col);
                last = Some(col);
            }
        }
        let (Some(first), Some(last)) = (first, last) else {
            return;
        };
        let dx0 = self.x + first;
        let dx1 = self.x + last;
        let side = crate::document::pixels::SIDE;
        let tiles_per_row = (layer.width as usize).div_ceil(side);
        let tile_row = dy as usize / side;
        let in_tile_y = dy as usize % side;
        let data = self.data;
        let alpha_lock = self.alpha_lock;
        let mut si = ((row * self.rw + first) * 4) as usize;
        let mut col = dx0;
        let end_col = dx1 + 1;
        while col < end_col {
            let col_us = col as usize;
            let in_tile_x = col_us % side;
            let n = (end_col - col).min((side - in_tile_x) as i32) as usize;
            let tile_off = (in_tile_y * side + in_tile_x) * 4;
            let tile = layer
                .pixels
                .tile_mut(tile_row * tiles_per_row + col_us / side);
            let dst = &mut tile[tile_off..tile_off + n * 4];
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
            col += n as i32;
        }
        bounds.min_x = bounds.min_x.min(dx0);
        bounds.min_y = bounds.min_y.min(dy);
        bounds.max_x = bounds.max_x.max(dx1);
        bounds.max_y = bounds.max_y.max(dy);
    }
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
    let lw = layer.width as i32;
    let lh = layer.height as i32;
    let col_start = (-x).max(0);
    let col_end = (lw - x).min(rw);
    if col_end <= col_start || y.saturating_add(rh) <= 0 || y >= lh {
        return Err(TextStampError::OutsideCanvas);
    }
    let ctx = TextStampCtx {
        data: &data,
        rw,
        x,
        alpha_lock,
    };
    let mut bounds = StampBounds {
        min_x: lw,
        min_y: lh,
        max_x: -1,
        max_y: -1,
    };
    match clip {
        None => {
            for row in 0..rh {
                let dy = y + row;
                if dy < 0 || dy >= lh {
                    continue;
                }
                ctx.stamp_span(layer, dy, row, col_start, col_end, &mut bounds);
            }
        }
        Some(Selection::Rect(sx, sy, sw, sh)) => {
            let sy_end = sy.saturating_add(*sh);
            let sx_end = sx.saturating_add(*sw);
            for row in 0..rh {
                let dy = y + row;
                if dy < 0 || dy >= lh || dy < *sy || dy >= sy_end {
                    continue;
                }
                let a = col_start.max(*sx - x);
                let b = col_end.min(sx_end - x);
                if a < b {
                    ctx.stamp_span(layer, dy, row, a, b, &mut bounds);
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
                return Err(TextStampError::OutsideCanvas);
            }
            let dx0 = (x + col_start) as usize;
            let dx1 = (x + col_end) as usize;
            for row in 0..rh {
                let dy = y + row;
                if dy < 0 || dy >= lh {
                    continue;
                }
                for (a, b, _) in mask.spans(dy as usize, dx0, dx1) {
                    let a = a as i32 - x;
                    let b = b as i32 - x;
                    if a < b {
                        ctx.stamp_span(layer, dy, row, a, b, &mut bounds);
                    }
                }
            }
        }
    }
    if bounds.max_x >= bounds.min_x {
        Ok((
            bounds.min_x,
            bounds.min_y,
            bounds.max_x - bounds.min_x + 1,
            bounds.max_y - bounds.min_y + 1,
        ))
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

    // Mirrors `assets_embed::install_fonts` in a release build, where eframe's
    // `default_fonts` feature is off and `FontDefinitions::default()` is empty.
    fn adwaita_only_egui_fonts() -> egui::FontDefinitions {
        let mut fonts = egui::FontDefinitions::empty();
        fonts.font_data.insert(
            "adwaita_sans".to_owned(),
            egui::FontData::from_static(FONT_SANS).into(),
        );
        fonts.font_data.insert(
            "adwaita_mono".to_owned(),
            egui::FontData::from_static(FONT_MONO).into(),
        );
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "adwaita_sans".to_owned());
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .insert(0, "adwaita_mono".to_owned());
        fonts
    }

    const UI_GLYPHS: &str = "°²·×α—•…→✓";
    const UI_TEXT_SAMPLES: &[&str] = &[
        "Rotate 90° CW",
        "✓  Pixel Grid",
        "Untitled  —  800×600",
        "[α]",
        "Type text…",
        "Saving…",
        "FG → BG",
        "80% · Mul",
        "512×512",
        "Hue / Saturation…",
        "°²·×α—•…→✓",
    ];

    #[test]
    fn egui_install_fonts_puts_adwaita_first() {
        let ctx = egui::Context::default();
        crate::assets_embed::install_fonts(&ctx);
        ctx.fonts(|fonts| {
            let defs = fonts.definitions();
            assert_eq!(
                defs.families[&egui::FontFamily::Proportional][0],
                "adwaita_sans"
            );
            assert_eq!(
                defs.families[&egui::FontFamily::Monospace][0],
                "adwaita_mono"
            );
            assert!(defs.font_data.contains_key("adwaita_sans"));
            assert!(defs.font_data.contains_key("adwaita_mono"));
        });
    }

    #[test]
    fn egui_adwaita_only_definitions_cover_ui_glyphs() {
        let ctx = egui::Context::default();
        ctx.set_fonts(adwaita_only_egui_fonts());
        let proportional = egui::FontId::proportional(13.0);
        let monospace = egui::FontId::monospace(12.0);
        ctx.fonts_mut(|fonts| {
            let defs = fonts.definitions();
            let names: Vec<&str> = defs.font_data.keys().map(String::as_str).collect();
            assert_eq!(names, ["adwaita_mono", "adwaita_sans"]);
            assert_eq!(
                defs.families[&egui::FontFamily::Proportional],
                vec!["adwaita_sans".to_owned()]
            );
            assert_eq!(
                defs.families[&egui::FontFamily::Monospace],
                vec!["adwaita_mono".to_owned()]
            );
            for c in (' '..='~').chain(UI_GLYPHS.chars()) {
                assert!(
                    fonts.has_glyph(&proportional, c),
                    "Adwaita Sans missing UI glyph {c:?} (U+{:04X})",
                    c as u32
                );
                assert!(
                    fonts.has_glyph(&monospace, c),
                    "Adwaita Mono missing UI glyph {c:?} (U+{:04X})",
                    c as u32
                );
            }
            for text in UI_TEXT_SAMPLES {
                for font in [&proportional, &monospace] {
                    let galley = fonts.layout_no_wrap(
                        (*text).to_owned(),
                        font.clone(),
                        egui::Color32::WHITE,
                    );
                    assert!(
                        galley.size().x > 0.0 && galley.size().y > 0.0,
                        "empty layout for {text:?}"
                    );
                }
            }
        });
    }

    #[test]
    fn egui_default_fonts_are_unreachable_for_ui_text() {
        let adwaita_only = egui::Context::default();
        adwaita_only.set_fonts(adwaita_only_egui_fonts());
        let with_defaults = egui::Context::default();
        crate::assets_embed::install_fonts(&with_defaults);
        let proportional = egui::FontId::proportional(13.0);
        let monospace = egui::FontId::monospace(12.0);
        for text in UI_TEXT_SAMPLES {
            for font in [&proportional, &monospace] {
                let layout = |ctx: &egui::Context| {
                    ctx.fonts_mut(|fonts| {
                        let galley = fonts.layout_no_wrap(
                            (*text).to_owned(),
                            font.clone(),
                            egui::Color32::WHITE,
                        );
                        let glyphs: Vec<(char, f32, f32, f32, f32)> = galley
                            .rows
                            .iter()
                            .flat_map(|row| {
                                row.row.glyphs.iter().map(|g| {
                                    (
                                        g.chr,
                                        g.pos.x,
                                        g.pos.y,
                                        g.advance_width,
                                        g.font_height,
                                    )
                                })
                            })
                            .collect();
                        (galley.size(), glyphs)
                    })
                };
                assert_eq!(
                    layout(&adwaita_only),
                    layout(&with_defaults),
                    "default fonts changed layout of {text:?} in {font:?}"
                );
            }
        }
    }

    #[test]
    fn egui_missing_glyph_renders_tofu_and_falls_back_to_font_provider() {
        // U+27F5 is in Adwaita Sans but not Adwaita Mono; U+6F22 is in neither.
        const SANS_ONLY: char = '⟵';
        const UNBUNDLED: char = '漢';
        let proportional = egui::FontId::proportional(14.0);
        let monospace = egui::FontId::monospace(14.0);

        let ctx = egui::Context::default();
        ctx.set_fonts(adwaita_only_egui_fonts());
        ctx.fonts_mut(|fonts| {
            assert!(fonts.has_glyph(&proportional, SANS_ONLY));
            assert!(!fonts.has_glyph(&monospace, SANS_ONLY));
            assert!(!fonts.has_glyph(&proportional, UNBUNDLED));
            assert!(!fonts.has_glyph(&monospace, UNBUNDLED));
            for (c, font) in [
                (SANS_ONLY, &monospace),
                (UNBUNDLED, &proportional),
                (UNBUNDLED, &monospace),
            ] {
                let galley =
                    fonts.layout_no_wrap(c.to_string(), font.clone(), egui::Color32::WHITE);
                assert!(
                    galley.size().x > 0.0 && galley.size().y > 0.0,
                    "missing glyph {c:?} should render as tofu"
                );
            }
        });

        // eframe installs a FontProvider for system fonts; a provider can supply a
        // fallback face for a glyph missing from the configured Adwaita family.
        let ctx = egui::Context::default();
        ctx.set_fonts(adwaita_only_egui_fonts());
        let provider = |request: &egui::FallbackRequest<'_>| -> Option<egui::FontInsert> {
            (request.family == &egui::FontFamily::Monospace
                && request.cluster.starts_with(SANS_ONLY))
            .then(|| {
                egui::FontInsert::new(
                    "fallback_adwaita_sans",
                    egui::FontData::from_static(FONT_SANS),
                    Vec::new(),
                )
            })
        };
        ctx.add_font_provider(std::sync::Arc::new(provider));
        ctx.fonts_mut(|fonts| {
            assert!(fonts.has_glyph(&monospace, SANS_ONLY));
            assert!(!fonts.has_glyph(&monospace, UNBUNDLED));
            let galley = fonts.layout_no_wrap(
                SANS_ONLY.to_string(),
                monospace.clone(),
                egui::Color32::WHITE,
            );
            assert!(galley.size().x > 0.0 && galley.size().y > 0.0);
        });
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
        let font = &loaded.font;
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

    fn coverage_u8_reference(coverage: f32, anti_alias: bool) -> u8 {
        if anti_alias {
            (coverage.clamp(0.0, 1.0) * 255.0).round() as u8
        } else if coverage >= 0.5 {
            255
        } else {
            0
        }
    }

    #[test]
    fn coverage_u8_matches_round_reference() {
        let mut samples = vec![
            f32::NAN,
            f32::NEG_INFINITY,
            f32::INFINITY,
            -1.0,
            -0.0,
            0.0,
            0.5 / 255.0,
            1.0 / 255.0,
            1.5 / 255.0,
            254.5 / 255.0,
            1.0,
            2.0,
        ];
        for i in 0..=100_000u32 {
            samples.push(i as f32 / 100_000.0);
            samples.push(i as f32);
        }
        for v in samples {
            for anti_alias in [true, false] {
                assert_eq!(
                    coverage_u8(v, anti_alias),
                    coverage_u8_reference(v, anti_alias),
                    "coverage {v:?} anti_alias={anti_alias}"
                );
            }
        }
    }

    fn line_width_reference(font: &FontArc, size: f32, line: &str) -> f32 {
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

    fn stamp_coverage_reference(buf: &mut [u8], width: i32, height: i32, x: i32, y: i32, cov: u8) {
        if cov == 0 || x < 0 || y < 0 || x >= width || y >= height {
            return;
        }
        let i = (y * width + x) as usize;
        buf[i] = buf[i].max(cov);
    }

    fn rasterize_text_reference(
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
        let font = &loaded.font;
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
                let w = line_width_reference(font, size, line);
                max_line_w = max_line_w.max(w);
                w
            })
            .collect();

        let synthetic_bold = style.bold && !loaded.native_bold;
        let bold_shift = if synthetic_bold { 1 } else { 0 };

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
                let glyph =
                    id.with_scale_and_position(PxScale::from(size), point(caret, baseline));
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
                    let cov_u8 = coverage_u8_reference(cov, style.anti_alias);
                    let x = bounds.min.x.floor() as i32 + gx as i32 - ink_min_x;
                    let y = bounds.min.y.floor() as i32 + gy as i32 - ink_min_y;
                    stamp_coverage_reference(&mut coverage, width, height, x, y, cov_u8);
                    if synthetic_bold {
                        stamp_coverage_reference(&mut coverage, width, height, x + 1, y, cov_u8);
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

    #[test]
    fn rasterize_matches_reference_implementation() {
        let mut cases: Vec<(String, TextStyle, [u8; 4])> = Vec::new();
        let texts = [
            "Hi",
            "Ag",
            "I\nWWWW",
            "A\u{0488}",
            "Ǻ⁄Ǚ",
            "Hello, world!\nSecond line\n\nFourth",
            "   ",
            "",
            "W",
            "\u{200B}",
            "\u{FEFF}",
            "\u{0000}",
        ];
        for text in texts {
            for align in [TextAlign::Left, TextAlign::Center, TextAlign::Right] {
                for bold in [false, true] {
                    for anti_alias in [true, false] {
                        let style = TextStyle {
                            font_name: BUILTIN_SANS.to_string(),
                            size_px: 24.0,
                            bold,
                            anti_alias,
                            align,
                        };
                        cases.push((text.to_string(), style, [200, 100, 50, 255]));
                    }
                }
            }
        }
        let base = TextStyle {
            size_px: 15.5,
            ..TextStyle::default()
        };
        cases.push(("Semi transparent".into(), base.clone(), [10, 20, 30, 128]));
        cases.push(("Tiny glyphs".into(), TextStyle { size_px: 9.0, ..base.clone() }, [1, 2, 3, 255]));
        cases.push((
            "Large Wg".to_string(),
            TextStyle {
                size_px: 180.0,
                bold: true,
                align: TextAlign::Center,
                ..TextStyle::default()
            },
            [255, 255, 255, 255],
        ));
        cases.push((
            "Mono font".to_string(),
            TextStyle {
                font_name: BUILTIN_MONO.to_string(),
                size_px: 20.0,
                ..TextStyle::default()
            },
            [9, 8, 7, 200],
        ));
        cases.push((
            "Unknown font".to_string(),
            TextStyle {
                font_name: "Definitely Missing Face 123".into(),
                size_px: 22.0,
                bold: true,
                ..TextStyle::default()
            },
            [77, 66, 55, 255],
        ));
        cases.push((
            "A".to_string(),
            TextStyle {
                size_px: 0.0,
                ..TextStyle::default()
            },
            [0, 0, 0, 255],
        ));
        cases.push((
            "A".to_string(),
            TextStyle {
                size_px: f32::NAN,
                ..TextStyle::default()
            },
            [0, 0, 0, 255],
        ));
        cases.push((
            "A".to_string(),
            TextStyle {
                size_px: -12.0,
                ..TextStyle::default()
            },
            [0, 0, 0, 255],
        ));
        cases.push((
            "A".to_string(),
            TextStyle {
                size_px: f32::INFINITY,
                ..TextStyle::default()
            },
            [0, 0, 0, 255],
        ));
        cases.push(("A".into(), TextStyle::default(), [0, 0, 0, 0]));
        cases.push((
            "W".repeat(64),
            TextStyle {
                size_px: 256.0,
                ..TextStyle::default()
            },
            [0, 0, 0, 255],
        ));
        for (text, style, color) in cases {
            assert_eq!(
                rasterize_text_to_premul_uncached(&text, &style, color),
                rasterize_text_reference(&text, &style, color),
                "raster mismatch for {text:?} {style:?} {color:?}"
            );
        }
        let cached_cases = [
            (
                "Cached parity",
                TextStyle {
                    size_px: 31.0,
                    bold: true,
                    align: TextAlign::Center,
                    ..TextStyle::default()
                },
                [5, 6, 7, 200],
            ),
            ("I\nWWWW", TextStyle::default(), [0, 0, 0, 255]),
        ];
        for (text, style, color) in cached_cases {
            let expected = rasterize_text_reference(text, &style, color);
            assert_eq!(
                rasterize_text_to_premul_checked(text, &style, color),
                expected
            );
            assert_eq!(
                rasterize_text_to_premul_checked(text, &style, color),
                expected
            );
        }
    }

    #[test]
    fn rasterize_output_is_tightly_trimmed() {
        for (text, bold, align) in [
            ("Ag", false, TextAlign::Left),
            ("Ag", true, TextAlign::Left),
            ("I\nWWWW", false, TextAlign::Center),
            ("Ǻ", false, TextAlign::Right),
        ] {
            let style = TextStyle {
                size_px: 32.0,
                bold,
                align,
                ..TextStyle::default()
            };
            let (w, h, px) =
                rasterize_text_to_premul_uncached(text, &style, [10, 20, 30, 255]).unwrap();
            assert_eq!(
                ink_bbox(&px, w, h),
                (0, 0, w - 1, h - 1),
                "{text:?} bold={bold} align={align:?}"
            );
        }
    }

    #[test]
    fn raster_cache_reuses_results_and_stays_bounded() {
        let style = TextStyle {
            size_px: 24.0,
            ..TextStyle::default()
        };
        let color = [12, 34, 56, 255];
        let first = rasterize_text_to_premul_checked("Cache me", &style, color).unwrap();
        let second = rasterize_text_to_premul_checked("Cache me", &style, color).unwrap();
        assert_eq!(first, second);
        assert!(cached_raster_bytes() <= MAX_CACHED_RASTER_BYTES);
        let hits_before = RASTER_CACHE_HITS.load(std::sync::atomic::Ordering::Relaxed);
        for _ in 0..20 {
            let repeated = rasterize_text_to_premul_checked("Cache me", &style, color).unwrap();
            assert_eq!(repeated, first);
        }
        let hits_after = RASTER_CACHE_HITS.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            hits_after - hits_before >= 10,
            "expected repeated rasterization to hit cache ({} hits)",
            hits_after - hits_before
        );
        let other = rasterize_text_to_premul_checked("Cache me", &style, [1, 2, 3, 255]).unwrap();
        assert_ne!(first.2, other.2);

        let huge_style = TextStyle {
            size_px: 200.0,
            ..TextStyle::default()
        };
        let huge = "W".repeat(36);
        let (w, h, px) =
            rasterize_text_to_premul_checked(&huge, &huge_style, color).unwrap();
        assert!(px.len() > MAX_CACHED_RASTER_BYTES, "sample must exceed cache cap ({w}x{h})");
        assert!(cached_raster_bytes() <= MAX_CACHED_RASTER_BYTES);
    }

    #[test]
    fn builtin_fonts_are_cached_across_bold_and_fallback() {
        let store = font_store();
        let sans = load_font(BUILTIN_SANS, false);
        assert!(!sans.native_bold);
        assert!(store.builtin_sans.get().is_some());
        let sans_bold = load_font(BUILTIN_SANS, true);
        assert!(!sans_bold.native_bold);
        let mono = load_font(BUILTIN_MONO, false);
        assert!(!mono.native_bold);
        assert!(store.builtin_mono.get().is_some());
        let mono_bold = load_font(BUILTIN_MONO, true);
        assert!(!mono_bold.native_bold);
        let fallback = load_font("Definitely Missing Face 123", false);
        assert!(!fallback.native_bold);
    }

    #[test]
    fn system_font_cache_parses_once_and_shares_face() {
        let store = font_store();
        let Some(name) = store.names.get(2).cloned() else {
            return;
        };
        let before = SYSTEM_FONT_LOADS.load(std::sync::atomic::Ordering::SeqCst);
        let first = load_font(&name, false);
        let after_first = SYSTEM_FONT_LOADS.load(std::sync::atomic::Ordering::SeqCst);
        let second = load_font(&name, false);
        let after_second = SYSTEM_FONT_LOADS.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(after_first, before + 1, "first system font load should parse once");
        assert_eq!(after_second, after_first, "second load should hit cache");
        assert_eq!(first.native_bold, second.native_bold);
        let regular = resolve_cached(store, &name, false);
        let bold_face = resolve_cached(store, &name, true);
        let _bold = load_font(&name, true);
        let after_bold = SYSTEM_FONT_LOADS.load(std::sync::atomic::Ordering::SeqCst);
        let expected_extra = match (regular, bold_face) {
            (Some((a, _)), Some((b, _))) if a == b => 0,
            (_, Some(_)) => 1,
            _ => 0,
        };
        assert_eq!(
            after_bold,
            after_second + expected_extra,
            "bold request should share the regular face when both resolve to the same ID"
        );
    }

    #[test]
    fn system_font_cache_is_bounded_and_lru() {
        let store = font_store();
        let ids: Vec<fontdb::ID> = store
            .db
            .faces()
            .map(|face| face.id)
            .take(MAX_CACHED_SYSTEM_FONTS + 3)
            .collect();
        if ids.len() < MAX_CACHED_SYSTEM_FONTS + 2 {
            return;
        }
        let font = builtin_font(store, BUILTIN_SANS).unwrap();
        let mut cache = SystemFontCache::new();
        for &id in &ids {
            cache.insert(
                id,
                LoadedFont {
                    font: font.clone(),
                    native_bold: false,
                },
            );
        }
        assert_eq!(cache.fonts.len(), MAX_CACHED_SYSTEM_FONTS);
        assert_eq!(cache.order.len(), MAX_CACHED_SYSTEM_FONTS);
        assert!(cache.get(ids[0]).is_none());
        let oldest_surviving = ids[ids.len() - MAX_CACHED_SYSTEM_FONTS];
        assert!(cache.get(oldest_surviving).is_some());
        cache.insert(
            ids[0],
            LoadedFont {
                font: font.clone(),
                native_bold: false,
            },
        );
        assert_eq!(cache.fonts.len(), MAX_CACHED_SYSTEM_FONTS);
        assert!(cache.get(oldest_surviving).is_some());
        let next_oldest = ids[ids.len() - MAX_CACHED_SYSTEM_FONTS + 1];
        assert!(cache.get(next_oldest).is_none());
    }

    #[allow(clippy::too_many_arguments)]
    fn stamp_reference(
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
        let lw = layer.width as i32;
        let lh = layer.height as i32;
        let mut min_x = lw;
        let mut min_y = lh;
        let mut max_x = -1;
        let mut max_y = -1;
        for row in 0..rh {
            let dy = y + row;
            if dy < 0 || dy >= lh {
                continue;
            }
            for col in 0..rw {
                let dx = x + col;
                if dx < 0 || dx >= lw {
                    continue;
                }
                let si = ((row * rw + col) * 4) as usize;
                let src = [data[si], data[si + 1], data[si + 2], data[si + 3]];
                if src[3] == 0 {
                    continue;
                }
                let inside = match clip {
                    None => true,
                    Some(Selection::Rect(sx, sy, sw, sh)) => {
                        dx >= *sx
                            && dx < sx.saturating_add(*sw)
                            && dy >= *sy
                            && dy < sy.saturating_add(*sh)
                    }
                    Some(Selection::Region {
                        width,
                        height,
                        mask,
                        ..
                    }) => {
                        mask.matches_size(*width as usize, *height as usize)
                            && mask.spans(dy as usize, dx as usize, dx as usize + 1).next().is_some()
                    }
                };
                if !inside {
                    continue;
                }
                let di = layer.idx(dx as u32, dy as u32);
                layer.pixels.edit(di..di + 4, |_, px| {
                    if alpha_lock {
                        blend_alpha_lock(px, src);
                    } else {
                        blend_premul(px, src);
                    }
                });
                min_x = min_x.min(dx);
                min_y = min_y.min(dy);
                max_x = max_x.max(dx);
                max_y = max_y.max(dy);
            }
        }
        if max_x >= min_x {
            Ok((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
        } else {
            Err(TextStampError::OutsideCanvas)
        }
    }

    #[test]
    fn stamp_text_reports_raster_error_before_outside_canvas() {
        let style = TextStyle::default();
        let mut layer = Layer::new(32, 32, "text");
        assert_eq!(
            stamp_text_onto_layer_checked(
                &mut layer,
                100,
                100,
                "   ",
                &style,
                [0, 0, 0, 255],
                None,
                false
            ),
            Err(TextStampError::Raster(TextRasterError::Empty))
        );
        assert_eq!(
            stamp_text_onto_layer_checked(
                &mut layer,
                100,
                100,
                "A",
                &style,
                [0, 0, 0, 0],
                None,
                false
            ),
            Err(TextStampError::Raster(TextRasterError::TransparentColor))
        );
        let mut tiny = style.clone();
        tiny.size_px = 0.0;
        assert_eq!(
            stamp_text_onto_layer_checked(
                &mut layer,
                0,
                0,
                "A",
                &tiny,
                [0, 0, 0, 255],
                None,
                false
            ),
            Err(TextStampError::Raster(TextRasterError::InvalidSize))
        );
        let huge_style = TextStyle {
            size_px: 256.0,
            ..TextStyle::default()
        };
        let huge = "W".repeat(64);
        assert_eq!(
            stamp_text_onto_layer_checked(
                &mut layer,
                0,
                0,
                &huge,
                &huge_style,
                [0, 0, 0, 255],
                None,
                false
            ),
            Err(TextStampError::Raster(TextRasterError::TooLarge))
        );
        let mismatched_mask = crate::selection::RegionMask::new(20, 20);
        let mismatched = Selection::Region {
            width: 10,
            height: 10,
            tight_bbox: mismatched_mask.tight_bbox(),
            mask: mismatched_mask.into(),
            outline_segments: Default::default(),
            seed_color: None,
        };
        assert_eq!(
            stamp_text_onto_layer_checked(
                &mut layer,
                100,
                100,
                "   ",
                &style,
                [0, 0, 0, 255],
                Some(&mismatched),
                false
            ),
            Err(TextStampError::Raster(TextRasterError::Empty))
        );
    }

    #[test]
    fn stamp_text_clip_variants_match_pixel_reference() {
        let style = TextStyle {
            size_px: 28.0,
            ..TextStyle::default()
        };
        let text = "Tile boundary clip parity";
        let color = [250, 180, 20, 255];
        let bg = [20, 40, 60, 128];
        let mut mask = crate::selection::RegionMask::new(140, 90);
        mask.insert(5, 3, 40, 2);
        mask.insert(70, 10, 60, 2);
        mask.insert(0, 40, 140, 1);
        let region = Selection::Region {
            width: 140,
            height: 90,
            tight_bbox: mask.tight_bbox(),
            mask: mask.into(),
            outline_segments: Default::default(),
            seed_color: None,
        };
        let rect = Selection::Rect(12, 6, 100, 50);
        let mismatched_mask = crate::selection::RegionMask::new(20, 20);
        let mismatched = Selection::Region {
            width: 10,
            height: 10,
            tight_bbox: mismatched_mask.tight_bbox(),
            mask: mismatched_mask.into(),
            outline_segments: Default::default(),
            seed_color: None,
        };
        let outside_rect = Selection::Rect(500, 500, 10, 10);
        let mut small_mask = crate::selection::RegionMask::new(80, 50);
        small_mask.insert(4, 2, 70, 1);
        small_mask.insert(20, 10, 60, 2);
        let small_region = Selection::Region {
            width: 80,
            height: 50,
            tight_bbox: small_mask.tight_bbox(),
            mask: small_mask.into(),
            outline_segments: Default::default(),
            seed_color: None,
        };
        let zero_rect = Selection::Rect(10, 10, 0, 0);
        let negative_rect = Selection::Rect(10, 10, -5, 20);
        let clips: [Option<&Selection>; 8] = [
            None,
            Some(&rect),
            Some(&region),
            Some(&mismatched),
            Some(&outside_rect),
            Some(&small_region),
            Some(&zero_rect),
            Some(&negative_rect),
        ];
        for (clip_i, clip) in clips.into_iter().enumerate() {
            for alpha_lock in [false, true] {
                for (x, y) in [(4, 3), (-7, -5), (100, 60), (200, 200)] {
                    let mut layer = Layer::new(140, 90, "stamped");
                    layer.pixels.fill_color(bg);
                    let mut reference = Layer::new(140, 90, "reference");
                    reference.pixels.fill_color(bg);
                    let got = stamp_text_onto_layer_checked(
                        &mut layer, x, y, text, &style, color, clip, alpha_lock,
                    );
                    let want =
                        stamp_reference(&mut reference, x, y, text, &style, color, clip, alpha_lock);
                    assert_eq!(
                        got, want,
                        "dirty mismatch clip={clip_i} alpha_lock={alpha_lock} at ({x},{y})"
                    );
                    for yy in 0..90 {
                        for xx in 0..140 {
                            assert_eq!(
                                layer.pixel_premul(xx, yy),
                                reference.pixel_premul(xx, yy),
                                "pixel ({xx}, {yy}) clip={clip_i} alpha_lock={alpha_lock} at ({x},{y})"
                            );
                        }
                    }
                }
            }
        }
    }

    fn peak_rss_kib() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                return rest.split_whitespace().next()?.parse().ok();
            }
        }
        None
    }

    #[test]
    #[ignore]
    fn bench_text_rasterization() {
        let style = TextStyle {
            size_px: 200.0,
            ..TextStyle::default()
        };
        let color = [255, 255, 255, 255];
        let line = "W".repeat(36);
        let text = format!("{line}\n{line}\n{line}\n{line}\n{line}");
        let _ = rasterize_text_to_premul_checked("warm", &style, color);
        let iters = 5u32;
        let mut total = std::time::Duration::ZERO;
        let mut dims = (0, 0);
        for i in 0..iters {
            let sample = format!("{text}{}", " ".repeat(i as usize));
            let start = std::time::Instant::now();
            let (w, h, px) = rasterize_text_to_premul_checked(&sample, &style, color)
                .expect("large text rasterizes");
            total += start.elapsed();
            assert_eq!(px.len(), (w * h * 4) as usize);
            dims = (w, h);
        }
        println!(
            "bench_text_rasterization: large dims={dims:?} pixels={} avg={:?} total={:?} peak_rss_kib={:?}",
            dims.0 as u64 * dims.1 as u64,
            total / iters,
            total,
            peak_rss_kib()
        );

        let small_style = TextStyle::default();
        let small_text = "The quick brown fox jumps over the lazy dog";
        let _ = rasterize_text_to_premul_checked("warm small", &small_style, color);
        let small_iters = 200u32;
        let start = std::time::Instant::now();
        for i in 0..small_iters {
            let sample = format!("{small_text}{i}");
            let _ = rasterize_text_to_premul_checked(&sample, &small_style, color).unwrap();
        }
        let elapsed = start.elapsed();
        println!(
            "bench_text_rasterization: small24 avg={:?} total={:?} peak_rss_kib={:?}",
            elapsed / small_iters,
            elapsed,
            peak_rss_kib()
        );

        let uncached_iters = 20u32;
        let start = std::time::Instant::now();
        for i in 0..uncached_iters {
            let sample = format!("{small_text}{i}");
            let _ = rasterize_text_to_premul_uncached(&sample, &small_style, color).unwrap();
        }
        let elapsed = start.elapsed();
        println!(
            "bench_text_rasterization: small24_uncached avg={:?} total={:?}",
            elapsed / uncached_iters,
            elapsed
        );

        let _ = rasterize_text_to_premul_checked(small_text, &small_style, color);
        let cache_iters = 1000u32;
        let start = std::time::Instant::now();
        for _ in 0..cache_iters {
            let r = rasterize_text_to_premul_checked(small_text, &small_style, color).unwrap();
            std::hint::black_box(r);
        }
        let cache_elapsed = start.elapsed();
        println!(
            "bench_text_rasterization: cache_hit24 avg={:?} total={:?}",
            cache_elapsed / cache_iters,
            cache_elapsed
        );
    }

    #[test]
    #[ignore]
    fn bench_text_stamp() {
        let style = TextStyle {
            size_px: 80.0,
            ..TextStyle::default()
        };
        let color = [255, 255, 255, 255];
        let line = "W".repeat(20);
        let text = format!("{line}\n{line}\n{line}");
        let (w, h, px) = rasterize_text_to_premul_checked(&text, &style, color).unwrap();
        assert!(
            px.len() <= MAX_CACHED_RASTER_BYTES,
            "medium sample must fit the raster cache ({w}x{h})"
        );
        let iters = 5u32;
        let mut total = std::time::Duration::ZERO;
        let mut last = None;
        for _ in 0..iters {
            let mut layer = Layer::new(1400, 240, "bench");
            let start = std::time::Instant::now();
            let dirty = stamp_text_onto_layer_checked(
                &mut layer,
                10,
                10,
                &text,
                &style,
                color,
                None,
                false,
            )
            .unwrap();
            total += start.elapsed();
            last = Some(dirty);
        }
        println!(
            "bench_text_stamp: dims={w}x{h} avg={:?} total={:?} dirty={last:?} peak_rss_kib={:?}",
            total / iters,
            total,
            peak_rss_kib()
        );
    }

    #[test]
    #[ignore]
    fn bench_text_stamp_large() {
        let style = TextStyle {
            size_px: 200.0,
            ..TextStyle::default()
        };
        let color = [255, 255, 255, 255];
        let line = "W".repeat(36);
        let text = format!("{line}\n{line}\n{line}\n{line}\n{line}");
        let _ = rasterize_text_to_premul_checked(&text, &style, color);
        let iters = 5u32;
        let mut total = std::time::Duration::ZERO;
        let mut last = None;
        for _ in 0..iters {
            let mut layer = Layer::new(6000, 1000, "bench");
            let start = std::time::Instant::now();
            let dirty = stamp_text_onto_layer_checked(
                &mut layer,
                10,
                10,
                &text,
                &style,
                color,
                None,
                false,
            )
            .unwrap();
            total += start.elapsed();
            last = Some(dirty);
        }
        println!(
            "bench_text_stamp_large: avg={:?} total={:?} dirty={last:?} peak_rss_kib={:?}",
            total / iters,
            total,
            peak_rss_kib()
        );
    }

    #[test]
    #[ignore]
    fn bench_font_load() {
        let start = std::time::Instant::now();
        let names = available_font_names();
        let scan = start.elapsed();
        let start = std::time::Instant::now();
        let _ = load_font(BUILTIN_SANS, false);
        let sans = start.elapsed();
        let start = std::time::Instant::now();
        let _ = load_font(BUILTIN_SANS, true);
        let sans_bold = start.elapsed();
        let start = std::time::Instant::now();
        let _ = load_font(BUILTIN_MONO, false);
        let mono = start.elapsed();
        let start = std::time::Instant::now();
        let _ = load_font(BUILTIN_SANS, false);
        let sans_cached = start.elapsed();
        println!(
            "bench_font_load: names={} scan={:?} sans={:?} sans_bold={:?} mono={:?} sans_cached={:?} peak_rss_kib={:?}",
            names.len(),
            scan,
            sans,
            sans_bold,
            mono,
            sans_cached,
            peak_rss_kib()
        );
        if let Some(name) = names.get(2).cloned() {
            let start = std::time::Instant::now();
            let _ = load_font(&name, false);
            let sys_first = start.elapsed();
            let start = std::time::Instant::now();
            let _ = load_font(&name, false);
            let sys_cached = start.elapsed();
            println!(
                "bench_font_load: system={name:?} first={sys_first:?} cached={sys_cached:?} peak_rss_kib={:?}",
                peak_rss_kib()
            );
        }
    }
}
