//! Persistent app preferences (color theme, tool keybinds) under the XDG config directory.

use crate::palette::{NamedPalette, PaletteBook};
use crate::state::AppState;
use crate::tools::ToolKind;
use libadwaita::ColorScheme;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Max paths kept in File → Recent Files and in settings.json.
pub const MAX_RECENT_FILES: usize = 5;

const CONFIG_DIR: &str = "wooly-paint";
const SETTINGS_FILE: &str = "settings.json";

#[derive(Serialize, Deserialize, Default)]
struct FileSettings {
    #[serde(default)]
    color_scheme: String,
    #[serde(default)]
    tool_keybinds: Vec<StoredBind>,
    #[serde(default)]
    recent_files: Vec<String>,
    #[serde(default)]
    palettes: Vec<NamedPalette>,
    #[serde(default)]
    active_palette: usize,
    #[serde(default)]
    show_pixel_grid: bool,
}

#[derive(Serialize, Deserialize)]
struct StoredBind {
    tool: String,
    #[serde(default)]
    key: Option<String>,
}

fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let mut h = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            h.push(".config");
            h
        });
    base.join(CONFIG_DIR).join(SETTINGS_FILE)
}

fn tool_to_name(t: ToolKind) -> &'static str {
    t.display_name()
}

fn tool_from_name(s: &str) -> Option<ToolKind> {
    match s.trim() {
        "Brush" => Some(ToolKind::Brush),
        "Pixel" => Some(ToolKind::Pixel),
        "Eraser" => Some(ToolKind::Eraser),
        "Eyedropper" => Some(ToolKind::Eyedropper),
        "Fill" => Some(ToolKind::Fill),
        "Line" => Some(ToolKind::Line),
        "Rectangle" => Some(ToolKind::Rect),
        "Ellipse" => Some(ToolKind::Ellipse),
        "Select" => Some(ToolKind::SelectRect),
        "Magic select" => Some(ToolKind::MagicSelect),
        "Move" => Some(ToolKind::Move),
        "Hand" => Some(ToolKind::Hand),
        _ => None,
    }
}

fn normalized_theme(s: &str) -> &'static str {
    match s {
        "light" => "light",
        "dark" => "dark",
        _ => "default",
    }
}

fn parse_saved_color_scheme(bytes: &[u8]) -> &'static str {
    let Ok(parsed) = serde_json::from_slice::<FileSettings>(bytes) else {
        return "default";
    };
    normalized_theme(parsed.color_scheme.trim())
}

/// Read only the stored appearance value (`"default"`, `"light"`, or `"dark"`) without touching [`AppState`].
/// Used before `GtkApplication` exists so libadwaita can apply the scheme early.
pub(crate) fn saved_color_scheme_menu_value() -> &'static str {
    let path = config_path();
    let Ok(bytes) = std::fs::read(&path) else {
        return "default";
    };
    parse_saved_color_scheme(&bytes)
}

fn merge_keybinds(stored: &[StoredBind]) -> Vec<(ToolKind, Option<char>)> {
    let mut out = AppState::default_tool_keybinds();
    if stored.is_empty() {
        return out;
    }
    for b in stored {
        let Some(tool) = tool_from_name(&b.tool) else {
            continue;
        };
        let key = b
            .key
            .as_ref()
            .and_then(|s| s.chars().next())
            .map(|c| c.to_ascii_lowercase())
            .filter(|c| !c.is_control() && !c.is_whitespace());
        if let Some(idx) = out.iter().position(|(t, _)| *t == tool) {
            out[idx].1 = key;
        }
    }
    let mut seen = std::collections::HashSet::new();
    for i in 0..out.len() {
        if let Some(c) = out[i].1 {
            if !seen.insert(c) {
                out[i].1 = None;
            }
        }
    }
    out
}

fn color_scheme_to_storage(scheme: ColorScheme) -> &'static str {
    match scheme {
        ColorScheme::ForceLight | ColorScheme::PreferLight => "light",
        ColorScheme::ForceDark | ColorScheme::PreferDark => "dark",
        ColorScheme::Default => "default",
        _ => "default",
    }
}

fn load_from_bytes(state: &mut AppState, bytes: &[u8]) -> (&'static str, bool) {
    let parsed: FileSettings = match serde_json::from_slice(bytes) {
        Ok(p) => p,
        Err(_) => return ("default", false),
    };
    if !parsed.tool_keybinds.is_empty() {
        state.tool_keybinds = merge_keybinds(&parsed.tool_keybinds);
    }
    if !parsed.palettes.is_empty() {
        state.palette_book = PaletteBook::from_loaded(parsed.palettes, parsed.active_palette);
    }
    let merged_presets = state.palette_book.merge_missing_builtin_presets();
    state.show_pixel_grid = parsed.show_pixel_grid;
    state.recent_files = parsed
        .recent_files
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .take(MAX_RECENT_FILES)
        .collect();
    (normalized_theme(parsed.color_scheme.trim()), merged_presets)
}

