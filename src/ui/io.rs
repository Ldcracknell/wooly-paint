//! Async file I/O, native dialogs, OS clipboard, and updater worker.

use crate::document::composite::premultiply_in_place;
#[cfg(not(test))]
use crate::document::premul_to_straight_rgba;
use crate::document::{Document, ScaleFilter, MAX_CANVAS_DIMENSION};
use crate::recovery::RecoveryEntry;
use crate::selection::{region_mask_outline_segments, Selection, SelectionOp};
use crate::state::{AppState, ClipboardImage, FloatingSelection};
use crate::tools::flood_select_with_options;
use crate::ui::dialogs::{CanvasFillMode, ResizeAnchor};
use crate::updater::{self, UpdateApplyResult, UpdateCheckResult, UpdateInfo};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
#[cfg(not(test))]
use std::sync::OnceLock;

const PALETTE_FILE_SIZE_CAP: u64 = 2 * 1024 * 1024;
const CLIPBOARD_IMAGE_BYTES_CAP: u64 = 64 * 1024 * 1024;
const MAX_CONCURRENT_LOADS: usize = 2;
const MAX_CONCURRENT_EXPORTS: usize = 1;
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "jpe", "webp", "bmp", "gif", "ora", "psd"];
const PALETTE_EXTENSIONS: &[&str] = &["hex", "gpl", "ase", "pal"];

/// Events produced by background I/O threads and drained on the UI thread.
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
    RecoveredDocLoaded {
        seq: u64,
        entry: RecoveryEntry,
        doc: Option<Document>,
    },
    RecoverTabsDone {
        seq: u64,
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
    TransformDone {
        id: u64,
        doc: Document,
    },
}

/// Heavy document transform executed on a worker thread.
#[derive(Clone, Copy, Debug)]
pub enum TransformOp {
    ScaleImage {
        width: u32,
        height: u32,
        filter: ScaleFilter,
    },
    ResizeCanvas {
        width: u32,
        height: u32,
        anchor: ResizeAnchor,
        fill: CanvasFillMode,
        bg: [u8; 4],
    },
}

struct PendingRecoveryWrite {
    ctx: egui::Context,
    dir: PathBuf,
    tab_id: u64,
    revision: u64,
    doc: Document,
    floating: Option<FloatingSelection>,
    title: String,
    token: crate::recovery::RecoveryToken,
}

enum RecoveryMaintenanceJob {
    Remove { dir: PathBuf, tab_ids: Vec<u64> },
    Clear { dir: PathBuf },
}

struct PendingMaintenanceGuard(Arc<(Mutex<usize>, std::sync::Condvar)>);

impl Drop for PendingMaintenanceGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.0;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            cv.notify_all();
        }
    }
}

/// Persistent worker for recovery manifest removals and directory purges.
struct RecoveryMaintenance {
    tx: Sender<RecoveryMaintenanceJob>,
    pending: Arc<(Mutex<usize>, std::sync::Condvar)>,
}

impl RecoveryMaintenance {
    fn spawn() -> Self {
        let (tx, rx) = mpsc::channel::<RecoveryMaintenanceJob>();
        let pending = Arc::new((Mutex::new(0usize), std::sync::Condvar::new()));
        let worker_pending = Arc::clone(&pending);
        std::thread::Builder::new()
            .name("wooly-recovery-maint".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let _guard = PendingMaintenanceGuard(Arc::clone(&worker_pending));
                    match job {
                        RecoveryMaintenanceJob::Remove { dir, tab_ids } => {
                            crate::recovery::remove_recovery_entries(&dir, &tab_ids);
                        }
                        RecoveryMaintenanceJob::Clear { dir } => {
                            crate::recovery::purge_recovery_dir(&dir);
                        }
                    }
                }
            })
            .expect("failed to spawn recovery maintenance worker");
        Self { tx, pending }
    }

    fn submit(&self, job: RecoveryMaintenanceJob) {
        {
            let (lock, _) = &*self.pending;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        }
        if self.tx.send(job).is_err() {
            let (lock, cv) = &*self.pending;
            let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
            *count = count.saturating_sub(1);
            if *count == 0 {
                cv.notify_all();
            }
        }
    }

    fn flush(&self) {
        let (lock, cv) = &*self.pending;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *count > 0 {
            count = cv.wait(count).unwrap_or_else(|e| e.into_inner());
        }
    }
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

struct PendingExport {
    ctx: egui::Context,
    doc: Document,
    floating: Option<FloatingSelection>,
    path: PathBuf,
    jpeg_quality: u8,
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

type LoadJob = Box<dyn FnOnce() + Send + 'static>;

/// Persistent worker pair for queued document loads, created on first use.
struct LoadPool {
    tx: Sender<LoadJob>,
}

impl LoadPool {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel::<LoadJob>();
        let rx = Arc::new(Mutex::new(rx));
        for index in 0..MAX_CONCURRENT_LOADS {
            let rx = Arc::clone(&rx);
            std::thread::Builder::new()
                .name(format!("wooly-load-{index}"))
                .spawn(move || loop {
                    let job = {
                        let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                        guard.recv()
                    };
                    match job {
                        Ok(job) => job(),
                        Err(_) => break,
                    }
                })
                .expect("failed to spawn load worker");
        }
        Self { tx }
    }

    fn submit(&self, job: LoadJob) -> Result<(), LoadJob> {
        self.tx.send(job).map_err(|err| err.0)
    }
}

/// Owns the I/O channel and in-flight save / load / update guards.
pub struct IoManager {
    tx: Sender<IoEvent>,
    rx: Receiver<IoEvent>,
    in_flight_saves: HashMap<u64, PathBuf>,
    active_loads: usize,
    load_queue: VecDeque<(egui::Context, PathBuf)>,
    load_pool: Option<LoadPool>,
    update_in_flight: bool,
    pending_manual_check: bool,
    pending_download: Option<(egui::Context, UpdateInfo)>,
    recovery_active: Option<(u64, u64)>,
    recovery_pending: HashMap<u64, PendingRecoveryWrite>,
    recovery_queue: VecDeque<u64>,
    recovery_done: Arc<Mutex<HashSet<u64>>>,
    recovery_maintenance: Option<RecoveryMaintenance>,
    magic_select_in_flight: HashSet<u64>,
    magic_select_pending: HashMap<u64, PendingMagicSelect>,
    magic_select_done: Arc<Mutex<HashSet<u64>>>,
    active_exports: Cell<usize>,
    export_queue: RefCell<VecDeque<PendingExport>>,
    in_flight_palette_writes: Cell<usize>,
    open_dialog_active: Arc<AtomicBool>,
    save_as_dialog_active: Arc<AtomicBool>,
    import_palette_dialog_active: Arc<AtomicBool>,
    export_palette_dialog_active: Arc<AtomicBool>,
    export_dialog_active: Arc<AtomicBool>,
    #[cfg(test)]
    transform_gate: Option<Arc<(Mutex<bool>, std::sync::Condvar)>>,
    #[cfg(test)]
    recovery_gate: Option<Arc<(Mutex<bool>, std::sync::Condvar)>>,
}

