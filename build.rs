//! Rasterize Lucide SVGs (ISC, see assets/cursors/svg).
//! Hotspots are SVG user-space points (24×24 viewBox) mapped with the same transform as the glyph
//! so they line up with `widget_to_doc`: brush/eraser = circle center, pencil = tip, shapes = first corner, etc.

use resvg::{tiny_skia, usvg};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Logical cursor size in egui points (drawn at 24×24 pt).
const CURSOR_LOGICAL_PX: u32 = 24;
/// Rasterize cursors at 2× (48×48 px) for crisp HiDPI / fractional scaling.
const CURSOR_PX: u32 = CURSOR_LOGICAL_PX * 2;
/// Inset at 2× bitmap scale (2.5 pt logical margin -> 19 pt glyph inside 24 pt box).
const MARGIN: f32 = 5.0;

/// Monochrome UI icons (tinted at runtime in egui).
const UI_ICON_PX: u32 = 48;
const UI_ICON_MARGIN: f32 = 5.0;
const UI_STROKE_WHITE: &str = "#ffffff";

/// Cursor foreground (crisp white) over tight dark contrast rim (drawn in two full passes so
/// overlapping paths never slice through each other).
const CURSOR_FG_STROKE: &str = "#ffffff";
const CURSOR_FG_WIDTH: &str = "2";
const CURSOR_OUTLINE_COLOR: &str = "#09090b";
const CURSOR_OUTLINE_STROKE: &str = "4.2";

/// Render all cursor shapes in two full `<g>` passes: dark contrast outline underneath,
/// crisp white foreground icon on top.
fn inject_cursor_stroke_halo(svg: &str) -> String {
    let Some(svg_start) = svg.find("<svg") else {
        return svg.to_string();
    };
    let after_open = &svg[svg_start..];
    let Some(gt_rel) = after_open.find('>') else {
        return svg.to_string();
    };
    let body_start = svg_start + gt_rel + 1;
    let Some(close_pos) = svg.rfind("</svg>") else {
        return svg.to_string();
    };
    let body = &svg[body_start..close_pos];
    let mut out = String::with_capacity(svg.len() + body.len() * 2 + 256);
    out.push_str(&svg[..body_start]);
    out.push_str("\n  <g fill=\"none\" stroke=\"");
    out.push_str(CURSOR_OUTLINE_COLOR);
    out.push_str("\" stroke-width=\"");
    out.push_str(CURSOR_OUTLINE_STROKE);
    out.push_str("\" stroke-linecap=\"round\" stroke-linejoin=\"round\">");
    out.push_str(body);
    out.push_str("</g>\n  <g fill=\"none\" stroke=\"");
    out.push_str(CURSOR_FG_STROKE);
    out.push_str("\" stroke-width=\"");
    out.push_str(CURSOR_FG_WIDTH);
    out.push_str("\" stroke-linecap=\"round\" stroke-linejoin=\"round\">");
    out.push_str(body);
    out.push_str("</g>\n");
    out.push_str(&svg[close_pos..]);
    out
}

/// Render `svg` into a transparent `px`×`px` PNG, returning the glyph `(scale, tx, ty)`.
fn render_svg_to_png(
    svg: &str,
    label: &str,
    png_path: &Path,
    px: u32,
    margin: f32,
    options: &usvg::Options,
) -> Result<(f32, f32, f32), String> {
    let tree = usvg::Tree::from_str(svg, options).map_err(|e| format!("parse {label}: {e}"))?;
    let w = tree.size().width();
    let h = tree.size().height();
    let inner = px as f32 - 2.0 * margin;
    let scale = inner / w.max(h);
    let tx = margin + (inner - w * scale) * 0.5;
    let ty = margin + (inner - h * scale) * 0.5;
    // Scale first, then translate: x' = x * scale + tx, y' = y * scale + ty.
    let transform = tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, tx, ty);

    let mut pixmap = tiny_skia::Pixmap::new(px, px).ok_or_else(|| format!("pixmap {label}"))?;
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    pixmap
        .save_png(png_path)
        .map_err(|e| format!("write {}: {e}", png_path.display()))?;
    Ok((scale, tx, ty))
}