/// Load preferences into `state` and return the color theme menu value (`"default"`, `"light"`, or `"dark"`).
pub fn load_into(state: &mut AppState) -> &'static str {
    let path = config_path();
    let Ok(bytes) = std::fs::read(&path) else {
        return "default";
    };
    let (theme, merged_presets) = load_from_bytes(state, &bytes);
    if merged_presets {
        persist(state);
    }
    theme
}

/// Write current preferences to disk (best-effort; ignores I/O errors).
pub fn persist(state: &AppState) {
    let scheme = libadwaita::StyleManager::default().color_scheme();
    let theme = color_scheme_to_storage(scheme);
    let binds: Vec<StoredBind> = state
        .tool_keybinds
        .iter()
        .map(|(t, k)| StoredBind {
            tool: tool_to_name(*t).to_string(),
            key: k.map(|c| c.to_string()),
        })
        .collect();
    let recent_files: Vec<String> = state
        .recent_files
        .iter()
        .filter_map(|p| p.to_str().map(str::to_owned))
        .collect();
    let data = FileSettings {
        color_scheme: theme.to_string(),
        tool_keybinds: binds,
        recent_files,
        palettes: state.palette_book.entries.clone(),
        active_palette: state.palette_book.active,
        show_pixel_grid: state.show_pixel_grid,
    };
    let path = config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(&data) {
        let _ = std::fs::write(path, json);
    }
}

