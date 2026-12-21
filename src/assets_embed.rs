//! Embedded fonts, app icon, and lazily uploaded UI / tool icon textures.

use crate::tools::ToolKind;
use egui::{Color32, ColorImage, Context, IconData, TextureHandle, TextureOptions};
use std::collections::HashMap;

#[allow(dead_code)]
mod cursor_hotspots {
    include!(concat!(env!("OUT_DIR"), "/cursor_hotspots.rs"));
}
use cursor_hotspots::*;

const FONT_SANS: &[u8] = include_bytes!("../assets/fonts/AdwaitaSans-Regular.ttf");
const FONT_MONO: &[u8] = include_bytes!("../assets/fonts/AdwaitaMono-Regular.ttf");
const APP_ICON_PNG: &[u8] = include_bytes!("assets/icon.png");

/// Install Adwaita Sans / Mono as the primary proportional and monospace faces.
pub fn install_fonts(ctx: &Context) {
    let mut fonts = egui::FontDefinitions::default();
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
    ctx.set_fonts(fonts);
}

/// Decode `src/assets/icon.png` into window icon data.
pub fn load_app_icon() -> Option<IconData> {
    let img = image::load_from_memory(APP_ICON_PNG).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

/// Monochrome UI icons rasterized as white 48×48 PNGs and tinted at draw time.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiIcon {
    File,
    New,
    Open,
    Recent,
    Save,
    SaveAs,
    Close,
    Canvas,
    Resize,
    FlipX,
    FlipY,
    Rotate,
    Grid,
    Settings,
    Keybinds,
    Updates,
    Theme,
    ThemeDefault,
    ThemeLight,
    ThemeDark,
    Palettes,
    ImportHex,
    ExportHex,
    ManagePalettes,
    Image,
    Menu,
    PanelLeft,
    Layers,
    ZoomIn,
    ZoomOut,
    Plus,
    Minus,
    Eye,
    EyeOff,
    Trash,
    ChevronDown,
    ChevronUp,
    Undo,
    Redo,
    Copy,
    Scissors,
    Clipboard,
    Check,
    ArrowUp,
    ArrowDown,
    Merge,
    Swap,
    Lock,
    Unlock,
    AlphaLock,
    Sliders,
    LayersFlatten,
    EraserClear,
    Export,
    Tool(ToolKind),
}

