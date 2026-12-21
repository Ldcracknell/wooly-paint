//! Async file I/O, native dialogs, OS clipboard, and updater worker.

use crate::document::{composite::premultiply_in_place, premul_to_straight_rgba, Document};
use crate::selection::{region_mask_outline_segments, Selection, SelectionOp};
use crate::state::{AppState, FloatingSelection};
use crate::tools::flood_select_with_options;
use crate::updater::{self, UpdateApplyResult, UpdateCheckResult, UpdateInfo};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

const PALETTE_FILE_SIZE_CAP: u64 = 2 * 1024 * 1024;
static PALETTE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Events produced by background I/O threads and drained on the UI thread.
#[derive(Clone)]
pub enum IoEvent {
    OpenPicked(Vec<PathBuf>),
    DocumentLoaded {
        path: PathBuf,
        result: Result<Document, String>,
        notice: Option<String>,
    },
    SavePathPicked {
        tab_id: u64,
        path: PathBuf,
        close_after: bool,
        quit_after: bool,
        needs_overwrite_confirm: bool,
    },
    DocumentSaved {
        tab_id: u64,
        path: PathBuf,
        started_save_revision: u64,
        close_after: bool,
        quit_after: bool,
        result: Result<(), String>,
    },
    PaletteImportPicked {
        path: PathBuf,
        bytes: Result<Vec<u8>, String>,
    },
    PaletteExportPathPicked {
        path: PathBuf,
        suggested_name: String,
        colors: Vec<[u8; 4]>,
        needs_overwrite_confirm: bool,
    },
    PaletteExportDone {
        path: PathBuf,
        result: Result<(), String>,
    },
    ExportPathPicked {
        tab_id: u64,
        path: PathBuf,
        jpeg_quality: u8,
        needs_overwrite_confirm: bool,
    },
    DocumentExported {
        path: PathBuf,
        result: Result<(), String>,
    },
    RecoverySaved {
        tab_id: u64,
        revision: u64,
    },
    MagicSelectDone {
        seq: u64,
        tab_id: u64,
        doc_revision: u64,
        op: SelectionOp,
        selection: Option<Selection>,
    },
    UpdateCheckDone {
        result: Result<UpdateCheckResult, String>,
        silent: bool,
    },
    UpdateApplyDone(Result<UpdateApplyResult, String>),
}

/// Owns the I/O channel and in-flight save / load / update guards.
pub struct IoManager {
    tx: Sender<IoEvent>,
    rx: Receiver<IoEvent>,
    in_flight_saves: HashMap<u64, PathBuf>,
    in_flight_save_paths: HashSet<PathBuf>,
    pending_loads: usize,
    update_in_flight: bool,
}

