//! Embedded fonts, app icon, and lazily uploaded UI / tool icon textures.

use crate::tools::ToolKind;
use egui::{Color32, ColorImage, Context, IconData, TextureHandle, TextureOptions};
use std::borrow::Cow;
use wooly_ui::fonts::decode_png_rgba;
use wooly_ui::icons::{CoreIcon, IconAsset, IconProvider};

mod cursor_hotspots {
    include!(concat!(env!("OUT_DIR"), "/cursor_hotspots.rs"));
}
use cursor_hotspots::*;

pub(crate) const FONT_SANS: &[u8] = wooly_ui::fonts::FONT_ADWAITA_SANS;
pub(crate) const FONT_MONO: &[u8] = wooly_ui::fonts::FONT_ADWAITA_MONO;
const APP_ICON_PNG: &[u8] = include_bytes!("assets/icon.png");

/// Install Adwaita Sans / Mono as the primary proportional and monospace faces.
pub use wooly_ui::fonts::install_fonts;

/// Decode `src/assets/icon.png` into window icon data.
pub fn load_app_icon() -> Option<IconData> {
    wooly_ui::fonts::load_app_icon_png(APP_ICON_PNG)
}

/// Monochrome UI icons rasterized as white 48×48 PNGs and tinted at draw time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiIcon {
    File,
    Close,
    Resize,
    Grid,
    ManagePalettes,
    Menu,
    PanelLeft,
    Layers,
    Plus,
    Minus,
    Eye,
    EyeOff,
    Trash,
    Undo,
    Redo,
    Copy,
    ArrowUp,
    ArrowDown,
    Merge,
    Swap,
    Lock,
    Unlock,
    AlphaLock,
    Tool(ToolKind),
}

impl IconAsset for UiIcon {
    fn png_bytes(self) -> &'static [u8] {
        match self {
            Self::File => CoreIcon::File.png_bytes(),
            Self::Close => CoreIcon::Close.png_bytes(),
            Self::Menu => CoreIcon::Menu.png_bytes(),
            Self::PanelLeft => CoreIcon::PanelLeft.png_bytes(),
            Self::Plus => CoreIcon::Plus.png_bytes(),
            Self::Minus => CoreIcon::Minus.png_bytes(),
            Self::Eye => CoreIcon::Eye.png_bytes(),
            Self::EyeOff => CoreIcon::EyeOff.png_bytes(),
            Self::Trash => CoreIcon::Trash.png_bytes(),
            Self::Undo => CoreIcon::Undo.png_bytes(),
            Self::Redo => CoreIcon::Redo.png_bytes(),
            Self::Copy => CoreIcon::Copy.png_bytes(),
            Self::ArrowUp => CoreIcon::ArrowUp.png_bytes(),
            Self::ArrowDown => CoreIcon::ArrowDown.png_bytes(),
            Self::Lock => CoreIcon::Lock.png_bytes(),
            Self::Unlock => CoreIcon::Unlock.png_bytes(),
            Self::Resize => include_bytes!(concat!(env!("OUT_DIR"), "/ui/resize.png")),
            Self::Grid => include_bytes!(concat!(env!("OUT_DIR"), "/ui/grid.png")),
            Self::ManagePalettes => {
                include_bytes!(concat!(env!("OUT_DIR"), "/ui/manage_palettes.png"))
            }
            Self::Layers => include_bytes!(concat!(env!("OUT_DIR"), "/ui/layers.png")),
            Self::Merge => include_bytes!(concat!(env!("OUT_DIR"), "/ui/merge.png")),
            Self::Swap => include_bytes!(concat!(env!("OUT_DIR"), "/ui/swap.png")),
            Self::AlphaLock => include_bytes!(concat!(env!("OUT_DIR"), "/ui/alpha_lock.png")),
            Self::Tool(tool) => tool_assets(tool).icon,
        }
    }

    fn texture_name(self) -> Cow<'static, str> {
        Cow::Owned(format!("ui-icon-{self:?}"))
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

