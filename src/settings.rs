//! Persistent app preferences (color theme, tool keybinds) under the platform config directory.

use crate::palette::{NamedPalette, PaletteBook};
use crate::state::AppState;
use crate::tools::ToolKind;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// Max paths kept in File → Recent Files and in settings.json.
pub const MAX_RECENT_FILES: usize = 5;

const CONFIG_DIR: &str = "wooly-paint";
const SETTINGS_FILE: &str = "settings.json";
const PALETTE_SCHEMA_VERSION: u32 = 2;
static SETTINGS_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Appearance preference stored as `"default"`, `"light"`, or `"dark"`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ColorTheme {
    #[default]
    System,
    Light,
    Dark,
}

impl ColorTheme {
    pub fn from_storage(s: &str) -> Self {
        match s.trim() {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }

    pub fn to_storage(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
            Self::System => "default",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct FileSettings {
    color_scheme: String,
    tool_keybinds: Vec<StoredBind>,
    recent_files: Vec<String>,
    palettes: Vec<NamedPalette>,
    active_palette: usize,
    show_pixel_grid: bool,
    gpu_compositing: bool,
    deleted_builtin_palettes: Vec<String>,
    palette_schema: u32,
    left_sidebar_width: f32,
    right_sidebar_width: f32,
    pressure_size: bool,
    pressure_opacity: bool,
    check_updates_on_launch: bool,
}

impl Default for FileSettings {
    fn default() -> Self {
        Self {
            color_scheme: String::new(),
            tool_keybinds: Vec::new(),
            recent_files: Vec::new(),
            palettes: Vec::new(),
            active_palette: 0,
            show_pixel_grid: false,
            gpu_compositing: false,
            deleted_builtin_palettes: Vec::new(),
            palette_schema: 0,
            left_sidebar_width: 236.0,
            right_sidebar_width: 228.0,
            pressure_size: true,
            pressure_opacity: false,
            check_updates_on_launch: true,
        }
    }
}

#[derive(Serialize)]
struct StoredBindRef {
    tool: &'static str,
    key: Option<char>,
}

/// Borrowed view of [`FileSettings`] for zero-clone serialization.
#[derive(Serialize)]
struct FileSettingsRef<'a> {
    color_scheme: &'static str,
    tool_keybinds: Vec<StoredBindRef>,
    recent_files: Vec<&'a str>,
    palettes: &'a [NamedPalette],
    active_palette: usize,
    show_pixel_grid: bool,
    gpu_compositing: bool,
    deleted_builtin_palettes: &'a [String],
    palette_schema: u32,
    left_sidebar_width: f32,
    right_sidebar_width: f32,
    pressure_size: bool,
    pressure_opacity: bool,
    check_updates_on_launch: bool,
}

#[derive(Serialize, Deserialize)]
struct StoredBind {
    tool: String,
    #[serde(default)]
    key: Option<String>,
}

fn config_path() -> &'static Path {
    static CONFIG_PATH: OnceLock<PathBuf> = OnceLock::new();
    CONFIG_PATH.get_or_init(|| {
        #[cfg(windows)]
        {
            let base = std::env::var_os("APPDATA")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    let mut h = std::env::var_os("USERPROFILE")
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from("."));
                    h.push("AppData");
                    h.push("Roaming");
                    h
                });
            return base.join(CONFIG_DIR).join(SETTINGS_FILE);
        }
        #[cfg(not(windows))]
        {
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
    })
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
        "Gradient" => Some(ToolKind::Gradient),
        "Line" => Some(ToolKind::Line),
        "Curve" => Some(ToolKind::Curve),
        "Rectangle" => Some(ToolKind::Rect),
        "Ellipse" => Some(ToolKind::Ellipse),
        "Polygon" => Some(ToolKind::Polygon),
        "Text" => Some(ToolKind::Text),
        "Select" => Some(ToolKind::SelectRect),
        "Ellipse select" => Some(ToolKind::SelectEllipse),
        "Lasso" => Some(ToolKind::SelectLasso),
        "Magic select" => Some(ToolKind::MagicSelect),
        "Crop" => Some(ToolKind::Crop),
        "Move" => Some(ToolKind::Move),
        "Hand" => Some(ToolKind::Hand),
        _ => None,
    }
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
            .filter(|c| !c.is_control() && !c.is_whitespace() && *c != '[' && *c != ']');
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