impl IoManager {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            in_flight_saves: HashMap::new(),
            active_loads: 0,
            load_queue: VecDeque::new(),
            load_pool: None,
            update_in_flight: false,
            pending_manual_check: false,
            pending_download: None,
            recovery_active: None,
            recovery_pending: HashMap::new(),
            recovery_queue: VecDeque::new(),
            recovery_done: Arc::new(Mutex::new(HashSet::new())),
            recovery_maintenance: None,
            magic_select_in_flight: HashSet::new(),
            magic_select_pending: HashMap::new(),
            magic_select_done: Arc::new(Mutex::new(HashSet::new())),
            active_exports: Cell::new(0),
            export_queue: RefCell::new(VecDeque::new()),
            in_flight_palette_writes: Cell::new(0),
            open_dialog_active: Arc::new(AtomicBool::new(false)),
            save_as_dialog_active: Arc::new(AtomicBool::new(false)),
            import_palette_dialog_active: Arc::new(AtomicBool::new(false)),
            export_palette_dialog_active: Arc::new(AtomicBool::new(false)),
            export_dialog_active: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            transform_gate: None,
            #[cfg(test)]
            recovery_gate: None,
        }
    }

    #[cfg(test)]
    pub fn set_transform_gate(&mut self, gate: Option<Arc<(Mutex<bool>, std::sync::Condvar)>>) {
        self.transform_gate = gate;
    }

    #[cfg(test)]
    pub fn set_recovery_gate(&mut self, gate: Option<Arc<(Mutex<bool>, std::sync::Condvar)>>) {
        self.recovery_gate = gate;
    }

    #[cfg(test)]
    pub fn push_test_event(&self, event: IoEvent) {
        let _ = self.tx.send(event);
    }

    /// Drain completed background events and clear matching in-flight guards.
    pub fn poll_events(&mut self) -> Vec<IoEvent> {
        let mut events = Vec::new();
        while let Ok(mut event) = self.rx.try_recv() {
            match &event {
                IoEvent::DocumentLoaded { .. } => {
                    self.active_loads = self.active_loads.saturating_sub(1);
                }
                IoEvent::DocumentSaved { tab_id, .. } => {
                    self.in_flight_saves.remove(tab_id);
                }
                IoEvent::DocumentExported { .. } => {
                    self.active_exports
                        .set(self.active_exports.get().saturating_sub(1));
                }
                IoEvent::PaletteExportDone { .. } => {
                    self.in_flight_palette_writes
                        .set(self.in_flight_palette_writes.get().saturating_sub(1));
                }
                IoEvent::UpdateCheckDone { silent, .. } => {
                    self.update_in_flight = false;
                    let manual_pending = std::mem::take(&mut self.pending_manual_check);
                    if *silent && manual_pending {
                        if let IoEvent::UpdateCheckDone { silent, .. } = &mut event {
                            *silent = false;
                        }
                    }
                }
                IoEvent::UpdateApplyDone(_) => {
                    self.update_in_flight = false;
                    self.pending_manual_check = false;
                }
                _ => {}
            }
            events.push(event);
        }
        self.pump_loads();
        self.pump_exports();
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
        self.active_loads + self.load_queue.len()
    }

    pub fn is_saving_tab(&self, tab_id: u64) -> bool {
        self.in_flight_saves.contains_key(&tab_id)
    }

    pub fn has_in_flight_saves(&self) -> bool {
        !self.in_flight_saves.is_empty()
            || self.active_exports.get() > 0
            || !self.export_queue.borrow().is_empty()
            || self.in_flight_palette_writes.get() > 0
    }

    fn pump_loads(&mut self) {
        while self.active_loads < MAX_CONCURRENT_LOADS {
            let Some((ctx, path)) = self.load_queue.pop_front() else {
                break;
            };
            self.active_loads += 1;
            let tx = self.tx.clone();
            let job: LoadJob = Box::new(move || {
                let (result, notice) = match load_document(&path) {
                    Ok((doc, notice)) => (Ok(doc), notice),
                    Err(e) => (Err(e.to_string()), None),
                };
                send_event(&tx, &ctx, IoEvent::DocumentLoaded { path, result, notice });
            });
            let submitted = self
                .load_pool
                .get_or_insert_with(LoadPool::new)
                .submit(job);
            if let Err(job) = submitted {
                self.load_pool = None;
                std::thread::spawn(job);
            }
        }
    }

    fn pump_exports(&self) {
        while self.active_exports.get() < MAX_CONCURRENT_EXPORTS {
            let Some(req) = self.export_queue.borrow_mut().pop_front() else {
                break;
            };
            self.active_exports.set(self.active_exports.get() + 1);
            let tx = self.tx.clone();
            let PendingExport {
                ctx,
                mut doc,
                floating,
                path,
                jpeg_quality,
            } = req;
            std::thread::spawn(move || {
                commit_floating_snapshot(&mut doc, floating.as_ref());
                let result = match path_extension_lower(&path).as_deref() {
                    Some("psd") => doc.save_psd(&path),
                    Some("ora") => doc.save_ora(&path),
                    _ => doc.save_raster_image_with_quality(&path, jpeg_quality),
                }
                .map_err(|e| e.to_string());
                send_event(&tx, &ctx, IoEvent::DocumentExported { path, result });
            });
        }
    }

    fn pump_recovery(&mut self) {
        let done: Vec<u64> = {
            let mut set = self.recovery_done.lock().unwrap_or_else(|e| e.into_inner());
            set.drain().collect()
        };
        for tab_id in done {
            if self.recovery_active.is_some_and(|(id, _)| id == tab_id) {
                self.recovery_active = None;
            }
        }
        if !self.recovery_pending.is_empty() {
            let stale: Vec<u64> = self
                .recovery_pending
                .iter()
                .filter(|(&tab_id, req)| {
                    !crate::recovery::recovery_token_is_current(&req.dir, tab_id, req.token)
                })
                .map(|(&tab_id, _)| tab_id)
                .collect();
            for tab_id in stale {
                self.recovery_pending.remove(&tab_id);
                self.recovery_queue.retain(|&id| id != tab_id);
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
        self.recovery_active = Some((req.tab_id, req.revision));
        let tx = self.tx.clone();
        let done = self.recovery_done.clone();
        let PendingRecoveryWrite {
            ctx,
            dir,
            tab_id,
            revision,
            mut doc,
            floating,
            title,
            token,
        } = req;
        std::thread::spawn(move || {
            let guard = DoneGuard {
                set: done,
                tab_id,
            };
            commit_floating_snapshot(&mut doc, floating.as_ref());
            let ok = crate::recovery::write_recovery_entry_with_token(
                &dir, tab_id, &doc, title, token,
            )
            .is_ok();
            let event = ok.then_some(IoEvent::RecoverySaved { tab_id, revision });
            complete_with_guard(&tx, &ctx, event, guard);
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
            if self.magic_select_in_flight.remove(&tab_id) {
                if let Some(req) = self.magic_select_pending.remove(&tab_id) {
                    self.start_magic_select(req);
                }
            }
        }
    }

    fn start_magic_select(&mut self, req: PendingMagicSelect) {
        self.magic_select_in_flight.insert(req.tab_id);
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
            let guard = DoneGuard {
                set: done,
                tab_id,
            };
            let selection = doc.active_layer_ref().and_then(|layer| {
                let active_only_visible = active_layer_is_only_visible(&doc);
                let sample_comp =
                    (sample_all_layers && !active_only_visible).then(|| doc.composite());
                let seed_color = if tolerance > 0 {
                    if let Some(comp) = sample_comp.as_deref() {
                        let i = (y as usize * doc.width as usize + x as usize) * 4;
                        comp.get(i..i + 4).map(|s| [s[0], s[1], s[2], s[3]])
                    } else if x < doc.width && y < doc.height {
                        Some(layer.pixel_premul(x, y))
                    } else {
                        None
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
                drop(sample_comp);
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
            complete_with_guard(
                &tx,
                &ctx,
                Some(IoEvent::MagicSelectDone {
                    seq,
                    tab_id,
                    doc_revision,
                    op,
                    selection,
                }),
                guard,
            );
        });
    }

    fn spawn_dialog<T, F, P, E>(
        &self,
        flag: &Arc<AtomicBool>,
        ctx: egui::Context,
        build: F,
        pick: P,
        on_picked: E,
    ) where
        T: Send + 'static,
        F: FnOnce() -> rfd::FileDialog + Send + 'static,
        P: FnOnce(rfd::FileDialog) -> Option<T> + Send + 'static,
        E: FnOnce(T) -> Option<IoEvent> + Send + 'static,
    {
        if cfg!(test) {
            return;
        }
        let Some(guard) = try_acquire_dialog(flag) else {
            return;
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _guard = guard;
            if let Some(picked) = pick(build()) {
                if let Some(event) = on_picked(picked) {
                    send_event(&tx, &ctx, event);
                }
            }
        });
    }

    pub fn spawn_open_dialog(&self, ctx: egui::Context, initial_dir: Option<PathBuf>) {
        self.spawn_dialog(
            &self.open_dialog_active,
            ctx,
            move || {
                let dialog = rfd::FileDialog::new().set_title("Open");
                let dialog = add_open_filters(dialog);
                maybe_set_directory(dialog, initial_dir)
            },
            |dialog| dialog.pick_files().filter(|paths| !paths.is_empty()),
            |paths| Some(IoEvent::OpenPicked(paths)),
        );
    }

    pub fn spawn_load_file(&mut self, ctx: egui::Context, path: PathBuf) {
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
        self.spawn_dialog(
            &self.save_as_dialog_active,
            ctx,
            move || {
                let suggested = suggested_save_name(&default_name, is_multi_layer);
                let dialog = rfd::FileDialog::new()
                    .set_title("Save As")
                    .set_file_name(&suggested);
                let dialog = add_save_filters(dialog, is_multi_layer);
                maybe_set_directory(dialog, initial_dir)
            },
            |dialog| dialog.save_file(),
            move |mut path| {
                let needs_overwrite_confirm = append_default_extension_if_missing(
                    &mut path,
                    default_save_extension(is_multi_layer),
                    IMAGE_EXTENSIONS,
                );
                Some(IoEvent::SavePathPicked {
                    tab_id,
                    path,
                    close_after,
                    quit_after,
                    needs_overwrite_confirm,
                })
            },
        );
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
        if self.in_flight_saves.contains_key(&tab_id) {
            return false;
        }
        if !self.in_flight_saves.is_empty() {
            let path_key = normalize_save_path_key(&path);
            if self
                .in_flight_saves
                .values()
                .any(|in_flight| normalize_save_path_key(in_flight) == path_key)
            {
                return false;
            }
        }
        self.in_flight_saves.insert(tab_id, path.clone());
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
        self.spawn_dialog(
            &self.import_palette_dialog_active,
            ctx,
            move || {
                let dialog = rfd::FileDialog::new().set_title("Import Palette");
                let dialog = add_palette_import_filters(dialog);
                maybe_set_directory(dialog, initial_dir)
            },
            |dialog| dialog.pick_file(),
            |path| {
                let bytes = read_palette_file_capped(&path);
                Some(IoEvent::PaletteImportPicked { path, bytes })
            },
        );
    }

    pub fn spawn_export_palette_dialog_formats(
        &self,
        ctx: egui::Context,
        initial_dir: Option<PathBuf>,
        suggested_name: String,
        colors: Vec<[u8; 4]>,
    ) {
        let name_source = suggested_name.clone();
        self.spawn_dialog(
            &self.export_palette_dialog_active,
            ctx,
            move || {
                let name = suggested_palette_export_name(&name_source);
                let dialog = rfd::FileDialog::new()
                    .set_title("Export Palette")
                    .set_file_name(&name);
                let dialog = add_palette_export_filters(dialog);
                maybe_set_directory(dialog, initial_dir)
            },
            |dialog| dialog.save_file(),
            move |mut path| {
                let needs_overwrite_confirm =
                    append_default_extension_if_missing(&mut path, "hex", PALETTE_EXTENSIONS);
                Some(IoEvent::PaletteExportPathPicked {
                    path,
                    suggested_name,
                    colors,
                    needs_overwrite_confirm,
                })
            },
        );
    }

    pub fn spawn_write_palette_file(
        &self,
        ctx: egui::Context,
        path: PathBuf,
        suggested_name: String,
        colors: Vec<[u8; 4]>,
    ) {
        self.in_flight_palette_writes
            .set(self.in_flight_palette_writes.get() + 1);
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
        self.spawn_dialog(
            &self.export_dialog_active,
            ctx,
            move || {
                let suggested = suggested_export_name(&default_stem, format);
                let dialog = rfd::FileDialog::new()
                    .set_title("Export")
                    .set_file_name(&suggested);
                let dialog = add_export_filters(dialog, format);
                maybe_set_directory(dialog, initial_dir)
            },
            |dialog| dialog.save_file(),
            move |mut path| {
                let needs_overwrite_confirm = append_default_extension_if_missing(
                    &mut path,
                    format.extension(),
                    IMAGE_EXTENSIONS,
                );
                Some(IoEvent::ExportPathPicked {
                    tab_id,
                    path,
                    jpeg_quality,
                    needs_overwrite_confirm,
                })
            },
        );
    }

    pub fn spawn_export_document(
        &self,
        ctx: egui::Context,
        doc: Document,
        floating: Option<FloatingSelection>,
        path: PathBuf,
        jpeg_quality: u8,
    ) {
        self.export_queue.borrow_mut().push_back(PendingExport {
            ctx,
            doc,
            floating,
            path,
            jpeg_quality,
        });
        self.pump_exports();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_recovery_write(
        &mut self,
        ctx: egui::Context,
        dir: PathBuf,
        tab_id: u64,
        revision: u64,
        doc: Document,
        floating: Option<FloatingSelection>,
        title: String,
    ) {
        if self.recovery_write_in_flight(tab_id, revision) {
            return;
        }
        let token = crate::recovery::recovery_token(&dir, tab_id);
        let req = PendingRecoveryWrite {
            ctx,
            dir,
            tab_id,
            revision,
            doc,
            floating,
            title,
            token,
        };
        if self.recovery_active.is_none() {
            self.start_recovery_write(req);
            return;
        }
        if !self.recovery_pending.contains_key(&tab_id) {
            self.recovery_queue.push_back(tab_id);
        }
        self.recovery_pending.insert(tab_id, req);
    }

    /// True while a recovery write for this tab and revision is active or queued.
    pub fn recovery_write_in_flight(&self, tab_id: u64, revision: u64) -> bool {
        self.recovery_active == Some((tab_id, revision))
            || self
                .recovery_pending
                .get(&tab_id)
                .is_some_and(|pending| pending.revision == revision)
    }

    /// Decode recovered ORA entries on a worker thread, emitting one event per entry.
    pub fn spawn_recover_tabs(
        &self,
        ctx: egui::Context,
        seq: u64,
        dir: PathBuf,
        entries: Vec<RecoveryEntry>,
    ) {
        let tx = self.tx.clone();
        #[cfg(test)]
        let gate = self.recovery_gate.clone();
        std::thread::Builder::new()
            .name("wooly-recover-tabs".into())
            .spawn(move || {
                for entry in entries {
                    #[cfg(test)]
                    if let Some(gate) = gate.as_ref() {
                        wait_test_gate(gate);
                    }
                    let doc = crate::recovery::load_recovery_document(&dir, &entry);
                    send_event(&tx, &ctx, IoEvent::RecoveredDocLoaded { seq, entry, doc });
                }
                send_event(&tx, &ctx, IoEvent::RecoverTabsDone { seq });
            })
            .expect("failed to spawn recovery worker");
    }

    /// Cancel recovery writes synchronously and queue manifest/file removal off the UI thread.
    pub fn remove_recovery_entry(&mut self, dir: &Path, tab_id: u64) {
        self.remove_recovery_entries(dir, &[tab_id]);
    }

    pub fn remove_recovery_entries(&mut self, dir: &Path, tab_ids: &[u64]) {
        if tab_ids.is_empty() {
            return;
        }
        crate::recovery::cancel_recovery_tabs(dir, tab_ids);
        let job = RecoveryMaintenanceJob::Remove {
            dir: dir.to_path_buf(),
            tab_ids: tab_ids.to_vec(),
        };
        self.recovery_maintenance
            .get_or_insert_with(RecoveryMaintenance::spawn)
            .submit(job);
    }

    /// Invalidate recovery tokens synchronously and purge the directory off the UI thread.
    pub fn clear_recovery_dir(&mut self, dir: &Path) {
        crate::recovery::cancel_recovery_dir(dir);
        let job = RecoveryMaintenanceJob::Clear {
            dir: dir.to_path_buf(),
        };
        self.recovery_maintenance
            .get_or_insert_with(RecoveryMaintenance::spawn)
            .submit(job);
    }

    /// Block until queued recovery maintenance jobs have finished.
    pub fn flush_recovery_maintenance(&self) {
        if let Some(maintenance) = self.recovery_maintenance.as_ref() {
            maintenance.flush();
        }
    }

    /// Run a heavy document transform on a worker thread and deliver the
    /// transformed document through [`IoEvent::TransformDone`].
    pub fn spawn_document_transform(
        &self,
        ctx: egui::Context,
        id: u64,
        doc: Document,
        op: TransformOp,
    ) {
        let tx = self.tx.clone();
        #[cfg(test)]
        let gate = self.transform_gate.clone();
        std::thread::spawn(move || {
            #[cfg(test)]
            if let Some(gate) = gate.as_ref() {
                wait_test_gate(gate);
            }
            let mut doc = doc;
            match op {
                TransformOp::ScaleImage {
                    width,
                    height,
                    filter,
                } => doc.scale_image(width, height, filter),
                TransformOp::ResizeCanvas {
                    width,
                    height,
                    anchor,
                    fill,
                    bg,
                } => crate::ui::dialogs::resize_document_with_anchor(
                    &mut doc, width, height, anchor, fill, bg,
                ),
            }
            send_event(&tx, &ctx, IoEvent::TransformDone { id, doc });
        });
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
        if self.magic_select_in_flight.contains(&tab_id) {
            self.magic_select_pending.insert(tab_id, req);
        } else {
            self.start_magic_select(req);
        }
    }

    pub fn spawn_check_updates(&mut self, ctx: egui::Context, silent: bool) {
        if self.update_in_flight {
            if !silent {
                self.pending_manual_check = true;
            }
            return;
        }
        self.update_in_flight = true;
        self.pending_manual_check = false;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = match updater::check_for_update() {
                Ok(Some(check)) => Ok(check),
                Ok(None) => {
                    Err("No compatible update package is available for this platform.".to_string())
                }
                Err(err) => Err(format!("{err:#}")),
            };
            send_event(&tx, &ctx, IoEvent::UpdateCheckDone { result, silent });
        });
    }

    fn start_download_and_apply(&mut self, ctx: egui::Context, info: UpdateInfo) {
        self.update_in_flight = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = updater::download_and_apply(&info).map_err(|e| format!("{e:#}"));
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

/// Prefer the active document's folder, then the newest recent file's folder.
/// Directory existence is validated on the dialog worker by `maybe_set_directory`.
pub fn initial_dialog_dir(state: &AppState) -> Option<PathBuf> {
    let doc_dir = state
        .doc
        .path
        .as_ref()
        .and_then(|p| p.parent())
        .filter(|dir| !dir.as_os_str().is_empty());
    doc_dir
        .or_else(|| {
            state
                .recent_files
                .first()
                .and_then(|p| p.parent())
                .filter(|dir| !dir.as_os_str().is_empty())
        })
        .map(Path::to_path_buf)
}

/// Snapshot a tab's document and floating selection for off-thread I/O.
/// The floating selection is committed on the worker thread.
pub fn tab_doc_snapshot_for_io(
    state: &AppState,
    tab_id: u64,
) -> Option<(Document, Option<FloatingSelection>)> {
    let doc = state.tab_doc(tab_id)?.clone();
    let floating = tab_floating(state, tab_id).cloned();
    Some((doc, floating))
}

/// Commit a floating-selection snapshot onto a document snapshot (worker side).
pub fn commit_floating_snapshot(doc: &mut Document, floating: Option<&FloatingSelection>) {
    if let Some(floating) = floating {
        commit_floating_onto_document(doc, floating);
    }
}

/// Share layer pixels with the snapshot. Baking a float detaches only its target layer.
pub fn clone_tab_doc_with_floating_committed(state: &AppState, tab_id: u64) -> Option<Document> {
    let (mut doc, floating) = tab_doc_snapshot_for_io(state, tab_id)?;
    commit_floating_snapshot(&mut doc, floating.as_ref());
    Some(doc)
}

#[cfg(not(test))]
enum ClipboardCommand {
    SetImage {
        image: ClipboardImage,
    },
    GetImage {
        reply: Sender<ClipboardRead>,
    },
    GetText {
        reply: Sender<Option<String>>,
    },
}

#[cfg_attr(test, allow(dead_code))]
enum ClipboardRead {
    Image(i32, i32, Vec<u8>),
    NoImage,
    Unavailable,
}

#[cfg(not(test))]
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

/// Convert an `egui::ColorImage` (e.g. from `egui::Event::PasteImage`) into premultiplied RGBA8.
pub fn color_image_to_premul(image: &egui::ColorImage) -> Option<(i32, i32, Vec<u8>)> {
    let w = image.width();
    let h = image.height();
    let expected = w.checked_mul(h)?.checked_mul(4)?;
    let mut bytes = Vec::with_capacity(expected);
    for px in image.pixels() {
        bytes.extend_from_slice(&px.to_srgba_unmultiplied());
    }
    match prepare_clipboard_image(w, h, bytes, MAX_CANVAS_DIMENSION) {
        ClipboardRead::Image(wi, hi, premul) => Some((wi, hi, premul)),
        _ => None,
    }
}

/// Decode encoded raster image bytes (PNG, JPEG, WebP, BMP, GIF) into premultiplied RGBA8.
#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
pub fn decode_clipboard_image_bytes(bytes: &[u8]) -> Option<(i32, i32, Vec<u8>)> {
    if bytes.is_empty() || bytes.len() as u64 > CLIPBOARD_IMAGE_BYTES_CAP {
        return None;
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let (w, h) = reader.into_dimensions().ok()?;
    if w == 0 || h == 0 || w > MAX_CANVAS_DIMENSION || h > MAX_CANVAS_DIMENSION {
        return None;
    }
    let rgba = image::load_from_memory(bytes).ok()?.into_rgba8();
    let (rw, rh) = rgba.dimensions();
    match prepare_clipboard_image(rw as usize, rh as usize, rgba.into_raw(), MAX_CANVAS_DIMENSION) {
        ClipboardRead::Image(wi, hi, premul) => Some((wi, hi, premul)),
        _ => None,
    }
}

/// Load a copied image file path from the clipboard into premultiplied RGBA8.
pub fn load_image_file_as_premul(path: &Path) -> Option<(i32, i32, Vec<u8>)> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > CLIPBOARD_IMAGE_BYTES_CAP {
        return None;
    }
    let reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let (w, h) = reader.into_dimensions().ok()?;
    if w == 0 || h == 0 || w > MAX_CANVAS_DIMENSION || h > MAX_CANVAS_DIMENSION {
        return None;
    }
    let rgba = image::open(path).ok()?.into_rgba8();
    let (rw, rh) = rgba.dimensions();
    match prepare_clipboard_image(rw as usize, rh as usize, rgba.into_raw(), MAX_CANVAS_DIMENSION) {
        ClipboardRead::Image(wi, hi, premul) => Some((wi, hi, premul)),
        _ => None,
    }
}

#[cfg(all(not(test), target_os = "linux"))]
fn read_wayland_non_png_image() -> Option<(i32, i32, Vec<u8>)> {
    use wl_clipboard_rs::paste::{self, ClipboardType, MimeType, Seat};

    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return None;
    }
    const PREFERRED_IMAGE_MIMES: &[&str] = &[
        "image/png",
        "image/webp",
        "image/jpeg",
        "image/jpg",
        "image/bmp",
        "image/x-bmp",
        "image/gif",
    ];
    let offered = paste::get_mime_types_ordered(ClipboardType::Regular, Seat::Unspecified).ok()?;
    for &mime in PREFERRED_IMAGE_MIMES {
        if !offered.iter().any(|m| m.eq_ignore_ascii_case(mime)) {
            continue;
        }
        let Ok((mut pipe, _)) = paste::get_contents(
            ClipboardType::Regular,
            Seat::Unspecified,
            MimeType::Specific(mime),
        ) else {
            continue;
        };
        let mut bytes = Vec::new();
        if pipe
            .by_ref()
            .take(CLIPBOARD_IMAGE_BYTES_CAP + 1)
            .read_to_end(&mut bytes)
            .is_err()
        {
            continue;
        }
        if let Some(decoded) = decode_clipboard_image_bytes(&bytes) {
            return Some(decoded);
        }
    }
    None
}

#[cfg(all(not(test), not(target_os = "linux")))]
fn read_wayland_non_png_image() -> Option<(i32, i32, Vec<u8>)> {
    None
}

#[cfg(not(test))]
fn clipboard_worker() -> &'static Sender<ClipboardCommand> {
    static WORKER: OnceLock<Sender<ClipboardCommand>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ClipboardCommand>();
        std::thread::spawn(move || {
            let mut clipboard: Option<arboard::Clipboard> = None;
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    ClipboardCommand::SetImage { image } => {
                        if let Some(cb) = ensure_clipboard(&mut clipboard) {
                            let (w, h, premul) = image.as_ref();
                            let straight = premul_to_straight_rgba(premul);
                            let _ = cb.set_image(arboard::ImageData {
                                width: *w as usize,
                                height: *h as usize,
                                bytes: straight.into(),
                            });
                        }
                    }
                    ClipboardCommand::GetImage { reply } => {
                        let outcome = match ensure_clipboard(&mut clipboard) {
                            None => {
                                if let Some((w, h, premul)) = read_wayland_non_png_image() {
                                    ClipboardRead::Image(w, h, premul)
                                } else {
                                    ClipboardRead::Unavailable
                                }
                            }
                            Some(cb) => match cb.get_image() {
                                Ok(image) => prepare_clipboard_image(
                                    image.width,
                                    image.height,
                                    image.bytes.into_owned(),
                                    MAX_CANVAS_DIMENSION,
                                ),
                                Err(err) => {
                                    if let Some((w, h, premul)) = read_wayland_non_png_image() {
                                        ClipboardRead::Image(w, h, premul)
                                    } else if let Some((w, h, premul)) = cb
                                        .get()
                                        .file_list()
                                        .ok()
                                        .and_then(|files| {
                                            files
                                                .into_iter()
                                                .find_map(|p| load_image_file_as_premul(&p))
                                        })
                                    {
                                        ClipboardRead::Image(w, h, premul)
                                    } else {
                                        classify_clipboard_error(&err)
                                    }
                                }
                            },
                        };
                        let _ = reply.send(outcome);
                    }
                    ClipboardCommand::GetText { reply } => {
                        let text = ensure_clipboard(&mut clipboard)
                            .and_then(|cb| cb.get_text().ok())
                            .map(|s| s.replace("\r\n", "\n"))
                            .filter(|s| !s.is_empty());
                        let _ = reply.send(text);
                    }
                }
            }
        });
        tx
    })
}

