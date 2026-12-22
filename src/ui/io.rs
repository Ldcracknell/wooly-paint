//! Async file I/O, native dialogs, OS clipboard, and updater worker.

use crate::document::{
    composite::premultiply_in_place, premul_to_straight_rgba, Document, MAX_CANVAS_DIMENSION,
};
use crate::selection::{
    region_mask_outline_segments, RegionMask, RegionOutlineSegment, Selection, SelectionOp,
};
use crate::state::{AppState, FloatingSelection};
use crate::tools::flood_select_with_options;
use crate::updater::{self, UpdateApplyResult, UpdateCheckResult, UpdateInfo};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};

const PALETTE_FILE_SIZE_CAP: u64 = 2 * 1024 * 1024;
const MAX_CONCURRENT_LOADS: usize = 2;
const MAX_OUTLINE_SPANS: usize = 131_072;
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "jpe", "webp", "bmp", "gif", "ora"];
const PALETTE_EXTENSIONS: &[&str] = &["hex", "gpl", "ase", "pal"];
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

struct PendingRecoveryWrite {
    ctx: egui::Context,
    dir: PathBuf,
    tab_id: u64,
    revision: u64,
    doc: Document,
    title: String,
    token: crate::recovery::RecoveryToken,
}

struct PendingMagicSelect {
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
}

struct DoneGuard {
    set: Arc<Mutex<HashSet<u64>>>,
    tab_id: u64,
}

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(self.tab_id);
    }
}

struct DialogGuard(Arc<AtomicBool>);

impl Drop for DialogGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn try_acquire_dialog(flag: &Arc<AtomicBool>) -> Option<DialogGuard> {
    if flag.swap(true, Ordering::AcqRel) {
        None
    } else {
        Some(DialogGuard(flag.clone()))
    }
}

fn decrement_counter(counter: &AtomicUsize) {
    let mut current = counter.load(Ordering::Acquire);
    while current > 0 {
        match counter.compare_exchange_weak(
            current,
            current - 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(next) => current = next,
        }
    }
}

