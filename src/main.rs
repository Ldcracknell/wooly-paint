#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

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

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;

const USAGE: &str = "Usage: wooly-paint [OPTIONS] [FILE]...\n\nOptions:\n  -h, --help     Show this help\n  -V, --version  Show version";
const APP_TITLE: &str = "Wooly Paint";

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Run(Vec<PathBuf>),
    Help,
    Version,
}

fn parse_cli_args(args: impl IntoIterator<Item = OsString>) -> Result<CliAction, String> {
    let mut paths = Vec::new();
    let mut flags_done = false;
    for arg in args {
        if !flags_done {
            if arg == "--" {
                flags_done = true;
                continue;
            }
            if arg == "--help" || arg == "-h" {
                return Ok(CliAction::Help);
            }
            if arg == "--version" || arg == "-V" {
                return Ok(CliAction::Version);
            }
            if let Some(s) = arg.to_str() {
                if s.starts_with('-') && s.len() > 1 {
                    return Err(format!("unknown option: {s}"));
                }
            }
        }
        paths.push(PathBuf::from(arg));
    }
    Ok(CliAction::Run(paths))
}

fn main() -> eframe::Result {
    let open_paths = match parse_cli_args(std::env::args_os().skip(1)) {
        Ok(CliAction::Run(paths)) => paths,
        Ok(CliAction::Help) => {
            let _ = writeln!(std::io::stdout(), "{USAGE}");
            return Ok(());
        }
        Ok(CliAction::Version) => {
            let _ = writeln!(
                std::io::stdout(),
                "wooly-paint {}",
                env!("CARGO_PKG_VERSION")
            );
            return Ok(());
        }
        Err(message) => {
            let _ = writeln!(std::io::stderr(), "wooly-paint: {message}\n\n{USAGE}");
            std::process::exit(2);
        }
    };

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(APP_TITLE)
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
        // Handle Ctrl/Cmd+C/X/V in WoolyApp so canvas copy/cut/paste works for
        // images (including non-PNG formats, copied files, and in-app fallback)
        // while still forwarding clipboard events to focused TextEdit widgets.
        clipboard_shortcuts: false,
        ..Default::default()
    };

    eframe::run_native(
        APP_TITLE,
        native_options,
        Box::new(move |cc| Ok(Box::new(ui::WoolyApp::new(cc, open_paths)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn parse_cli_args_passes_missing_paths_through() {
        assert_eq!(
            parse_cli_args(args(&["missing.png", "also-missing.ora"])).unwrap(),
            CliAction::Run(vec![
                PathBuf::from("missing.png"),
                PathBuf::from("also-missing.ora"),
            ])
        );
    }

    #[test]
    fn parse_cli_args_handles_help_version_and_flags() {
        assert_eq!(parse_cli_args(args(&["--help"])).unwrap(), CliAction::Help);
        assert_eq!(parse_cli_args(args(&["-h"])).unwrap(), CliAction::Help);
        assert_eq!(
            parse_cli_args(args(&["--version"])).unwrap(),
            CliAction::Version
        );
        assert_eq!(parse_cli_args(args(&["-V"])).unwrap(), CliAction::Version);
        assert!(parse_cli_args(args(&["--bogus"])).is_err());
        assert_eq!(
            parse_cli_args(args(&["--", "--weird-name.png"])).unwrap(),
            CliAction::Run(vec![PathBuf::from("--weird-name.png")])
        );
    }
}