fn load_from_bytes(state: &mut AppState, bytes: &[u8]) -> (ColorTheme, bool) {
    let parsed: FileSettings = match serde_json::from_slice(bytes) {
        Ok(p) => p,
        Err(_) => return (ColorTheme::System, false),
    };
    if !parsed.tool_keybinds.is_empty() {
        state.tool_keybinds = merge_keybinds(&parsed.tool_keybinds);
    }
    let had_valid_palettes = parsed
        .palettes
        .iter()
        .any(|p| !p.name.is_empty() && !p.colors.is_empty());
    if !parsed.palettes.is_empty() {
        state.palette_book = PaletteBook::from_loaded(parsed.palettes, parsed.active_palette);
    }
    state.palette_book.deleted_builtin_palettes = parsed.deleted_builtin_palettes;
    let mut merged_presets = if parsed.palette_schema < PALETTE_SCHEMA_VERSION {
        state.palette_book.merge_missing_builtin_presets()
    } else {
        false
    };
    if !had_valid_palettes && !state.palette_book.deleted_builtin_palettes.is_empty() {
        let PaletteBook {
            entries,
            deleted_builtin_palettes: deleted,
            ..
        } = &mut state.palette_book;
        let before = entries.len();
        entries.retain(|p| !deleted.iter().any(|n| n == &p.name));
        if entries.len() != before {
            merged_presets = true;
            if entries.is_empty() {
                let mut fallback = PaletteBook::new_builtin_only();
                fallback
                    .entries
                    .retain(|p| !deleted.iter().any(|n| n == &p.name));
                if fallback.entries.is_empty() {
                    fallback = PaletteBook::new_builtin_only();
                    fallback.entries.truncate(1);
                }
                *entries = fallback.entries;
            }
            state.palette_book.clamp_active();
        }
    }
    state.show_pixel_grid = parsed.show_pixel_grid;
    state.gpu_compositing = parsed.gpu_compositing;
    state.left_sidebar_width = if parsed.left_sidebar_width.is_finite() {
        parsed.left_sidebar_width.clamp(196.0, 360.0)
    } else {
        236.0
    };
    state.right_sidebar_width = if parsed.right_sidebar_width.is_finite() {
        parsed.right_sidebar_width.clamp(196.0, 360.0)
    } else {
        228.0
    };
    state.pressure_size = parsed.pressure_size;
    state.pressure_opacity = parsed.pressure_opacity;
    state.check_updates_on_launch = parsed.check_updates_on_launch;
    state.recent_files = parsed
        .recent_files
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .take(MAX_RECENT_FILES)
        .collect();
    let theme = ColorTheme::from_storage(parsed.color_scheme.trim());
    state.color_theme = theme;
    (theme, merged_presets)
}

/// Load preferences into `state`, including [`AppState::color_theme`].
pub fn load_into(state: &mut AppState) -> ColorTheme {
    let Ok(bytes) = std::fs::read(config_path()) else {
        return state.color_theme;
    };
    let (theme, merged_presets) = load_from_bytes(state, &bytes);
    if merged_presets {
        persist(state);
    }
    theme
}

fn atomic_write(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(SETTINGS_FILE);
    let n = SETTINGS_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{file_name}.wooly-tmp-{}-{n}",
        std::process::id()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        if path.exists() && !path.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "destination is not a regular file",
            ));
        }
        std::fs::rename(&tmp, path)?;
        #[cfg(not(windows))]
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn file_settings_ref(state: &AppState) -> FileSettingsRef<'_> {
    FileSettingsRef {
        color_scheme: state.color_theme.to_storage(),
        tool_keybinds: state
            .tool_keybinds
            .iter()
            .map(|(t, k)| StoredBindRef {
                tool: tool_to_name(*t),
                key: *k,
            })
            .collect(),
        recent_files: state.recent_files.iter().filter_map(|p| p.to_str()).collect(),
        palettes: &state.palette_book.entries,
        active_palette: state.palette_book.active,
        show_pixel_grid: state.show_pixel_grid,
        gpu_compositing: state.gpu_compositing,
        deleted_builtin_palettes: &state.palette_book.deleted_builtin_palettes,
        palette_schema: PALETTE_SCHEMA_VERSION,
        left_sidebar_width: state.left_sidebar_width.clamp(196.0, 360.0),
        right_sidebar_width: state.right_sidebar_width.clamp(196.0, 360.0),
        pressure_size: state.pressure_size,
        pressure_opacity: state.pressure_opacity,
        check_updates_on_launch: state.check_updates_on_launch,
    }
}

