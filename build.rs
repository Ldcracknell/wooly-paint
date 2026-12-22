//! Rasterize Lucide SVGs (ISC, see assets/cursors/svg).
//! Hotspots are SVG user-space points (24×24 viewBox) mapped with the same transform as the glyph
//! so they line up with `widget_to_doc`: brush/eraser = circle center, pencil = tip, shapes = first corner, etc.

use resvg::{tiny_skia, usvg};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Total bitmap size (smaller cursors).
const CURSOR_PX: u32 = 24;
/// Inset so the icon glyph is visibly smaller than the bitmap.
const MARGIN: f32 = 4.0;

/// Monochrome UI icons (tinted at runtime in egui).
const UI_ICON_PX: u32 = 48;
const UI_ICON_MARGIN: f32 = 5.0;
const UI_STROKE_WHITE: &str = "#ffffff";

/// Lucide cursors use `stroke-width="2"` on the root; draw a wider white stroke underneath for contrast on black.
const CURSOR_OUTLINE_STROKE: &str = "5";

/// Duplicate each stroked shape with a white underlay (no filters).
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
    let mut out = String::with_capacity(svg.len() + body.len().saturating_mul(6));
    out.push_str(&svg[..body_start]);
    svg_body_insert_stroke_outlines(body, &mut out);
    out.push_str(&svg[close_pos..]);
    out
}