pub const CURSOR_LOGICAL_PX: f32 = 24.0;

/// Lazily uploads white PNG icons and tool cursors as egui textures.
pub struct IconAtlas {
    icons: wooly_ui::icons::IconAtlas<UiIcon>,
    cursor_textures: [Option<TextureHandle>; TOOL_ASSETS.len()],
}

impl IconAtlas {
    pub fn new() -> Self {
        Self {
            icons: wooly_ui::icons::IconAtlas::new(),
            cursor_textures: std::array::from_fn(|_| None),
        }
    }

    pub fn cursor_texture(&mut self, ctx: &Context, tool: ToolKind) -> (TextureHandle, (f32, f32)) {
        let idx = tool.dropdown_index() as usize;
        let assets = tool_assets(tool);
        if let Some(handle) = &self.cursor_textures[idx] {
            return (handle.clone(), assets.hotspot);
        }
        let image = decode_png_rgba(assets.cursor)
            .unwrap_or_else(|| ColorImage::from_rgba_unmultiplied([1, 1], &[0, 0, 0, 0]));
        let handle = ctx.load_texture(format!("tool-cursor-{idx}"), image, TextureOptions::LINEAR);
        self.cursor_textures[idx] = Some(handle.clone());
        (handle, assets.hotspot)
    }

    pub fn image(
        &mut self,
        ctx: &Context,
        icon: UiIcon,
        size: f32,
        tint: Color32,
    ) -> egui::Image<'static> {
        self.icons.image(ctx, icon, size, tint)
    }
}

impl IconProvider<UiIcon> for IconAtlas {
    fn texture(&mut self, ctx: &Context, icon: UiIcon) -> TextureHandle {
        self.icons.texture(ctx, icon)
    }
}

struct ToolAsset {
    cursor: &'static [u8],
    hotspot: (f32, f32),
    icon: &'static [u8],
}

/// Indexed by `ToolKind::dropdown_index()` (enum order).
const TOOL_ASSETS: [ToolAsset; 19] = [
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/brush.png")),
        hotspot: HOTSPOT_BRUSH,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_brush.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/pixel.png")),
        hotspot: HOTSPOT_PIXEL,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_pixel.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/eraser.png")),
        hotspot: HOTSPOT_ERASER,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_eraser.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/eyedropper.png")),
        hotspot: HOTSPOT_EYEDROPPER,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_eyedropper.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/fill.png")),
        hotspot: HOTSPOT_FILL,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_fill.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/gradient.png")),
        hotspot: HOTSPOT_GRADIENT,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_gradient.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/line.png")),
        hotspot: HOTSPOT_LINE,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_line.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/curve.png")),
        hotspot: HOTSPOT_CURVE,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_curve.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/rect.png")),
        hotspot: HOTSPOT_RECT,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_rect.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/ellipse.png")),
        hotspot: HOTSPOT_ELLIPSE,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_ellipse.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/polygon.png")),
        hotspot: HOTSPOT_POLYGON,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_polygon.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/text.png")),
        hotspot: HOTSPOT_TEXT,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_text.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/select.png")),
        hotspot: HOTSPOT_SELECT,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_select.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/select_ellipse.png")),
        hotspot: HOTSPOT_SELECT_ELLIPSE,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_select_ellipse.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/lasso.png")),
        hotspot: HOTSPOT_LASSO,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_lasso.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/wand.png")),
        hotspot: HOTSPOT_WAND,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_wand.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/crop.png")),
        hotspot: HOTSPOT_CROP,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_crop.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/move.png")),
        hotspot: HOTSPOT_MOVE,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_move.png")),
    },
    ToolAsset {
        cursor: include_bytes!(concat!(env!("OUT_DIR"), "/hand.png")),
        hotspot: HOTSPOT_HAND,
        icon: include_bytes!(concat!(env!("OUT_DIR"), "/ui/tool_hand.png")),
    },
];