impl IoManager {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            in_flight_saves: HashMap::new(),
            in_flight_save_paths: HashSet::new(),
            pending_loads: 0,
            update_in_flight: false,
        }
    }

    /// Drain completed background events and clear matching in-flight guards.
    pub fn poll_events(&mut self) -> Vec<IoEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.rx.try_recv() {
            match &event {
                IoEvent::DocumentLoaded { .. } => {
                    self.pending_loads = self.pending_loads.saturating_sub(1);
                }
                IoEvent::DocumentSaved { tab_id, .. } => {
                    if let Some(key) = self.in_flight_saves.remove(tab_id) {
                        self.in_flight_save_paths.remove(&key);
                    }
                }
                IoEvent::UpdateCheckDone { .. } | IoEvent::UpdateApplyDone(_) => {
                    self.update_in_flight = false;
                }
                _ => {}
            }
            events.push(event);
        }
        events
    }

    pub fn pending_load_count(&self) -> usize {
        self.pending_loads
    }

    pub fn is_saving_tab(&self, tab_id: u64) -> bool {
        self.in_flight_saves.contains_key(&tab_id)
    }

    pub fn has_in_flight_saves(&self) -> bool {
        !self.in_flight_saves.is_empty()
    }

    pub fn spawn_open_dialog(&self, ctx: egui::Context, initial_dir: Option<PathBuf>) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title("Open");
            dialog = add_open_filters(dialog);
            dialog = maybe_set_directory(dialog, initial_dir);
            if let Some(paths) = dialog.pick_files() {
                if !paths.is_empty() {
                    send_event(&tx, &ctx, IoEvent::OpenPicked(paths));
                }
            }
        });
    }

    pub fn spawn_load_file(&mut self, ctx: egui::Context, path: PathBuf) {
        self.pending_loads = self.pending_loads.saturating_add(1);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let (result, notice) = match load_document(&path) {
                Ok((doc, notice)) => (Ok(doc), notice),
                Err(e) => (Err(e.to_string()), None),
            };
            send_event(&tx, &ctx, IoEvent::DocumentLoaded { path, result, notice });
        });
    }

    pub fn spawn_save_as_dialog(
        &self,
        ctx: egui::Context,
        tab_id: u64,
        initial_dir: Option<PathBuf>,
        default_name: String,
        is_multi_layer: bool,
        close_after: bool,
        quit_after: bool,
    ) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let suggested = suggested_save_name(&default_name, is_multi_layer);
            let mut dialog = rfd::FileDialog::new()
                .set_title("Save As")
                .set_file_name(&suggested);
            dialog = add_save_filters(dialog, is_multi_layer);
            dialog = maybe_set_directory(dialog, initial_dir);
            if let Some(mut path) = dialog.save_file() {
                let default_ext = if is_multi_layer { "ora" } else { "png" };
                let needs_overwrite_confirm = append_default_extension_if_missing(&mut path, default_ext);
                send_event(
                    &tx,
                    &ctx,
                    IoEvent::SavePathPicked {
                        tab_id,
                        path,
                        close_after,
                        quit_after,
                        needs_overwrite_confirm,
                    },
                );
            }
        });
    }

    /// Spawn a background save. Returns `false` if this tab or destination path already has a save in flight.
    pub fn spawn_save_document(
        &mut self,
        ctx: egui::Context,
        tab_id: u64,
        doc: Document,
        path: PathBuf,
        started_save_revision: u64,
        close_after: bool,
        quit_after: bool,
    ) -> bool {
        let path_key = normalize_save_path_key(&path);
        if self.in_flight_saves.contains_key(&tab_id)
            || self.in_flight_save_paths.contains(&path_key)
        {
            return false;
        }
        self.in_flight_saves.insert(tab_id, path_key.clone());
        self.in_flight_save_paths.insert(path_key);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = save_document(&doc, &path).map_err(|e| e.to_string());
            send_event(
                &tx,
                &ctx,
                IoEvent::DocumentSaved {
                    tab_id,
                    path,
                    started_save_revision,
                    close_after,
                    quit_after,
                    result,
                },
            );
        });
        true
    }

    pub fn spawn_import_palette_dialog(&self, ctx: egui::Context, initial_dir: Option<PathBuf>) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title("Import Palette");
            dialog = add_palette_import_filters(dialog);
            dialog = maybe_set_directory(dialog, initial_dir);
            if let Some(path) = dialog.pick_file() {
                let bytes = read_palette_file_capped(&path);
                send_event(&tx, &ctx, IoEvent::PaletteImportPicked { path, bytes });
            }
        });
    }

    pub fn spawn_export_palette_dialog_formats(
        &self,
        ctx: egui::Context,
        initial_dir: Option<PathBuf>,
        suggested_name: String,
        colors: Vec<[u8; 4]>,
    ) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let mut name = suggested_name.clone();
            if Path::new(&name).extension().is_none() {
                name.push_str(".hex");
            }
            let mut dialog = rfd::FileDialog::new()
                .set_title("Export Palette")
                .set_file_name(&name);
            dialog = add_palette_export_filters(dialog);
            dialog = maybe_set_directory(dialog, initial_dir);
            if let Some(mut path) = dialog.save_file() {
                let needs_overwrite_confirm = append_default_extension_if_missing(&mut path, "hex");
                send_event(
                    &tx,
                    &ctx,
                    IoEvent::PaletteExportPathPicked {
                        path,
                        suggested_name,
                        colors,
                        needs_overwrite_confirm,
                    },
                );
            }
        });
    }

    pub fn spawn_write_palette_file(
        &self,
        ctx: egui::Context,
        path: PathBuf,
        suggested_name: String,
        colors: Vec<[u8; 4]>,
    ) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let bytes = format_palette_bytes_for_path(&path, &suggested_name, &colors);
            let result = atomic_write_bytes(&path, &bytes);
            send_event(&tx, &ctx, IoEvent::PaletteExportDone { path, result });
        });
    }

    pub fn spawn_export_dialog(
        &self,
        ctx: egui::Context,
        tab_id: u64,
        initial_dir: Option<PathBuf>,
        default_stem: String,
        format: crate::ui::dialogs::ExportFormat,
        jpeg_quality: u8,
    ) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let suggested = suggested_export_name(&default_stem, format);
            let mut dialog = rfd::FileDialog::new()
                .set_title("Export")
                .set_file_name(&suggested);
            dialog = add_export_filters(dialog, format);
            dialog = maybe_set_directory(dialog, initial_dir);
            if let Some(mut path) = dialog.save_file() {
                let needs_overwrite_confirm =
                    append_default_extension_if_missing(&mut path, format.extension());
                send_event(
                    &tx,
                    &ctx,
                    IoEvent::ExportPathPicked {
                        tab_id,
                        path,
                        jpeg_quality,
                        needs_overwrite_confirm,
                    },
                );
            }
        });
    }

    pub fn spawn_export_document(
        &self,
        ctx: egui::Context,
        doc: Document,
        path: PathBuf,
        jpeg_quality: u8,
    ) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = doc
                .save_raster_image_with_quality(&path, jpeg_quality)
                .map_err(|e| e.to_string());
            send_event(&tx, &ctx, IoEvent::DocumentExported { path, result });
        });
    }

    pub fn spawn_recovery_write(
        &self,
        ctx: egui::Context,
        dir: PathBuf,
        tab_id: u64,
        revision: u64,
        doc: Document,
        title: String,
    ) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if crate::recovery::write_recovery_entry(&dir, tab_id, &doc, title).is_ok() {
                send_event(&tx, &ctx, IoEvent::RecoverySaved { tab_id, revision });
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_magic_select(
        &self,
        ctx: egui::Context,
        seq: u64,
        tab_id: u64,
        doc_revision: u64,
        doc: Document,
        x: u32,
        y: u32,
        tolerance: u8,
        contiguous: bool,
        sample_all_layers: bool,
        op: SelectionOp,
    ) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let sample_comp = sample_all_layers.then(|| doc.composite());
            let selection = doc.active_layer_ref().and_then(|layer| {
                let seed_color = if tolerance > 0 {
                    if let Some(comp) = sample_comp.as_deref() {
                        let i = ((y * doc.width + x) * 4) as usize;
                        comp.get(i..i + 4).map(|s| [s[0], s[1], s[2], s[3]])
                    } else {
                        Some(layer.pixel_premul(x, y))
                    }
                } else {
                    None
                };
                let (mask, bbox) = flood_select_with_options(
                    layer,
                    x,
                    y,
                    tolerance,
                    contiguous,
                    sample_comp.as_deref(),
                );
                let bbox = bbox?;
                let outline = region_mask_outline_segments(&mask, doc.width, doc.height);
                Some(Selection::Region {
                    width: doc.width,
                    height: doc.height,
                    mask: Arc::new(mask),
                    tight_bbox: Some(bbox),
                    outline_segments: Arc::new(outline),
                    seed_color,
                })
            });
            send_event(
                &tx,
                &ctx,
                IoEvent::MagicSelectDone {
                    seq,
                    tab_id,
                    doc_revision,
                    op,
                    selection,
                },
            );
        });
    }

    pub fn spawn_check_updates(&mut self, ctx: egui::Context, silent: bool) {
        if self.update_in_flight {
            return;
        }
        self.update_in_flight = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = match updater::check_for_update() {
                Ok(Some(check)) => Ok(check),
                Ok(None) => {
                    Err("No compatible update package is available for this platform.".to_string())
                }
                Err(err) => Err(err.to_string()),
            };
            send_event(&tx, &ctx, IoEvent::UpdateCheckDone { result, silent });
        });
    }

    pub fn spawn_download_and_apply_update(&mut self, ctx: egui::Context, info: UpdateInfo) {
        if self.update_in_flight {
            return;
        }
        self.update_in_flight = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = updater::download_and_apply(&info).map_err(|e| e.to_string());
            send_event(&tx, &ctx, IoEvent::UpdateApplyDone(result));
        });
    }
}

