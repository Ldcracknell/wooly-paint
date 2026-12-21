mod assets_embed;
mod document;
mod floating;
mod palette;
mod recovery;
mod selection;
mod settings;
mod state;
mod text;
mod tools;
mod ui;
mod updater;

use std::path::PathBuf;

fn main() -> eframe::Result {
    let open_paths: Vec<PathBuf> = std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Wooly Paint")
        .with_decorations(false)
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([860.0, 560.0])
        .with_app_id("dev.woolymelon.WoolyPaint");
    if let Some(icon) = assets_embed::load_app_icon() {
        viewport = viewport.with_icon(icon);
    }

    let native_options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };

    eframe::run_native(
        "Wooly Paint",
        native_options,
        Box::new(move |cc| Ok(Box::new(ui::WoolyApp::new(cc, open_paths)))),
    )
}