fn rasterize_cursor(
    raw: &str,
    label: &str,
    png_path: &Path,
    hx_svg: f32,
    hy_svg: f32,
    options: &usvg::Options,
) -> Result<(f32, f32), String> {
    let svg = inject_cursor_stroke_halo(raw);
    let (scale, tx, ty) = render_svg_to_png(&svg, label, png_path, CURSOR_PX, MARGIN, options)?;
    // Hotspots are emitted in exact logical cursor points (0.0..=CURSOR_LOGICAL_PX).
    let scale_down = CURSOR_LOGICAL_PX as f32 / CURSOR_PX as f32;
    let max = CURSOR_LOGICAL_PX as f32;
    let hx = ((tx + hx_svg * scale) * scale_down).clamp(0.0, max);
    let hy = ((ty + hy_svg * scale) * scale_down).clamp(0.0, max);
    Ok((hx, hy))
}

fn rasterize_ui_svg(
    raw: &str,
    label: &str,
    png_path: &Path,
    options: &usvg::Options,
) -> Result<(), String> {
    let svg = raw.replace("currentColor", UI_STROKE_WHITE);
    render_svg_to_png(&svg, label, png_path, UI_ICON_PX, UI_ICON_MARGIN, options).map(|_| ())
}

/// Embed `src/assets/icon.ico` so the `.exe` has a shell icon when pinned or when the app is not running.
#[cfg(windows)]
fn embed_windows_exe_icon() {
    println!("cargo:rerun-if-changed=src/assets/icon.ico");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("src/assets/icon.ico");
    if let Err(e) = res.compile() {
        panic!(
            "Windows resource compile failed: {e}\n\
             Install the Windows SDK (rc.exe) or MinGW windres on PATH."
        );
    }
}