impl UiIcon {
    pub fn png_bytes(self) -> &'static [u8] {
        match self {
            Self::File => include_bytes!(concat!(env!("OUT_DIR"), "/ui/file.png")),
            Self::New => include_bytes!(concat!(env!("OUT_DIR"), "/ui/new.png")),
            Self::Open => include_bytes!(concat!(env!("OUT_DIR"), "/ui/open.png")),
            Self::Recent => include_bytes!(concat!(env!("OUT_DIR"), "/ui/recent.png")),
            Self::Save => include_bytes!(concat!(env!("OUT_DIR"), "/ui/save.png")),
            Self::SaveAs => include_bytes!(concat!(env!("OUT_DIR"), "/ui/save_as.png")),
            Self::Close => include_bytes!(concat!(env!("OUT_DIR"), "/ui/close.png")),
            Self::Canvas => include_bytes!(concat!(env!("OUT_DIR"), "/ui/canvas.png")),
            Self::Resize => include_bytes!(concat!(env!("OUT_DIR"), "/ui/resize.png")),
            Self::FlipX => include_bytes!(concat!(env!("OUT_DIR"), "/ui/flip_x.png")),
            Self::FlipY => include_bytes!(concat!(env!("OUT_DIR"), "/ui/flip_y.png")),
            Self::Rotate => include_bytes!(concat!(env!("OUT_DIR"), "/ui/rotate.png")),
            Self::Grid => include_bytes!(concat!(env!("OUT_DIR"), "/ui/grid.png")),
            Self::Settings => include_bytes!(concat!(env!("OUT_DIR"), "/ui/settings.png")),
            Self::Keybinds => include_bytes!(concat!(env!("OUT_DIR"), "/ui/keybinds.png")),
            Self::Updates => include_bytes!(concat!(env!("OUT_DIR"), "/ui/updates.png")),
            Self::Theme => include_bytes!(concat!(env!("OUT_DIR"), "/ui/theme.png")),
            Self::ThemeDefault => include_bytes!(concat!(env!("OUT_DIR"), "/ui/theme_default.png")),
            Self::ThemeLight => include_bytes!(concat!(env!("OUT_DIR"), "/ui/theme_light.png")),
            Self::ThemeDark => include_bytes!(concat!(env!("OUT_DIR"), "/ui/theme_dark.png")),
            Self::Palettes => include_bytes!(concat!(env!("OUT_DIR"), "/ui/palettes.png")),
            Self::ImportHex => include_bytes!(concat!(env!("OUT_DIR"), "/ui/import_hex.png")),
            Self::ExportHex => include_bytes!(concat!(env!("OUT_DIR"), "/ui/export_hex.png")),
            Self::ManagePalettes => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/manage_palettes.png"))
            }
            Self::Image => include_bytes!(concat!(env!("OUT_DIR"), "/ui/image.png")),
            Self::Menu => include_bytes!(concat!(env!("OUT_DIR"), "/ui/menu.png")),
            Self::PanelLeft => include_bytes!(concat!(env!("OUT_DIR"), "/ui/panel_left.png")),
            Self::Layers => include_bytes!(concat!(env!("OUT_DIR"), "/ui/layers.png")),
            Self::ZoomIn => include_bytes!(concat!(env!("OUT_DIR"), "/ui/zoom_in.png")),
            Self::ZoomOut => include_bytes!(concat!(env!("OUT_DIR"), "/ui/zoom_out.png")),
            Self::Plus => include_bytes!(concat!(env!("OUT_DIR"), "/ui/plus.png")),
            Self::Minus => include_bytes!(concat!(env!("OUT_DIR"), "/ui/minus.png")),
            Self::Eye => include_bytes!(concat!(env!("OUT_DIR"), "/ui/eye.png")),
            Self::EyeOff => include_bytes!(concat!(env!("OUT_DIR"), "/ui/eye_off.png")),
            Self::Trash => include_bytes!(concat!(env!("OUT_DIR"), "/ui/trash.png")),
            Self::ChevronDown => include_bytes!(concat!(env!("OUT_DIR"), "/ui/chevron_down.png")),
            Self::ChevronUp => include_bytes!(concat!(env!("OUT_DIR"), "/ui/chevron_up.png")),
            Self::Undo => include_bytes!(concat!(env!("OUT_DIR"), "/ui/undo.png")),
            Self::Redo => include_bytes!(concat!(env!("OUT_DIR"), "/ui/redo.png")),
            Self::Copy => include_bytes!(concat!(env!("OUT_DIR"), "/ui/copy.png")),
            Self::Scissors => include_bytes!(concat!(env!("OUT_DIR"), "/ui/scissors.png")),
            Self::Clipboard => include_bytes!(concat!(env!("OUT_DIR"), "/ui/clipboard.png")),
            Self::Check => include_bytes!(concat!(env!("OUT_DIR"), "/ui/check.png")),
            Self::ArrowUp => include_bytes!(concat!(env!("OUT_DIR"), "/ui/arrow_up.png")),
            Self::ArrowDown => include_bytes!(concat!(env!("OUT_DIR"), "/ui/arrow_down.png")),
            Self::Merge => include_bytes!(concat!(env!("OUT_DIR"), "/ui/merge.png")),
            Self::Swap => include_bytes!(concat!(env!("OUT_DIR"), "/ui/swap.png")),
            Self::Lock => include_bytes!(concat!(env!("OUT_DIR"), "/ui/lock.png")),
            Self::Unlock => include_bytes!(concat!(env!("OUT_DIR"), "/ui/unlock.png")),
            Self::AlphaLock => include_bytes!(concat!(env!("OUT_DIR"), "/ui/alpha_lock.png")),
            Self::Sliders => include_bytes!(concat!(env!("OUT_DIR"), "/ui/sliders.png")),
            Self::LayersFlatten => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/layers_flatten.png"))
            }
            Self::EraserClear => include_bytes!(concat!(env!("OUT_DIR"), "/ui/eraser_clear.png")),
            Self::Export => include_bytes!(concat!(env!("OUT_DIR"), "/ui/export.png")),
            Self::Tool(ToolKind::Brush) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_brush.png"))
            }
            Self::Tool(ToolKind::Pixel) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_pixel.png"))
            }
            Self::Tool(ToolKind::Eraser) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_eraser.png"))
            }
            Self::Tool(ToolKind::Eyedropper) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_eyedropper.png"))
            }
            Self::Tool(ToolKind::Fill) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_fill.png"))
            }
            Self::Tool(ToolKind::Gradient) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_gradient.png"))
            }
            Self::Tool(ToolKind::Line) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_line.png"))
            }
            Self::Tool(ToolKind::Curve) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_curve.png"))
            }
            Self::Tool(ToolKind::Rect) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_rect.png"))
            }
            Self::Tool(ToolKind::Ellipse) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_ellipse.png"))
            }
            Self::Tool(ToolKind::Polygon) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_polygon.png"))
            }
            Self::Tool(ToolKind::Text) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_text.png"))
            }
            Self::Tool(ToolKind::SelectRect) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_select.png"))
            }
            Self::Tool(ToolKind::SelectEllipse) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_select_ellipse.png"))
            }
            Self::Tool(ToolKind::SelectLasso) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_lasso.png"))
            }
            Self::Tool(ToolKind::MagicSelect) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_wand.png"))
            }
            Self::Tool(ToolKind::Crop) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_crop.png"))
            }
            Self::Tool(ToolKind::Move) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_move.png"))
            }
            Self::Tool(ToolKind::Hand) => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_hand.png"))
            }
        }
    }

    fn texture_name(self) -> String {
        format!("ui-icon-{self:?}")
    }
}