#[cfg(test)]
fn file_settings(state: &AppState) -> FileSettings {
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
    FileSettings {
        color_scheme: state.color_theme.to_storage().to_string(),
        tool_keybinds: binds,
        recent_files,
        palettes: state.palette_book.entries.clone(),
        active_palette: state.palette_book.active,
        show_pixel_grid: state.show_pixel_grid,
        gpu_compositing: state.gpu_compositing,
        deleted_builtin_palettes: state.palette_book.deleted_builtin_palettes.clone(),
        palette_schema: PALETTE_SCHEMA_VERSION,
        left_sidebar_width: state.left_sidebar_width.clamp(196.0, 360.0),
        right_sidebar_width: state.right_sidebar_width.clamp(196.0, 360.0),
        pressure_size: state.pressure_size,
        pressure_opacity: state.pressure_opacity,
        check_updates_on_launch: state.check_updates_on_launch,
    }
}

#[cfg(not(test))]
fn log_error(message: &str) {
    #[cfg(debug_assertions)]
    eprintln!("{message}");
    let path = config_path().with_file_name("wooly-paint.log");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write;
        let _ = writeln!(file, "{message}");
    }
}

/// Serialize `state` and write it to `path` atomically unless the file already holds those bytes.
/// Returns `Ok(true)` when the file was written, `Ok(false)` when the write was skipped.
fn persist_to_path(state: &AppState, path: &Path) -> Result<bool, String> {
    let json = serde_json::to_string_pretty(&file_settings_ref(state))
        .map_err(|err| format!("wooly-paint: failed to serialize settings: {err}"))?;
    if std::fs::read(path).ok().as_deref() == Some(json.as_bytes()) {
        return Ok(false);
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !parent.is_dir() {
            std::fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "wooly-paint: failed to create settings dir {}: {err}",
                    parent.display()
                )
            })?;
        }
    }
    atomic_write(path, &json).map_err(|err| {
        format!(
            "wooly-paint: failed to persist settings to {}: {err}",
            path.display()
        )
    })?;
    Ok(true)
}

/// Write current preferences to disk (best-effort; logs I/O errors to a log file).
pub fn persist(state: &AppState) {
    #[cfg(test)]
    {
        let _ = state;
    }
    #[cfg(not(test))]
    {
        if let Err(message) = persist_to_path(state, config_path()) {
            log_error(&message);
        }
    }
}