fn main() {
    #[cfg(windows)]
    embed_windows_exe_icon();

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let svg_dir = Path::new("assets/cursors/svg");

    // (rust stem / png name, svg file, hotspot in SVG user space matching Lucide 24×24 viewBox)
    // Mapped with the exact same scale + translate transform as the rendered glyph.
    let icons: &[(&str, &str, f32, f32)] = &[
        // Pointed tip of the brush bristle (`(2.07, 19.98)` in brush.svg) so the tip
        // meets the exact center of the brush-size indicator circle.
        ("brush", "brush.svg", 2.1, 20.0),
        // Pencil nib tip (`(2.2, 21.8)` in pencil.svg).
        ("pixel", "pencil.svg", 2.2, 21.8),
        // Bottom-left wiping corner of the eraser pad (`M22 21H7` corner at `(7, 21)`).
        ("eraser", "eraser.svg", 7.0, 21.0),
        // Intake tip at path origin `m2 22`.
        ("eyedropper", "pipette.svg", 2.0, 22.0),
        // Tip of the pouring paint droplet (`M22 20a2 2 0 1 1-4 0...` bottom at `(20, 21)`).
        ("fill", "paint-bucket.svg", 20.0, 21.0),
        ("gradient", "gradient.svg", 12.0, 12.0),
        // Slash bottom-left endpoint at `(2, 22)`.
        ("line", "slash.svg", 2.0, 22.0),
        // Center of the bottom-left spline anchor circle (`cx="5" cy="19"`).
        ("curve", "spline.svg", 5.0, 19.0),
        // Top-left corner of the square stroke (`x="3" y="3"`).
        ("rect", "square.svg", 3.0, 3.0),
        // Top-left rim of the circle (`12 - 10 / sqrt(2)`).
        ("ellipse", "circle.svg", 4.93, 4.93),
        // Top apex of the pentagon.
        ("polygon", "pentagon.svg", 12.0, 2.38),
        // Center of the `T` stem.
        ("text", "type.svg", 12.0, 12.0),
        // Top-left corner of the dashed marquee (`x="3" y="3"`).
        ("select", "square-dashed.svg", 3.0, 3.0),
        // Top-left arc of the dashed ellipse (`12 - 10 / sqrt(2)`).
        ("select_ellipse", "circle-dashed.svg", 4.93, 4.93),
        // Center of the lasso knot loop (`cx="5" cy="16"`).
        ("lasso", "lasso.svg", 5.0, 16.0),
        // Center of the magic wand sparkle burst (`M15 9h.01`).
        ("wand", "wand.svg", 15.0, 9.0),
        // Top-left crop corner intersection (`(6, 6)`).
        ("crop", "crop.svg", 6.0, 6.0),
        // Exact center of the 4-way cross (`(12, 12)`).
        ("move", "move.svg", 12.0, 12.0),
        // Palm center for pan.
        ("hand", "hand.svg", 12.0, 14.0),
    ];

    let mut hs = String::from("// @generated by build.rs\n\n");

    println!("cargo:rerun-if-changed=assets/cursors/svg");
    println!("cargo:rerun-if-changed=assets/menu/svg");

    let options = usvg::Options::default();

    let ui_out = out.join("ui");
    fs::create_dir_all(&ui_out).expect("ui out dir");

    for (stem, file, hx_svg, hy_svg) in icons {
        let svg = svg_dir.join(file);
        let raw =
            fs::read_to_string(&svg).unwrap_or_else(|e| panic!("read {}: {e}", svg.display()));
        let label = svg.display().to_string();
        let png = out.join(format!("{stem}.png"));
        match rasterize_cursor(&raw, &label, &png, *hx_svg, *hy_svg, &options) {
            Ok((hx, hy)) => {
                hs.push_str(&format!(
                    "pub const HOTSPOT_{}: (f32, f32) = ({hx:.3}, {hy:.3});\n",
                    stem.to_ascii_uppercase()
                ));
            }
            Err(e) => panic!("cursor rasterize {stem}: {e}"),
        }
        let ui_png = ui_out.join(format!("tool_{stem}.png"));
        rasterize_ui_svg(&raw, &label, &ui_png, &options)
            .unwrap_or_else(|e| panic!("tool ui icon {stem}: {e}"));
    }

    fs::write(out.join("cursor_hotspots.rs"), hs).expect("write cursor_hotspots.rs");

    let menu_svg_dir = Path::new("assets/menu/svg");

    let menu_icons: &[(&str, &str)] = &[
        ("file", "files.svg"),
        ("close", "x.svg"),
        ("resize", "maximize-2.svg"),
        ("grid", "grid-3x3.svg"),
        ("manage_palettes", "library.svg"),
        ("menu", "menu.svg"),
        ("panel_left", "panel-left.svg"),
        ("layers", "layers.svg"),
        ("plus", "plus.svg"),
        ("minus", "minus.svg"),
        ("eye", "eye.svg"),
        ("eye_off", "eye-off.svg"),
        ("trash", "trash-2.svg"),
        ("undo", "undo-2.svg"),
        ("redo", "redo-2.svg"),
        ("copy", "copy.svg"),
        ("arrow_up", "arrow-up.svg"),
        ("arrow_down", "arrow-down.svg"),
        ("merge", "merge.svg"),
        ("swap", "swap.svg"),
        ("lock", "lock.svg"),
        ("unlock", "unlock.svg"),
        ("alpha_lock", "alpha-lock.svg"),
    ];

    for (alias, file) in menu_icons {
        let svg = menu_svg_dir.join(file);
        let raw =
            fs::read_to_string(&svg).unwrap_or_else(|e| panic!("read {}: {e}", svg.display()));
        let png = ui_out.join(format!("{alias}.png"));
        rasterize_ui_svg(&raw, &svg.display().to_string(), &png, &options)
            .unwrap_or_else(|e| panic!("ui icon {alias}: {e}"));
    }
}