impl std::hash::Hash for UiIcon {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        if let Self::Tool(tool) = self {
            tool.dropdown_index().hash(state);
        }
    }
}

fn decode_png_rgba(bytes: &[u8]) -> Option<ColorImage> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Some(ColorImage::from_rgba_unmultiplied(
        [w as usize, h as usize],
        img.as_raw(),
    ))
}

/// Lazily uploads white PNG icons as egui textures.
#[derive(Default)]
pub struct IconAtlas {
    textures: HashMap<UiIcon, TextureHandle>,
    cursor_textures: HashMap<u32, TextureHandle>,
}

impl IconAtlas {
    pub fn new() -> Self {
        Self {
            textures: HashMap::new(),
            cursor_textures: HashMap::new(),
        }
    }

    pub fn texture(&mut self, ctx: &Context, icon: UiIcon) -> TextureHandle {
        if let Some(handle) = self.textures.get(&icon) {
            return handle.clone();
        }
        let image = decode_png_rgba(icon.png_bytes()).unwrap_or_else(|| {
            ColorImage::from_rgba_unmultiplied([1, 1], &[0, 0, 0, 0])
        });
        let handle = ctx.load_texture(icon.texture_name(), image, TextureOptions::LINEAR);
        self.textures.insert(icon, handle.clone());
        handle
    }

    pub fn cursor_texture(&mut self, ctx: &Context, tool: ToolKind) -> (TextureHandle, (i32, i32)) {
        let idx = tool.dropdown_index();
        let (bytes, hotspot) = tool_cursor_image(tool);
        if let Some(handle) = self.cursor_textures.get(&idx) {
            return (handle.clone(), hotspot);
        }
        let image = decode_png_rgba(bytes).unwrap_or_else(|| {
            ColorImage::from_rgba_unmultiplied([1, 1], &[0, 0, 0, 0])
        });
        let handle = ctx.load_texture(
            format!("tool-cursor-{idx}"),
            image,
            TextureOptions::NEAREST,
        );
        self.cursor_textures.insert(idx, handle.clone());
        (handle, hotspot)
    }

