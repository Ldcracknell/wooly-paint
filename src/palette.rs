//! Named color palettes, hex import/export (Lospec / Pico-8 style: `#RRGGBB` or plain `RRGGBB` lines), and persistence helpers.

use serde::{Deserialize, Serialize};

/// Built-in sidebar palette name (always kept at index0; not deletable).
const BUILTIN_PALETTE_NAME: &str = "Default";

/// Trailing row in the sidebar palette `DropDown`; selecting it creates a new palette.
pub const NEW_PALETTE_DROPDOWN_LABEL: &str = "+ New palette";

/// Hard cap per palette to keep the UI responsive.
const MAX_COLORS_PER_PALETTE: usize = 512;

/// Straight RGBA presets matching the original sidebar defaults.
const BUILTIN_SWATCHES: &[[u8; 4]] = &[
    [0, 0, 0, 255],
    [255, 255, 255, 255],
    [255, 0, 0, 255],
    [255, 128, 0, 255],
    [255, 200, 0, 255],
    [0, 160, 0, 255],
    [0, 220, 220, 255],
    [0, 100, 255, 255],
    [160, 0, 255, 255],
    [255, 0, 200, 255],
    [64, 64, 64, 255],
    [128, 128, 128, 255],
    [192, 192, 192, 255],
    [139, 90, 43, 255],
];

/// Lexaloffle Pico-8 display palette (16 colours).
const PICO8_COLORS: &[[u8; 4]] = &[
    [0, 0, 0, 255],
    [29, 43, 83, 255],
    [126, 37, 83, 255],
    [0, 135, 81, 255],
    [171, 82, 54, 255],
    [95, 87, 79, 255],
    [194, 195, 199, 255],
    [255, 241, 232, 255],
    [255, 0, 77, 255],
    [255, 163, 0, 255],
    [255, 236, 39, 255],
    [0, 231, 86, 255],
    [41, 173, 255, 255],
    [131, 118, 156, 255],
    [255, 119, 168, 255],
    [255, 204, 170, 255],
];

/// ENDESGA 32 (order matches common `.palette` / Lospec exports).
const ENDESGA_32_COLORS: &[[u8; 4]] = &[
    [190, 74, 47, 255],
    [215, 118, 67, 255],
    [234, 212, 170, 255],
    [228, 166, 114, 255],
    [184, 111, 80, 255],
    [115, 62, 57, 255],
    [62, 39, 49, 255],
    [162, 38, 51, 255],
    [228, 59, 68, 255],
    [247, 118, 34, 255],
    [254, 174, 52, 255],
    [254, 231, 97, 255],
    [99, 199, 77, 255],
    [62, 137, 72, 255],
    [38, 92, 66, 255],
    [25, 60, 62, 255],
    [18, 78, 137, 255],
    [0, 153, 219, 255],
    [44, 232, 245, 255],
    [255, 255, 255, 255],
    [192, 203, 220, 255],
    [139, 155, 180, 255],
    [90, 105, 136, 255],
    [58, 68, 102, 255],
    [38, 43, 68, 255],
    [24, 20, 37, 255],
    [255, 0, 68, 255],
    [104, 56, 108, 255],
    [181, 80, 136, 255],
    [246, 117, 122, 255],
    [232, 183, 150, 255],
    [194, 133, 105, 255],
];

/// Sweetie 16 (GrafxKid).
const SWEETIE_16_COLORS: &[[u8; 4]] = &[
    [27, 38, 50, 255],
    [72, 59, 58, 255],
    [158, 40, 53, 255],
    [229, 59, 68, 255],
    [239, 101, 85, 255],
    [252, 158, 79, 255],
    [255, 210, 142, 255],
    [153, 229, 80, 255],
    [52, 190, 91, 255],
    [69, 175, 110, 255],
    [36, 128, 137, 255],
    [30, 111, 124, 255],
    [38, 92, 100, 255],
    [44, 232, 244, 255],
    [255, 255, 255, 255],
    [75, 105, 47, 255],
];

/// DawnBringer 16.
const DAWNBRINGER_16_COLORS: &[[u8; 4]] = &[
    [20, 12, 28, 255],
    [68, 36, 52, 255],
    [48, 52, 109, 255],
    [78, 74, 78, 255],
    [133, 76, 48, 255],
    [208, 70, 72, 255],
    [89, 125, 206, 255],
    [210, 125, 44, 255],
    [133, 149, 161, 255],
    [109, 170, 44, 255],
    [210, 170, 153, 255],
    [69, 40, 60, 255],
    [126, 37, 83, 255],
    [223, 113, 38, 255],
    [25, 60, 62, 255],
    [254, 231, 97, 255],
];

/// Classic 4-colour Game Boy-style greens.
const GAMEBOY_4_COLORS: &[[u8; 4]] = &[
    [15, 56, 15, 255],
    [48, 98, 48, 255],
    [139, 172, 15, 255],
    [155, 188, 15, 255],
];

/// Maximum number of entries kept in the LAST USED recent-colours list.
const RECENT_COLOR_CAP: usize = 8;