impl Default for IoManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Prefer the active document's folder, then the newest recent file's folder.
pub fn initial_dialog_dir(state: &AppState) -> Option<PathBuf> {
    if let Some(dir) = state
        .doc
        .path
        .as_ref()
        .and_then(|p| p.parent())
        .filter(|dir| dir.is_dir())
    {
        return Some(dir.to_path_buf());
    }
    state
        .recent_files
        .first()
        .and_then(|p| p.parent())
        .filter(|dir| dir.is_dir())
        .map(Path::to_path_buf)
}

/// Share layer pixels with the snapshot. Baking a float detaches only its target layer.
pub fn clone_tab_doc_with_floating_committed(state: &AppState, tab_id: u64) -> Option<Document> {
    let mut doc = state.tab_doc(tab_id)?.clone();
    if let Some(floating) = tab_floating(state, tab_id) {
        commit_floating_onto_document(&mut doc, floating);
    }
    Some(doc)
}

/// Convert premul RGBA to straight, stash premul internally, and write the OS clipboard.
pub fn copy_premul_to_clipboard(
    w: i32,
    h: i32,
    mut premul_rgba: Vec<u8>,
    internal_fallback: &mut Option<(i32, i32, Vec<u8>)>,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let expected = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4));
    let Some(expected) = expected else {
        return;
    };
    if premul_rgba.len() < expected {
        return;
    }
    premul_rgba.truncate(expected);
    let (_, _, premul) = internal_fallback.insert((w, h, premul_rgba));
    if let Ok(mut clipboard) = arboard::Clipboard::new() {
        let straight = premul_to_straight_rgba(premul);
        let _ = clipboard.set_image(arboard::ImageData {
            width: w as usize,
            height: h as usize,
            bytes: straight.into(),
        });
    }
}

/// Read the OS clipboard as premul RGBA, falling back to the in-app copy.
pub fn paste_premul_from_clipboard(
    internal_fallback: &Option<(i32, i32, Vec<u8>)>,
) -> Option<(i32, i32, Vec<u8>)> {
    if let Ok(mut clipboard) = arboard::Clipboard::new() {
        if let Ok(image) = clipboard.get_image() {
            if image.width > 0 && image.height > 0 {
                let expected = image.width.saturating_mul(image.height).saturating_mul(4);
                if image.bytes.len() >= expected {
                    let mut premul = image.bytes.into_owned();
                    premul.truncate(expected);
                    premultiply_in_place(&mut premul);
                    return Some((image.width as i32, image.height as i32, premul));
                }
            }
        }
    }
    internal_fallback.clone()
}