/// Move `path` to the front of the recent list (deduped) and cap at [`MAX_RECENT_FILES`], without writing disk.
pub fn record_recent_open_no_persist(state: &mut AppState, path: PathBuf) {
    state.recent_files.retain(|p| p != &path);
    state.recent_files.insert(0, path);
    state.recent_files.truncate(MAX_RECENT_FILES);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn t04_tool_to_name_round_trip() {
        for tool in ToolKind::ALL {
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
    fn t04_color_theme_storage_mapping() {
        assert_eq!(ColorTheme::from_storage("light"), ColorTheme::Light);
        assert_eq!(ColorTheme::from_storage("dark"), ColorTheme::Dark);
        assert_eq!(ColorTheme::from_storage("default"), ColorTheme::System);
        assert_eq!(ColorTheme::from_storage(""), ColorTheme::System);
        assert_eq!(ColorTheme::from_storage("LIGHT"), ColorTheme::System);
        assert_eq!(ColorTheme::from_storage("UNKNOWN"), ColorTheme::System);
        assert_eq!(ColorTheme::Light.to_storage(), "light");
        assert_eq!(ColorTheme::Dark.to_storage(), "dark");
        assert_eq!(ColorTheme::System.to_storage(), "default");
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
        assert_eq!(result.len(), ToolKind::ALL.len());
        assert_eq!(result[0], (ToolKind::Brush, Some('q')));
        assert_eq!(result[1], (ToolKind::Pixel, None));
    }

    #[test]
    fn sidebar_widths_and_pressure_settings_round_trip_and_clamp() {
        let mut state = AppState::new();
        load_from_bytes(&mut state, b"{}");
        assert_eq!(state.left_sidebar_width, 236.0);
        assert_eq!(state.right_sidebar_width, 228.0);
        assert!(state.pressure_size);
        assert!(!state.pressure_opacity);

        state.left_sidebar_width = 999.0;
        state.right_sidebar_width = 50.0;
        state.pressure_size = false;
        state.pressure_opacity = true;
        let bytes = serde_json::to_vec(&file_settings(&state)).unwrap();
        let mut restored = AppState::new();
        load_from_bytes(&mut restored, &bytes);
        assert_eq!(restored.left_sidebar_width, 360.0);
        assert_eq!(restored.right_sidebar_width, 196.0);
        assert!(!restored.pressure_size);
        assert!(restored.pressure_opacity);
    }

    #[test]
    fn check_updates_on_launch_round_trips_and_defaults_true() {
        let mut state = AppState::new();
        load_from_bytes(&mut state, b"{}");
        assert!(state.check_updates_on_launch);
        state.check_updates_on_launch = false;
        let bytes = serde_json::to_vec(&file_settings(&state)).unwrap();
        let mut restored = AppState::new();
        load_from_bytes(&mut restored, &bytes);
        assert!(!restored.check_updates_on_launch);
    }

    #[test]
    fn merge_keybinds_rejects_reserved_bracket_keys() {
        let stored = vec![
            StoredBind {
                tool: "Brush".to_string(),
                key: Some("[".to_string()),
            },
            StoredBind {
                tool: "Pixel".to_string(),
                key: Some("]".to_string()),
            },
            StoredBind {
                tool: "Eraser".to_string(),
                key: Some("e".to_string()),
            },
        ];
        let result = merge_keybinds(&stored);
        assert_eq!(result[0], (ToolKind::Brush, None));
        assert_eq!(result[1], (ToolKind::Pixel, None));
        assert_eq!(result[2], (ToolKind::Eraser, Some('e')));
    }

    #[test]
    fn file_settings_default_matches_serde_defaults() {
        let default_value = serde_json::to_value(FileSettings::default()).unwrap();
        let parsed: FileSettings = serde_json::from_str("{}").unwrap();
        let parsed_value = serde_json::to_value(parsed).unwrap();
        assert_eq!(default_value, parsed_value);
        assert_eq!(FileSettings::default().left_sidebar_width, 236.0);
        assert_eq!(FileSettings::default().right_sidebar_width, 228.0);
        assert!(FileSettings::default().pressure_size);
        assert!(FileSettings::default().check_updates_on_launch);
    }

    #[test]
    fn palette_schema_prevents_resurrecting_renamed_builtin() {
        let mut state = AppState::default();
        let settings = serde_json::json!({
            "palette_schema": PALETTE_SCHEMA_VERSION,
            "palettes": [
                {"name": "Default", "colors": [[0, 0, 0, 255]]},
                {"name": "Retro", "colors": [[255, 0, 0, 255]]}
            ],
            "active_palette": 0
        });
        let (_theme, merged) = load_from_bytes(&mut state, settings.to_string().as_bytes());
        assert!(!merged);
        assert!(state.palette_book.entries.iter().any(|p| p.name == "Retro"));
        assert!(!state.palette_book.entries.iter().any(|p| p.name == "Pico-8"));
    }

    #[test]
    fn palette_schema_round_trips_in_file_settings() {
        let mut state = AppState::new();
        let bytes = serde_json::to_vec(&file_settings(&state)).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["palette_schema"], PALETTE_SCHEMA_VERSION);
        load_from_bytes(&mut state, &bytes);
        assert!(state.palette_book.entries.iter().any(|p| p.name == "Pico-8"));
    }

    #[test]
    fn fallback_palette_load_respects_deleted_builtins() {
        let mut state = AppState::default();
        let settings = serde_json::json!({
            "palette_schema": PALETTE_SCHEMA_VERSION,
            "palettes": [],
            "deleted_builtin_palettes": ["Pico-8", "Game Boy"]
        });
        let (_theme, merged) = load_from_bytes(&mut state, settings.to_string().as_bytes());
        assert!(merged);
        assert!(!state.palette_book.entries.iter().any(|p| p.name == "Pico-8"));
        assert!(!state.palette_book.entries.iter().any(|p| p.name == "Game Boy"));
        assert!(state.palette_book.entries.iter().any(|p| p.name == "Default"));
    }

    #[test]
    fn t06_load_bytes_corrupt_json() {
        let mut state = AppState::default();
        let (theme, merged) = load_from_bytes(&mut state, b"{corrupt");
        assert_eq!(theme, ColorTheme::System);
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
        assert_eq!(theme, ColorTheme::Dark);
        assert_eq!(state.color_theme, ColorTheme::Dark);
        assert!(merged);
        assert!(state.show_pixel_grid);
        assert_eq!(state.tool_keybinds[0], (ToolKind::Brush, Some('z')));
        assert!(state.palette_book.entries.iter().any(|p| p.name == "Custom"));
        assert!(state.palette_book.entries.iter().any(|p| p.name == "Pico-8"));
    }

    #[test]
    fn gpu_compositing_round_trips_without_persisting_session_overrides() {
        let mut state = AppState::new();
        load_from_bytes(&mut state, b"{}");
        assert!(!state.gpu_compositing_enabled());
        for enabled in [true, false] {
            state.gpu_compositing = enabled;
            state.gpu_compositing_override = Some(!enabled);
            assert_eq!(state.gpu_compositing_enabled(), !enabled);
            let bytes = serde_json::to_vec(&file_settings(&state)).unwrap();
            let mut restored = AppState::new();
            load_from_bytes(&mut restored, &bytes);
            assert_eq!(restored.gpu_compositing_enabled(), enabled);
        }
    }

    #[test]
    fn t06_load_bytes_partial_empty_json() {
        let mut state = AppState::default();
        let (theme, merged) = load_from_bytes(&mut state, b"{}");
        assert_eq!(theme, ColorTheme::System);
        assert!(!merged);
    }

    #[test]
    fn t06_deleted_builtin_palette_stays_deleted() {
        let mut state = AppState::default();
        let settings = serde_json::json!({
            "color_scheme": "light",
            "palettes": [
                {"name": "Default", "colors": [[0, 0, 0, 255]]},
                {"name": "Custom", "colors": [[255, 0, 0, 255]]}
            ],
            "active_palette": 0,
            "deleted_builtin_palettes": ["Pico-8", "Game Boy"]
        });
        let (theme, merged) = load_from_bytes(&mut state, settings.to_string().as_bytes());
        assert_eq!(theme, ColorTheme::Light);
        assert!(merged);
        assert!(!state.palette_book.entries.iter().any(|p| p.name == "Pico-8"));
        assert!(!state.palette_book.entries.iter().any(|p| p.name == "Game Boy"));
        assert!(state.palette_book.entries.iter().any(|p| p.name == "Endesga 32"));
        assert!(state
            .palette_book
            .deleted_builtin_palettes
            .iter()
            .any(|n| n == "Pico-8"));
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
        assert_eq!(theme, ColorTheme::Light);
        assert!(!merged);
        assert_eq!(state.recent_files.len(), MAX_RECENT_FILES);
        assert_eq!(state.recent_files, existing[..MAX_RECENT_FILES].to_vec());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t06_atomic_write_replaces_existing_file() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t06_atomic_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        let path = temp_dir.join("settings.json");
        fs::write(&path, b"old").unwrap();
        atomic_write(&path, "new-contents").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new-contents");
        let leftovers: Vec<_> = fs::read_dir(&temp_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "{leftovers:?}");
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn atomic_write_rejects_directory_destination() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t06_atomic_dir_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(temp_dir.join("settings.json")).unwrap();
        let err = atomic_write(&temp_dir.join("settings.json"), "x").unwrap_err();
        assert!(err.to_string().contains("not a regular file"));
        assert!(temp_dir.join("settings.json").is_dir());
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t06_config_path_uses_platform_config_dir() {
        let path = config_path();
        let s = path.to_string_lossy();
        assert!(s.ends_with("wooly-paint/settings.json") || s.ends_with("wooly-paint\\settings.json"));
        #[cfg(windows)]
        {
            assert!(
                std::env::var_os("APPDATA").is_some()
                    || s.contains("AppData")
                    || path.starts_with(".")
            );
        }
        #[cfg(not(windows))]
        {
            assert!(s.contains(".config") || std::env::var_os("XDG_CONFIG_HOME").is_some());
        }
        assert!(std::ptr::eq(config_path(), path));
    }

    #[test]
    fn borrowed_file_settings_serializes_identically_to_owned() {
        let mut state = AppState::new();
        state.color_theme = ColorTheme::Dark;
        state.show_pixel_grid = true;
        state.gpu_compositing = true;
        state.left_sidebar_width = 999.0;
        state.right_sidebar_width = 50.0;
        state.pressure_size = false;
        state.pressure_opacity = true;
        state.check_updates_on_launch = false;
        state.tool_keybinds[0].1 = Some('q');
        state.recent_files = vec![PathBuf::from("/tmp/one.ora"), PathBuf::from("two.png")];
        state
            .palette_book
            .entries
            .push(NamedPalette::new("Custom", vec![[1, 2, 3, 255]; 17]));
        state.palette_book.active = 2;
        state.palette_book.deleted_builtin_palettes =
            vec!["Pico-8".to_string(), "Game Boy".to_string()];

        let owned = serde_json::to_string_pretty(&file_settings(&state)).unwrap();
        let borrowed = serde_json::to_string_pretty(&file_settings_ref(&state)).unwrap();
        assert_eq!(owned, borrowed);

        let mut restored = AppState::new();
        load_from_bytes(&mut restored, borrowed.as_bytes());
        assert_eq!(restored.color_theme, ColorTheme::Dark);
        assert!(restored.show_pixel_grid);
        assert!(restored.gpu_compositing);
        assert_eq!(restored.left_sidebar_width, 360.0);
        assert_eq!(restored.right_sidebar_width, 196.0);
        assert!(!restored.pressure_size);
        assert!(restored.pressure_opacity);
        assert!(!restored.check_updates_on_launch);
        assert_eq!(restored.palette_book.active, 2);
        assert_eq!(restored.palette_book.deleted_builtin_palettes.len(), 2);
    }

    #[test]
    fn persist_to_path_skips_unchanged_and_writes_changed() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_persist_skip_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&temp_dir);
        let path = temp_dir.join("settings.json");
        let mut state = AppState::new();

        assert_eq!(persist_to_path(&state, &path), Ok(true));
        let first = fs::read(&path).unwrap();
        assert_eq!(
            String::from_utf8(first.clone()).unwrap(),
            serde_json::to_string_pretty(&file_settings_ref(&state)).unwrap()
        );

        assert_eq!(persist_to_path(&state, &path), Ok(false));
        assert_eq!(fs::read(&path).unwrap(), first);

        let external = br#"{"external": true}"#;
        fs::write(&path, external).unwrap();
        assert_eq!(persist_to_path(&state, &path), Ok(true));
        assert_eq!(fs::read(&path).unwrap(), first);

        state.show_pixel_grid = true;
        assert_eq!(persist_to_path(&state, &path), Ok(true));
        let changed = fs::read(&path).unwrap();
        assert_ne!(changed, first);
        let value: serde_json::Value = serde_json::from_slice(&changed).unwrap();
        assert_eq!(value["show_pixel_grid"], true);

        let leftovers: Vec<_> = fs::read_dir(&temp_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "{leftovers:?}");
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn persist_to_path_creates_parent_and_rejects_directory_destination() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_persist_parent_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&temp_dir);
        let path = temp_dir.join("nested").join("settings.json");
        let state = AppState::new();
        assert_eq!(persist_to_path(&state, &path), Ok(true));
        assert!(path.is_file());

        fs::create_dir_all(temp_dir.join("dir-dest").join("settings.json")).unwrap();
        let err = persist_to_path(&state, &temp_dir.join("dir-dest").join("settings.json"))
            .unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
        let _ = fs::remove_dir_all(&temp_dir);
    }
}