/// Insert `color` at the front of `recents`, deduplicating and capping at [`RECENT_COLOR_CAP`].
pub fn push_recent_color(recents: &mut Vec<[u8; 4]>, color: [u8; 4]) {
    recents.retain(|c| *c != color);
    recents.insert(0, color);
    recents.truncate(RECENT_COLOR_CAP);
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NamedPalette {
    pub name: String,
    pub colors: Vec<[u8; 4]>,
    /// Original built-in preset name when this entry is a built-in (survives renames).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builtin_id: Option<String>,
}

impl NamedPalette {
    pub fn new(name: impl Into<String>, colors: Vec<[u8; 4]>) -> Self {
        Self {
            name: name.into(),
            colors,
            builtin_id: None,
        }
    }

    fn builtin(name: &str, colors: Vec<[u8; 4]>) -> Self {
        Self {
            name: name.to_string(),
            colors,
            builtin_id: Some(name.to_string()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PaletteBook {
    pub entries: Vec<NamedPalette>,
    pub active: usize,
    /// Built-in preset names the user deleted; skipped by [`Self::merge_missing_builtin_presets`].
    pub deleted_builtin_palettes: Vec<String>,
}

const BUILTIN_PRESETS: [(&str, &[[u8; 4]]); 6] = [
    (BUILTIN_PALETTE_NAME, BUILTIN_SWATCHES),
    ("Pico-8", PICO8_COLORS),
    ("Endesga 32", ENDESGA_32_COLORS),
    ("Sweetie 16", SWEETIE_16_COLORS),
    ("DawnBringer 16", DAWNBRINGER_16_COLORS),
    ("Game Boy", GAMEBOY_4_COLORS),
];

fn is_builtin_preset_name(name: &str) -> bool {
    BUILTIN_PRESETS.iter().any(|(n, _)| *n == name)
}

impl PaletteBook {
    pub fn new_builtin_only() -> Self {
        Self {
            entries: BUILTIN_PRESETS
                .iter()
                .map(|(name, colors)| NamedPalette::builtin(name, colors.to_vec()))
                .collect(),
            active: 0,
            deleted_builtin_palettes: Vec::new(),
        }
    }

    /// Restore from settings; falls back to built-in if data is unusable.
    pub fn from_loaded(mut entries: Vec<NamedPalette>, active: usize) -> Self {
        entries.retain(|e| !e.name.is_empty() && !e.colors.is_empty());
        for e in &mut entries {
            e.colors.truncate(MAX_COLORS_PER_PALETTE);
        }
        if entries.is_empty() {
            return Self::new_builtin_only();
        }
        let active = active.min(entries.len() - 1);
        Self {
            entries,
            active,
            deleted_builtin_palettes: Vec::new(),
        }
    }

    /// Append any built-in named palettes that are not already in the book (for upgrades / old settings files).
    /// Built-ins listed in [`Self::deleted_builtin_palettes`] stay deleted, and any stale copies are removed.
    pub fn merge_missing_builtin_presets(&mut self) -> bool {
        let deleted = &self.deleted_builtin_palettes;
        let is_deleted = |name: &str| name != BUILTIN_PALETTE_NAME && deleted.iter().any(|n| n == name);
        let mut changed = false;
        for entry in &mut self.entries {
            if entry.builtin_id.is_none()
                && is_builtin_preset_name(&entry.name)
                && !is_deleted(&entry.name)
            {
                entry.builtin_id = Some(entry.name.clone());
                changed = true;
            }
        }
        let before = self.entries.len();
        self.entries.retain(|e| {
            e.builtin_id
                .as_deref()
                .is_none_or(|id| !is_deleted(id))
        });
        if self.entries.len() != before {
            changed = true;
        }
        for (name, colors) in BUILTIN_PRESETS {
            let present = self
                .entries
                .iter()
                .any(|e| e.builtin_id.as_deref().unwrap_or(&e.name) == name);
            if present || is_deleted(name) {
                continue;
            }
            self.entries.push(NamedPalette::builtin(name, colors.to_vec()));
            changed = true;
        }
        self.clamp_active();
        changed
    }

    pub fn active_palette(&self) -> &NamedPalette {
        &self.entries[self.active]
    }

    pub fn active_colors(&self) -> &[[u8; 4]] {
        &self.entries[self.active].colors
    }

    /// Append a swatch to the active palette. Returns `false` if the palette is at capacity.
    pub fn append_color_to_active(&mut self, rgba: [u8; 4]) -> bool {
        self.clamp_active();
        let pal = &mut self.entries[self.active];
        if pal.colors.len() >= MAX_COLORS_PER_PALETTE {
            return false;
        }
        pal.colors.push(rgba);
        true
    }

    pub fn clamp_active(&mut self) {
        if self.entries.is_empty() {
            *self = Self::new_builtin_only();
            return;
        }
        self.active = self.active.min(self.entries.len() - 1);
    }

    /// Insert after import or duplicate. `name` is trimmed; empty becomes `"Imported"`.
    pub fn push_palette(&mut self, name: impl AsRef<str>, colors: Vec<[u8; 4]>) {
        let name = name.as_ref().trim();
        let name = if name.is_empty() {
            "Imported".to_string()
        } else {
            name.to_string()
        };
        self.entries.push(NamedPalette::new(name, colors));
        self.active = self.entries.len() - 1;
    }

    /// Remove palette at index. Index 0 (built-in slot) cannot be removed.
    pub fn remove_at(&mut self, index: usize) -> bool {
        if index == 0 || index >= self.entries.len() || self.entries.len() <= 1 {
            return false;
        }
        let removed = self.entries.remove(index);
        let builtin_id = removed
            .builtin_id
            .or_else(|| is_builtin_preset_name(&removed.name).then(|| removed.name.clone()));
        if let Some(id) = builtin_id {
            if !self.deleted_builtin_palettes.iter().any(|n| n == &id) {
                self.deleted_builtin_palettes.push(id);
            }
        }
        if self.active >= self.entries.len() {
            self.active = self.entries.len() - 1;
        } else if self.active > index {
            self.active -= 1;
        }
        true
    }

    pub fn rename(&mut self, index: usize, new_name: &str) -> bool {
        let new_name = new_name.trim();
        if new_name.is_empty() || index >= self.entries.len() {
            return false;
        }
        self.entries[index].name = new_name.to_string();
        true
    }

    /// Drop one swatch from a palette. Returns `false` if the palette would become empty.
    pub fn remove_color_at(&mut self, palette_index: usize, color_index: usize) -> bool {
        if palette_index >= self.entries.len() {
            return false;
        }
        let colors = &mut self.entries[palette_index].colors;
        if color_index >= colors.len() || colors.len() <= 1 {
            return false;
        }
        colors.remove(color_index);
        true
    }

    pub fn move_color(&mut self, palette_index: usize, from: usize, to: usize) -> bool {
        let Some(colors) = self.entries.get_mut(palette_index).map(|p| &mut p.colors) else {
            return false;
        };
        if from >= colors.len() || to >= colors.len() || from == to {
            return false;
        }
        if from < to {
            colors[from..=to].rotate_left(1);
        } else {
            colors[to..=from].rotate_right(1);
        }
        true
    }
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

fn parse_channel(s: &str) -> Option<u8> {
    s.parse::<u8>().ok()
}

fn parse_gpl_lines<'a>(lines: impl Iterator<Item = &'a str>) -> Result<Vec<[u8; 4]>, String> {
    let mut colors = Vec::new();
    for line in lines {
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with("Name:")
            || line.starts_with("Columns:")
        {
            continue;
        }
        let mut tokens = line.split_whitespace();
        let (Some(rs), Some(gs), Some(bs)) = (tokens.next(), tokens.next(), tokens.next()) else {
            return Err(format!("Invalid GPL color: {line}"));
        };
        let (Some(r), Some(g), Some(b)) = (parse_channel(rs), parse_channel(gs), parse_channel(bs))
        else {
            return Err(format!("Invalid GPL RGB values: {line}"));
        };
        if colors.len() == MAX_COLORS_PER_PALETTE {
            return Err(format!("Too many colors (max {MAX_COLORS_PER_PALETTE})"));
        }
        colors.push([r, g, b, 255]);
    }
    if colors.is_empty() {
        Err("GIMP Palette contains no colors".into())
    } else {
        Ok(colors)
    }
}

#[allow(dead_code)]
pub fn parse_gpl_text(text: &str) -> Result<Vec<[u8; 4]>, String> {
    let mut lines = strip_bom(text)
        .lines()
        .map(str::trim)
        .skip_while(|line| line.is_empty());
    if !lines
        .next()
        .is_some_and(|line| line.eq_ignore_ascii_case("GIMP Palette"))
    {
        return Err("Missing GIMP Palette header".into());
    }
    parse_gpl_lines(lines)
}

pub fn format_gpl_palette(name: &str, colors: &[[u8; 4]]) -> String {
    use std::fmt::Write as _;
    let colors = &colors[..colors.len().min(MAX_COLORS_PER_PALETTE)];
    let mut out = String::with_capacity(40 + name.len() + colors.len() * 24);
    let _ = write!(out, "GIMP Palette\nName: {name}\nColumns: 8\n#\n");
    for [r, g, b, _] in colors {
        let _ = writeln!(out, "{r:3} {g:3} {b:3}\t#{r:02x}{g:02x}{b:02x}");
    }
    out
}

fn ase_u16(b: &[u8], p: &mut usize) -> Result<u16, String> {
    let s = b.get(*p..*p + 2).ok_or("Truncated ASE data")?;
    *p += 2;
    Ok(u16::from_be_bytes([s[0], s[1]]))
}
fn ase_u32(b: &[u8], p: &mut usize) -> Result<u32, String> {
    let s = b.get(*p..*p + 4).ok_or("Truncated ASE data")?;
    *p += 4;
    Ok(u32::from_be_bytes(s.try_into().unwrap()))
}
fn ase_f32(b: &[u8], p: &mut usize) -> Result<f32, String> {
    let s = b.get(*p..*p + 4).ok_or("Truncated ASE data")?;
    *p += 4;
    Ok(f32::from_bits(u32::from_be_bytes(s.try_into().unwrap())))
}
fn unit(v: f32) -> Result<u8, String> {
    if !v.is_finite() || !(0.0..=1.0).contains(&v) {
        return Err("Invalid ASE channel".into());
    }
    Ok((v * 255.0).round() as u8)
}

pub fn parse_ase_bytes(bytes: &[u8]) -> Result<Vec<[u8; 4]>, String> {
    if bytes.get(..4) != Some(b"ASEF") {
        return Err("Invalid ASEF header".into());
    }
    let mut p = 4;
    let major = ase_u16(bytes, &mut p)?;
    let _minor = ase_u16(bytes, &mut p)?;
    let count = ase_u32(bytes, &mut p)? as usize;
    if major != 1 {
        return Err("Unsupported ASE version".into());
    }
    let mut colors = Vec::new();
    for _ in 0..count {
        let kind = ase_u16(bytes, &mut p)?;
        let len = ase_u32(bytes, &mut p)? as usize;
        let end = p
            .checked_add(len)
            .filter(|e| *e <= bytes.len())
            .ok_or("Truncated ASE block")?;
        let mut q = p;
        match kind {
            0xC001 | 0xC002 => {}
            0x0001 => {
                let n = ase_u16(bytes, &mut q)? as usize;
                let name_bytes = n.checked_mul(2).ok_or("Invalid ASE name")?;
                bytes
                    .get(q..q + name_bytes)
                    .filter(|_| q + name_bytes <= end)
                    .ok_or("Truncated ASE name")?;
                q += name_bytes;
                let model = bytes
                    .get(q..q + 4)
                    .filter(|_| q + 4 <= end)
                    .ok_or("Truncated ASE model")?;
                q += 4;
                let rgb = match model {
                    b"RGB " => [
                        unit(ase_f32(bytes, &mut q)?)?,
                        unit(ase_f32(bytes, &mut q)?)?,
                        unit(ase_f32(bytes, &mut q)?)?,
                    ],
                    b"GRAY" => {
                        let v = unit(ase_f32(bytes, &mut q)?)?;
                        [v; 3]
                    }
                    b"CMYK" => {
                        let c = ase_f32(bytes, &mut q)?;
                        let m = ase_f32(bytes, &mut q)?;
                        let y = ase_f32(bytes, &mut q)?;
                        let k = ase_f32(bytes, &mut q)?;
                        [
                            unit((1. - c) * (1. - k))?,
                            unit((1. - m) * (1. - k))?,
                            unit((1. - y) * (1. - k))?,
                        ]
                    }
                    _ => return Err("Unsupported ASE color model".into()),
                };
                let _color_type = ase_u16(bytes, &mut q)?;
                if q > end {
                    return Err("Truncated ASE color block".into());
                }
                if colors.len() == MAX_COLORS_PER_PALETTE {
                    return Err("Too many ASE colors".into());
                }
                colors.push([rgb[0], rgb[1], rgb[2], 255]);
            }
            _ => return Err("Unsupported ASE block".into()),
        }
        p = end;
    }
    if colors.is_empty() {
        Err("ASE contains no colors".into())
    } else {
        Ok(colors)
    }
}

pub fn format_ase_palette(name: &str, colors: &[[u8; 4]]) -> Vec<u8> {
    fn block(out: &mut Vec<u8>, kind: u16, data: &[u8]) {
        out.extend_from_slice(&kind.to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(data);
    }
    let colors = &colors[..colors.len().min(MAX_COLORS_PER_PALETTE)];
    let name_units = name.encode_utf16().count();
    let name_bytes = 2 + name_units * 2 + 2;
    let mut out = Vec::with_capacity(12 + 6 + name_bytes + 6 + 4 + colors.len() * 28);
    out.extend_from_slice(b"ASEF");
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&((colors.len() + 2) as u32).to_be_bytes());
    let mut d = Vec::with_capacity(name_bytes.max(22));
    d.extend_from_slice(&((name_units + 1) as u16).to_be_bytes());
    for u in name.encode_utf16() {
        d.extend_from_slice(&u.to_be_bytes());
    }
    d.extend_from_slice(&0u16.to_be_bytes());
    block(&mut out, 0xC001, &d);
    d.clear();
    block(&mut out, 0xC002, &d);
    for [r, g, b, _] in colors {
        d.clear();
        d.extend_from_slice(&[0, 1, 0, 0]);
        d.extend_from_slice(b"RGB ");
        for c in [r, g, b] {
            d.extend_from_slice(&((*c as f32 / 255.0).to_bits()).to_be_bytes());
        }
        d.extend_from_slice(&2u16.to_be_bytes());
        block(&mut out, 1, &d);
    }
    out
}

pub fn format_jasc_pal(colors: &[[u8; 4]]) -> String {
    use std::fmt::Write as _;
    let colors = &colors[..colors.len().min(MAX_COLORS_PER_PALETTE)];
    let mut s = String::with_capacity(24 + colors.len() * 12);
    let _ = writeln!(s, "JASC-PAL\n0100\n{}", colors.len());
    for [r, g, b, _] in colors {
        let _ = writeln!(s, "{r} {g} {b}");
    }
    s
}

pub fn parse_palette_bytes(bytes: &[u8]) -> Result<Vec<[u8; 4]>, String> {
    if bytes.starts_with(b"ASEF") {
        return parse_ase_bytes(bytes);
    }
    let text =
        strip_bom(std::str::from_utf8(bytes).map_err(|e| format!("Palette is not UTF-8: {e}"))?);
    let mut lines = text.lines().map(str::trim).skip_while(|s| s.is_empty());
    let Some(first) = lines.next() else {
        return parse_hex_palette_text(text);
    };
    if first.eq_ignore_ascii_case("GIMP Palette") {
        parse_gpl_lines(lines)
    } else if first.eq_ignore_ascii_case("JASC-PAL") {
        parse_jasc_lines(lines.filter(|l| !l.is_empty()))
    } else {
        parse_hex_palette_text(text)
    }
}

#[cfg(test)]
mod exchange_tests {
    use super::*;
    #[test]
    fn gpl_and_detection() {
        let p = parse_gpl_text(" gimp palette\nName: x\nColumns: 2\n# hi\n1 2 3 azure\n").unwrap();
        assert_eq!(p, vec![[1, 2, 3, 255]]);
        assert_eq!(parse_gpl_text("nope\n").is_err(), true);
        assert_eq!(
            parse_gpl_text(&format!("GIMP Palette\n{}", "1 2 3\n".repeat(513))).is_err(),
            true
        );
        assert_eq!(parse_gpl_text(&format_gpl_palette("x", &p)).unwrap(), p);
        assert_eq!(
            parse_palette_bytes(format_gpl_palette("x", &p).as_bytes()).unwrap(),
            p
        );
    }
    #[test]
    fn ase_jasc_hex_detection() {
        let p = vec![[255, 0, 128, 255], [2, 3, 4, 255]];
        let ase = format_ase_palette("test", &p);
        assert_eq!(parse_ase_bytes(&ase).unwrap(), p);
        assert_eq!(parse_palette_bytes(&ase).unwrap(), p);
        assert!(parse_ase_bytes(&ase[..ase.len() - 1]).is_err());
        assert!(parse_ase_bytes(b"ASEF").is_err());
        for model in [(*b"RGB ", 3usize), (*b"CMYK", 4), (*b"GRAY", 1)] {
            let mut d = 1u16.to_be_bytes().to_vec();
            d.extend([0, 0]);
            d.extend(model.0);
            for _ in 0..model.1 {
                d.extend(0.5f32.to_bits().to_be_bytes())
            }
            d.extend(2u16.to_be_bytes());
            let mut b = b"ASEF\0\x01\0\0\0\0\0\x01\0\x01".to_vec();
            b.extend((d.len() as u32).to_be_bytes());
            b.extend(d);
            assert_eq!(parse_ase_bytes(&b).unwrap().len(), 1)
        }
        let j = format_jasc_pal(&p);
        assert_eq!(parse_jasc_pal_text(&j).unwrap(), p);
        assert_eq!(parse_palette_bytes(j.as_bytes()).unwrap(), p);
        assert_eq!(
            parse_palette_bytes(b"#ff0080\n").unwrap(),
            vec![[255, 0, 128, 255]]
        );
        assert!(parse_palette_bytes(&[0xff]).is_err());
    }
    #[test]
    fn reorders() {
        let mut b = PaletteBook::from_loaded(
            vec![NamedPalette::new(
                "x",
                vec![[1, 0, 0, 0], [2, 0, 0, 0], [3, 0, 0, 0]],
            )],
            0,
        );
        assert!(b.move_color(0, 0, 2));
        assert_eq!(b.entries[0].colors[2][0], 1);
        assert!(b.move_color(0, 2, 0));
        assert!(!b.move_color(0, 8, 0));
        assert!(!b.move_color(0, 0, 0));
    }
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(10 + (b - b'a')),
        b'A'..=b'F' => Some(10 + (b - b'A')),
        _ => None,
    }
}

fn parse_hex_nibble_pair(hi: u8, lo: u8) -> Option<u8> {
    Some(hex_value(hi)? << 4 | hex_value(lo)?)
}

/// Expand `#RGB` to `[r,g,b]`.
fn rgb12_to_rgb24(r: u8, g: u8, b: u8) -> [u8; 3] {
    [r << 4 | r, g << 4 | g, b << 4 | b]
}

/// Parse `RGB`, `RGBA`, `RRGGBB`, or `RRGGBBAA` from a byte slice of ASCII hex digits (no `#`).
/// When alpha digits are omitted, `preserve_alpha` is kept.
pub(crate) fn parse_hex_color_digits(slice: &[u8], preserve_alpha: u8) -> Option<[u8; 4]> {
    let len = slice.len();
    match len {
        3 => {
            let r = hex_value(slice[0])?;
            let g = hex_value(slice[1])?;
            let b = hex_value(slice[2])?;
            let [r, g, b] = rgb12_to_rgb24(r, g, b);
            Some([r, g, b, preserve_alpha])
        }
        4 => {
            let r = hex_value(slice[0])?;
            let g = hex_value(slice[1])?;
            let b = hex_value(slice[2])?;
            let a = hex_value(slice[3])?;
            let [r, g, b] = rgb12_to_rgb24(r, g, b);
            Some([r, g, b, a << 4 | a])
        }
        6 => Some([
            parse_hex_nibble_pair(slice[0], slice[1])?,
            parse_hex_nibble_pair(slice[2], slice[3])?,
            parse_hex_nibble_pair(slice[4], slice[5])?,
            preserve_alpha,
        ]),
        8 => Some([
            parse_hex_nibble_pair(slice[0], slice[1])?,
            parse_hex_nibble_pair(slice[2], slice[3])?,
            parse_hex_nibble_pair(slice[4], slice[5])?,
            parse_hex_nibble_pair(slice[6], slice[7])?,
        ]),
        _ => None,
    }
}

/// One token: optional `#` prefix, then 3/4/6/8 hex digits.
fn color_from_token(token: &[u8]) -> Option<[u8; 4]> {
    let had_hash = token.first() == Some(&b'#');
    let token = if had_hash { &token[1..] } else { token };
    if token.is_empty() {
        return None;
    }
    // Bare 3/4-digit tokens (`255`, `add`, `cafe`) are not palette colors; require `#`.
    if !had_hash && (token.len() == 3 || token.len() == 4) {
        return None;
    }
    // Skip English hex-letter words such as `facade` / `decade` written without `#`.
    if !had_hash && token.iter().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    parse_hex_color_digits(token, 255)
}

/// Parse hex palette text: lines of `#RRGGBB` or plain `RRGGBB` (Pico-8 export), optional `#RRGGBBAA` / `RRGGBBAA`, `#RGB`, `;` / `# ` comments, comma/whitespace-separated tokens.
pub fn parse_hex_palette_text(text: &str) -> Result<Vec<[u8; 4]>, String> {
    let mut colors = Vec::with_capacity((text.len() / 8).min(MAX_COLORS_PER_PALETTE));
    for raw in strip_bom(text).lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('#') {
            if rest.starts_with(|c: char| c.is_whitespace()) {
                continue;
            }
        }
        for raw_token in line
            .as_bytes()
            .split(|b| *b == b',' || b.is_ascii_whitespace())
        {
            if raw_token.is_empty() {
                continue;
            }
            if let Some(rgba) = color_from_token(raw_token) {
                if colors.len() >= MAX_COLORS_PER_PALETTE {
                    return Err(format!("Too many colors (max {MAX_COLORS_PER_PALETTE})"));
                }
                colors.push(rgba);
            }
        }
    }
    if colors.is_empty() {
        Err("No hex colors found (expected lines like #RRGGBB or RRGGBB)".to_string())
    } else {
        Ok(colors)
    }
}

fn parse_jasc_lines<'a>(mut lines: impl Iterator<Item = &'a str>) -> Result<Vec<[u8; 4]>, String> {
    let Some(_version) = lines.next() else {
        return Err("JASC-PAL missing version line".to_string());
    };
    let Some(count_line) = lines.next() else {
        return Err("JASC-PAL missing color count".to_string());
    };
    let declared: usize = count_line
        .parse()
        .map_err(|_| format!("JASC-PAL invalid color count: {count_line}"))?;
    if declared > MAX_COLORS_PER_PALETTE {
        return Err(format!("Too many colors (max {MAX_COLORS_PER_PALETTE})"));
    }
    let mut colors = Vec::with_capacity(declared);
    for line in lines {
        if line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        let mut tokens = line.split_whitespace();
        let (Some(rs), Some(gs), Some(bs)) = (tokens.next(), tokens.next(), tokens.next()) else {
            continue;
        };
        let (Some(r), Some(g), Some(b)) = (parse_channel(rs), parse_channel(gs), parse_channel(bs))
        else {
            return Err(format!("JASC-PAL invalid RGB triple: {line}"));
        };
        if colors.len() >= MAX_COLORS_PER_PALETTE {
            return Err(format!("Too many colors (max {MAX_COLORS_PER_PALETTE})"));
        }
        colors.push([r, g, b, 255]);
        if colors.len() == declared {
            break;
        }
    }
    if colors.is_empty() {
        Err("JASC-PAL contained no colors".to_string())
    } else {
        Ok(colors)
    }
}

/// Parse a JASC-PAL (`*.pal`) file: `JASC-PAL` header, version, count, then `R G B` decimal triples.
#[allow(dead_code)]
pub fn parse_jasc_pal_text(text: &str) -> Result<Vec<[u8; 4]>, String> {
    let mut lines = strip_bom(text)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty());
    let Some(header) = lines.next() else {
        return Err("Empty JASC-PAL file".to_string());
    };
    if !header.eq_ignore_ascii_case("JASC-PAL") {
        return Err("Not a JASC-PAL file (missing JASC-PAL header)".to_string());
    }
    parse_jasc_lines(lines)
}

/// Export as Lospec-friendly hex: one `#RRGGBB` per line. Uses opaque alpha only; otherwise `#RRGGBBAA`.
pub fn format_hex_palette(colors: &[[u8; 4]]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(colors.len() * 10);
    for c in colors {
        if c[3] == 255 {
            let _ = writeln!(s, "#{:02x}{:02x}{:02x}", c[0], c[1], c[2]);
        } else {
            let _ = writeln!(s, "#{:02x}{:02x}{:02x}{:02x}", c[0], c[1], c[2], c[3]);
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_trim_ascii(mut s: &[u8]) -> &[u8] {
        while let Some((&first, rest)) = s.split_first() {
            if first.is_ascii_whitespace() {
                s = rest;
            } else {
                break;
            }
        }
        while let Some((&last, rest)) = s.split_last() {
            if last.is_ascii_whitespace() {
                s = rest;
            } else {
                break;
            }
        }
        s
    }

    fn reference_hex_value(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(10 + (b - b'a')),
            b'A'..=b'F' => Some(10 + (b - b'A')),
            _ => None,
        }
    }

    fn reference_hex_pair(hi: u8, lo: u8) -> Option<u8> {
        Some(reference_hex_value(hi)? << 4 | reference_hex_value(lo)?)
    }

    fn reference_parse_hex_color_digits(slice: &[u8], preserve_alpha: u8) -> Option<[u8; 4]> {
        if !slice.iter().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let len = slice.len();
        match len {
            3 => {
                let r = reference_hex_value(slice[0])?;
                let g = reference_hex_value(slice[1])?;
                let b = reference_hex_value(slice[2])?;
                Some([r << 4 | r, g << 4 | g, b << 4 | b, preserve_alpha])
            }
            4 => {
                let r = reference_hex_value(slice[0])?;
                let g = reference_hex_value(slice[1])?;
                let b = reference_hex_value(slice[2])?;
                let a = reference_hex_value(slice[3])?;
                Some([r << 4 | r, g << 4 | g, b << 4 | b, a << 4 | a])
            }
            6 => Some([
                reference_hex_pair(slice[0], slice[1])?,
                reference_hex_pair(slice[2], slice[3])?,
                reference_hex_pair(slice[4], slice[5])?,
                preserve_alpha,
            ]),
            8 => Some([
                reference_hex_pair(slice[0], slice[1])?,
                reference_hex_pair(slice[2], slice[3])?,
                reference_hex_pair(slice[4], slice[5])?,
                reference_hex_pair(slice[6], slice[7])?,
            ]),
            _ => None,
        }
    }

    fn reference_token(mut token: &[u8]) -> Option<[u8; 4]> {
        token = reference_trim_ascii(token);
        let had_hash = token.first() == Some(&b'#');
        if had_hash {
            token = &token[1..];
        }
        token = reference_trim_ascii(token);
        if token.is_empty() {
            return None;
        }
        if !had_hash && (token.len() == 3 || token.len() == 4) {
            return None;
        }
        if !had_hash && token.iter().all(|b| b.is_ascii_alphabetic()) {
            return None;
        }
        reference_parse_hex_color_digits(token, 255)
    }

    fn reference_colors_from_line(line: &[u8]) -> Vec<[u8; 4]> {
        let mut out = Vec::new();
        for raw in line.split(|b| *b == b',' || b.is_ascii_whitespace()) {
            let raw = reference_trim_ascii(raw);
            if raw.is_empty() {
                continue;
            }
            if let Some(rgba) = reference_token(raw) {
                out.push(rgba);
            }
        }
        out
    }

    fn reference_line_is_hash_comment(line: &str) -> bool {
        let Some(rest) = line.strip_prefix('#') else {
            return false;
        };
        if rest.starts_with(|c: char| c.is_whitespace()) {
            return true;
        }
        reference_colors_from_line(line.as_bytes()).is_empty()
    }

    fn reference_parse_hex_palette_text(text: &str) -> Result<Vec<[u8; 4]>, String> {
        let mut colors = Vec::new();
        for raw in strip_bom(text).lines() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with(';') || reference_line_is_hash_comment(line) {
                continue;
            }
            for rgba in reference_colors_from_line(line.as_bytes()) {
                if colors.len() >= MAX_COLORS_PER_PALETTE {
                    return Err(format!("Too many colors (max {MAX_COLORS_PER_PALETTE})"));
                }
                colors.push(rgba);
            }
        }
        if colors.is_empty() {
            Err("No hex colors found (expected lines like #RRGGBB or RRGGBB)".to_string())
        } else {
            Ok(colors)
        }
    }

    fn reference_format_gpl_palette(name: &str, colors: &[[u8; 4]]) -> String {
        let mut out = format!("GIMP Palette\nName: {name}\nColumns: 8\n#\n");
        for [r, g, b, _] in colors.iter().take(MAX_COLORS_PER_PALETTE) {
            out.push_str(&format!("{r:3} {g:3} {b:3}\t#{r:02x}{g:02x}{b:02x}\n"));
        }
        out
    }

    fn reference_format_jasc_pal(colors: &[[u8; 4]]) -> String {
        let colors = &colors[..colors.len().min(MAX_COLORS_PER_PALETTE)];
        let mut s = format!("JASC-PAL\n0100\n{}\n", colors.len());
        for [r, g, b, _] in colors {
            s.push_str(&format!("{r} {g} {b}\n"));
        }
        s
    }

    fn reference_format_hex_palette(colors: &[[u8; 4]]) -> String {
        let mut s = String::new();
        for c in colors {
            if c[3] == 255 {
                s.push_str(&format!("#{:02x}{:02x}{:02x}\n", c[0], c[1], c[2]));
            } else {
                s.push_str(&format!(
                    "#{:02x}{:02x}{:02x}{:02x}\n",
                    c[0], c[1], c[2], c[3]
                ));
            }
        }
        s
    }

    fn reference_format_ase_palette(name: &str, colors: &[[u8; 4]]) -> Vec<u8> {
        fn block(out: &mut Vec<u8>, kind: u16, data: &[u8]) {
            out.extend(kind.to_be_bytes());
            out.extend((data.len() as u32).to_be_bytes());
            out.extend(data)
        }
        fn encoded_name(name: &str) -> Vec<u8> {
            let units: Vec<u16> = name.encode_utf16().collect();
            let mut v = Vec::new();
            v.extend(((units.len() + 1) as u16).to_be_bytes());
            for u in units {
                v.extend(u.to_be_bytes())
            }
            v.extend(0u16.to_be_bytes());
            v
        }
        let mut blocks = Vec::new();
        let mut group = encoded_name(name);
        block(&mut blocks, 0xC001, &group);
        group.clear();
        block(&mut blocks, 0xC002, &group);
        let colors = &colors[..colors.len().min(MAX_COLORS_PER_PALETTE)];
        for [r, g, b, _] in colors {
            let mut d = encoded_name("");
            d.extend(b"RGB ");
            for c in [r, g, b] {
                d.extend(((*c as f32 / 255.0).to_bits()).to_be_bytes())
            }
            d.extend(2u16.to_be_bytes());
            block(&mut blocks, 1, &d);
        }
        let mut out = b"ASEF".to_vec();
        out.extend(1u16.to_be_bytes());
        out.extend(0u16.to_be_bytes());
        out.extend(((colors.len() + 2) as u32).to_be_bytes());
        out.extend(blocks);
        out
    }

    fn reference_parse_gpl_text(text: &str) -> Result<Vec<[u8; 4]>, String> {
        let mut lines = strip_bom(text)
            .lines()
            .map(str::trim)
            .skip_while(|line| line.is_empty());
        if !lines
            .next()
            .is_some_and(|line| line.eq_ignore_ascii_case("GIMP Palette"))
        {
            return Err("Missing GIMP Palette header".into());
        }
        let mut colors = Vec::new();
        for line in lines {
            if line.is_empty()
                || line.starts_with('#')
                || line.starts_with("Name:")
                || line.starts_with("Columns:")
            {
                continue;
            }
            let parts: Vec<_> = line.split_whitespace().collect();
            if parts.len() < 3 {
                return Err(format!("Invalid GPL color: {line}"));
            }
            let channel = |s: &str| s.parse::<u16>().ok().and_then(|v| u8::try_from(v).ok());
            let (Some(r), Some(g), Some(b)) = (channel(parts[0]), channel(parts[1]), channel(parts[2]))
            else {
                return Err(format!("Invalid GPL RGB values: {line}"));
            };
            if colors.len() == MAX_COLORS_PER_PALETTE {
                return Err(format!("Too many colors (max {MAX_COLORS_PER_PALETTE})"));
            }
            colors.push([r, g, b, 255]);
        }
        if colors.is_empty() {
            Err("GIMP Palette contains no colors".into())
        } else {
            Ok(colors)
        }
    }

    fn reference_parse_jasc_pal_text(text: &str) -> Result<Vec<[u8; 4]>, String> {
        let mut lines = strip_bom(text)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty());
        let Some(header) = lines.next() else {
            return Err("Empty JASC-PAL file".to_string());
        };
        if !header.eq_ignore_ascii_case("JASC-PAL") {
            return Err("Not a JASC-PAL file (missing JASC-PAL header)".to_string());
        }
        let Some(_version) = lines.next() else {
            return Err("JASC-PAL missing version line".to_string());
        };
        let Some(count_line) = lines.next() else {
            return Err("JASC-PAL missing color count".to_string());
        };
        let declared: usize = count_line
            .parse()
            .map_err(|_| format!("JASC-PAL invalid color count: {count_line}"))?;
        if declared > MAX_COLORS_PER_PALETTE {
            return Err(format!("Too many colors (max {MAX_COLORS_PER_PALETTE})"));
        }
        let mut colors = Vec::with_capacity(declared);
        for line in lines {
            if line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 3 {
                continue;
            }
            let channel = |s: &str| s.parse::<u16>().ok().and_then(|v| u8::try_from(v).ok());
            let (Some(r), Some(g), Some(b)) = (channel(parts[0]), channel(parts[1]), channel(parts[2]))
            else {
                return Err(format!("JASC-PAL invalid RGB triple: {line}"));
            };
            if colors.len() >= MAX_COLORS_PER_PALETTE {
                return Err(format!("Too many colors (max {MAX_COLORS_PER_PALETTE})"));
            }
            colors.push([r, g, b, 255]);
            if colors.len() == declared {
                break;
            }
        }
        if colors.is_empty() {
            Err("JASC-PAL contained no colors".to_string())
        } else {
            Ok(colors)
        }
    }

    fn reference_merge_missing_builtin_presets(book: &mut PaletteBook) -> bool {
        let builtins = PaletteBook::new_builtin_only().entries;
        let deleted: std::collections::HashSet<String> = book
            .deleted_builtin_palettes
            .iter()
            .filter(|name| name.as_str() != BUILTIN_PALETTE_NAME)
            .cloned()
            .collect();
        let mut changed = false;
        for entry in &mut book.entries {
            if entry.builtin_id.is_none()
                && is_builtin_preset_name(&entry.name)
                && !deleted.contains(&entry.name)
            {
                entry.builtin_id = Some(entry.name.clone());
                changed = true;
            }
        }
        let before = book.entries.len();
        book.entries.retain(|e| {
            e.builtin_id
                .as_deref()
                .is_none_or(|id| !deleted.contains(id))
        });
        if book.entries.len() != before {
            changed = true;
        }
        let mut present: std::collections::HashSet<String> = book
            .entries
            .iter()
            .filter_map(|e| e.builtin_id.clone())
            .collect();
        for bp in builtins {
            let id = bp.builtin_id.clone().unwrap_or_else(|| bp.name.clone());
            if present.contains(&id) || deleted.contains(&id) {
                continue;
            }
            present.insert(id);
            book.entries.push(bp);
            changed = true;
        }
        book.clamp_active();
        changed
    }

    #[test]
    fn lospec_pico8_style() {
        let text = "#000000\n#1D2B53\n#7E2553\n";
        let v = parse_hex_palette_text(text).unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0], [0, 0, 0, 255]);
        assert_eq!(v[1], [0x1d, 0x2b, 0x53, 255]);
    }

    #[test]
    fn pico8_bare_hex_lines() {
        let text = "000000\n1D2B53\n7E2553\n";
        let v = parse_hex_palette_text(text).unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0], [0, 0, 0, 255]);
        assert_eq!(v[1], [0x1d, 0x2b, 0x53, 255]);
        assert_eq!(v[2], [0x7e, 0x25, 0x53, 255]);
    }

    #[test]
    fn rgb_short_form() {
        let v = parse_hex_palette_text("#f0a\n").unwrap();
        assert_eq!(v[0], [0xff, 0x00, 0xaa, 255]);
    }

    #[test]
    fn with_alpha() {
        let v = parse_hex_palette_text("#10203040\n").unwrap();
        assert_eq!(v[0], [0x10, 0x20, 0x30, 0x40]);
    }

    #[test]
    fn builtin_book_includes_presets() {
        let book = PaletteBook::new_builtin_only();
        assert_eq!(book.entries.len(), 6);
        assert_eq!(book.entries[1].name, "Pico-8");
        assert_eq!(book.entries[1].colors.len(), 16);
        assert_eq!(book.entries[2].colors.len(), 32);
        assert_eq!(book.entries[2].name, "Endesga 32");
    }

    #[test]
    fn merge_presets_after_old_save() {
        let mut book =
            PaletteBook::from_loaded(vec![NamedPalette::new("Default", vec![[0, 0, 0, 255]])], 0);
        assert_eq!(book.entries.len(), 1);
        assert!(book.merge_missing_builtin_presets());
        assert_eq!(book.entries.len(), 6);
        assert!(book.entries.iter().any(|e| e.name == "Pico-8"));
        assert!(!book.merge_missing_builtin_presets());
    }

    #[test]
    fn t19_from_loaded_filters_truncates_clamps_and_falls_back() {
        let long_colors = vec![[1, 2, 3, 255]; MAX_COLORS_PER_PALETTE + 20];
        let book = PaletteBook::from_loaded(
            vec![
                NamedPalette::new("", vec![[0, 0, 0, 255]]),
                NamedPalette::new("Empty", vec![]),
                NamedPalette::new("Valid", long_colors),
            ],
            99,
        );
        assert_eq!(book.entries.len(), 1);
        assert_eq!(book.entries[0].name, "Valid");
        assert_eq!(book.entries[0].colors.len(), MAX_COLORS_PER_PALETTE);
        assert_eq!(book.active, 0);

        let fallback = PaletteBook::from_loaded(vec![NamedPalette::new("", vec![])], 0);
        assert_eq!(fallback, PaletteBook::new_builtin_only());
    }

    #[test]
    fn t19_append_color_to_active_respects_limit() {
        let mut book = PaletteBook::new_builtin_only();
        let initial = book.active_colors().len();
        for i in 0..(MAX_COLORS_PER_PALETTE - initial) {
            assert!(book.append_color_to_active([i as u8, 0, 0, 255]));
        }
        assert_eq!(book.active_colors().len(), MAX_COLORS_PER_PALETTE);
        assert!(!book.append_color_to_active([255, 255, 255, 255]));
    }

    #[test]
    fn t19_push_rename_and_remove_protections() {
        let mut book = PaletteBook::new_builtin_only();
        book.push_palette("  Trimmed  ", vec![[1, 2, 3, 255]]);
        assert_eq!(book.active_palette().name, "Trimmed");
        book.push_palette("   ", vec![[4, 5, 6, 255]]);
        assert_eq!(book.active_palette().name, "Imported");

        assert!(!book.remove_at(0));
        let idx = book.active;
        assert!(book.rename(idx, "  Renamed  "));
        assert_eq!(book.entries[idx].name, "Renamed");
        assert!(!book.rename(idx, "   "));
        assert!(!book.rename(999, "Nope"));

        assert!(book.remove_at(idx));
        assert_eq!(book.active, idx - 1);

        let custom = book.entries.len();
        book.push_palette("Two", vec![[0, 0, 0, 255], [255, 255, 255, 255]]);
        assert!(book.remove_color_at(custom, 0));
        assert!(!book.remove_color_at(custom, 0));
        assert_eq!(book.entries[custom].colors.len(), 1);
    }

    #[test]
    fn t20_format_hex_palette_roundtrip() {
        let colors = [[0xff, 0x00, 0x00, 255], [0x12, 0x34, 0x56, 0x80]];
        let text = format_hex_palette(&colors);
        assert_eq!(text, "#ff0000\n#12345680\n");
        let parsed = parse_hex_palette_text(&text).unwrap();
        assert_eq!(parsed, colors);
    }

    #[test]
    fn t20_parse_hex_palette_text_comments_and_whitespace() {
        let input = "; comment\n\n#ff0000, #00ff00  0000ff\n#fff";
        let colors = parse_hex_palette_text(input).unwrap();
        assert_eq!(
            colors,
            vec![
                [0xff, 0x00, 0x00, 255],
                [0x00, 0xff, 0x00, 255],
                [0x00, 0x00, 0xff, 255],
                [0xff, 0xff, 0xff, 255],
            ]
        );
    }

    #[test]
    fn t20_parse_hex_palette_text_4digit_rgba() {
        assert_eq!(
            parse_hex_palette_text("#f08a").unwrap(),
            vec![[0xff, 0x00, 0x88, 0xaa]]
        );
    }

    #[test]
    fn t20_parse_hex_palette_text_errors() {
        assert!(parse_hex_palette_text("").is_err());
        assert!(parse_hex_palette_text("; only comment\n").is_err());
        assert!(parse_hex_palette_text("#ffgg00").is_err());
        assert!(parse_hex_palette_text("# comment only\n").is_err());

        let too_many: Vec<[u8; 4]> = (0..=MAX_COLORS_PER_PALETTE)
            .map(|i| [i as u8, 0, 0, 255])
            .collect();
        let err = parse_hex_palette_text(&format_hex_palette(&too_many)).unwrap_err();
        assert!(err.contains("Too many colors"));
    }

    #[test]
    fn t20_hash_comments_and_english_hex_words_are_skipped() {
        let input = "# Pico-8 export\n#ff0000\nadd bad fade cafe beef dead\n0000ff\n";
        let colors = parse_hex_palette_text(input).unwrap();
        assert_eq!(
            colors,
            vec![[0xff, 0x00, 0x00, 255], [0x00, 0x00, 0xff, 255]]
        );
    }

    #[test]
    fn t20_jasc_pal_import() {
        let text = "JASC-PAL\n0100\n3\n255 0 0\n0 128 0\n0 0 255\n";
        let colors = parse_jasc_pal_text(text).unwrap();
        assert_eq!(
            colors,
            vec![[255, 0, 0, 255], [0, 128, 0, 255], [0, 0, 255, 255]]
        );
        // Hex parser must not treat version `0100` or decimal channels as colors.
        assert!(parse_hex_palette_text(text).is_err());
    }

    #[test]
    fn t19_deleted_builtin_presets_are_not_merged_back() {
        let mut book = PaletteBook::from_loaded(
            vec![
                NamedPalette::new("Default", vec![[0, 0, 0, 255]]),
                NamedPalette::new("Pico-8", PICO8_COLORS.to_vec()),
                NamedPalette::new("Custom", vec![[1, 2, 3, 255]]),
            ],
            0,
        );
        assert!(book.remove_at(1));
        assert!(book.deleted_builtin_palettes.iter().any(|n| n == "Pico-8"));
        assert!(book.merge_missing_builtin_presets());
        assert!(!book.entries.iter().any(|e| e.name == "Pico-8"));
        assert!(book.entries.iter().any(|e| e.name == "Endesga 32"));
    }

    fn reload_book(book: &PaletteBook) -> PaletteBook {
        let mut loaded = PaletteBook::from_loaded(book.entries.clone(), book.active);
        loaded.deleted_builtin_palettes = book.deleted_builtin_palettes.clone();
        loaded.merge_missing_builtin_presets();
        loaded
    }

    #[test]
    fn renamed_builtin_palette_does_not_resurrect_on_reload() {
        let mut book = PaletteBook::new_builtin_only();
        let pico = book
            .entries
            .iter()
            .position(|p| p.name == "Pico-8")
            .unwrap();
        assert!(book.rename(pico, "Retro"));
        assert_eq!(book.entries[pico].builtin_id.as_deref(), Some("Pico-8"));

        let reloaded = reload_book(&book);
        assert_eq!(reloaded.entries.len(), 6);
        assert!(!reloaded.entries.iter().any(|p| p.name == "Pico-8"));
        assert!(reloaded.entries.iter().any(|p| p.name == "Retro"));

        let mut book = reloaded;
        let retro = book.entries.iter().position(|p| p.name == "Retro").unwrap();
        assert!(book.remove_at(retro));
        assert!(book.deleted_builtin_palettes.iter().any(|n| n == "Pico-8"));
        let reloaded = reload_book(&book);
        assert_eq!(reloaded.entries.len(), 5);
        assert!(!reloaded.entries.iter().any(|p| p.name == "Pico-8"));
        assert!(!reloaded.entries.iter().any(|p| p.name == "Retro"));
    }

    #[test]
    fn renamed_default_slot_is_not_duplicated_on_reload() {
        let mut book = PaletteBook::new_builtin_only();
        assert!(book.rename(0, "Mine"));
        let reloaded = reload_book(&book);
        assert_eq!(reloaded.entries.len(), 6);
        assert_eq!(reloaded.entries[0].name, "Mine");
        assert!(!reloaded.entries.iter().any(|p| p.name == "Default"));
    }

    #[test]
    fn deleted_builtin_is_removed_even_on_fallback_load() {
        let mut book = PaletteBook::new_builtin_only();
        book.deleted_builtin_palettes = vec!["Pico-8".into()];
        assert!(book.merge_missing_builtin_presets());
        assert_eq!(book.entries.len(), 5);
        assert!(!book.entries.iter().any(|p| p.name == "Pico-8"));

        let mut book = PaletteBook::new_builtin_only();
        book.deleted_builtin_palettes = vec!["Default".into(), "Pico-8".into()];
        book.merge_missing_builtin_presets();
        assert!(book.entries.iter().any(|p| p.name == "Default"));
        assert!(!book.entries.iter().any(|p| p.name == "Pico-8"));
    }

    #[test]
    fn legacy_builtin_entries_without_ids_keep_identity() {
        let legacy: Vec<NamedPalette> = serde_json::from_str(
            r#"[{"name":"Default","colors":[[0,0,0,255]]},{"name":"Pico-8","colors":[[1,2,3,255]]},{"name":"Custom","colors":[[4,5,6,255]]}]"#,
        )
        .unwrap();
        let mut book = PaletteBook::from_loaded(legacy, 0);
        book.merge_missing_builtin_presets();
        let pico = book
            .entries
            .iter()
            .position(|p| p.name == "Pico-8")
            .unwrap();
        assert_eq!(book.entries[pico].builtin_id.as_deref(), Some("Pico-8"));
        assert!(book.rename(pico, "Retro"));
        let reloaded = reload_book(&book);
        assert_eq!(reloaded.entries.len(), 7);
        assert!(!reloaded.entries.iter().any(|p| p.name == "Pico-8"));
        assert!(reloaded.entries.iter().any(|p| p.name == "Retro"));

        // A legacy custom palette that happens to share a deleted built-in's name is kept.
        let legacy: Vec<NamedPalette> = serde_json::from_str(
            r#"[{"name":"Default","colors":[[0,0,0,255]]},{"name":"Pico-8","colors":[[1,2,3,255]]}]"#,
        )
        .unwrap();
        let mut book = PaletteBook::from_loaded(legacy, 0);
        book.deleted_builtin_palettes = vec!["Pico-8".into()];
        book.merge_missing_builtin_presets();
        let pico: Vec<_> = book.entries.iter().filter(|p| p.name == "Pico-8").collect();
        assert_eq!(pico.len(), 1);
        assert_eq!(pico[0].colors, vec![[1, 2, 3, 255]]);
    }

    #[test]
    fn named_palette_builtin_id_serde_roundtrip() {
        let book = PaletteBook::new_builtin_only();
        let json = serde_json::to_string(&book.entries).unwrap();
        let restored: Vec<NamedPalette> = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, book.entries);
        assert_eq!(restored[1].builtin_id.as_deref(), Some("Pico-8"));
        let legacy: NamedPalette =
            serde_json::from_str(r#"{"name":"Custom","colors":[[1,2,3,255]]}"#).unwrap();
        assert_eq!(legacy.builtin_id, None);
    }

    #[test]
    fn bom_and_leading_blank_lines_are_handled() {
        let hex = "\u{feff}#000000\n#1D2B53\n";
        assert_eq!(
            parse_palette_bytes(hex.as_bytes()).unwrap(),
            vec![[0, 0, 0, 255], [0x1d, 0x2b, 0x53, 255]]
        );
        let gpl = "\u{feff}GIMP Palette\nName: x\n1 2 3\n";
        assert_eq!(
            parse_palette_bytes(gpl.as_bytes()).unwrap(),
            vec![[1, 2, 3, 255]]
        );
        let jasc = "\u{feff}JASC-PAL\n0100\n1\n255 0 0\n";
        assert_eq!(
            parse_palette_bytes(jasc.as_bytes()).unwrap(),
            vec![[255, 0, 0, 255]]
        );
        let blank_gpl = "\n\n  \nGIMP Palette\n4 5 6\n";
        assert_eq!(
            parse_palette_bytes(blank_gpl.as_bytes()).unwrap(),
            vec![[4, 5, 6, 255]]
        );
        let blank_jasc = "\nJASC-PAL\n0100\n1\n0 255 0\n";
        assert_eq!(
            parse_palette_bytes(blank_jasc.as_bytes()).unwrap(),
            vec![[0, 255, 0, 255]]
        );
        assert_eq!(
            parse_hex_palette_text("\u{feff}#ffffff\n").unwrap(),
            vec![[255, 255, 255, 255]]
        );
        assert_eq!(
            parse_gpl_text("\u{feff}GIMP Palette\n7 8 9\n").unwrap(),
            vec![[7, 8, 9, 255]]
        );
    }

    #[test]
    fn shared_recent_color_helper_dedupes_and_caps_at_eight() {
        let mut recents = Vec::new();
        for i in 0..10u8 {
            push_recent_color(&mut recents, [i, 0, 0, 255]);
        }
        assert_eq!(RECENT_COLOR_CAP, 8);
        assert_eq!(recents.len(), 8);
        assert_eq!(recents[0], [9, 0, 0, 255]);
        assert_eq!(recents[7], [2, 0, 0, 255]);
        push_recent_color(&mut recents, [5, 0, 0, 255]);
        assert_eq!(recents[0], [5, 0, 0, 255]);
        assert_eq!(recents.len(), 8);
    }

    #[test]
    fn hex_palette_parser_matches_reference_tokenizer() {
        let cases = [
            "",
            "; only comment\n",
            "# comment only\n",
            "#ffgg00\n",
            "#ff0000\n#00ff00, #0000ff  add cafe\n#fff\n",
            "\u{feff}#10203040\n #f08a \n",
            "000000\n1D2B53\n7E2553\n",
            "# Pico-8 export\n#000000, #1D2B53; trailing\nadd bad fade cafe beef dead\n0000ff\n",
            "FF004D\n0x123456\n#ab\n#12345\n#gg0000\n",
            "  #aaaaaa   ,,  , #bbbbbb  \r\n\n\t#cccccc\t\n",
            "#",
            "# #",
            "#deadbeef\n",
            "deadbeef\n",
            "aabbcc\n",
        ];
        for case in cases {
            assert_eq!(
                parse_hex_palette_text(case),
                reference_parse_hex_palette_text(case),
                "input: {case:?}"
            );
        }
        let too_many = (0..=MAX_COLORS_PER_PALETTE)
            .map(|i| format!("#{:06x}", i))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            parse_hex_palette_text(&too_many),
            reference_parse_hex_palette_text(&too_many)
        );
        let words = "facade decade beef dead f00 aaa bbbb #abc #abc1 #ff0000ff #ff0000ee\n";
        assert_eq!(
            parse_hex_palette_text(words),
            reference_parse_hex_palette_text(words)
        );
    }

    #[test]
    fn palette_formatters_match_reference_bytes() {
        let colors = [
            [0u8, 0, 0, 255],
            [255, 128, 3, 255],
            [12, 34, 56, 128],
            [0xab, 0xcd, 0xef, 0],
        ];
        for i in 0..=colors.len() {
            let slice = &colors[..i];
            assert_eq!(
                format_gpl_palette("Test", slice),
                reference_format_gpl_palette("Test", slice)
            );
            assert_eq!(format_jasc_pal(slice), reference_format_jasc_pal(slice));
            assert_eq!(
                format_hex_palette(slice),
                reference_format_hex_palette(slice)
            );
        }
        assert_eq!(
            format_hex_palette(&colors),
            "#000000\n#ff8003\n#0c223880\n#abcdef00\n"
        );
        for name in ["Test", "", "Palette 🎨 ünïcode"] {
            for count in [0usize, 1, colors.len()] {
                let slice = &colors[..count];
                assert_eq!(
                    format_ase_palette(name, slice),
                    reference_format_ase_palette(name, slice),
                    "name={name:?} count={count}"
                );
                if count > 0 {
                    let expected: Vec<[u8; 4]> = slice
                        .iter()
                        .map(|c| [c[0], c[1], c[2], 255])
                        .collect();
                    assert_eq!(
                        parse_ase_bytes(&format_ase_palette(name, slice)).unwrap(),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn gpl_and_jasc_parsers_handle_edge_cases_like_reference() {
        let gpl_cases = [
            "\u{feff}\n GIMP Palette \nName: x\nColumns: 8\n# hi\n1 2 3 azure\n255 255 255\n",
            "GIMP Palette\n1 2\n",
            "GIMP Palette\n1 2 300\n",
            "GIMP Palette\n+1 02 3\n",
            "GIMP Palette\n",
            "nope\n",
            "\n\n  \nGIMP Palette\n4 5 6\n",
        ];
        for case in gpl_cases {
            assert_eq!(
                parse_gpl_text(case),
                reference_parse_gpl_text(case),
                "gpl input: {case:?}"
            );
        }
        for case in gpl_cases.iter().filter(|c| !c.starts_with("nope")) {
            assert_eq!(
                parse_palette_bytes(case.as_bytes()),
                reference_parse_gpl_text(case),
                "gpl bytes: {case:?}"
            );
        }
        assert_eq!(
            parse_gpl_text(gpl_cases[0]).unwrap(),
            vec![[1, 2, 3, 255], [255, 255, 255, 255]]
        );
        assert_eq!(
            parse_gpl_text("GIMP Palette\n+1 02 3\n").unwrap(),
            vec![[1, 2, 3, 255]]
        );

        let jasc_cases = [
            "JASC-PAL\n0100\n3\n255 0 0\n0 128\n; c\n0 0 255\n9 9 9\n",
            "JASC-PAL\n0100\n1\n255 0 300\n",
            "JASC-PAL\n0100\n513\n",
            "\nJASC-PAL\n\n0100\n\n1\n\n0 255 0\n",
            "JASC-PAL\n0100\n0\n",
            "JASC-PAL\n",
            "JASC-PAL\n0100\nx\n",
        ];
        for case in jasc_cases {
            assert_eq!(
                parse_jasc_pal_text(case),
                reference_parse_jasc_pal_text(case),
                "jasc input: {case:?}"
            );
            assert_eq!(
                parse_palette_bytes(case.as_bytes()),
                reference_parse_jasc_pal_text(case),
                "jasc bytes: {case:?}"
            );
        }
        assert_eq!(
            parse_jasc_pal_text(jasc_cases[0]).unwrap(),
            vec![[255, 0, 0, 255], [0, 0, 255, 255], [9, 9, 9, 255]]
        );
        assert_eq!(
            parse_palette_bytes(jasc_cases[3].as_bytes()).unwrap(),
            vec![[0, 255, 0, 255]]
        );
        assert_eq!(
            parse_palette_bytes("\n\n  \nGIMP Palette\n4 5 6\n".as_bytes()).unwrap(),
            vec![[4, 5, 6, 255]]
        );
        assert!(parse_palette_bytes(b"").is_err());
    }

    #[test]
    fn merge_missing_builtin_presets_matches_reference() {
        let cases: Vec<PaletteBook> = vec![
            PaletteBook::from_loaded(
                vec![NamedPalette::new("Default", vec![[0, 0, 0, 255]])],
                0,
            ),
            {
                let mut b = PaletteBook::new_builtin_only();
                b.deleted_builtin_palettes = vec!["Pico-8".into(), "Default".into()];
                b
            },
            {
                let mut b = PaletteBook::new_builtin_only();
                b.rename(1, "Retro");
                b.remove_at(2);
                b
            },
            {
                let mut b = PaletteBook::from_loaded(
                    vec![
                        NamedPalette::new("Default", vec![[0, 0, 0, 255]]),
                        NamedPalette::new("Pico-8", vec![[1, 2, 3, 255]]),
                        NamedPalette::new("Custom", vec![[4, 5, 6, 255]]),
                    ],
                    1,
                );
                b.deleted_builtin_palettes = vec!["Pico-8".into()];
                b
            },
        ];
        for case in cases {
            let mut old = PaletteBook {
                entries: case.entries.clone(),
                active: case.active,
                deleted_builtin_palettes: case.deleted_builtin_palettes.clone(),
            };
            let mut new = PaletteBook {
                entries: case.entries.clone(),
                active: case.active,
                deleted_builtin_palettes: case.deleted_builtin_palettes.clone(),
            };
            let old_changed = reference_merge_missing_builtin_presets(&mut old);
            let new_changed = new.merge_missing_builtin_presets();
            assert_eq!(new_changed, old_changed);
            assert_eq!(new, old);
        }
    }

    #[test]
    fn move_color_matches_remove_insert_for_all_pairs() {
        for len in 0..=5usize {
            for from in 0..=len {
                for to in 0..=len {
                    let mut book = PaletteBook {
                        entries: vec![NamedPalette::new(
                            "x",
                            (0..len).map(|i| [i as u8, 0, 0, 255]).collect(),
                        )],
                        active: 0,
                        deleted_builtin_palettes: Vec::new(),
                    };
                    let mut reference = book.entries[0].colors.clone();
                    let moved = book.move_color(0, from, to);
                    let expected = if from < len && to < len && from != to {
                        let c = reference.remove(from);
                        reference.insert(to, c);
                        true
                    } else {
                        false
                    };
                    assert_eq!(moved, expected, "len={len} from={from} to={to}");
                    assert_eq!(book.entries[0].colors, reference, "len={len} from={from} to={to}");
                }
            }
        }
    }

    #[test]
    fn parse_hex_color_digits_rejects_oversized_and_invalid_tokens() {
        assert_eq!(parse_hex_color_digits(&vec![b'f'; 100_000], 255), None);
        assert_eq!(parse_hex_color_digits(b"ff0000g0", 255), None);
        assert_eq!(parse_hex_color_digits(b"1234567", 255), None);
    }

    #[test]
    fn builtin_presets_table_is_single_source_of_truth() {
        let book = PaletteBook::new_builtin_only();
        assert_eq!(book.entries.len(), BUILTIN_PRESETS.len());
        for (entry, (name, colors)) in book.entries.iter().zip(BUILTIN_PRESETS.iter()) {
            assert_eq!(entry.name, *name);
            assert_eq!(entry.builtin_id.as_deref(), Some(*name));
            assert_eq!(entry.colors, colors.to_vec());
        }
        assert_eq!(
            BUILTIN_PRESETS.map(|(name, _)| name),
            [
                "Default",
                "Pico-8",
                "Endesga 32",
                "Sweetie 16",
                "DawnBringer 16",
                "Game Boy"
            ]
        );
    }

    #[test]
    #[ignore]
    fn bench_palette_parse_and_format() {
        let colors: Vec<[u8; 4]> = (0..MAX_COLORS_PER_PALETTE)
            .map(|i| {
                [
                    (i * 7) as u8,
                    (i * 13) as u8,
                    (i * 29) as u8,
                    if i % 3 == 0 { 255 } else { (i * 5) as u8 },
                ]
            })
            .collect();
        let hex = format_hex_palette(&colors);
        let gpl = format_gpl_palette("Bench", &colors);
        let jasc = format_jasc_pal(&colors);
        let ase = format_ase_palette("Bench", &colors);
        let iters = 200u32;
        let mut sink = 0usize;
        let mut bench_pair = |name: &str,
                              mut old: Box<dyn FnMut() -> usize>,
                              mut new: Box<dyn FnMut() -> usize>| {
            let start = std::time::Instant::now();
            for _ in 0..iters {
                sink += old();
            }
            let old_avg = start.elapsed() / iters;
            let start = std::time::Instant::now();
            for _ in 0..iters {
                sink += new();
            }
            let new_avg = start.elapsed() / iters;
            println!(
                "{name}: old {} ns/op, new {} ns/op",
                old_avg.as_nanos(),
                new_avg.as_nanos()
            );
        };
        bench_pair(
            "parse_hex_palette_text(512)",
            Box::new(|| reference_parse_hex_palette_text(&hex).unwrap().len()),
            Box::new(|| parse_hex_palette_text(&hex).unwrap().len()),
        );
        bench_pair(
            "parse_gpl_text(512)",
            Box::new(|| reference_parse_gpl_text(&gpl).unwrap().len()),
            Box::new(|| parse_gpl_text(&gpl).unwrap().len()),
        );
        bench_pair(
            "parse_jasc_pal_text(512)",
            Box::new(|| reference_parse_jasc_pal_text(&jasc).unwrap().len()),
            Box::new(|| parse_jasc_pal_text(&jasc).unwrap().len()),
        );
        bench_pair(
            "parse_ase_bytes(512)",
            Box::new(|| parse_ase_bytes(&ase).unwrap().len()),
            Box::new(|| parse_ase_bytes(&ase).unwrap().len()),
        );
        bench_pair(
            "format_hex_palette(512)",
            Box::new(|| reference_format_hex_palette(&colors).len()),
            Box::new(|| format_hex_palette(&colors).len()),
        );
        bench_pair(
            "format_gpl_palette(512)",
            Box::new(|| reference_format_gpl_palette("Bench", &colors).len()),
            Box::new(|| format_gpl_palette("Bench", &colors).len()),
        );
        bench_pair(
            "format_jasc_pal(512)",
            Box::new(|| reference_format_jasc_pal(&colors).len()),
            Box::new(|| format_jasc_pal(&colors).len()),
        );
        bench_pair(
            "format_ase_palette(512)",
            Box::new(|| reference_format_ase_palette("Bench", &colors).len()),
            Box::new(|| format_ase_palette("Bench", &colors).len()),
        );
        let legacy = PaletteBook::from_loaded(
            vec![NamedPalette::new("Default", vec![[0, 0, 0, 255]])],
            0,
        );
        bench_pair(
            "merge_missing_builtin_presets",
            Box::new(|| {
                let mut book = PaletteBook {
                    entries: legacy.entries.clone(),
                    active: legacy.active,
                    deleted_builtin_palettes: legacy.deleted_builtin_palettes.clone(),
                };
                reference_merge_missing_builtin_presets(&mut book) as usize
            }),
            Box::new(|| {
                let mut book = PaletteBook {
                    entries: legacy.entries.clone(),
                    active: legacy.active,
                    deleted_builtin_palettes: legacy.deleted_builtin_palettes.clone(),
                };
                book.merge_missing_builtin_presets() as usize
            }),
        );
        assert!(sink != usize::MAX);
    }

    #[test]
    fn shared_hex_digit_parser_preserves_alpha() {
        assert_eq!(parse_hex_color_digits(b"f00", 77), Some([255, 0, 0, 77]));
        assert_eq!(parse_hex_color_digits(b"f008", 77), Some([255, 0, 0, 0x88]));
        assert_eq!(parse_hex_color_digits(b"ff0000", 77), Some([255, 0, 0, 77]));
        assert_eq!(
            parse_hex_color_digits(b"ff000080", 77),
            Some([255, 0, 0, 0x80])
        );
        assert_eq!(parse_hex_color_digits(b"ff000", 77), None);
        assert_eq!(parse_hex_color_digits(b"gg0000", 77), None);
        assert_eq!(parse_hex_color_digits(b"", 77), None);
    }
}