fn send_event(tx: &Sender<IoEvent>, ctx: &egui::Context, event: IoEvent) {
    let _ = tx.send(event);
    ctx.request_repaint();
}

fn maybe_set_directory(dialog: rfd::FileDialog, initial_dir: Option<PathBuf>) -> rfd::FileDialog {
    match initial_dir {
        Some(dir) if dir.is_dir() => dialog.set_directory(dir),
        _ => dialog,
    }
}

fn case_variants(exts: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(exts.len() * 2);
    for ext in exts {
        out.push((*ext).to_string());
        let upper = ext.to_ascii_uppercase();
        if upper != *ext {
            out.push(upper);
        }
    }
    out
}

fn add_open_filters(dialog: rfd::FileDialog) -> rfd::FileDialog {
    let images = case_variants(&["png", "jpg", "jpeg", "webp", "gif", "bmp", "ora"]);
    dialog
        .add_filter("Images", &images)
        .add_filter("All files", &["*"])
}

fn append_default_extension_if_missing(path: &mut PathBuf, ext: &str) -> bool {
    if path.extension().is_none() {
        path.set_extension(ext);
        path.exists()
    } else {
        false
    }
}

fn normalize_save_path_key(path: &Path) -> PathBuf {
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_dir) = fs::canonicalize(dir) {
            return canon_dir.join(name);
        }
    }
    path.to_path_buf()
}

fn add_save_filters(dialog: rfd::FileDialog, is_multi_layer: bool) -> rfd::FileDialog {
    let d = if is_multi_layer {
        dialog
            .add_filter("OpenRaster", &case_variants(&["ora"]))
            .add_filter("PNG", &case_variants(&["png"]))
    } else {
        dialog
            .add_filter("PNG", &case_variants(&["png"]))
            .add_filter("OpenRaster", &case_variants(&["ora"]))
    };
    d.add_filter("JPEG", &case_variants(&["jpg", "jpeg"]))
        .add_filter("WebP", &case_variants(&["webp"]))
        .add_filter("BMP", &case_variants(&["bmp"]))
        .add_filter("GIF", &case_variants(&["gif"]))
        .add_filter("All files", &["*"])
}

fn add_palette_import_filters(dialog: rfd::FileDialog) -> rfd::FileDialog {
    let exts = case_variants(&["hex", "gpl", "ase", "pal", "txt"]);
    dialog
        .add_filter("Palettes", &exts)
        .add_filter("All files", &["*"])
}

fn add_palette_export_filters(dialog: rfd::FileDialog) -> rfd::FileDialog {
    dialog
        .add_filter("Hex palette", &case_variants(&["hex"]))
        .add_filter("GIMP palette", &case_variants(&["gpl"]))
        .add_filter("Adobe Swatch Exchange", &case_variants(&["ase"]))
        .add_filter("JASC palette", &case_variants(&["pal"]))
        .add_filter("All files", &["*"])
}

fn add_export_filters(
    dialog: rfd::FileDialog,
    format: crate::ui::dialogs::ExportFormat,
) -> rfd::FileDialog {
    let selected_exts: &[&str] = match format {
        crate::ui::dialogs::ExportFormat::Png => &["png"],
        crate::ui::dialogs::ExportFormat::Jpeg => &["jpg", "jpeg"],
        crate::ui::dialogs::ExportFormat::WebP => &["webp"],
        crate::ui::dialogs::ExportFormat::Bmp => &["bmp"],
        crate::ui::dialogs::ExportFormat::Gif => &["gif"],
    };
    dialog
        .add_filter(format.label(), &case_variants(selected_exts))
        .add_filter("PNG", &case_variants(&["png"]))
        .add_filter("JPEG", &case_variants(&["jpg", "jpeg"]))
        .add_filter("WebP", &case_variants(&["webp"]))
        .add_filter("BMP", &case_variants(&["bmp"]))
        .add_filter("GIF", &case_variants(&["gif"]))
        .add_filter("All files", &["*"])
}

fn suggested_export_name(default_stem: &str, format: crate::ui::dialogs::ExportFormat) -> String {
    let path = Path::new(default_stem);
    if path.extension().is_some() {
        return default_stem.to_string();
    }
    if default_stem.is_empty() {
        format!("untitled.{}", format.extension())
    } else {
        format!("{default_stem}.{}", format.extension())
    }
}