    pub fn image(
        &mut self,
        ctx: &Context,
        icon: UiIcon,
        size: f32,
        tint: Color32,
    ) -> egui::Image<'static> {
        let handle = self.texture(ctx, icon);
        egui::Image::from_texture(&handle)
            .fit_to_exact_size(egui::vec2(size, size))
            .tint(tint)
    }
}

/// Canvas cursor PNG (white-halo 24×24) and hotspot for `tool`.
pub fn tool_cursor_image(tool: ToolKind) -> (&'static [u8], (i32, i32)) {
    match tool {
        ToolKind::Brush => (
            include_bytes!(concat!(env!("OUT_DIR"), "/brush.png")),
            HOTSPOT_BRUSH,
        ),
        ToolKind::Pixel => (
            include_bytes!(concat!(env!("OUT_DIR"), "/pixel.png")),
            HOTSPOT_PIXEL,
        ),
        ToolKind::Eraser => (
            include_bytes!(concat!(env!("OUT_DIR"), "/eraser.png")),
            HOTSPOT_ERASER,
        ),
        ToolKind::Eyedropper => (
            include_bytes!(concat!(env!("OUT_DIR"), "/eyedropper.png")),
            HOTSPOT_EYEDROPPER,
        ),
        ToolKind::Fill => (
            include_bytes!(concat!(env!("OUT_DIR"), "/fill.png")),
            HOTSPOT_FILL,
        ),
        ToolKind::Gradient => (
            include_bytes!(concat!(env!("OUT_DIR"), "/gradient.png")),
            HOTSPOT_GRADIENT,
        ),
        ToolKind::Line => (
            include_bytes!(concat!(env!("OUT_DIR"), "/line.png")),
            HOTSPOT_LINE,
        ),
        ToolKind::Curve => (
            include_bytes!(concat!(env!("OUT_DIR"), "/curve.png")),
            HOTSPOT_CURVE,
        ),
        ToolKind::Rect => (
            include_bytes!(concat!(env!("OUT_DIR"), "/rect.png")),
            HOTSPOT_RECT,
        ),
        ToolKind::Ellipse => (
            include_bytes!(concat!(env!("OUT_DIR"), "/ellipse.png")),
            HOTSPOT_ELLIPSE,
        ),
        ToolKind::Polygon => (
            include_bytes!(concat!(env!("OUT_DIR"), "/polygon.png")),
            HOTSPOT_POLYGON,
        ),
        ToolKind::Text => (
            include_bytes!(concat!(env!("OUT_DIR"), "/text.png")),
            HOTSPOT_TEXT,
        ),
        ToolKind::SelectRect => (
            include_bytes!(concat!(env!("OUT_DIR"), "/select.png")),
            HOTSPOT_SELECT,
        ),
        ToolKind::SelectEllipse => (
            include_bytes!(concat!(env!("OUT_DIR"), "/select_ellipse.png")),
            HOTSPOT_SELECT_ELLIPSE,
        ),
        ToolKind::SelectLasso => (
            include_bytes!(concat!(env!("OUT_DIR"), "/lasso.png")),
            HOTSPOT_LASSO,
        ),
        ToolKind::MagicSelect => (
            include_bytes!(concat!(env!("OUT_DIR"), "/wand.png")),
            HOTSPOT_WAND,
        ),
        ToolKind::Crop => (
            include_bytes!(concat!(env!("OUT_DIR"), "/crop.png")),
            HOTSPOT_CROP,
        ),
        ToolKind::Move => (
            include_bytes!(concat!(env!("OUT_DIR"), "/move.png")),
            HOTSPOT_MOVE,
        ),
        ToolKind::Hand => (
            include_bytes!(concat!(env!("OUT_DIR"), "/hand.png")),
            HOTSPOT_HAND,
        ),
    }
}