fn tool_assets(tool: ToolKind) -> &'static ToolAsset {
    &TOOL_ASSETS[tool.dropdown_index() as usize]
}

#[cfg(test)]
mod tests {
    use super::*;

    const MENU_ICONS: [UiIcon; 23] = [
        UiIcon::File,
        UiIcon::Close,
        UiIcon::Resize,
        UiIcon::Grid,
        UiIcon::ManagePalettes,
        UiIcon::Menu,
        UiIcon::PanelLeft,
        UiIcon::Layers,
        UiIcon::Plus,
        UiIcon::Minus,
        UiIcon::Eye,
        UiIcon::EyeOff,
        UiIcon::Trash,
        UiIcon::Undo,
        UiIcon::Redo,
        UiIcon::Copy,
        UiIcon::ArrowUp,
        UiIcon::ArrowDown,
        UiIcon::Merge,
        UiIcon::Swap,
        UiIcon::Lock,
        UiIcon::Unlock,
        UiIcon::AlphaLock,
    ];

    #[test]
    fn embedded_fonts_are_valid_sfnt() {
        for (name, bytes) in [("sans", FONT_SANS), ("mono", FONT_MONO)] {
            assert!(bytes.len() > 1024, "{name} font too small");
            let magic = &bytes[..4];
            assert!(
                matches!(
                    magic,
                    [0, 1, 0, 0]
                        | [b'O', b'T', b'T', b'O']
                        | [b't', b'r', b'u', b'e']
                        | [b't', b't', b'c', b'f']
                ),
                "{name} font has unexpected sfnt magic {magic:?}"
            );
        }
        assert_ne!(FONT_SANS.as_ptr(), FONT_MONO.as_ptr());
    }

    #[test]
    fn tool_asset_table_matches_tool_kind_order_and_is_distinct() {
        assert_eq!(TOOL_ASSETS.len(), ToolKind::ALL.len());
        for (i, tool) in ToolKind::ALL.into_iter().enumerate() {
            assert_eq!(tool.dropdown_index() as usize, i, "{tool:?}");
        }
        for (i, a) in TOOL_ASSETS.iter().enumerate() {
            for (j, b) in TOOL_ASSETS.iter().enumerate().skip(i + 1) {
                assert_ne!(a.cursor, b.cursor, "cursor {i} duplicates {j}");
                assert_ne!(a.icon, b.icon, "icon {i} duplicates {j}");
            }
        }
    }

    #[test]
    fn embedded_icon_pngs_decode_at_expected_sizes() {
        let icon = load_app_icon().expect("app icon decodes");
        assert_eq!((icon.width, icon.height), (128, 128));
        let decoded = decode_png_rgba(APP_ICON_PNG).expect("app icon decodes via decode_png_rgba");
        assert_eq!(decoded.resolution(), [128, 128]);
        assert_eq!(decoded.as_raw(), icon.rgba.as_slice());
        for icon in MENU_ICONS {
            let image =
                decode_png_rgba(icon.png_bytes()).unwrap_or_else(|| panic!("{icon:?} png decodes"));
            assert_eq!(image.resolution(), [48, 48], "{icon:?} size");
        }
        for tool in ToolKind::ALL {
            let assets = tool_assets(tool);
            let image =
                decode_png_rgba(assets.cursor).unwrap_or_else(|| panic!("{tool:?} cursor decodes"));
            assert_eq!(image.resolution(), [48, 48], "{tool:?} cursor size");
            let (hx, hy) = assets.hotspot;
            assert!(
                (0.0..=CURSOR_LOGICAL_PX).contains(&hx)
                    && (0.0..=CURSOR_LOGICAL_PX).contains(&hy),
                "{tool:?} hotspot ({hx}, {hy}) out of bounds"
            );
            let ui = decode_png_rgba(UiIcon::Tool(tool).png_bytes())
                .unwrap_or_else(|| panic!("{tool:?} tool icon decodes"));
            assert_eq!(ui.resolution(), [48, 48], "{tool:?} tool icon size");
        }
    }
}