/// Owns the I/O channel and in-flight save / load / update guards.
pub struct IoManager {
    tx: Sender<IoEvent>,
    rx: Receiver<IoEvent>,
    in_flight_saves: HashMap<u64, PathBuf>,
    in_flight_save_paths: HashSet<PathBuf>,
    pending_loads: usize,
    active_loads: usize,
    load_queue: VecDeque<(egui::Context, PathBuf)>,
    update_in_flight: bool,
    pending_manual_check: Option<egui::Context>,
    pending_download: Option<(egui::Context, UpdateInfo)>,
    recovery_active: Option<u64>,
    recovery_pending: HashMap<u64, PendingRecoveryWrite>,
    recovery_queue: VecDeque<u64>,
    recovery_done: Arc<Mutex<HashSet<u64>>>,
    magic_select_in_flight: HashMap<u64, u64>,
    magic_select_pending: HashMap<u64, PendingMagicSelect>,
    magic_select_done: Arc<Mutex<HashSet<u64>>>,
    in_flight_exports: AtomicUsize,
    in_flight_palette_writes: AtomicUsize,
    open_dialog_active: Arc<AtomicBool>,
    save_as_dialog_active: Arc<AtomicBool>,
    import_palette_dialog_active: Arc<AtomicBool>,
    export_palette_dialog_active: Arc<AtomicBool>,
    export_dialog_active: Arc<AtomicBool>,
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
            active_loads: 0,
            load_queue: VecDeque::new(),
            update_in_flight: false,
            pending_manual_check: None,
            pending_download: None,
            recovery_active: None,
            recovery_pending: HashMap::new(),
            recovery_queue: VecDeque::new(),
            recovery_done: Arc::new(Mutex::new(HashSet::new())),
            magic_select_in_flight: HashMap::new(),
            magic_select_pending: HashMap::new(),
            magic_select_done: Arc::new(Mutex::new(HashSet::new())),
            in_flight_exports: AtomicUsize::new(0),
            in_flight_palette_writes: AtomicUsize::new(0),
            open_dialog_active: Arc::new(AtomicBool::new(false)),
            save_as_dialog_active: Arc::new(AtomicBool::new(false)),
            import_palette_dialog_active: Arc::new(AtomicBool::new(false)),
            export_palette_dialog_active: Arc::new(AtomicBool::new(false)),
            export_dialog_active: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Drain completed background events and clear matching in-flight guards.
    pub fn poll_events(&mut self) -> Vec<IoEvent> {
        let mut events = Vec::new();
        while let Ok(mut event) = self.rx.try_recv() {
            match &event {
                IoEvent::DocumentLoaded { .. } => {
                    self.pending_loads = self.pending_loads.saturating_sub(1);
                    self.active_loads = self.active_loads.saturating_sub(1);
                }
                IoEvent::DocumentSaved { tab_id, .. } => {
                    if let Some(key) = self.in_flight_saves.remove(tab_id) {
                        self.in_flight_save_paths.remove(&key);
                    }
                }
                IoEvent::DocumentExported { .. } => {
                    decrement_counter(&self.in_flight_exports);
                }
                IoEvent::PaletteExportDone { .. } => {
                    decrement_counter(&self.in_flight_palette_writes);
                }
                IoEvent::UpdateCheckDone { silent, .. } => {
                    self.update_in_flight = false;
                    let manual_pending = self.pending_manual_check.take().is_some();
                    if *silent && manual_pending {
                        if let IoEvent::UpdateCheckDone { silent, .. } = &mut event {
                            *silent = false;
                        }
                    }
                }
                IoEvent::UpdateApplyDone(_) => {
                    self.update_in_flight = false;
                    self.pending_manual_check = None;
                }
                _ => {}
            }
            events.push(event);
        }
        self.pump_loads();
        self.pump_recovery();
        self.pump_magic_select();
        if let Some((ctx, info)) = self.pending_download.take() {
            if self.update_in_flight {
                self.pending_download = Some((ctx, info));
            } else {
                self.start_download_and_apply(ctx, info);
            }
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
            || self.in_flight_exports.load(Ordering::Acquire) > 0
            || self.in_flight_palette_writes.load(Ordering::Acquire) > 0
    }

    fn pump_loads(&mut self) {
        while self.active_loads < MAX_CONCURRENT_LOADS {
            let Some((ctx, path)) = self.load_queue.pop_front() else {
                break;
            };
            self.active_loads += 1;
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let (result, notice) = match load_document(&path) {
                    Ok((doc, notice)) => (Ok(doc), notice),
                    Err(e) => (Err(e.to_string()), None),
                };
                send_event(&tx, &ctx, IoEvent::DocumentLoaded { path, result, notice });
            });
        }
    }

    fn pump_recovery(&mut self) {
        let done: Vec<u64> = {
            let mut set = self.recovery_done.lock().unwrap_or_else(|e| e.into_inner());
            set.drain().collect()
        };
        for tab_id in done {
            if self.recovery_active == Some(tab_id) {
                self.recovery_active = None;
            }
        }
        while self.recovery_active.is_none() {
            let Some(tab_id) = self.recovery_queue.pop_front() else {
                break;
            };
            let Some(req) = self.recovery_pending.remove(&tab_id) else {
                continue;
            };
            if !crate::recovery::recovery_token_is_current(&req.dir, tab_id, req.token) {
                continue;
            }
            self.start_recovery_write(req);
        }
    }

    fn start_recovery_write(&mut self, req: PendingRecoveryWrite) {
        self.recovery_active = Some(req.tab_id);
        let tx = self.tx.clone();
        let done = self.recovery_done.clone();
        let PendingRecoveryWrite {
            ctx,
            dir,
            tab_id,
            revision,
            doc,
            title,
            token,
        } = req;
        std::thread::spawn(move || {
            let _guard = DoneGuard {
                set: done,
                tab_id,
            };
            if crate::recovery::write_recovery_entry_with_token(&dir, tab_id, &doc, title, token)
                .is_ok()
            {
                send_event(&tx, &ctx, IoEvent::RecoverySaved { tab_id, revision });
            }
        });
    }

    fn pump_magic_select(&mut self) {
        let done: Vec<u64> = {
            let mut set = self
                .magic_select_done
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            set.drain().collect()
        };
        for tab_id in done {
            if self.magic_select_in_flight.remove(&tab_id).is_some() {
                if let Some(req) = self.magic_select_pending.remove(&tab_id) {
                    self.start_magic_select(req);
                }
            }
        }
    }

    fn start_magic_select(&mut self, req: PendingMagicSelect) {
        self.magic_select_in_flight.insert(req.tab_id, req.seq);
        let tx = self.tx.clone();
        let done = self.magic_select_done.clone();
        let PendingMagicSelect {
            ctx,
            seq,
            tab_id,
            doc_revision,
            doc,
            x,
            y,
            tolerance,
            contiguous,
            sample_all_layers,
            op,
        } = req;
        std::thread::spawn(move || {
            let _guard = DoneGuard {
                set: done,
                tab_id,
            };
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
                let outline = outline_segments_capped(
                    &mask,
                    doc.width,
                    doc.height,
                    bbox,
                    MAX_OUTLINE_SPANS,
                );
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

    pub fn spawn_open_dialog(&self, ctx: egui::Context, initial_dir: Option<PathBuf>) {
        let Some(guard) = try_acquire_dialog(&self.open_dialog_active) else {
            return;
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _guard = guard;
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
        self.load_queue.push_back((ctx, path));
        self.pump_loads();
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
        let Some(guard) = try_acquire_dialog(&self.save_as_dialog_active) else {
            return;
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _guard = guard;
            let suggested = suggested_save_name(&default_name, is_multi_layer);
            let mut dialog = rfd::FileDialog::new()
                .set_title("Save As")
                .set_file_name(&suggested);
            dialog = add_save_filters(dialog, is_multi_layer);
            dialog = maybe_set_directory(dialog, initial_dir);
            if let Some(mut path) = dialog.save_file() {
                let default_ext = if is_multi_layer { "ora" } else { "png" };
                let needs_overwrite_confirm =
                    append_default_extension_if_missing(&mut path, default_ext, IMAGE_EXTENSIONS);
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
        let Some(guard) = try_acquire_dialog(&self.import_palette_dialog_active) else {
            return;
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _guard = guard;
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
        let Some(guard) = try_acquire_dialog(&self.export_palette_dialog_active) else {
            return;
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _guard = guard;
            let name = suggested_palette_export_name(&suggested_name);
            let mut dialog = rfd::FileDialog::new()
                .set_title("Export Palette")
                .set_file_name(&name);
            dialog = add_palette_export_filters(dialog);
            dialog = maybe_set_directory(dialog, initial_dir);
            if let Some(mut path) = dialog.save_file() {
                let needs_overwrite_confirm =
                    append_default_extension_if_missing(&mut path, "hex", PALETTE_EXTENSIONS);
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
        self.in_flight_palette_writes
            .fetch_add(1, Ordering::AcqRel);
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
        let Some(guard) = try_acquire_dialog(&self.export_dialog_active) else {
            return;
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _guard = guard;
            let suggested = suggested_export_name(&default_stem, format);
            let mut dialog = rfd::FileDialog::new()
                .set_title("Export")
                .set_file_name(&suggested);
            dialog = add_export_filters(dialog, format);
            dialog = maybe_set_directory(dialog, initial_dir);
            if let Some(mut path) = dialog.save_file() {
                let needs_overwrite_confirm =
                    append_default_extension_if_missing(&mut path, format.extension(), IMAGE_EXTENSIONS);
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
        self.in_flight_exports.fetch_add(1, Ordering::AcqRel);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = doc
                .save_raster_image_with_quality(&path, jpeg_quality)
                .map_err(|e| e.to_string());
            send_event(&tx, &ctx, IoEvent::DocumentExported { path, result });
        });
    }

    pub fn spawn_recovery_write(
        &mut self,
        ctx: egui::Context,
        dir: PathBuf,
        tab_id: u64,
        revision: u64,
        doc: Document,
        title: String,
    ) {
        let token = crate::recovery::recovery_token(&dir, tab_id);
        let req = PendingRecoveryWrite {
            ctx,
            dir,
            tab_id,
            revision,
            doc,
            title,
            token,
        };
        if self.recovery_active == Some(tab_id) || self.recovery_pending.contains_key(&tab_id) {
            if !self.recovery_pending.contains_key(&tab_id) {
                self.recovery_queue.push_back(tab_id);
            }
            self.recovery_pending.insert(tab_id, req);
            return;
        }
        if self.recovery_active.is_none() {
            self.start_recovery_write(req);
        } else {
            self.recovery_queue.push_back(tab_id);
            self.recovery_pending.insert(tab_id, req);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_magic_select(
        &mut self,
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
        let req = PendingMagicSelect {
            ctx,
            seq,
            tab_id,
            doc_revision,
            doc,
            x,
            y,
            tolerance,
            contiguous,
            sample_all_layers,
            op,
        };
        if self.magic_select_in_flight.contains_key(&tab_id) {
            self.magic_select_pending.insert(tab_id, req);
        } else {
            self.start_magic_select(req);
        }
    }

    pub fn spawn_check_updates(&mut self, ctx: egui::Context, silent: bool) {
        if self.update_in_flight {
            if !silent {
                self.pending_manual_check = Some(ctx);
            }
            return;
        }
        self.update_in_flight = true;
        self.pending_manual_check = None;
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

    fn start_download_and_apply(&mut self, ctx: egui::Context, info: UpdateInfo) {
        self.update_in_flight = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = updater::download_and_apply(&info).map_err(|e| e.to_string());
            send_event(&tx, &ctx, IoEvent::UpdateApplyDone(result));
        });
    }

    pub fn spawn_download_and_apply_update(&mut self, ctx: egui::Context, info: UpdateInfo) {
        if self.update_in_flight {
            self.pending_download = Some((ctx, info));
            return;
        }
        self.start_download_and_apply(ctx, info);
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

enum ClipboardCommand {
    SetImage {
        width: usize,
        height: usize,
        bytes: Vec<u8>,
    },
    GetImage {
        reply: Sender<ClipboardRead>,
    },
}

enum ClipboardRead {
    Image(i32, i32, Vec<u8>),
    NoImage,
    Unavailable,
}

fn ensure_clipboard(slot: &mut Option<arboard::Clipboard>) -> Option<&mut arboard::Clipboard> {
    if slot.is_none() {
        *slot = arboard::Clipboard::new().ok();
    }
    slot.as_mut()
}

fn classify_clipboard_error(err: &arboard::Error) -> ClipboardRead {
    match err {
        arboard::Error::ContentNotAvailable => ClipboardRead::NoImage,
        _ => ClipboardRead::Unavailable,
    }
}

fn clipboard_worker() -> &'static Sender<ClipboardCommand> {
    static WORKER: OnceLock<Sender<ClipboardCommand>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ClipboardCommand>();
        std::thread::spawn(move || {
            let mut clipboard: Option<arboard::Clipboard> = None;
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    ClipboardCommand::SetImage {
                        width,
                        height,
                        bytes,
                    } => {
                        if let Some(cb) = ensure_clipboard(&mut clipboard) {
                            let _ = cb.set_image(arboard::ImageData {
                                width,
                                height,
                                bytes: bytes.into(),
                            });
                        }
                    }
                    ClipboardCommand::GetImage { reply } => {
                        let outcome = match ensure_clipboard(&mut clipboard) {
                            None => ClipboardRead::Unavailable,
                            Some(cb) => match cb.get_image() {
                                Ok(image) => {
                                    if image.width > 0 && image.height > 0 {
                                        let expected = image
                                            .width
                                            .saturating_mul(image.height)
                                            .saturating_mul(4);
                                        if image.bytes.len() >= expected {
                                            let mut premul = image.bytes.into_owned();
                                            premul.truncate(expected);
                                            premultiply_in_place(&mut premul);
                                            match (
                                                i32::try_from(image.width),
                                                i32::try_from(image.height),
                                            ) {
                                                (Ok(w), Ok(h)) => {
                                                    ClipboardRead::Image(w, h, premul)
                                                }
                                                _ => ClipboardRead::NoImage,
                                            }
                                        } else {
                                            ClipboardRead::NoImage
                                        }
                                    } else {
                                        ClipboardRead::NoImage
                                    }
                                }
                                Err(err) => classify_clipboard_error(&err),
                            },
                        };
                        let _ = reply.send(outcome);
                    }
                }
            }
        });
        tx
    })
}

fn cap_clipboard_image(w: i32, h: i32, premul: Vec<u8>, max_dim: u32) -> (i32, i32, Vec<u8>) {
    if w <= 0 || h <= 0 {
        return (w, h, premul);
    }
    let max_dim = max_dim as i32;
    if w <= max_dim && h <= max_dim {
        return (w, h, premul);
    }
    let new_w = w.min(max_dim);
    let new_h = h.min(max_dim);
    let src_stride = w as usize * 4;
    let dst_stride = new_w as usize * 4;
    let mut out = vec![0u8; dst_stride * new_h as usize];
    for row in 0..new_h as usize {
        let src_start = row * src_stride;
        let src_end = src_start + dst_stride;
        if src_end <= premul.len() {
            out[row * dst_stride..(row + 1) * dst_stride]
                .copy_from_slice(&premul[src_start..src_end]);
        }
    }
    (new_w, new_h, out)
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
    let straight = premul_to_straight_rgba(premul);
    let _ = clipboard_worker().send(ClipboardCommand::SetImage {
        width: w as usize,
        height: h as usize,
        bytes: straight,
    });
}

/// Read the OS clipboard as premul RGBA, falling back to the in-app copy.
pub fn paste_premul_from_clipboard(
    internal_fallback: &Option<(i32, i32, Vec<u8>)>,
) -> Option<(i32, i32, Vec<u8>)> {
    let (reply_tx, reply_rx) = mpsc::channel();
    if clipboard_worker()
        .send(ClipboardCommand::GetImage { reply: reply_tx })
        .is_ok()
    {
        if let Ok(outcome) = reply_rx.recv() {
            match outcome {
                ClipboardRead::Image(w, h, premul) => {
                    let (w, h, premul) =
                        cap_clipboard_image(w, h, premul, MAX_CANVAS_DIMENSION);
                    return Some((w, h, premul));
                }
                ClipboardRead::NoImage => return None,
                ClipboardRead::Unavailable => {}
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

fn has_known_extension(path: &Path, known: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| known.iter().any(|k| e.eq_ignore_ascii_case(k)))
}

/// True when saving to `path` should show the in-app overwrite confirmation.
pub(crate) fn save_path_needs_overwrite_confirm(path: &Path) -> bool {
    path.exists()
}

fn append_default_extension_if_missing(path: &mut PathBuf, ext: &str, known: &[&str]) -> bool {
    if has_known_extension(path, known) {
        return false;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .unwrap_or_default();
    if name.is_empty() {
        path.set_extension(ext);
    } else {
        path.set_file_name(format!("{name}.{ext}"));
    }
    save_path_needs_overwrite_confirm(path)
}

fn normalize_save_path_key(path: &Path) -> PathBuf {
    normalize_save_path_key_with(path, cfg!(any(windows, target_os = "macos")))
}

fn normalize_save_path_key_with(path: &Path, case_insensitive: bool) -> PathBuf {
    let key = if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_dir) = fs::canonicalize(dir) {
            canon_dir.join(name)
        } else {
            path.to_path_buf()
        }
    } else {
        path.to_path_buf()
    };
    if case_insensitive {
        PathBuf::from(key.to_string_lossy().to_lowercase())
    } else {
        key
    }
}

fn add_save_filters(dialog: rfd::FileDialog, is_multi_layer: bool) -> rfd::FileDialog {
    if is_multi_layer {
        dialog.add_filter("OpenRaster", &case_variants(&["ora"]))
    } else {
        dialog.add_filter("PNG", &case_variants(&["png"]))
    }
}

fn add_palette_import_filters(dialog: rfd::FileDialog) -> rfd::FileDialog {
    let exts = case_variants(&["hex", "gpl", "ase", "pal", "txt"]);
    dialog
        .add_filter("Palettes", &exts)
        .add_filter("All files", &["*"])
}

fn add_palette_export_filters(dialog: rfd::FileDialog) -> rfd::FileDialog {
    dialog.add_filter("Hex palette", &case_variants(&["hex"]))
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
    if default_stem.is_empty() {
        return format!("untitled.{}", format.extension());
    }
    let path = Path::new(default_stem);
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if IMAGE_EXTENSIONS.contains(&lower.as_str()) {
            let matches_format = lower == format.extension()
                || (matches!(format, crate::ui::dialogs::ExportFormat::Jpeg)
                    && (lower == "jpeg" || lower == "jpe"));
            if matches_format {
                return default_stem.to_string();
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(default_stem);
            return format!("{stem}.{}", format.extension());
        }
    }
    format!("{default_stem}.{}", format.extension())
}

fn suggested_palette_export_name(name: &str) -> String {
    if name.is_empty() {
        return "palette.hex".to_string();
    }
    if has_known_extension(Path::new(name), PALETTE_EXTENSIONS) {
        name.to_string()
    } else {
        format!("{name}.hex")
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
    let ext = if is_multi_layer { "ora" } else { "png" };
    if default_name.is_empty() {
        return format!("untitled.{ext}");
    }
    if has_known_extension(Path::new(default_name), IMAGE_EXTENSIONS) {
        return default_name.to_string();
    }
    format!("{default_name}.{ext}")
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
    let active = doc.active_layer;
    if doc.layers.get(active).is_some_and(|layer| layer.locked) {
        return;
    }
    if let Some((orig_idx, before)) = &floating.lifted_before {
        if *orig_idx != active {
            if let Some(layer) = doc.layers.get_mut(*orig_idx) {
                layer.pixels = before.clone();
            }
        }
    }
    let Some(layer) = doc.layers.get_mut(active) else {
        return;
    };
    let alpha_lock = layer.alpha_lock;
    crate::tools::paste_rect_ex(layer, x, y, w, h, &premul, alpha_lock);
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
        #[cfg(not(windows))]
        if let Ok(dir_file) = File::open(dir) {
            let _ = dir_file.sync_all();
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

fn atomic_rename_replace(tmp: &Path, dest: &Path) -> Result<(), String> {
    if dest.exists() && !dest.is_file() {
        return Err(format!(
            "destination {} is not a regular file",
            dest.display()
        ));
    }
    fs::rename(tmp, dest).map_err(|e| format!("rename onto {}: {e}", dest.display()))
}

fn outline_segments_capped(
    mask: &RegionMask,
    width: u32,
    height: u32,
    bbox: (i32, i32, i32, i32),
    max_spans: usize,
) -> Vec<RegionOutlineSegment> {
    let mut spans = 0usize;
    for y in 0..height as usize {
        for _ in mask.spans(y, 0, width as usize) {
            spans += 1;
            if spans > max_spans {
                let (x, y0, w, h) = bbox;
                return vec![
                    (x, y0, x + w, y0),
                    (x + w, y0, x + w, y0 + h),
                    (x + w, y0 + h, x, y0 + h),
                    (x, y0 + h, x, y0),
                ];
            }
        }
    }
    region_mask_outline_segments(mask, width, height)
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
        assert!(io.has_in_flight_saves());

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
        assert!(root.join("manifest.json").is_file());
        let loaded = crate::recovery::load_recovery_entries(&root);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0.tab_id, 11);
        assert_eq!(loaded[0].0.title, "Recovered tab");
        assert!(root.join(&loaded[0].0.file_name).is_file());
        assert_ne!(loaded[0].0.file_name, "tab_11.ora");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn recovery_writes_coalesce_per_tab_and_serialize() {
        let root = temp_dir("recovery_coalesce");
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let doc = Document::new(8, 8);
        io.spawn_recovery_write(ctx.clone(), root.clone(), 3, 1, doc.clone(), "First".into());
        io.spawn_recovery_write(ctx, root.clone(), 3, 2, doc, "Second".into());
        let mut revisions = Vec::new();
        let start = Instant::now();
        while revisions.len() < 2 {
            for event in io.poll_events() {
                if let IoEvent::RecoverySaved { tab_id, revision } = event {
                    assert_eq!(tab_id, 3);
                    revisions.push(revision);
                }
            }
            if start.elapsed() > Duration::from_secs(8) {
                panic!("timed out waiting for coalesced recovery writes");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(revisions, vec![1, 2]);
        let loaded = crate::recovery::load_recovery_entries(&root);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0.title, "Second");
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
            "keep.gif"
        );
        assert_eq!(
            suggested_export_name("2026.12.22", crate::ui::dialogs::ExportFormat::Png),
            "2026.12.22.png"
        );
        assert_eq!(
            suggested_export_name("art.jpg", crate::ui::dialogs::ExportFormat::Png),
            "art.png"
        );
        assert_eq!(
            suggested_export_name("art.jpeg", crate::ui::dialogs::ExportFormat::Jpeg),
            "art.jpeg"
        );
        assert_eq!(suggested_save_name("photo.v1", false), "photo.v1.png");
        assert_eq!(suggested_save_name("photo.v1", true), "photo.v1.ora");
        assert_eq!(suggested_save_name("art.png", true), "art.png");
        assert_eq!(suggested_palette_export_name("My.Palette"), "My.Palette.hex");
        assert_eq!(suggested_palette_export_name("studio.gpl"), "studio.gpl");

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
        assert!(append_default_extension_if_missing(
            &mut bare,
            "png",
            IMAGE_EXTENSIONS
        ));
        assert_eq!(bare, existing);

        let mut explicit = root.join("art.png");
        assert!(!append_default_extension_if_missing(
            &mut explicit,
            "png",
            IMAGE_EXTENSIONS
        ));

        let mut fresh = root.join("brand_new");
        assert!(!append_default_extension_if_missing(
            &mut fresh,
            "png",
            IMAGE_EXTENSIONS
        ));
        assert_eq!(fresh, root.join("brand_new.png"));

        let mut dotted = root.join("2026.12.22");
        assert!(!append_default_extension_if_missing(
            &mut dotted,
            "png",
            IMAGE_EXTENSIONS
        ));
        assert_eq!(dotted, root.join("2026.12.22.png"));

        let mut palette = root.join("My.Palette");
        assert!(!append_default_extension_if_missing(
            &mut palette,
            "hex",
            PALETTE_EXTENSIONS
        ));
        assert_eq!(palette, root.join("My.Palette.hex"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clipboard_error_classification_and_image_cap() {
        assert!(matches!(
            classify_clipboard_error(&arboard::Error::ContentNotAvailable),
            ClipboardRead::NoImage
        ));
        assert!(matches!(
            classify_clipboard_error(&arboard::Error::ClipboardNotSupported),
            ClipboardRead::Unavailable
        ));
        assert!(matches!(
            classify_clipboard_error(&arboard::Error::ClipboardOccupied),
            ClipboardRead::Unavailable
        ));

        let mut data = Vec::new();
        for i in 0..(3 * 3 * 4) {
            data.push(i as u8);
        }
        let (w, h, capped) = cap_clipboard_image(3, 3, data, 2);
        assert_eq!((w, h), (2, 2));
        assert_eq!(capped.len(), 2 * 2 * 4);
        assert_eq!(&capped[0..8], &[0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(&capped[8..16], &[12, 13, 14, 15, 16, 17, 18, 19]);
    }

    #[test]
    fn manual_update_check_during_silent_check_is_rewritten_non_silent() {
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        io.update_in_flight = true;
        io.spawn_check_updates(ctx, false);
        assert!(io.pending_manual_check.is_some());
        io.tx
            .send(IoEvent::UpdateCheckDone {
                result: Err("offline".into()),
                silent: true,
            })
            .unwrap();
        let events = io.poll_events();
        assert_eq!(events.len(), 1);
        match &events[0] {
            IoEvent::UpdateCheckDone { silent, .. } => assert!(!silent),
            _ => panic!("expected UpdateCheckDone"),
        }
        assert!(io.pending_manual_check.is_none());
        assert!(!io.update_in_flight);
    }

    #[test]
    fn snapshot_commit_respects_alpha_lock_and_lifted_layer() {
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.layers[0].pixels.fill(0);
        state.doc.layers[0].alpha_lock = true;
        let mut premul = vec![0u8; 2 * 2 * 4];
        for px in premul.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[200, 10, 10, 255]);
        }
        state.floating = Some(FloatingSelection::new_pasted(2, 2, premul.clone(), 1.0, 1.0));
        let locked = clone_tab_doc_with_floating_committed(&state, state.active_tab_id).unwrap();
        assert_eq!(locked.layers[0].pixel_premul(1, 1), [0, 0, 0, 0]);

        state.doc.layers[0].alpha_lock = false;
        state.doc.add_layer();
        state.doc.active_layer = 1;
        state.doc.layers[1].pixels.fill(0);
        let before = state.doc.layers[0].pixels.clone();
        let mut lifted = FloatingSelection::new_pasted(2, 2, premul, 1.0, 1.0);
        lifted.lifted_before = Some((0, before.clone()));
        state.floating = Some(lifted);
        let snapshot = clone_tab_doc_with_floating_committed(&state, state.active_tab_id).unwrap();
        assert_eq!(snapshot.layers[0].pixels, before);
        assert_eq!(snapshot.layers[1].pixel_premul(1, 1), [200, 10, 10, 255]);
    }

    #[test]
    fn load_queue_drains_all_queued_files() {
        let root = temp_dir("load_queue");
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let mut paths = Vec::new();
        for i in 0..3 {
            let path = root.join(format!("img_{i}.png"));
            let doc = Document::new(4, 4);
            doc.save_raster_image(&path).unwrap();
            paths.push(path);
        }
        for path in &paths {
            io.spawn_load_file(ctx.clone(), path.clone());
        }
        assert_eq!(io.pending_load_count(), 3);
        let mut loaded = 0;
        let start = Instant::now();
        while loaded < 3 {
            for event in io.poll_events() {
                if let IoEvent::DocumentLoaded { result, .. } = event {
                    assert!(result.is_ok(), "{:?}", result.err());
                    loaded += 1;
                }
            }
            if start.elapsed() > Duration::from_secs(8) {
                panic!("timed out waiting for queued loads");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(io.pending_load_count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn magic_select_coalesces_requests_per_tab() {
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let mut doc = Document::new(8, 8);
        doc.layers[0].pixels.fill_color([255, 0, 0, 255]);
        io.spawn_magic_select(
            ctx.clone(),
            1,
            1,
            7,
            doc.clone(),
            2,
            2,
            10,
            true,
            false,
            SelectionOp::Replace,
        );
        io.spawn_magic_select(
            ctx,
            2,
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
        let mut seqs = Vec::new();
        let start = Instant::now();
        while seqs.len() < 2 {
            for event in io.poll_events() {
                if let IoEvent::MagicSelectDone { seq, .. } = event {
                    seqs.push(seq);
                }
            }
            if start.elapsed() > Duration::from_secs(8) {
                panic!("timed out waiting for coalesced magic selects");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(seqs, vec![1, 2]);
    }

    #[test]
    fn dialog_guard_blocks_second_dialog_until_released() {
        let flag = Arc::new(AtomicBool::new(false));
        let guard = try_acquire_dialog(&flag).expect("first acquire");
        assert!(try_acquire_dialog(&flag).is_none());
        drop(guard);
        assert!(try_acquire_dialog(&flag).is_some());
    }

    #[test]
    fn normalize_save_path_key_case_insensitive_mode() {
        let root = temp_dir("path_key");
        let lower = root.join("out.png");
        let upper = root.join("OUT.PNG");
        assert_eq!(
            normalize_save_path_key_with(&lower, true),
            normalize_save_path_key_with(&upper, true)
        );
        assert_ne!(
            normalize_save_path_key_with(&lower, false),
            normalize_save_path_key_with(&upper, false)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn atomic_write_bytes_rejects_directory_destination() {
        let root = temp_dir("atomic_dir");
        let dest = root.join("out.hex");
        fs::create_dir_all(&dest).unwrap();
        let err = atomic_write_bytes(&dest, b"x").unwrap_err();
        assert!(err.contains("not a regular file"));
        assert!(dest.is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn outline_segments_capped_falls_back_to_bbox_for_fragmented_masks() {
        let mut dense = vec![0u8; 8 * 8];
        for y in 0..8 {
            for x in 0..8 {
                if (x + y) % 2 == 0 {
                    dense[y * 8 + x] = 1;
                }
            }
        }
        let mask = RegionMask::from_dense(&dense, 8, 8);
        let bbox = mask.tight_bbox().unwrap();
        let capped = outline_segments_capped(&mask, 8, 8, bbox, 4);
        assert_eq!(capped.len(), 4);
        let full = outline_segments_capped(&mask, 8, 8, bbox, 4096);
        assert!(full.len() > 4);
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