/// Read plain text from the OS clipboard for focused `egui::TextEdit` widgets.
pub fn read_text_from_clipboard() -> Option<String> {
    #[cfg(not(test))]
    {
        let (reply_tx, reply_rx) = mpsc::channel();
        if clipboard_worker()
            .send(ClipboardCommand::GetText { reply: reply_tx })
            .is_ok()
        {
            return reply_rx.recv().ok().flatten();
        }
    }
    None
}

fn cap_clipboard_image_in_place(
    w: i32,
    h: i32,
    pixels: &mut Vec<u8>,
    max_dim: u32,
) -> (i32, i32) {
    if w <= 0 || h <= 0 {
        return (w, h);
    }
    let max_dim = max_dim.min(i32::MAX as u32) as i32;
    if w <= max_dim && h <= max_dim {
        return (w, h);
    }
    let new_w = w.min(max_dim);
    let new_h = h.min(max_dim);
    let src_stride = w as usize * 4;
    let dst_stride = new_w as usize * 4;
    let dst_len = dst_stride * new_h as usize;
    let orig_len = pixels.len();
    if orig_len < dst_len {
        pixels.resize(dst_len, 0);
    }
    for row in 0..new_h as usize {
        let src_start = row * src_stride;
        let src_end = src_start + dst_stride;
        let dst_start = row * dst_stride;
        if src_end <= orig_len {
            pixels.copy_within(src_start..src_end, dst_start);
        } else {
            pixels[dst_start..dst_start + dst_stride].fill(0);
        }
    }
    pixels.truncate(dst_len);
    pixels.shrink_to_fit();
    (new_w, new_h)
}