fn svg_body_insert_stroke_outlines(body: &str, out: &mut String) {
    const SHAPES: &[(&str, &str, &str)] = &[
        (
            "path",
            "<path",
            " stroke-linecap=\"round\" stroke-linejoin=\"round\"",
        ),
        ("circle", "<circle", ""),
        ("rect", "<rect", ""),
    ];
    let mut i = 0usize;
    while i < body.len() {
        let rest = &body[i..];
        if let Some((label, tag, suffix)) = SHAPES.iter().find(|(_, tag, _)| rest.starts_with(tag))
        {
            let stripped = &rest[tag.len()..];
            let idx = stripped
                .find("/>")
                .unwrap_or_else(|| panic!("cursor svg: expected {label} `/>` after byte {i}"));
            let inner = &stripped[..idx];
            let orig_len = tag.len() + idx + 2;
            out.push_str("  ");
            out.push_str(tag);
            out.push_str(inner);
            out.push_str(" fill=\"none\" stroke=\"");
            out.push_str(UI_STROKE_WHITE);
            out.push_str("\" stroke-width=\"");
            out.push_str(CURSOR_OUTLINE_STROKE);
            out.push('"');
            out.push_str(suffix);
            out.push_str(" />\n");
            out.push_str(&rest[..orig_len]);
            i += orig_len;
        } else {
            match rest.find('<') {
                Some(0) => {
                    out.push('<');
                    i += 1;
                }
                Some(n) => {
                    out.push_str(&rest[..n]);
                    i += n;
                }
                None => {
                    out.push_str(rest);
                    i = body.len();
                }
            }
        }
    }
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
    let transform = tiny_skia::Transform::from_translate(tx, ty)
        .post_concat(tiny_skia::Transform::from_scale(scale, scale));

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
) -> Result<(i32, i32), String> {
    let svg = inject_cursor_stroke_halo(raw);
    let (scale, tx, ty) = render_svg_to_png(&svg, label, png_path, CURSOR_PX, MARGIN, options)?;
    let hx_pix_f = tx + hx_svg * scale;
    let hy_pix_f = ty + hy_svg * scale;
    let max = (CURSOR_PX - 1) as f32;
    let hx = hx_pix_f.round().clamp(0.0, max) as i32;
    let hy = hy_pix_f.round().clamp(0.0, max) as i32;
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
    // Coordinates are tuned against the rasterized 24×24 PNG (margin + scale in `rasterize_cursor`), not
    // raw path math only — so the visible dab / tip / corner lines up with `widget_to_doc`.
    let icons: &[(&str, &str, f32, f32)] = &[
        // Center of the bristle blob in the bitmap (not handle geometry in SVG space).
        ("brush", "brush.svg", 3.0, 18.0),
        // Pencil nib tip (`floor` doc cell under the tip for `stamp_square`).
        ("pixel", "pencil.svg", 0.0, 19.5),
        // Eraser pad centroid in the raster.
        ("eraser", "eraser.svg", 10.5, 16.5),
        // Intake tip at path origin m2 22.
        ("eyedropper", "pipette.svg", 2.0, 22.0),
        // Pour / fill origin above drip.
        ("fill", "paint-bucket.svg", 10.5, 9.6),
        ("gradient", "gradient.svg", 12.0, 12.0),
        // Slash endpoint at (2,22) — first click anchors the line here.
        ("line", "slash.svg", 2.0, 22.0),
        ("curve", "spline.svg", 5.0, 19.0),
        // Outer top-left of the square stroke in the bitmap (~1px inset from centerline at (3,3)).
        ("rect", "square.svg", 2.0, 2.0),
        // Outer top-left of the circle stroke (fractional coords so 24px raster rounds to (4,4)).
        ("ellipse", "circle.svg", 0.6, 0.6),
        ("polygon", "pentagon.svg", 12.0, 2.5),
        ("text", "type.svg", 12.0, 12.0),
        // Marquee corner aligned with rect cursor.
        ("select", "square-dashed.svg", 2.0, 2.0),
        ("select_ellipse", "circle-dashed.svg", 2.0, 2.0),
        ("lasso", "lasso.svg", 5.0, 18.0),
        // Tip of wand shaft (path `m3 21 9-9` → (12,12)), not the sparkles centroid.
        ("wand", "wand.svg", 12.0, 12.0),
        ("crop", "crop.svg", 6.0, 6.0),
        ("move", "move.svg", 12.0, 12.0),
        // Palm / grab centroid for pan.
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
                    "pub const HOTSPOT_{}: (i32, i32) = ({hx}, {hy});\n",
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
        ("new", "file-plus.svg"),
        ("open", "folder-open.svg"),
        ("recent", "history.svg"),
        ("save", "save.svg"),
        ("save_as", "file-up.svg"),
        ("close", "x.svg"),
        ("canvas", "image.svg"),
        ("resize", "maximize-2.svg"),
        ("flip_x", "flip-horizontal-2.svg"),
        ("flip_y", "flip-vertical-2.svg"),
        ("rotate", "rotate-cw.svg"),
        ("grid", "grid-3x3.svg"),
        ("settings", "settings.svg"),
        ("keybinds", "keyboard.svg"),
        ("updates", "updates.svg"),
        ("theme", "sun-moon.svg"),
        ("theme_default", "monitor.svg"),
        ("theme_light", "sun.svg"),
        ("theme_dark", "moon.svg"),
        ("palettes", "palette.svg"),
        ("import_hex", "file-down.svg"),
        ("export_hex", "file-up.svg"),
        ("manage_palettes", "library.svg"),
        ("image", "image.svg"),
        ("menu", "menu.svg"),
        ("panel_left", "panel-left.svg"),
        ("layers", "layers.svg"),
        ("zoom_in", "zoom-in.svg"),
        ("zoom_out", "zoom-out.svg"),
        ("plus", "plus.svg"),
        ("minus", "minus.svg"),
        ("eye", "eye.svg"),
        ("eye_off", "eye-off.svg"),
        ("trash", "trash-2.svg"),
        ("chevron_down", "chevron-down.svg"),
        ("chevron_up", "chevron-up.svg"),
        ("undo", "undo-2.svg"),
        ("redo", "redo-2.svg"),
        ("copy", "copy.svg"),
        ("scissors", "scissors.svg"),
        ("clipboard", "clipboard.svg"),
        ("check", "check.svg"),
        ("arrow_up", "arrow-up.svg"),
        ("arrow_down", "arrow-down.svg"),
        ("merge", "merge.svg"),
        ("swap", "swap.svg"),
        ("lock", "lock.svg"),
        ("unlock", "unlock.svg"),
        ("alpha_lock", "alpha-lock.svg"),
        ("sliders", "sliders.svg"),
        ("layers_flatten", "layers-flatten.svg"),
        ("eraser_clear", "eraser-clear.svg"),
        ("export", "download.svg"),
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