/// Move `path` to the front of the recent list (deduped), cap at [`MAX_RECENT_FILES`], persist.
pub fn record_recent_open(state: &mut AppState, path: PathBuf) {
    state.recent_files.retain(|p| p != &path);
    state.recent_files.insert(0, path);
    state.recent_files.truncate(MAX_RECENT_FILES);
    persist(state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn t04_tool_to_name_round_trip() {
        let variants = [
            ToolKind::Brush,
            ToolKind::Pixel,
            ToolKind::Eraser,
            ToolKind::Eyedropper,
            ToolKind::Fill,
            ToolKind::Line,
            ToolKind::Rect,
            ToolKind::Ellipse,
            ToolKind::SelectRect,
            ToolKind::MagicSelect,
            ToolKind::Move,
            ToolKind::Hand,
        ];
        for tool in variants {
            let name = tool_to_name(tool);
            assert_eq!(tool_from_name(name), Some(tool), "round-trip {tool:?}");
        }
    }

    #[test]
    fn t04_tool_from_name_whitespace_and_unknown() {
        assert_eq!(tool_from_name("  Brush "), Some(ToolKind::Brush));
        assert_eq!(tool_from_name("\t\nPixel\r\n"), Some(ToolKind::Pixel));
        assert_eq!(tool_from_name(""), None);
        assert_eq!(tool_from_name("UnknownTool"), None);
        assert_eq!(tool_from_name("  Unknown  "), None);
    }

    #[test]
    fn t04_normalized_theme_mapping() {
        assert_eq!(normalized_theme("light"), "light");
        assert_eq!(normalized_theme("dark"), "dark");
        assert_eq!(normalized_theme(""), "default");
        assert_eq!(normalized_theme("default"), "default");
        assert_eq!(normalized_theme("LIGHT"), "default");
        assert_eq!(normalized_theme("UNKNOWN"), "default");
    }

    #[test]
    fn t04_color_scheme_to_storage_mapping() {
        assert_eq!(color_scheme_to_storage(ColorScheme::ForceLight), "light");
        assert_eq!(color_scheme_to_storage(ColorScheme::PreferLight), "light");
        assert_eq!(color_scheme_to_storage(ColorScheme::ForceDark), "dark");
        assert_eq!(color_scheme_to_storage(ColorScheme::PreferDark), "dark");
        assert_eq!(color_scheme_to_storage(ColorScheme::Default), "default");
    }

    #[test]
    fn t05_merge_keybinds_empty_stored_returns_default() {
        let result = merge_keybinds(&[]);
        assert_eq!(result, AppState::default_tool_keybinds());
    }

    #[test]
    fn t05_merge_keybinds_lowercases_and_none_keys() {
        let stored = vec![
            StoredBind {
                tool: "Brush".to_string(),
                key: Some("Z".to_string()),
            },
            StoredBind {
                tool: "Pixel".to_string(),
                key: None,
            },
        ];
        let result = merge_keybinds(&stored);
        assert_eq!(result[0], (ToolKind::Brush, Some('z')));
        assert_eq!(result[1], (ToolKind::Pixel, None));
    }

    #[test]
    fn t05_merge_keybinds_filters_whitespace_and_control() {
        let stored = vec![
            StoredBind {
                tool: "Brush".to_string(),
                key: Some(" \t\n".to_string()),
            },
            StoredBind {
                tool: "Pixel".to_string(),
                key: Some("\x07".to_string()),
            },
        ];
        let result = merge_keybinds(&stored);
        assert_eq!(result[0], (ToolKind::Brush, None));
        assert_eq!(result[1], (ToolKind::Pixel, None));
    }

    #[test]
    fn t05_merge_keybinds_deduplicates_and_ignores_unknown() {
        let stored = vec![
            StoredBind {
                tool: "Brush".to_string(),
                key: Some("q".to_string()),
            },
            StoredBind {
                tool: "Pixel".to_string(),
                key: Some("q".to_string()),
            },
            StoredBind {
                tool: "UnknownTool".to_string(),
                key: Some("x".to_string()),
            },
        ];
        let result = merge_keybinds(&stored);
        assert_eq!(result.len(), 12);
        assert_eq!(result[0], (ToolKind::Brush, Some('q')));
        assert_eq!(result[1], (ToolKind::Pixel, None));
    }

    #[test]
    fn t06_parse_color_scheme_valid_and_invalid() {
        assert_eq!(
            parse_saved_color_scheme(br#"{"color_scheme": "  light  "}"#),
            "light"
        );
        assert_eq!(parse_saved_color_scheme(br#"{"color_scheme": "dark"}"#), "dark");
        assert_eq!(
            parse_saved_color_scheme(br#"{"color_scheme": "system"}"#),
            "default"
        );
        assert_eq!(parse_saved_color_scheme(b"{not valid json"), "default");
    }

    #[test]
    fn t06_load_bytes_corrupt_json() {
        let mut state = AppState::default();
        let (theme, merged) = load_from_bytes(&mut state, b"{corrupt");
        assert_eq!(theme, "default");
        assert!(!merged);
        assert_eq!(state.palette_book.entries.len(), 6);
    }

    #[test]
    fn t06_load_bytes_full_settings() {
        let mut state = AppState::default();
        let settings = serde_json::json!({
            "color_scheme": "dark",
            "tool_keybinds": [{"tool": "Brush", "key": "Z"}],
            "palettes": [{"name": "Custom", "colors": [[255, 0, 0, 255]]}],
            "active_palette": 0,
            "show_pixel_grid": true
        });
        let bytes = settings.to_string();
        let (theme, merged) = load_from_bytes(&mut state, bytes.as_bytes());
        assert_eq!(theme, "dark");
        assert!(merged);
        assert!(state.show_pixel_grid);
        assert_eq!(state.tool_keybinds[0], (ToolKind::Brush, Some('z')));
        assert!(state.palette_book.entries.iter().any(|p| p.name == "Custom"));
        assert!(state.palette_book.entries.iter().any(|p| p.name == "Pico-8"));
    }

    #[test]
    fn t06_load_bytes_partial_empty_json() {
        let mut state = AppState::default();
        let (theme, merged) = load_from_bytes(&mut state, b"{}");
        assert_eq!(theme, "default");
        assert!(!merged);
    }

    #[test]
    fn t06_load_bytes_recent_files_filter_and_cap() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t06_recent_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let mut recent_files = Vec::new();
        recent_files.push(temp_dir.join("missing.png").to_string_lossy().to_string());
        let mut existing = Vec::new();
        for i in 0..7 {
            let p = temp_dir.join(format!("file_{i}.png"));
            fs::write(&p, b"x").unwrap();
            recent_files.push(p.to_string_lossy().to_string());
            existing.push(p);
        }

        let settings = serde_json::json!({
            "color_scheme": "light",
            "recent_files": recent_files
        });
        let mut state = AppState::default();
        let (theme, merged) = load_from_bytes(&mut state, settings.to_string().as_bytes());
        assert_eq!(theme, "light");
        assert!(!merged);
        assert_eq!(state.recent_files.len(), MAX_RECENT_FILES);
        assert_eq!(state.recent_files, existing[..MAX_RECENT_FILES].to_vec());

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