fn prepare_clipboard_image(
    width: usize,
    height: usize,
    mut bytes: Vec<u8>,
    max_dim: u32,
) -> ClipboardRead {
    if width == 0 || height == 0 {
        return ClipboardRead::NoImage;
    }
    let expected = width.saturating_mul(height).saturating_mul(4);
    if bytes.len() < expected {
        return ClipboardRead::NoImage;
    }
    bytes.truncate(expected);
    let (Ok(w), Ok(h)) = (i32::try_from(width), i32::try_from(height)) else {
        return ClipboardRead::NoImage;
    };
    let (w, h) = cap_clipboard_image_in_place(w, h, &mut bytes, max_dim);
    premultiply_in_place(&mut bytes);
    ClipboardRead::Image(w, h, bytes)
}

/// Stash premul RGBA internally and send it to the OS clipboard worker.
pub fn copy_premul_to_clipboard(
    w: i32,
    h: i32,
    mut premul_rgba: Vec<u8>,
    internal_fallback: &mut Option<ClipboardImage>,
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
    let image: ClipboardImage = Arc::new((w, h, premul_rgba));
    #[cfg(not(test))]
    let _ = clipboard_worker().send(ClipboardCommand::SetImage {
        image: Arc::clone(&image),
    });
    *internal_fallback = Some(image);
}

/// Read the OS clipboard as premul RGBA, falling back to the in-app copy.
pub fn paste_premul_from_clipboard(
    internal_fallback: &Option<ClipboardImage>,
) -> Option<(i32, i32, Vec<u8>)> {
    #[cfg(not(test))]
    {
        let (reply_tx, reply_rx) = mpsc::channel();
        if clipboard_worker()
            .send(ClipboardCommand::GetImage { reply: reply_tx })
            .is_ok()
        {
            if let Ok(outcome) = reply_rx.recv() {
                match outcome {
                    ClipboardRead::Image(w, h, premul) => return Some((w, h, premul)),
                    ClipboardRead::NoImage => return None,
                    ClipboardRead::Unavailable => {}
                }
            }
        }
    }
    internal_fallback
        .as_ref()
        .map(|image| (image.0, image.1, image.2.clone()))
}

fn send_event(tx: &Sender<IoEvent>, ctx: &egui::Context, event: IoEvent) {
    let _ = tx.send(event);
    ctx.request_repaint();
}

#[cfg(test)]
fn wait_test_gate(gate: &Arc<(Mutex<bool>, std::sync::Condvar)>) {
    let (lock, cv) = &**gate;
    let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !*open {
        open = cv.wait(open).unwrap_or_else(|e| e.into_inner());
    }
}

fn complete_with_guard(
    tx: &Sender<IoEvent>,
    ctx: &egui::Context,
    event: Option<IoEvent>,
    guard: DoneGuard,
) {
    if let Some(event) = event {
        let _ = tx.send(event);
    }
    drop(guard);
    ctx.request_repaint();
}

fn pick_existing_dir(candidates: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    candidates.into_iter().find(|dir| dir.is_dir())
}

fn maybe_set_directory(dialog: rfd::FileDialog, initial_dir: Option<PathBuf>) -> rfd::FileDialog {
    match pick_existing_dir(initial_dir) {
        Some(dir) => dialog.set_directory(dir),
        None => dialog,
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
    let images = case_variants(IMAGE_EXTENSIONS);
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

fn default_save_extension(is_multi_layer: bool) -> &'static str {
    if is_multi_layer {
        "ora"
    } else {
        "png"
    }
}

fn add_save_filters(dialog: rfd::FileDialog, is_multi_layer: bool) -> rfd::FileDialog {
    if is_multi_layer {
        dialog
            .add_filter("OpenRaster", &case_variants(&["ora"]))
            .add_filter("Photoshop", &case_variants(&["psd"]))
            .add_filter("PNG", &case_variants(&["png"]))
            .add_filter("All files", &["*"])
    } else {
        dialog
            .add_filter("PNG", &case_variants(&["png"]))
            .add_filter("Photoshop", &case_variants(&["psd"]))
            .add_filter("OpenRaster", &case_variants(&["ora"]))
            .add_filter("All files", &["*"])
    }
}

fn add_palette_import_filters(dialog: rfd::FileDialog) -> rfd::FileDialog {
    let mut exts = PALETTE_EXTENSIONS.to_vec();
    exts.push("txt");
    let exts = case_variants(&exts);
    dialog
        .add_filter("Palettes", &exts)
        .add_filter("All files", &["*"])
}

fn add_palette_export_filters(dialog: rfd::FileDialog) -> rfd::FileDialog {
    dialog.add_filter("Hex palette", &case_variants(&["hex"]))
}

fn export_format_extensions(format: crate::ui::dialogs::ExportFormat) -> &'static [&'static str] {
    use crate::ui::dialogs::ExportFormat;
    match format {
        ExportFormat::Png => &["png"],
        ExportFormat::Jpeg => &["jpg", "jpeg", "jpe"],
        ExportFormat::WebP => &["webp"],
        ExportFormat::Bmp => &["bmp"],
        ExportFormat::Gif => &["gif"],
        ExportFormat::Psd => &["psd"],
    }
}

fn add_export_filters(
    dialog: rfd::FileDialog,
    format: crate::ui::dialogs::ExportFormat,
) -> rfd::FileDialog {
    use crate::ui::dialogs::ExportFormat;
    let mut dialog = dialog.add_filter(
        format.label(),
        &case_variants(export_format_extensions(format)),
    );
    for other in ExportFormat::ALL {
        if other != format {
            dialog = dialog.add_filter(
                other.label(),
                &case_variants(export_format_extensions(other)),
            );
        }
    }
    dialog.add_filter("All files", &["*"])
}