fn format_palette_bytes_for_path(path: &Path, suggested_name: &str, colors: &[[u8; 4]]) -> Vec<u8> {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            Path::new(suggested_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("palette");
    match path_extension_lower(path).as_deref() {
        Some("gpl") => crate::palette::format_gpl_palette(stem, colors).into_bytes(),
        Some("ase") => crate::palette::format_ase_palette(stem, colors),
        Some("pal") => crate::palette::format_jasc_pal(colors).into_bytes(),
        _ => crate::palette::format_hex_palette(colors).into_bytes(),
    }
}

fn suggested_save_name(default_name: &str, is_multi_layer: bool) -> String {
    let path = Path::new(default_name);
    if path.extension().is_some() {
        return default_name.to_string();
    }
    let ext = if is_multi_layer { "ora" } else { "png" };
    if default_name.is_empty() {
        format!("untitled.{ext}")
    } else {
        format!("{default_name}.{ext}")
    }
}

fn path_extension_lower(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
}

fn load_document(path: &Path) -> anyhow::Result<(Document, Option<String>)> {
    if path_extension_lower(path).as_deref() == Some("ora") {
        Document::load_ora(path).map(|doc| (doc, None))
    } else {
        Document::load_raster_image_with_notice(path)
    }
}

fn save_document(doc: &Document, path: &Path) -> anyhow::Result<()> {
    if path_extension_lower(path).as_deref() == Some("ora") {
        doc.save_ora(path)
    } else {
        doc.save_raster_image(path)
    }
}

fn tab_floating(state: &AppState, tab_id: u64) -> Option<&FloatingSelection> {
    if tab_id == state.active_tab_id {
        state.floating.as_ref()
    } else {
        state
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .and_then(|t| t.inactive.as_ref())
            .and_then(|d| d.floating.as_ref())
    }
}

fn commit_floating_onto_document(doc: &mut Document, floating: &FloatingSelection) {
    let Some((x, y, w, h, premul)) =
        crate::floating::rasterize_floating_to_premul_clipped(floating, doc.width, doc.height)
    else {
        return;
    };
    let Some(layer) = doc.active_layer_mut() else {
        return;
    };
    crate::tools::paste_rect(layer, x, y, w, h, &premul);
}

fn read_palette_file_capped(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::metadata(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    if meta.len() > PALETTE_FILE_SIZE_CAP {
        return Err(format!(
            "Palette file exceeds the {} MB size cap",
            PALETTE_FILE_SIZE_CAP / (1024 * 1024)
        ));
    }
    let file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut limited = file.take(PALETTE_FILE_SIZE_CAP.saturating_add(1));
    let mut buf = Vec::new();
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if buf.len() as u64 > PALETTE_FILE_SIZE_CAP {
        return Err(format!(
            "Palette file exceeds the {} MB size cap",
            PALETTE_FILE_SIZE_CAP / (1024 * 1024)
        ));
    }
    Ok(buf)
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let filename = path
        .file_name()
        .ok_or_else(|| "save path has no file name".to_string())?
        .to_string_lossy();
    let n = PALETTE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{filename}.wooly-tmp-{}-{n}", std::process::id()));
    let write_result = (|| {
        let mut file = File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
        file.write_all(bytes)
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
        file.sync_all()
            .map_err(|e| format!("sync {}: {e}", tmp.display()))?;
        atomic_rename_replace(&tmp, path)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

fn atomic_rename_replace(tmp: &Path, dest: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        if dest.exists() {
            let backup = dest.with_extension(format!(
                "wooly-bak-{}-{}",
                std::process::id(),
                PALETTE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::rename(dest, &backup)
                .map_err(|e| format!("move existing {} aside: {e}", dest.display()))?;
            match fs::rename(tmp, dest) {
                Ok(()) => {
                    let _ = fs::remove_file(&backup);
                    Ok(())
                }
                Err(err) => {
                    let _ = fs::rename(&backup, dest);
                    Err(format!("replace {}: {err}", dest.display()))
                }
            }
        } else {
            fs::rename(tmp, dest).map_err(|e| format!("rename onto {}: {e}", dest.display()))
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp, dest).map_err(|e| format!("rename onto {}: {e}", dest.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use crate::state::{AppState, FloatingSelection};
    use std::time::{Duration, Instant};

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("wooly_paint_io_{label}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn wait_for_saved(io: &mut IoManager) -> IoEvent {
        let start = Instant::now();
        loop {
            for event in io.poll_events() {
                if matches!(event, IoEvent::DocumentSaved { .. }) {
                    return event;
                }
            }
            if start.elapsed() > Duration::from_secs(8) {
                panic!("timed out waiting for DocumentSaved");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn initial_dialog_dir_prefers_document_parent_then_recent() {
        let root = temp_dir("dialog_dir");
        let doc_dir = root.join("docs");
        let recent_dir = root.join("recent");
        fs::create_dir_all(&doc_dir).unwrap();
        fs::create_dir_all(&recent_dir).unwrap();
        let doc_path = doc_dir.join("art.png");
        let recent_path = recent_dir.join("old.png");
        fs::write(&doc_path, b"x").unwrap();
        fs::write(&recent_path, b"y").unwrap();

        let mut state = AppState::new();
        assert!(initial_dialog_dir(&state).is_none());

        state.recent_files.push(recent_path.clone());
        assert_eq!(
            initial_dialog_dir(&state).as_deref(),
            Some(recent_dir.as_path())
        );

        state.doc.path = Some(doc_path);
        assert_eq!(
            initial_dialog_dir(&state).as_deref(),
            Some(doc_dir.as_path())
        );

        state.doc.path = Some(root.join("missing").join("gone.png"));
        assert_eq!(
            initial_dialog_dir(&state).as_deref(),
            Some(recent_dir.as_path())
        );

        state.recent_files = vec![root.join("nope").join("x.png")];
        assert!(initial_dialog_dir(&state).is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_snapshot_detaches_only_mutated_layers() {
        let mut state = AppState::new();
        state.doc = Document::new(128, 128);
        state.doc.add_layer();
        let snapshot = clone_tab_doc_with_floating_committed(&state, state.active_tab_id).unwrap();
        for (live, saved) in state.doc.layers.iter().zip(&snapshot.layers) {
            assert_eq!(live.pixels.as_ptr(), saved.pixels.as_ptr());
        }
        state.doc.layers[1].pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        assert!(!state.doc.layers[1].pixels.same_tile(&snapshot.layers[1].pixels, 0));
        for i in 1..4 {
            assert!(state.doc.layers[1].pixels.same_tile(&snapshot.layers[1].pixels, i));
        }
        assert_ne!(state.doc.layers[1].pixels.as_ptr(), snapshot.layers[1].pixels.as_ptr());
        assert_eq!(state.doc.layers[0].pixels.as_ptr(), snapshot.layers[0].pixels.as_ptr());
        assert_eq!(snapshot.layers[1].pixel_premul(0, 0), [0; 4]);
    }

    #[test]
    fn clone_tab_doc_commits_active_and_parked_floating() {
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.layers[0].pixels.fill(0);
        let mut premul = vec![0u8; 2 * 2 * 4];
        premul[0..4].copy_from_slice(&[200, 10, 10, 255]);
        premul[4..8].copy_from_slice(&[200, 10, 10, 255]);
        premul[8..12].copy_from_slice(&[200, 10, 10, 255]);
        premul[12..16].copy_from_slice(&[200, 10, 10, 255]);
        state.floating = Some(FloatingSelection::new_pasted(2, 2, premul, 1.0, 1.0));
        let tab1 = state.active_tab_id;
        let live_before = state.doc.layers[0].pixels.clone();

        let cloned = clone_tab_doc_with_floating_committed(&state, tab1).unwrap();
        assert_eq!(state.doc.layers[0].pixels, live_before);
        let idx = cloned.layers[0].idx(1, 1);
        assert_eq!(&cloned.layers[0].pixels[idx..idx + 4], &[200, 10, 10, 255]);

        let tab2 = state.add_tab(Document::new(4, 4), false, false, true);
        assert!(state.floating.is_none());
        let parked = clone_tab_doc_with_floating_committed(&state, tab1).unwrap();
        let idx = parked.layers[0].idx(1, 1);
        assert_eq!(&parked.layers[0].pixels[idx..idx + 4], &[200, 10, 10, 255]);
        assert!(clone_tab_doc_with_floating_committed(&state, tab2).is_some());
        assert!(clone_tab_doc_with_floating_committed(&state, 999_999).is_none());
    }

    #[test]
    fn in_flight_saves_rejects_duplicate_tab_save() {
        let root = temp_dir("save_guard");
        let path = root.join("out.png");
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let doc = Document::new(8, 8);
        let tab_id = 7;

        assert!(io.spawn_save_document(
            ctx.clone(),
            tab_id,
            doc.clone(),
            path.clone(),
            3,
            false,
            false,
        ));
        assert!(io.is_saving_tab(tab_id));
        assert!(io.has_in_flight_saves());
        assert!(!io.spawn_save_document(ctx, tab_id, doc, path.clone(), 4, false, false,));

        match wait_for_saved(&mut io) {
            IoEvent::DocumentSaved {
                tab_id: saved_id,
                started_save_revision,
                result,
                ..
            } => {
                assert_eq!(saved_id, tab_id);
                assert_eq!(started_save_revision, 3);
                assert!(result.is_ok(), "{result:?}");
            }
            other => panic!(
                "unexpected event: {}",
                matches!(other, IoEvent::OpenPicked(_))
            ),
        }
        assert!(!io.is_saving_tab(tab_id));
        assert!(!io.has_in_flight_saves());
        assert!(path.is_file());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_and_paste_clipboard_roundtrip_uses_fallback() {
        let premul = vec![128, 0, 0, 128, 0, 255, 0, 255];
        let mut fallback = None;
        let original = premul.as_ptr();
        copy_premul_to_clipboard(2, 1, premul, &mut fallback);
        assert_eq!(fallback.as_ref().map(|c| (c.0, c.1)), Some((2, 1)));
        assert_eq!(fallback.as_ref().unwrap().2.as_ptr(), original);
        assert_eq!(fallback.as_ref().unwrap().2, [128, 0, 0, 128, 0, 255, 0, 255]);

        let pasted = paste_premul_from_clipboard(&fallback).expect("paste");
        assert_eq!(pasted.0, 2);
        assert_eq!(pasted.1, 1);
        assert_eq!(pasted.2.len(), 8);
    }

    #[test]
    fn palette_read_rejects_oversize_and_atomic_write_roundtrips() {
        let root = temp_dir("palette_io");
        let small = root.join("ok.hex");
        fs::write(&small, "#ff0000\n").unwrap();
        assert_eq!(read_palette_file_capped(&small).unwrap(), b"#ff0000\n");

        let big = root.join("big.hex");
        fs::write(&big, vec![b'a'; (PALETTE_FILE_SIZE_CAP as usize) + 8]).unwrap();
        let err = read_palette_file_capped(&big).unwrap_err();
        assert!(err.contains("size cap"));

        let dest = root.join("export.hex");
        atomic_write_bytes(&dest, b"#00ff00\n").unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "#00ff00\n");

        let _ = fs::remove_dir_all(&root);
    }

    fn wait_for_event(io: &mut IoManager, pred: impl Fn(&IoEvent) -> bool) -> IoEvent {
        let start = Instant::now();
        loop {
            for event in io.poll_events() {
                if pred(&event) {
                    return event;
                }
            }
            if start.elapsed() > Duration::from_secs(8) {
                panic!("timed out waiting for I/O event");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn palette_ase_roundtrip_via_capped_read_and_format() {
        let root = temp_dir("palette_ase");
        let colors = [[255u8, 0, 0, 255], [0, 128, 255, 255]];
        let path = root.join("swatches.ase");
        let bytes = format_palette_bytes_for_path(&path, "Swatches", &colors);
        assert!(bytes.starts_with(b"ASEF"));
        fs::write(&path, &bytes).unwrap();
        let read = read_palette_file_capped(&path).unwrap();
        assert_eq!(read, bytes);
        let parsed = crate::palette::parse_ase_bytes(&read).unwrap();
        assert_eq!(parsed, colors);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn palette_format_follows_gpl_pal_and_hex_extensions() {
        let colors = [[10u8, 20, 30, 255], [40, 50, 60, 128]];
        let gpl = String::from_utf8(format_palette_bytes_for_path(
            Path::new("studio.gpl"),
            "Studio",
            &colors,
        ))
        .unwrap();
        assert!(gpl.starts_with("GIMP Palette\nName: studio\n"));
        assert!(gpl.contains("10  20  30"));

        let pal = String::from_utf8(format_palette_bytes_for_path(
            Path::new("studio.pal"),
            "Studio",
            &colors,
        ))
        .unwrap();
        assert!(pal.starts_with("JASC-PAL\n0100\n2\n"));
        assert!(pal.contains("10 20 30\n"));

        let hex = String::from_utf8(format_palette_bytes_for_path(
            Path::new("studio.hex"),
            "Studio",
            &colors,
        ))
        .unwrap();
        assert_eq!(hex, "#0a141e\n#28323c80\n");

        let fallback = format_palette_bytes_for_path(Path::new("studio.txt"), "Studio", &colors);
        assert_eq!(fallback, hex.into_bytes());
    }

    #[test]
    fn spawn_export_document_honors_jpeg_quality() {
        let root = temp_dir("export_jpeg_q");
        let mut doc = Document::new(64, 64);
        for y in 0..64u32 {
            for x in 0..64u32 {
                let i = doc.layers[0].idx(x, y);
                let v = ((x.wrapping_mul(37) ^ y.wrapping_mul(91)) & 0xff) as u8;
                doc.layers[0].pixels[i..i + 4].copy_from_slice(&[(x * 4) as u8, (y * 4) as u8, v, 255]);
            }
        }

        let io = IoManager::new();
        let ctx = egui::Context::default();
        let low = root.join("low.jpg");
        let high = root.join("high.jpg");
        io.spawn_export_document(ctx.clone(), doc.clone(), low.clone(), 20);
        io.spawn_export_document(ctx, doc, high.clone(), 95);

        let mut io = io;
        let mut saw_low = false;
        let mut saw_high = false;
        let start = Instant::now();
        while !(saw_low && saw_high) {
            for event in io.poll_events() {
                match event {
                    IoEvent::DocumentExported { path, result } => {
                        assert!(result.is_ok(), "{result:?}");
                        if path == low {
                            saw_low = true;
                        } else if path == high {
                            saw_high = true;
                        }
                    }
                    other => panic!(
                        "unexpected event: {}",
                        matches!(other, IoEvent::OpenPicked(_))
                    ),
                }
            }
            if start.elapsed() > Duration::from_secs(8) {
                panic!("timed out waiting for DocumentExported");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!io.has_in_flight_saves());
        assert!(low.is_file() && high.is_file());
        assert!(fs::metadata(&high).unwrap().len() > fs::metadata(&low).unwrap().len());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn spawn_recovery_write_emits_recovery_saved() {
        let root = temp_dir("recovery_write");
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let mut doc = Document::new(8, 8);
        doc.path = Some(root.join("original.png"));
        io.spawn_recovery_write(ctx, root.clone(), 11, 42, doc, "Recovered tab".into());

        match wait_for_event(&mut io, |event| {
            matches!(event, IoEvent::RecoverySaved { .. })
        }) {
            IoEvent::RecoverySaved { tab_id, revision } => {
                assert_eq!(tab_id, 11);
                assert_eq!(revision, 42);
            }
            other => panic!(
                "unexpected event: {}",
                matches!(other, IoEvent::OpenPicked(_))
            ),
        }
        assert!(root.join("tab_11.ora").is_file());
        assert!(root.join("manifest.json").is_file());
        let loaded = crate::recovery::load_recovery_entries(&root);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0.tab_id, 11);
        assert_eq!(loaded[0].0.title, "Recovered tab");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn export_dialog_helpers_default_names_and_spawners_exist() {
        assert_eq!(
            suggested_export_name("art", crate::ui::dialogs::ExportFormat::Jpeg),
            "art.jpg"
        );
        assert_eq!(
            suggested_export_name("", crate::ui::dialogs::ExportFormat::Png),
            "untitled.png"
        );
        assert_eq!(
            suggested_export_name("keep.webp", crate::ui::dialogs::ExportFormat::Gif),
            "keep.webp"
        );

        let io = IoManager::new();
        let _formats = IoManager::spawn_export_palette_dialog_formats;
        let _export = IoManager::spawn_export_dialog;
        let _ = io;
        let _ = add_export_filters;

        match (IoEvent::ExportPathPicked {
            tab_id: 3,
            path: PathBuf::from("out.jpg"),
            jpeg_quality: 77,
            needs_overwrite_confirm: false,
        }) {
            IoEvent::ExportPathPicked {
                tab_id,
                path,
                jpeg_quality,
                needs_overwrite_confirm,
            } => {
                assert_eq!(tab_id, 3);
                assert_eq!(path, PathBuf::from("out.jpg"));
                assert_eq!(jpeg_quality, 77);
                assert!(!needs_overwrite_confirm);
            }
            _ => panic!("expected ExportPathPicked"),
        }
    }

    #[test]
    fn cross_tab_same_path_save_guard_blocks_concurrent_writer() {
        let root = temp_dir("same_path_guard");
        let path = root.join("shared.png");
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let doc = Document::new(4, 4);

        assert!(io.spawn_save_document(ctx.clone(), 1, doc.clone(), path.clone(), 1, false, false));
        // Different tab saving to the exact same path must be rejected.
        assert!(!io.spawn_save_document(ctx.clone(), 2, doc.clone(), path.clone(), 1, false, false));
        let _ = wait_for_saved(&mut io);
        // Once finished, tab 2 can save to that path.
        assert!(io.spawn_save_document(ctx, 2, doc, path, 1, false, false));
        let _ = wait_for_saved(&mut io);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn overwrite_confirm_helper_flags_existing_when_extension_appended() {
        let root = temp_dir("overwrite_helper");
        let existing = root.join("art.png");
        fs::write(&existing, b"old").unwrap();

        let mut bare = root.join("art");
        assert!(append_default_extension_if_missing(&mut bare, "png"));
        assert_eq!(bare, existing);

        let mut explicit = root.join("art.png");
        assert!(!append_default_extension_if_missing(&mut explicit, "png"));

        let mut fresh = root.join("brand_new");
        assert!(!append_default_extension_if_missing(&mut fresh, "png"));
        assert_eq!(fresh, root.join("brand_new.png"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn spawn_magic_select_returns_region_and_tracks_pending_loads() {
        let root = temp_dir("magic_select_async");
        let img_path = root.join("img.png");
        let mut doc = Document::new(8, 8);
        doc.layers[0].pixels.fill_color([255, 0, 0, 255]);
        doc.save_raster_image(&img_path).unwrap();

        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        io.spawn_load_file(ctx.clone(), img_path);
        assert_eq!(io.pending_load_count(), 1);
        let _ = wait_for_event(&mut io, |e| matches!(e, IoEvent::DocumentLoaded { .. }));
        assert_eq!(io.pending_load_count(), 0);

        io.spawn_magic_select(
            ctx,
            9,
            1,
            7,
            doc,
            2,
            2,
            10,
            true,
            false,
            SelectionOp::Replace,
        );
        match wait_for_event(&mut io, |e| matches!(e, IoEvent::MagicSelectDone { .. })) {
            IoEvent::MagicSelectDone {
                seq,
                tab_id,
                doc_revision,
                op,
                selection,
            } => {
                assert_eq!((seq, tab_id, doc_revision, op), (9, 1, 7, SelectionOp::Replace));
                assert!(selection.is_some());
            }
            _ => panic!("expected MagicSelectDone"),
        }

        let _ = fs::remove_dir_all(&root);
    }
}