fn suggested_export_name(default_stem: &str, format: crate::ui::dialogs::ExportFormat) -> String {
    if default_stem.is_empty() {
        return format!("untitled.{}", format.extension());
    }
    let path = Path::new(default_stem);
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if IMAGE_EXTENSIONS.contains(&lower.as_str()) {
            if export_format_extensions(format).contains(&lower.as_str()) {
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
    let ext = default_save_extension(is_multi_layer);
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
    match path_extension_lower(path).as_deref() {
        Some("ora") => Document::load_ora(path).map(|doc| (doc, None)),
        Some("psd") => Document::load_psd(path).map(|doc| (doc, None)),
        _ => Document::load_raster_image_with_notice(path),
    }
}

fn save_document(doc: &Document, path: &Path) -> anyhow::Result<()> {
    match path_extension_lower(path).as_deref() {
        Some("ora") => doc.save_ora(path),
        Some("psd") => doc.save_psd(path),
        _ => doc.save_raster_image(path),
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

fn restore_lifted_before(doc: &mut Document, floating: &FloatingSelection, active: usize) {
    if let Some((orig_idx, before)) = &floating.lifted_before {
        if *orig_idx != active {
            if let Some(layer) = doc.layers.get_mut(*orig_idx) {
                layer.pixels = before.clone();
            }
        }
    }
}

fn commit_floating_onto_document(doc: &mut Document, floating: &FloatingSelection) {
    let active = doc.active_layer;
    if doc.layers.get(active).is_some_and(|layer| layer.locked) {
        return;
    }
    let Some((x, y, w, h, premul)) =
        crate::floating::rasterize_floating_to_premul_clipped(floating, doc.width, doc.height)
    else {
        return;
    };
    restore_lifted_before(doc, floating, active);
    let Some(layer) = doc.layers.get_mut(active) else {
        return;
    };
    let alpha_lock = layer.alpha_lock;
    crate::tools::paste_rect_ex(layer, x, y, w, h, &premul, alpha_lock);
}

fn read_palette_file_capped(path: &Path) -> Result<Vec<u8>, String> {
    let cap_error = || {
        format!(
            "Palette file exceeds the {} MB size cap",
            PALETTE_FILE_SIZE_CAP / (1024 * 1024)
        )
    };
    let meta = fs::metadata(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    if meta.len() > PALETTE_FILE_SIZE_CAP {
        return Err(cap_error());
    }
    let file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut limited = file.take(PALETTE_FILE_SIZE_CAP.saturating_add(1));
    let mut buf = Vec::with_capacity(meta.len().min(PALETTE_FILE_SIZE_CAP) as usize);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if buf.len() as u64 > PALETTE_FILE_SIZE_CAP {
        return Err(cap_error());
    }
    Ok(buf)
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    #[cfg(not(windows))]
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    crate::document::atomic_write_with(path, |tmp| {
        let mut file = File::create(tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })
    .map_err(|e| format!("write {}: {e}", path.display()))?;
    #[cfg(not(windows))]
    if let Ok(dir_file) = File::open(dir) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

fn active_layer_is_only_visible(doc: &Document) -> bool {
    let Some(active) = doc.layers.get(doc.active_layer) else {
        return false;
    };
    active.visible
        && active.opacity >= 1.0
        && doc
            .layers
            .iter()
            .enumerate()
            .all(|(i, layer)| i == doc.active_layer || !layer.visible || layer.opacity <= 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::BlendMode;
    use std::time::{Duration, Instant};

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("wooly_paint_io_{label}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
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

    fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
        crate::ui::canvas::alloc_counter::start();
        let result = f();
        let (allocs, bytes) = crate::ui::canvas::alloc_counter::stop();
        (result, allocs, bytes)
    }

    fn current_thread_count() -> Option<usize> {
        #[cfg(target_os = "linux")]
        {
            let status = fs::read_to_string("/proc/self/status").ok()?;
            status
                .lines()
                .find_map(|line| line.strip_prefix("Threads:"))
                .and_then(|value| value.trim().parse().ok())
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    fn wait_for_events(
        io: &mut IoManager,
        count: usize,
        pred: impl Fn(&IoEvent) -> bool,
    ) -> Vec<IoEvent> {
        let mut matched = Vec::with_capacity(count);
        let start = Instant::now();
        while matched.len() < count {
            for event in io.poll_events() {
                if pred(&event) {
                    matched.push(event);
                }
            }
            if start.elapsed() > Duration::from_secs(8) {
                panic!("timed out waiting for I/O events");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        matched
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

        let mut state = AppState::new();
        assert!(initial_dialog_dir(&state).is_none());

        state.recent_files.push(recent_path);
        assert_eq!(
            initial_dialog_dir(&state).as_deref(),
            Some(recent_dir.as_path())
        );

        state.doc.path = Some(doc_path);
        assert_eq!(
            initial_dialog_dir(&state).as_deref(),
            Some(doc_dir.as_path())
        );

        // No UI-thread stat: a missing document folder is still returned as the
        // candidate and validated later on the dialog worker.
        let missing_dir = root.join("missing");
        state.doc.path = Some(missing_dir.join("gone.png"));
        assert_eq!(
            initial_dialog_dir(&state).as_deref(),
            Some(missing_dir.as_path())
        );

        state.doc.path = Some(PathBuf::from("relative.png"));
        assert_eq!(
            initial_dialog_dir(&state).as_deref(),
            Some(recent_dir.as_path())
        );

        state.doc.path = None;
        state.recent_files = vec![root.join("nope").join("x.png")];
        assert_eq!(
            initial_dialog_dir(&state).as_deref(),
            Some(root.join("nope").as_path())
        );

        state.recent_files.clear();
        assert!(initial_dialog_dir(&state).is_none());

        assert_eq!(
            pick_existing_dir([doc_dir.clone(), recent_dir.clone()]),
            Some(doc_dir.clone())
        );
        assert_eq!(
            pick_existing_dir([missing_dir.clone(), recent_dir.clone()]),
            Some(recent_dir.clone())
        );
        assert_eq!(pick_existing_dir([missing_dir]), None);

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
        let premul = [200u8, 10, 10, 255].repeat(4);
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

        match wait_for_event(&mut io, |event| {
            matches!(event, IoEvent::DocumentSaved { .. })
        }) {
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

    #[cfg(unix)]
    #[test]
    fn save_guard_matches_symlinked_directory_alias() {
        let root = temp_dir("symlink_guard");
        let real = root.join("real");
        fs::create_dir_all(&real).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let doc = Document::new(4, 4);
        assert!(io.spawn_save_document(
            ctx.clone(),
            1,
            doc.clone(),
            real.join("out.png"),
            1,
            false,
            false,
        ));
        assert!(!io.spawn_save_document(
            ctx,
            2,
            doc,
            link.join("out.png"),
            1,
            false,
            false,
        ));
        let _ = wait_for_event(&mut io, |event| {
            matches!(event, IoEvent::DocumentSaved { .. })
        });
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_and_paste_clipboard_roundtrip_uses_fallback() {
        let premul = vec![128, 0, 0, 128, 0, 255, 0, 255];
        let mut fallback: Option<ClipboardImage> = None;
        let original = premul.as_ptr();
        copy_premul_to_clipboard(2, 1, premul, &mut fallback);
        let image = fallback.as_ref().expect("fallback");
        assert_eq!((image.0, image.1), (2, 1));
        assert_eq!(image.2.as_ptr(), original);
        assert_eq!(image.2, [128, 0, 0, 128, 0, 255, 0, 255]);
        let shared = fallback.clone().expect("fallback");
        assert!(
            Arc::ptr_eq(image, &shared),
            "fallback clones must be refcount bumps"
        );

        let pasted = paste_premul_from_clipboard(&fallback).expect("paste");
        assert_eq!(pasted.0, 2);
        assert_eq!(pasted.1, 1);
        assert_eq!(pasted.2, [128, 0, 0, 128, 0, 255, 0, 255]);
        assert_eq!(fallback.as_ref().unwrap().2.as_ptr(), original);
        assert!(paste_premul_from_clipboard(&None).is_none());
    }

    #[test]
    fn palette_read_rejects_oversize_and_atomic_write_roundtrips() {
        let root = temp_dir("palette_io");
        let small = root.join("ok.hex");
        fs::write(&small, "#ff0000\n").unwrap();
        assert_eq!(read_palette_file_capped(&small).unwrap(), b"#ff0000\n");

        let big = root.join("big.hex");
        File::create(&big)
            .unwrap()
            .set_len(PALETTE_FILE_SIZE_CAP + 8)
            .unwrap();
        let err = read_palette_file_capped(&big).unwrap_err();
        assert!(err.contains("size cap"));

        let dest = root.join("export.hex");
        atomic_write_bytes(&dest, b"#00ff00\n").unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "#00ff00\n");

        let _ = fs::remove_dir_all(&root);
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

        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let low = root.join("low.jpg");
        let high = root.join("high.jpg");
        io.spawn_export_document(ctx.clone(), doc.clone(), None, low.clone(), 20);
        io.spawn_export_document(ctx, doc, None, high.clone(), 95);
        assert_eq!(io.active_exports.get(), 1);
        assert_eq!(io.export_queue.borrow().len(), 1);
        assert!(io.has_in_flight_saves());

        let events = wait_for_events(&mut io, 2, |event| {
            matches!(event, IoEvent::DocumentExported { .. })
        });
        let mut saw_low = false;
        let mut saw_high = false;
        for event in events {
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
        assert!(saw_low && saw_high);
        assert!(!io.has_in_flight_saves());
        assert!(low.is_file() && high.is_file());
        assert!(fs::metadata(&high).unwrap().len() > fs::metadata(&low).unwrap().len());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn spawn_export_document_commits_floating_on_worker() {
        let root = temp_dir("export_floating");
        let mut doc = Document::new(8, 8);
        doc.layers[0].pixels.fill_color([0, 0, 0, 255]);
        let floating =
            FloatingSelection::new_pasted(2, 2, [255, 0, 0, 255].repeat(4), 1.0, 1.0);
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let path = root.join("float.png");
        io.spawn_export_document(ctx, doc.clone(), Some(floating), path.clone(), 90);
        match wait_for_event(&mut io, |event| {
            matches!(event, IoEvent::DocumentExported { .. })
        }) {
            IoEvent::DocumentExported { path: p, result } => {
                assert_eq!(p, path);
                assert!(result.is_ok(), "{result:?}");
            }
            _ => unreachable!(),
        }
        let loaded = Document::load_raster_image_with_notice(&path).unwrap().0;
        assert_eq!(loaded.layers[0].pixel_premul(1, 1), [255, 0, 0, 255]);
        assert_eq!(doc.layers[0].pixel_premul(1, 1), [0, 0, 0, 255]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn spawn_document_transform_scales_and_resizes_off_thread() {
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let mut doc = Document::new(16, 16);
        doc.layers[0].pixels.fill_color([10, 20, 30, 255]);
        io.spawn_document_transform(
            ctx.clone(),
            7,
            doc.clone(),
            TransformOp::ScaleImage {
                width: 8,
                height: 8,
                filter: ScaleFilter::Nearest,
            },
        );
        match wait_for_event(&mut io, |event| {
            matches!(event, IoEvent::TransformDone { .. })
        }) {
            IoEvent::TransformDone { id, doc: out } => {
                assert_eq!(id, 7);
                assert_eq!((out.width, out.height), (8, 8));
                assert_eq!(out.layers[0].pixel_premul(1, 1), [10, 20, 30, 255]);
            }
            _ => unreachable!(),
        }
        io.spawn_document_transform(
            ctx,
            8,
            doc,
            TransformOp::ResizeCanvas {
                width: 20,
                height: 12,
                anchor: ResizeAnchor::TopLeft,
                fill: CanvasFillMode::Transparent,
                bg: [0, 0, 0, 255],
            },
        );
        match wait_for_event(&mut io, |event| {
            matches!(event, IoEvent::TransformDone { .. })
        }) {
            IoEvent::TransformDone { id, doc: out } => {
                assert_eq!(id, 8);
                assert_eq!((out.width, out.height), (20, 12));
                assert_eq!(out.layers[0].pixel_premul(0, 0), [10, 20, 30, 255]);
                assert_eq!(out.layers[0].pixel_premul(19, 11), [0, 0, 0, 0]);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn spawn_recovery_write_commits_floating_on_worker() {
        let root = temp_dir("recovery_floating");
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let mut doc = Document::new(8, 8);
        doc.layers[0].pixels.fill_color([0, 0, 0, 255]);
        let floating =
            FloatingSelection::new_pasted(2, 2, [255, 0, 0, 255].repeat(4), 1.0, 1.0);
        io.spawn_recovery_write(
            ctx,
            root.clone(),
            21,
            5,
            doc,
            Some(floating),
            "Float tab".into(),
        );
        let _ = wait_for_event(&mut io, |event| {
            matches!(event, IoEvent::RecoverySaved { .. })
        });
        let loaded = crate::recovery::load_recovery_entries(&root);
        assert_eq!(loaded.len(), 1);
        let doc =
            crate::recovery::load_recovery_document(&root, &loaded[0].0).expect("recovery doc");
        assert_eq!(doc.layers[0].pixel_premul(1, 1), [255, 0, 0, 255]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn spawn_recovery_write_emits_recovery_saved() {
        let root = temp_dir("recovery_write");
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let mut doc = Document::new(8, 8);
        doc.path = Some(root.join("original.png"));
        io.spawn_recovery_write(ctx, root.clone(), 11, 42, doc, None, "Recovered tab".into());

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
        io.spawn_recovery_write(ctx.clone(), root.clone(), 3, 1, doc.clone(), None, "First".into());
        io.spawn_recovery_write(ctx, root.clone(), 3, 2, doc, None, "Second".into());
        let events = wait_for_events(&mut io, 2, |event| {
            matches!(event, IoEvent::RecoverySaved { .. })
        });
        let mut revisions = Vec::new();
        for event in events {
            if let IoEvent::RecoverySaved { tab_id, revision } = event {
                assert_eq!(tab_id, 3);
                revisions.push(revision);
            }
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
        assert_eq!(
            suggested_export_name("art.ora", crate::ui::dialogs::ExportFormat::Psd),
            "art.psd"
        );
        assert_eq!(
            suggested_export_name("art.psd", crate::ui::dialogs::ExportFormat::Png),
            "art.png"
        );
        assert_eq!(suggested_save_name("photo.v1", false), "photo.v1.png");
        assert_eq!(suggested_save_name("photo.v1", true), "photo.v1.ora");
        assert_eq!(suggested_save_name("art.psd", true), "art.psd");
        assert_eq!(suggested_save_name("art.png", true), "art.png");
        assert_eq!(suggested_palette_export_name("My.Palette"), "My.Palette.hex");
        assert_eq!(suggested_palette_export_name("studio.gpl"), "studio.gpl");

        let _formats = IoManager::spawn_export_palette_dialog_formats;
        let _export = IoManager::spawn_export_dialog;

        let dir = std::env::temp_dir().join(format!("wooly_io_psd_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let psd_path = dir.join("layered.psd");
        let mut doc = Document::new(8, 8);
        doc.add_layer();
        doc.layers[1].name = "Top".into();
        let idx = doc.layers[1].idx(2, 3);
        doc.layers[1].pixels[idx..idx + 4].copy_from_slice(&[200, 50, 25, 255]);
        save_document(&doc, &psd_path).unwrap();
        let (reloaded, notice) = load_document(&psd_path).unwrap();
        assert!(notice.is_none());
        assert_eq!(reloaded.layers.len(), 2);
        assert_eq!(reloaded.layers[1].name, "Top");
        assert_eq!(reloaded.layers[1].pixel_premul(2, 3), [200, 50, 25, 255]);
        let _ = fs::remove_dir_all(&dir);
        let _ = add_export_filters;
        for format in crate::ui::dialogs::ExportFormat::ALL {
            assert!(export_format_extensions(format).contains(&format.extension()));
        }
        assert_eq!(
            export_format_extensions(crate::ui::dialogs::ExportFormat::Jpeg),
            &["jpg", "jpeg", "jpe"]
        );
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
        let _ = wait_for_event(&mut io, |event| {
            matches!(event, IoEvent::DocumentSaved { .. })
        });
        // Once finished, tab 2 can save to that path.
        assert!(io.spawn_save_document(ctx, 2, doc, path, 1, false, false));
        let _ = wait_for_event(&mut io, |event| {
            matches!(event, IoEvent::DocumentSaved { .. })
        });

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
        let (w, h) = cap_clipboard_image_in_place(3, 3, &mut data, 2);
        assert_eq!((w, h), (2, 2));
        assert_eq!(data.len(), 2 * 2 * 4);
        assert_eq!(&data[0..8], &[0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(&data[8..16], &[12, 13, 14, 15, 16, 17, 18, 19]);
    }

    #[test]
    fn prepare_clipboard_image_crops_before_premultiplying() {
        let mut straight = Vec::new();
        for _ in 0..2 {
            for _ in 0..3 {
                straight.extend_from_slice(&[200, 100, 50, 128]);
            }
        }
        let ClipboardRead::Image(w, h, premul) = prepare_clipboard_image(3, 2, straight, 2) else {
            panic!("expected image");
        };
        assert_eq!((w, h), (2, 2));
        assert_eq!(premul.len(), 2 * 2 * 4);
        for px in premul.as_chunks::<4>().0 {
            assert_eq!(px, &[100, 50, 25, 128]);
        }
        assert!(matches!(
            prepare_clipboard_image(0, 2, vec![0; 16], 2),
            ClipboardRead::NoImage
        ));
        assert!(matches!(
            prepare_clipboard_image(2, 2, vec![0; 15], 2),
            ClipboardRead::NoImage
        ));
    }

    #[test]
    fn manual_update_check_during_silent_check_is_rewritten_non_silent() {
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        io.update_in_flight = true;
        io.spawn_check_updates(ctx, false);
        assert!(io.pending_manual_check);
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
        assert!(!io.pending_manual_check);
        assert!(!io.update_in_flight);
    }

    #[test]
    fn snapshot_commit_respects_alpha_lock_and_lifted_layer() {
        let mut state = AppState::new();
        state.doc = Document::new(8, 8);
        state.doc.layers[0].pixels.fill(0);
        state.doc.layers[0].alpha_lock = true;
        let premul = [200u8, 10, 10, 255].repeat(4);
        state.floating = Some(FloatingSelection::new_pasted(2, 2, premul.clone(), 1.0, 1.0));
        let locked = clone_tab_doc_with_floating_committed(&state, state.active_tab_id).unwrap();
        assert_eq!(locked.layers[0].pixel_premul(1, 1), [0, 0, 0, 0]);

        state.doc.layers[0].alpha_lock = false;
        state.doc.add_layer();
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
        let events = wait_for_events(&mut io, 3, |event| {
            matches!(event, IoEvent::DocumentLoaded { .. })
        });
        for event in events {
            if let IoEvent::DocumentLoaded { result, .. } = event {
                assert!(result.is_ok(), "{:?}", result.err());
            }
        }
        assert_eq!(io.pending_load_count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_queue_caps_concurrency_and_reuses_pool() {
        let root = temp_dir("load_cap");
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let mut paths = Vec::new();
        for i in 0..5 {
            let path = root.join(format!("img_{i}.png"));
            Document::new(4, 4).save_raster_image(&path).unwrap();
            paths.push(path);
        }
        for path in &paths {
            io.spawn_load_file(ctx.clone(), path.clone());
        }
        assert_eq!(io.active_loads, MAX_CONCURRENT_LOADS);
        assert_eq!(io.load_queue.len(), paths.len() - MAX_CONCURRENT_LOADS);
        assert_eq!(io.pending_load_count(), paths.len());
        let pool = io.load_pool.as_ref().expect("load pool created") as *const LoadPool;

        let mut loaded = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(8);
        while loaded.len() < paths.len() && Instant::now() < deadline {
            for event in io.poll_events() {
                if let IoEvent::DocumentLoaded { path, result, .. } = event {
                    assert!(result.is_ok(), "{:?}", result.err());
                    loaded.push(path);
                }
            }
            assert!(io.active_loads <= MAX_CONCURRENT_LOADS);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(loaded.len(), paths.len());
        loaded.sort();
        let mut expected = paths.clone();
        expected.sort();
        assert_eq!(loaded, expected);
        assert_eq!(io.pending_load_count(), 0);
        assert_eq!(
            io.load_pool.as_ref().expect("load pool retained") as *const LoadPool,
            pool
        );

        io.spawn_load_file(ctx, paths[0].clone());
        let _ = wait_for_event(&mut io, |event| {
            matches!(event, IoEvent::DocumentLoaded { .. })
        });
        assert_eq!(
            io.load_pool.as_ref().expect("load pool reused") as *const LoadPool,
            pool
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[ignore = "timing benchmark; run with --ignored --nocapture bench_"]
    fn bench_load_batch() {
        let root = temp_dir("bench_load_batch");
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let count = 100;
        let mut paths = Vec::with_capacity(count);
        for i in 0..count {
            let path = root.join(format!("img_{i}.png"));
            Document::new(64, 64).save_raster_image(&path).unwrap();
            paths.push(path);
        }
        let threads_before = current_thread_count();
        let start = Instant::now();
        for path in &paths {
            io.spawn_load_file(ctx.clone(), path.clone());
        }
        let spawn_ms = start.elapsed().as_secs_f64() * 1000.0;
        let events = wait_for_events(&mut io, count, |event| {
            matches!(event, IoEvent::DocumentLoaded { .. })
        });
        let total_ms = start.elapsed().as_secs_f64() * 1000.0;
        let threads_after = current_thread_count();
        for event in events {
            if let IoEvent::DocumentLoaded { result, .. } = event {
                assert!(result.is_ok(), "{:?}", result.err());
            }
        }
        println!(
            "BENCH load_batch count={count} spawn_ms={spawn_ms:.2} total_ms={total_ms:.2} threads_before={threads_before:?} threads_after={threads_after:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[ignore = "timing benchmark; run with --ignored --nocapture bench_"]
    fn bench_clipboard_oversize_crop() {
        let width = 20000usize;
        let height = 2000usize;
        let bytes = vec![200u8; width * height * 4];
        let start = Instant::now();
        let (out, alloc_count, alloc_bytes) = measure_allocs(|| {
            let ClipboardRead::Image(w, h, out) = prepare_clipboard_image(
                width,
                height,
                bytes,
                crate::document::MAX_CANVAS_DIMENSION,
            ) else {
                panic!("expected image");
            };
            assert_eq!((w, h), (16384, 2000));
            out
        });
        assert_eq!(out.len(), 16384 * 2000 * 4);
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "BENCH clipboard_oversize_crop ms={ms:.2} allocs={alloc_count} alloc_mb={:.1} out_mb={:.1}",
            alloc_bytes as f64 / (1024.0 * 1024.0),
            (16384.0 * 2000.0 * 4.0) / (1024.0 * 1024.0),
        );
        if let Ok(status) = fs::read_to_string("/proc/self/status") {
            if let Some(line) = status.lines().find(|l| l.starts_with("VmHWM:")) {
                println!("BENCH clipboard_oversize_crop {line}");
            }
        }
    }

    #[test]
    #[ignore = "timing benchmark; run with --ignored --nocapture bench_"]
    fn bench_load_pool_overhead() {
        let n = 1000;
        let start = Instant::now();
        let mut handles = Vec::with_capacity(n);
        for _ in 0..n {
            handles.push(std::thread::spawn(|| {}));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let spawn_ms = start.elapsed().as_secs_f64() * 1000.0;

        let pool = LoadPool::new();
        let (tx, rx) = mpsc::channel();
        let start = Instant::now();
        for _ in 0..n {
            let tx = tx.clone();
            assert!(pool
                .submit(Box::new(move || {
                    let _ = tx.send(());
                }))
                .is_ok());
        }
        for _ in 0..n {
            rx.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        let pool_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "BENCH load_pool_overhead jobs={n} spawn_join_ms={spawn_ms:.2} pool_ms={pool_ms:.2}"
        );
    }

    #[test]
    fn load_pool_reuses_two_workers() {
        let pool = LoadPool::new();
        let (tx, rx) = mpsc::channel();
        let barrier = Arc::new(std::sync::Barrier::new(MAX_CONCURRENT_LOADS));
        for _ in 0..MAX_CONCURRENT_LOADS {
            let tx = tx.clone();
            let barrier = Arc::clone(&barrier);
            assert!(pool
                .submit(Box::new(move || {
                    barrier.wait();
                    let _ = tx.send(std::thread::current().id());
                }))
                .is_ok());
        }
        let first: Vec<_> = (0..MAX_CONCURRENT_LOADS)
            .map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert_ne!(first[0], first[1], "both workers should run concurrently");
        for _ in 0..6 {
            let tx = tx.clone();
            assert!(pool
                .submit(Box::new(move || {
                    let _ = tx.send(std::thread::current().id());
                }))
                .is_ok());
        }
        for _ in 0..6 {
            let id = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(
                first.contains(&id),
                "job ran on a fresh thread instead of a pooled worker"
            );
        }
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
        let events = wait_for_events(&mut io, 2, |event| {
            matches!(event, IoEvent::MagicSelectDone { .. })
        });
        let mut seqs = Vec::new();
        for event in events {
            if let IoEvent::MagicSelectDone { seq, .. } = event {
                seqs.push(seq);
            }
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
        assert!(err.contains("non-file destination"));
        assert!(dest.is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn magic_select_async_caps_fragmented_outline_to_bbox() {
        let mut doc = Document::new(512, 512);
        doc.layers[0]
            .pixels
            .edit(0..512 * 512 * 4, |offset, dst| {
                for (px, chunk) in (offset / 4..).zip(dst.as_chunks_mut::<4>().0) {
                    let x = px % 512;
                    let y = px / 512;
                    *chunk = if (x + y) % 2 == 0 {
                        [255, 0, 0, 255]
                    } else {
                        [0, 0, 255, 255]
                    };
                }
            });
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        io.spawn_magic_select(
            ctx,
            1,
            1,
            1,
            doc,
            0,
            0,
            0,
            false,
            false,
            SelectionOp::Replace,
        );
        match wait_for_event(&mut io, |event| matches!(event, IoEvent::MagicSelectDone { .. })) {
            IoEvent::MagicSelectDone {
                selection:
                    Some(Selection::Region {
                        mask,
                        outline_segments,
                        ..
                    }),
                ..
            } => {
                assert_eq!(mask.get(0, 0), 1);
                assert_eq!(mask.get(1, 0), 0);
                assert_eq!(outline_segments.len(), 4);
            }
            _ => panic!("expected region selection"),
        }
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
        match wait_for_event(&mut io, |e| matches!(e, IoEvent::DocumentLoaded { .. })) {
            IoEvent::DocumentLoaded { result, .. } => assert!(result.is_ok()),
            _ => panic!("expected DocumentLoaded"),
        }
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

    #[test]
    fn active_layer_is_only_visible_checks_visibility_and_opacity() {
        let mut doc = Document::new(4, 4);
        assert!(active_layer_is_only_visible(&doc));

        doc.layers[0].opacity = 0.5;
        assert!(!active_layer_is_only_visible(&doc));
        doc.layers[0].opacity = 1.0;

        doc.layers[0].visible = false;
        assert!(!active_layer_is_only_visible(&doc));
        doc.layers[0].visible = true;

        doc.add_layer();
        assert!(!active_layer_is_only_visible(&doc));
        doc.layers[0].visible = false;
        assert!(active_layer_is_only_visible(&doc));

        doc.layers[1].opacity = 0.0;
        assert!(!active_layer_is_only_visible(&doc));
        doc.layers[1].opacity = 1.0;

        doc.layers[0].visible = true;
        doc.layers[0].opacity = 0.0;
        assert!(active_layer_is_only_visible(&doc));

        doc.active_layer = 99;
        assert!(!active_layer_is_only_visible(&doc));
    }

    fn run_magic_select(io: &mut IoManager, doc: Document, sample_all_layers: bool) -> Selection {
        let ctx = egui::Context::default();
        io.spawn_magic_select(
            ctx,
            1,
            1,
            1,
            doc,
            2,
            2,
            10,
            true,
            sample_all_layers,
            SelectionOp::Replace,
        );
        match wait_for_event(io, |event| matches!(event, IoEvent::MagicSelectDone { .. })) {
            IoEvent::MagicSelectDone {
                selection: Some(selection),
                ..
            } => selection,
            _ => panic!("expected region selection"),
        }
    }

    fn assert_region_selections_equal(a: &Selection, b: &Selection) {
        match (a, b) {
            (
                Selection::Region {
                    width: aw,
                    height: ah,
                    mask: am,
                    tight_bbox: ab,
                    outline_segments: ao,
                    seed_color: ac,
                },
                Selection::Region {
                    width: bw,
                    height: bh,
                    mask: bm,
                    tight_bbox: bb,
                    outline_segments: bo,
                    seed_color: bc,
                },
            ) => {
                assert_eq!((aw, ah), (bw, bh));
                assert_eq!(ab, bb);
                assert_eq!(ao, bo);
                assert_eq!(ac, bc);
                for y in 0..*ah as usize {
                    for x in 0..*aw as usize {
                        assert_eq!(am.get(x, y), bm.get(x, y), "mask mismatch at {x},{y}");
                    }
                }
            }
            _ => panic!("expected region selections"),
        }
    }

    fn composite_region_selection(doc: &Document, x: u32, y: u32, tolerance: u8) -> Selection {
        let comp = doc.composite();
        let layer = doc.active_layer_ref().unwrap();
        let seed_color = if tolerance > 0 {
            let i = (y as usize * doc.width as usize + x as usize) * 4;
            comp.get(i..i + 4).map(|s| [s[0], s[1], s[2], s[3]])
        } else {
            None
        };
        let (mask, bbox) = flood_select_with_options(layer, x, y, tolerance, true, Some(&comp));
        let bbox = bbox.unwrap();
        let outline = region_mask_outline_segments(&mask, doc.width, doc.height);
        Selection::Region {
            width: doc.width,
            height: doc.height,
            mask: Arc::new(mask),
            tight_bbox: Some(bbox),
            outline_segments: Arc::new(outline),
            seed_color,
        }
    }

    #[test]
    fn magic_select_single_visible_layer_matches_composite_path() {
        let mut io = IoManager::new();
        let mut doc = Document::new(8, 8);
        doc.layers[0].pixels.fill_color([200, 100, 50, 255]);
        doc.add_layer();
        doc.layers[1].pixels.fill_color([10, 20, 30, 255]);
        doc.layers[1].visible = false;
        doc.active_layer = 0;
        assert!(active_layer_is_only_visible(&doc));

        let expected = composite_region_selection(&doc, 2, 2, 10);
        let via_composite = run_magic_select(&mut io, doc.clone(), true);
        let via_active = run_magic_select(&mut io, doc.clone(), false);
        assert_region_selections_equal(&via_composite, &expected);
        assert_region_selections_equal(&via_active, &expected);

        doc.layers[0].blend = BlendMode::Multiply;
        let expected = composite_region_selection(&doc, 2, 2, 10);
        let blended_composite = run_magic_select(&mut io, doc.clone(), true);
        let blended_active = run_magic_select(&mut io, doc, false);
        assert_region_selections_equal(&blended_composite, &expected);
        assert_region_selections_equal(&blended_active, &expected);
    }

    #[test]
    fn magic_select_samples_composite_when_active_is_not_only_visible() {
        let mut io = IoManager::new();
        let mut doc = Document::new(8, 8);
        doc.layers[0].pixels.fill_color([255, 0, 0, 255]);
        doc.add_layer();
        doc.layers[1].pixels.fill_color([0, 0, 255, 255]);
        doc.active_layer = 0;
        assert!(!active_layer_is_only_visible(&doc));

        let seed = |selection: &Selection| match selection {
            Selection::Region { seed_color, .. } => *seed_color,
            _ => panic!("expected region selection"),
        };
        let all_layers = run_magic_select(&mut io, doc.clone(), true);
        let active_only = run_magic_select(&mut io, doc, false);
        assert_eq!(seed(&all_layers), Some([0, 0, 255, 255]));
        assert_eq!(seed(&active_only), Some([255, 0, 0, 255]));
    }

    #[test]
    fn complete_with_guard_enqueues_event_before_releasing_guard() {
        let (tx, rx) = mpsc::channel();
        let ctx = egui::Context::default();
        let done = Arc::new(Mutex::new(HashSet::new()));
        let guard = DoneGuard {
            set: done.clone(),
            tab_id: 42,
        };
        complete_with_guard(
            &tx,
            &ctx,
            Some(IoEvent::RecoverySaved {
                tab_id: 42,
                revision: 3,
            }),
            guard,
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(IoEvent::RecoverySaved {
                tab_id: 42,
                revision: 3
            })
        ));
        assert!(done.lock().unwrap().contains(&42));
    }

    #[test]
    fn recovery_failed_write_clears_active_without_event() {
        let root = temp_dir("recovery_fail");
        let not_a_dir = root.join("not_a_dir");
        fs::write(&not_a_dir, b"x").unwrap();
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let doc = Document::new(8, 8);
        io.spawn_recovery_write(ctx, not_a_dir, 31, 2, doc, None, "Fail".into());
        let start = Instant::now();
        loop {
            let events = io.poll_events();
            assert!(!events
                .iter()
                .any(|event| matches!(event, IoEvent::RecoverySaved { .. })));
            if io.recovery_active.is_none() {
                break;
            }
            if start.elapsed() > Duration::from_secs(8) {
                panic!("timed out waiting for failed recovery write to clear active");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn recovery_write_dedupes_same_revision() {
        let root = temp_dir("recovery_dedupe");
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let doc = Document::new(8, 8);
        io.spawn_recovery_write(ctx.clone(), root.clone(), 4, 7, doc.clone(), None, "One".into());
        io.spawn_recovery_write(ctx, root.clone(), 4, 7, doc, None, "One".into());
        assert!(io.recovery_pending.is_empty());
        assert!(io.recovery_queue.is_empty());
        let events = wait_for_events(&mut io, 1, |event| {
            matches!(event, IoEvent::RecoverySaved { .. })
        });
        assert!(matches!(
            events[0],
            IoEvent::RecoverySaved {
                tab_id: 4,
                revision: 7
            }
        ));
        std::thread::sleep(Duration::from_millis(100));
        assert!(io.poll_events().is_empty());
        let loaded = crate::recovery::load_recovery_entries(&root);
        assert_eq!(loaded.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn recovery_prunes_pending_snapshot_for_cancelled_tab() {
        let root = temp_dir("recovery_cancel");
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let doc = Document::new(8, 8);
        io.spawn_recovery_write(ctx.clone(), root.clone(), 1, 1, doc.clone(), None, "Active".into());
        io.spawn_recovery_write(ctx.clone(), root.clone(), 2, 1, doc, None, "Closed".into());
        assert!(io.recovery_pending.contains_key(&2));
        crate::recovery::remove_recovery_entry(&root, 2);
        let mut events = io.poll_events();
        assert!(!io.recovery_pending.contains_key(&2));
        assert!(!io.recovery_queue.contains(&2));
        if !events
            .iter()
            .any(|event| matches!(event, IoEvent::RecoverySaved { tab_id: 1, .. }))
        {
            events.extend(wait_for_events(&mut io, 1, |event| {
                matches!(event, IoEvent::RecoverySaved { .. })
            }));
        }
        assert!(events
            .iter()
            .any(|event| matches!(event, IoEvent::RecoverySaved { tab_id: 1, .. })));
        std::thread::sleep(Duration::from_millis(100));
        assert!(io.poll_events().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn recovery_write_dedupes_pending_same_revision() {
        let root = temp_dir("recovery_pending_dedupe");
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let doc = Document::new(8, 8);
        io.spawn_recovery_write(ctx.clone(), root.clone(), 1, 1, doc.clone(), None, "Active".into());
        io.spawn_recovery_write(ctx.clone(), root.clone(), 2, 1, doc.clone(), None, "Pending".into());
        io.spawn_recovery_write(ctx, root.clone(), 2, 1, doc, None, "Pending".into());
        assert_eq!(io.recovery_queue.len(), 1);
        assert_eq!(io.recovery_pending.get(&2).map(|req| req.revision), Some(1));
        let events = wait_for_events(&mut io, 2, |event| {
            matches!(event, IoEvent::RecoverySaved { .. })
        });
        let mut tab_ids: Vec<u64> = events
            .iter()
            .filter_map(|event| match event {
                IoEvent::RecoverySaved { tab_id, .. } => Some(*tab_id),
                _ => None,
            })
            .collect();
        tab_ids.sort_unstable();
        assert_eq!(tab_ids, vec![1, 2]);
        std::thread::sleep(Duration::from_millis(100));
        assert!(io.poll_events().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn commit_floating_skips_locked_and_missing_active_layer() {
        let mut doc = Document::new(8, 8);
        doc.layers[0].pixels.fill_color([10, 20, 30, 255]);
        doc.layers[0].locked = true;
        let premul = [200u8, 10, 10, 255].repeat(4);
        let floating = FloatingSelection::new_pasted(2, 2, premul.clone(), 1.0, 1.0);
        commit_floating_onto_document(&mut doc, &floating);
        assert_eq!(doc.layers[0].pixel_premul(1, 1), [10, 20, 30, 255]);

        let mut doc = Document::new(8, 8);
        doc.layers[0].pixels.fill_color([10, 20, 30, 255]);
        let before = doc.layers[0].pixels.clone();
        doc.layers[0].pixels.fill_color([1, 2, 3, 255]);
        doc.active_layer = 99;
        let mut lifted = FloatingSelection::new_pasted(2, 2, premul, 1.0, 1.0);
        lifted.lifted_before = Some((0, before.clone()));
        commit_floating_onto_document(&mut doc, &lifted);
        assert_eq!(doc.layers[0].pixels, before);
    }

    #[test]
    fn spawn_recover_tabs_emits_entries_in_order_and_done() {
        let root = temp_dir("recover_tabs_events");
        let doc = Document::new(8, 8);
        for tab_id in [1u64, 2, 3] {
            let token = crate::recovery::recovery_token(&root, tab_id);
            crate::recovery::write_recovery_entry_with_token(
                &root,
                tab_id,
                &doc,
                format!("Tab {tab_id}"),
                token,
            )
            .unwrap();
        }
        let entries = crate::recovery::load_recovery_manifest(&root);
        assert_eq!(entries.len(), 3);
        fs::write(root.join(&entries[1].file_name), b"not a zip").unwrap();
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        io.spawn_recover_tabs(ctx, 7, root.clone(), entries);
        let mut loaded = Vec::new();
        let start = Instant::now();
        loop {
            for event in io.poll_events() {
                match event {
                    IoEvent::RecoveredDocLoaded { seq, entry, doc } => {
                        assert_eq!(seq, 7);
                        loaded.push((entry.tab_id, doc.is_some()));
                    }
                    IoEvent::RecoverTabsDone { seq } => {
                        assert_eq!(seq, 7);
                        assert_eq!(loaded, vec![(1, true), (2, false), (3, true)]);
                        let _ = fs::remove_dir_all(&root);
                        return;
                    }
                    _ => {}
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "timed out waiting for recovery events"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn recovery_remove_entries_runs_off_thread_and_batches() {
        let root = temp_dir("recovery_remove_batch");
        let doc = Document::new(8, 8);
        for tab_id in 1..=3u64 {
            let token = crate::recovery::recovery_token(&root, tab_id);
            crate::recovery::write_recovery_entry_with_token(
                &root,
                tab_id,
                &doc,
                format!("Tab {tab_id}"),
                token,
            )
            .unwrap();
        }
        let t1 = crate::recovery::recovery_token(&root, 1);
        let t2 = crate::recovery::recovery_token(&root, 2);
        let t3 = crate::recovery::recovery_token(&root, 3);
        let mut io = IoManager::new();
        io.remove_recovery_entries(&root, &[1, 3]);
        assert!(!crate::recovery::recovery_token_is_current(&root, 1, t1));
        assert!(crate::recovery::recovery_token_is_current(&root, 2, t2));
        assert!(!crate::recovery::recovery_token_is_current(&root, 3, t3));
        io.flush_recovery_maintenance();
        let entries = crate::recovery::load_recovery_manifest(&root);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].tab_id, 2);
        let session = entries[0].session_id;
        assert!(!root.join(format!("tab_{session}_1.ora")).exists());
        assert!(root.join(format!("tab_{session}_2.ora")).is_file());
        assert!(!root.join(format!("tab_{session}_3.ora")).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn recovery_clear_dir_runs_off_thread() {
        let root = temp_dir("recovery_clear_async");
        let doc = Document::new(8, 8);
        let token = crate::recovery::recovery_token(&root, 1);
        crate::recovery::write_recovery_entry_with_token(&root, 1, &doc, "Tab".into(), token)
            .unwrap();
        fs::write(root.join("notes.txt"), b"keep").unwrap();
        let stale = crate::recovery::recovery_token(&root, 1);
        let mut io = IoManager::new();
        io.clear_recovery_dir(&root);
        assert!(!crate::recovery::recovery_token_is_current(&root, 1, stale));
        io.flush_recovery_maintenance();
        assert!(!root.join("manifest.json").exists());
        assert!(root.join("notes.txt").is_file());
        let leftovers: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("notes.txt")]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn recovery_removal_cancels_in_flight_write() {
        let root = temp_dir("recovery_remove_inflight");
        let mut io = IoManager::new();
        let ctx = egui::Context::default();
        let doc = Document::new(64, 64);
        for round in 0..5 {
            io.spawn_recovery_write(
                ctx.clone(),
                root.clone(),
                5,
                round + 1,
                doc.clone(),
                None,
                "Draft".into(),
            );
            io.remove_recovery_entry(&root, 5);
            io.flush_recovery_maintenance();
            let start = Instant::now();
            while io.recovery_active.is_some() || !io.recovery_pending.is_empty() {
                io.poll_events();
                assert!(
                    start.elapsed() < Duration::from_secs(8),
                    "timed out waiting for recovery write"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            io.poll_events();
            assert!(crate::recovery::load_recovery_manifest(&root).is_empty());
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clipboard_decoders_handle_jpeg_webp_files_and_color_image() {
        let root = temp_dir("clipboard_decoders");
        let img = image::RgbaImage::from_pixel(3, 2, image::Rgba([200, 100, 50, 255]));

        let mut jpeg_bytes = Vec::new();
        let rgb = image::DynamicImage::ImageRgba8(img.clone()).to_rgb8();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, 95)
            .encode_image(&rgb)
            .unwrap();
        let (jw, jh, jpx) = decode_clipboard_image_bytes(&jpeg_bytes).expect("jpeg decode");
        assert_eq!((jw, jh), (3, 2));
        assert_eq!(jpx.len(), 3 * 2 * 4);

        let webp_path = root.join("copied.webp");
        img.save(&webp_path).unwrap();
        let (ww, wh, wpx) = load_image_file_as_premul(&webp_path).expect("webp file decode");
        assert_eq!((ww, wh), (3, 2));
        assert_eq!(&wpx[0..4], &[200, 100, 50, 255]);

        let txt_path = root.join("notes.txt");
        fs::write(&txt_path, b"not an image").unwrap();
        assert!(load_image_file_as_premul(&txt_path).is_none());
        assert!(decode_clipboard_image_bytes(b"not an image").is_none());

        let color_img = egui::ColorImage::from_rgba_unmultiplied(
            [2, 1],
            &[255, 0, 0, 255, 255, 255, 255, 128],
        );
        let (cw, ch, cpx) = color_image_to_premul(&color_img).expect("color image");
        assert_eq!((cw, ch), (2, 1));
        assert_eq!(&cpx[0..4], &[255, 0, 0, 255]);
        assert_eq!(cpx[7], 128);
        assert!(cpx[4] <= cpx[7] && cpx[5] <= cpx[7] && cpx[6] <= cpx[7]);

        let _ = fs::remove_dir_all(&root);
    }
}
