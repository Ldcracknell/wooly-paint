use crate::document::Document;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static MANIFEST_LOCK: Mutex<()> = Mutex::new(());
static MANIFEST_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const TAB_CANCEL_CAP: usize = 1024;
const ABSENT_TAB_BIT: u64 = 1 << 63;

#[derive(Default)]
struct CancelState {
    // Per-dir clear epochs are kept for the process lifetime: dropping an entry would reset the
    // epoch to 0 and let stale pre-clear tokens match again. Production has a single recovery dir.
    clear_epoch: HashMap<PathBuf, u64>,
    tab_cancel: HashMap<PathBuf, HashMap<u64, u64>>,
    // Absent-tab tokens use a high-bit namespace so they can never collide with per-tab counters.
    tab_floor: HashMap<PathBuf, u64>,
    next_epoch: u64,
    next_tab_cancel: u64,
}

static CANCEL_STATE: LazyLock<Mutex<CancelState>> =
    LazyLock::new(|| Mutex::new(CancelState::default()));

impl CancelState {
    fn clear_epoch(&self, dir: &Path) -> u64 {
        self.clear_epoch.get(dir).copied().unwrap_or(0)
    }

    fn tab_cancel(&self, dir: &Path, tab_id: u64) -> u64 {
        match self.tab_cancel.get(dir).and_then(|tabs| tabs.get(&tab_id)) {
            Some(&value) => value,
            None => self.tab_floor.get(dir).copied().unwrap_or(0),
        }
    }

    fn bump_clear_epoch(&mut self, dir: &Path) {
        self.next_epoch += 1;
        let epoch = self.next_epoch;
        self.clear_epoch.insert(dir.to_path_buf(), epoch);
    }

    fn bump_tab_cancel(&mut self, dir: &Path, tab_id: u64) {
        self.next_tab_cancel += 1;
        let value = self.next_tab_cancel;
        let tabs = self.tab_cancel.entry(dir.to_path_buf()).or_default();
        if let Some(slot) = tabs.get_mut(&tab_id) {
            *slot = value;
            return;
        }
        if tabs.len() >= TAB_CANCEL_CAP {
            // Raising the absent-tab floor prevents a stale token for the evicted tab (or one
            // minted while absent) from matching again; absent-tab tokens minted before eviction
            // are conservatively cancelled, which only happens past the 1024-tab cap.
            if let Some((&old_tab, &old_value)) = tabs.iter().min_by_key(|(_, &v)| v) {
                tabs.remove(&old_tab);
                let floor = self.tab_floor.entry(dir.to_path_buf()).or_insert(0);
                *floor = (*floor).max(ABSENT_TAB_BIT | old_value);
            }
        }
        tabs.insert(tab_id, value);
    }
}

/// Cancellation token captured when a recovery write is requested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecoveryToken {
    clear_epoch: u64,
    tab_cancel: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecoveryEntry {
    pub tab_id: u64,
    pub file_name: String,
    pub original_path: Option<PathBuf>,
    pub title: String,
    #[serde(default)]
    pub session_id: u64,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecoveryManifest {
    pub entries: Vec<RecoveryEntry>,
}

fn session_id() -> u64 {
    static SESSION: OnceLock<u64> = OnceLock::new();
    *SESSION.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let pid = std::process::id() as u64;
        let marker = 0u8;
        let addr = &marker as *const u8 as u64;
        (nanos.rotate_left(17) ^ pid.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ addr) | 1
    })
}

pub fn recovery_dir() -> PathBuf {
    static RECOVERY_DIR: OnceLock<PathBuf> = OnceLock::new();
    RECOVERY_DIR
        .get_or_init(|| {
            #[cfg(windows)]
            {
                let base = std::env::var_os("APPDATA")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                base.join("wooly-paint").join("recovery")
            }
            #[cfg(not(windows))]
            {
                let base = std::env::var_os("XDG_CONFIG_HOME")
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        std::env::var_os("HOME")
                            .map(PathBuf::from)
                            .unwrap_or_else(|| PathBuf::from("."))
                            .join(".config")
                    });
                base.join("wooly-paint").join("recovery")
            }
        })
        .clone()
}

fn valid_entry_file_name(name: &str) -> bool {
    let p = Path::new(name);
    p.components().count() == 1
        && p.file_name().and_then(|n| n.to_str()) == Some(name)
        && !name.contains("..")
}

fn parse_recovery_file_name(name: &str) -> Option<(u64, u64)> {
    let rest = name.strip_prefix("tab_")?.strip_suffix(".ora")?;
    if let Some((session, tab)) = rest.rsplit_once('_') {
        Some((session.parse().ok()?, tab.parse().ok()?))
    } else {
        Some((0, rest.parse().ok()?))
    }
}

fn rebuild_manifest_after_corruption(dir: &Path, manifest_path: &Path) -> RecoveryManifest {
    let n = MANIFEST_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let backup = dir.join(format!("manifest.json.corrupt-{}-{n}", std::process::id()));
    let _ = std::fs::rename(manifest_path, &backup);
    let mut entries = Vec::new();
    if let Ok(items) = std::fs::read_dir(dir) {
        for item in items.flatten() {
            let path = item.path();
            if path.extension().and_then(|e| e.to_str()) != Some("ora") {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some((session_id, tab_id)) = parse_recovery_file_name(name) else {
                continue;
            };
            entries.push(RecoveryEntry {
                tab_id,
                file_name: name.to_string(),
                original_path: None,
                title: format!("Recovered tab {tab_id}"),
                session_id,
            });
        }
    }
    entries.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    let manifest = RecoveryManifest { entries };
    if !manifest.entries.is_empty() {
        let _ = write_manifest_locked(dir, &manifest);
    }
    manifest
}

fn read_manifest_locked(dir: &Path) -> (RecoveryManifest, bool) {
    let path = dir.join("manifest.json");
    match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(m) => (m, false),
            Err(_) => (rebuild_manifest_after_corruption(dir, &path), true),
        },
        Err(_) => (RecoveryManifest::default(), false),
    }
}

#[cfg(test)]
fn read_manifest(dir: &Path) -> RecoveryManifest {
    let (m, rebuilt) = {
        let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        read_manifest_locked(dir)
    };
    if rebuilt {
        sync_manifest(dir);
    }
    m
}

fn write_manifest_locked(dir: &Path, m: &RecoveryManifest) -> Result<()> {
    use std::io::Write;
    let path = dir.join("manifest.json");
    let n = MANIFEST_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".manifest.json.wooly-tmp-{}-{n}",
        std::process::id()
    ));
    let result = (|| -> Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec(m)?)?;
        if std::fs::metadata(&path).is_ok_and(|meta| !meta.is_file()) {
            anyhow::bail!("manifest path {} is not a regular file", path.display());
        }
        std::fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn sync_manifest(dir: &Path) {
    let path = dir.join("manifest.json");
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path) {
        let _ = file.sync_all();
    }
    #[cfg(not(windows))]
    if let Ok(dir_file) = std::fs::File::open(dir) {
        let _ = dir_file.sync_all();
    }
}

#[cfg(test)]
fn write_manifest(dir: &Path, m: &RecoveryManifest) -> Result<()> {
    let result = {
        let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        write_manifest_locked(dir, m)
    };
    if result.is_ok() {
        sync_manifest(dir);
    }
    result
}

/// Capture the cancellation state for a recovery write to `tab_id` in `dir`.
pub fn recovery_token(dir: &Path, tab_id: u64) -> RecoveryToken {
    let state = CANCEL_STATE.lock().unwrap_or_else(|e| e.into_inner());
    RecoveryToken {
        clear_epoch: state.clear_epoch(dir),
        tab_cancel: state.tab_cancel(dir, tab_id),
    }
}

pub fn recovery_token_is_current(dir: &Path, tab_id: u64, token: RecoveryToken) -> bool {
    let state = CANCEL_STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.clear_epoch(dir) == token.clear_epoch && state.tab_cancel(dir, tab_id) == token.tab_cancel
}

pub fn write_recovery_entry_with_token(
    dir: &Path,
    tab_id: u64,
    doc: &Document,
    title: String,
    token: RecoveryToken,
) -> Result<()> {
    if !recovery_token_is_current(dir, tab_id, token) {
        anyhow::bail!("recovery write cancelled");
    }
    std::fs::create_dir_all(dir)?;
    let session = session_id();
    let file_name = format!("tab_{session}_{tab_id}.ora");
    let file_path = dir.join(&file_name);
    // Recovery archives are only read by load_ora, which ignores merged image and thumbnail.
    doc.save_ora_recovery(&file_path)?;
    let wrote = {
        let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !recovery_token_is_current(dir, tab_id, token) {
            let _ = std::fs::remove_file(&file_path);
            anyhow::bail!("recovery write cancelled");
        }
        let (mut m, rebuilt) = read_manifest_locked(dir);
        let e = RecoveryEntry {
            tab_id,
            file_name,
            original_path: doc.path.clone(),
            title,
            session_id: session,
        };
        let unchanged = match m
            .entries
            .iter_mut()
            .find(|x| x.session_id == session && x.tab_id == tab_id)
        {
            Some(old) => {
                let same = *old == e;
                if !same {
                    *old = e;
                }
                same
            }
            None => {
                m.entries.push(e);
                false
            }
        };
        let mut wrote = rebuilt;
        if !unchanged {
            if let Err(err) = write_manifest_locked(dir, &m) {
                let _ = std::fs::remove_file(&file_path);
                return Err(err);
            }
            wrote = true;
        }
        wrote
    };
    if wrote {
        sync_manifest(dir);
    }
    Ok(())
}

/// Cancel in-flight recovery writes for the given tabs without touching the manifest.
pub fn cancel_recovery_tabs(dir: &Path, tab_ids: &[u64]) {
    if tab_ids.is_empty() {
        return;
    }
    let mut state = CANCEL_STATE.lock().unwrap_or_else(|e| e.into_inner());
    for &tab_id in tab_ids {
        state.bump_tab_cancel(dir, tab_id);
    }
}

/// Remove manifest entries and `.ora` files for the given tabs in one manifest update.
pub fn remove_recovery_entries(dir: &Path, tab_ids: &[u64]) {
    if tab_ids.is_empty() {
        return;
    }
    let manifest_path = dir.join("manifest.json");
    let session = session_id();
    let wrote = {
        let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if std::fs::symlink_metadata(&manifest_path).is_err() {
            return;
        }
        let (mut m, rebuilt) = read_manifest_locked(dir);
        let before = m.entries.len();
        m.entries.retain(|e| {
            let remove = e.session_id == session && tab_ids.contains(&e.tab_id);
            if remove && valid_entry_file_name(&e.file_name) {
                let _ = std::fs::remove_file(dir.join(&e.file_name));
            }
            !remove
        });
        if m.entries.is_empty() {
            let _ = std::fs::remove_file(&manifest_path);
            false
        } else if m.entries.len() != before {
            write_manifest_locked(dir, &m).is_ok()
        } else {
            rebuilt
        }
    };
    if wrote {
        sync_manifest(dir);
    }
}

#[cfg(test)]
pub fn remove_recovery_entry(dir: &Path, tab_id: u64) {
    cancel_recovery_tabs(dir, &[tab_id]);
    remove_recovery_entries(dir, &[tab_id]);
}

/// Load only manifest metadata without decoding any ORA archives.
pub fn load_recovery_manifest(dir: &Path) -> Vec<RecoveryEntry> {
    let (mut m, rebuilt) = {
        let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        read_manifest_locked(dir)
    };
    if rebuilt {
        sync_manifest(dir);
    }
    m.entries.retain(|e| valid_entry_file_name(&e.file_name));
    m.entries
}

/// Decode one recovery entry on demand.
pub fn load_recovery_document(dir: &Path, entry: &RecoveryEntry) -> Option<Document> {
    if !valid_entry_file_name(&entry.file_name) {
        return None;
    }
    let mut d = Document::load_ora(&dir.join(&entry.file_name)).ok()?;
    d.path = entry.original_path.clone();
    Some(d)
}

#[cfg(test)]
pub fn load_recovery_entries(dir: &Path) -> Vec<(RecoveryEntry, Document)> {
    load_recovery_manifest(dir)
        .into_iter()
        .filter_map(|e| {
            let d = load_recovery_document(dir, &e)?;
            Some((e, d))
        })
        .collect()
}

/// Invalidate all recovery tokens for `dir` without touching the filesystem.
pub fn cancel_recovery_dir(dir: &Path) {
    let mut state = CANCEL_STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.bump_clear_epoch(dir);
    state.tab_cancel.remove(dir);
    state.tab_floor.remove(dir);
}

/// Delete recovery files in `dir` without changing cancellation state.
pub fn purge_recovery_dir(dir: &Path) {
    let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(items) = std::fs::read_dir(dir) else {
        return;
    };
    let mut removals = Vec::new();
    for item in items.flatten() {
        let path = item.path();
        if !path.is_file() {
            continue;
        }
        let name = item.file_name();
        let name = name.to_str().unwrap_or("");
        let is_recovery_file = path
            .extension()
            .is_some_and(|e| e == "ora" || e == "tmp")
            || name.starts_with("manifest.json")
            || name.contains(".wooly-tmp-");
        if is_recovery_file {
            removals.push(path);
        }
    }
    for path in removals {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
pub fn clear_recovery_dir(dir: &Path) {
    cancel_recovery_dir(dir);
    purge_recovery_dir(dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use std::time::{SystemTime, UNIX_EPOCH};
    fn dir() -> PathBuf {
        std::env::temp_dir().join(format!(
            "wp-recovery-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }
    fn write_recovery_entry(dir: &Path, tab_id: u64, doc: &Document, title: String) -> Result<()> {
        write_recovery_entry_with_token(dir, tab_id, doc, title, recovery_token(dir, tab_id))
    }
    #[test]
    fn roundtrip_lifecycle_and_bad_entries() {
        let d = dir();
        let mut doc = Document::new(2, 2);
        doc.path = Some(PathBuf::from("original.ora"));
        write_recovery_entry(&d, 7, &doc, "Draft".into()).unwrap();
        write_recovery_entry(&d, 7, &doc, "Updated".into()).unwrap();
        let got = load_recovery_entries(&d);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0.title, "Updated");
        assert_eq!(got[0].1.path, doc.path);
        let mut m = read_manifest(&d);
        m.entries.push(RecoveryEntry {
            tab_id: 8,
            file_name: "../outside.ora".into(),
            original_path: None,
            title: "bad".into(),
            session_id: 0,
        });
        m.entries.push(RecoveryEntry {
            tab_id: 9,
            file_name: "missing.ora".into(),
            original_path: None,
            title: "missing".into(),
            session_id: 0,
        });
        m.entries.push(RecoveryEntry {
            tab_id: 10,
            file_name: "corrupt.ora".into(),
            original_path: None,
            title: "corrupt".into(),
            session_id: 0,
        });
        std::fs::write(d.join("corrupt.ora"), b"bad").unwrap();
        write_manifest(&d, &m).unwrap();
        assert_eq!(load_recovery_entries(&d).len(), 1);
        write_manifest(
            &d,
            &RecoveryManifest {
                entries: vec![m.entries[0].clone()],
            },
        )
        .unwrap();
        remove_recovery_entry(&d, 7);
        assert!(load_recovery_entries(&d).is_empty());
        assert!(!d.join("manifest.json").exists());
        write_recovery_entry(&d, 11, &doc, "clear".into()).unwrap();
        clear_recovery_dir(&d);
        assert!(!d.join("manifest.json").exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn session_nonce_prevents_overwriting_other_session_entries() {
        let d = dir();
        let mut doc = Document::new(2, 2);
        doc.path = Some(PathBuf::from("original.ora"));
        std::fs::create_dir_all(&d).unwrap();
        let legacy_doc = Document::new(2, 2);
        legacy_doc.save_ora(&d.join("tab_1.ora")).unwrap();
        write_manifest(
            &d,
            &RecoveryManifest {
                entries: vec![RecoveryEntry {
                    tab_id: 1,
                    file_name: "tab_1.ora".into(),
                    original_path: None,
                    title: "Old".into(),
                    session_id: 0,
                }],
            },
        )
        .unwrap();

        write_recovery_entry(&d, 1, &doc, "New".into()).unwrap();
        let m = read_manifest(&d);
        assert_eq!(m.entries.len(), 2);
        assert!(m
            .entries
            .iter()
            .any(|e| e.session_id == 0 && e.file_name == "tab_1.ora"));
        assert!(m
            .entries
            .iter()
            .any(|e| e.session_id == session_id() && e.tab_id == 1));
        assert!(d.join("tab_1.ora").is_file());

        remove_recovery_entry(&d, 1);
        let m = read_manifest(&d);
        assert_eq!(m.entries.len(), 1);
        assert_eq!(m.entries[0].file_name, "tab_1.ora");
        assert!(d.join("tab_1.ora").is_file());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn stale_token_cancels_in_flight_recovery_write() {
        let d = dir();
        let doc = Document::new(2, 2);
        let token = recovery_token(&d, 5);
        remove_recovery_entry(&d, 5);
        assert!(write_recovery_entry_with_token(&d, 5, &doc, "Stale".into(), token).is_err());
        assert!(read_manifest(&d).entries.is_empty());
        assert!(!d.join(format!("tab_{}_5.ora", session_id())).exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn corrupt_manifest_is_backed_up_and_rebuilt_from_ora_files() {
        let d = dir();
        let doc = Document::new(2, 2);
        write_recovery_entry(&d, 3, &doc, "Draft".into()).unwrap();
        std::fs::write(d.join("manifest.json"), b"{not json").unwrap();
        let entries = load_recovery_manifest(&d);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].tab_id, 3);
        assert!(std::fs::read_dir(&d).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("manifest.json.corrupt-")
        }));
        let loaded = load_recovery_entries(&d);
        assert_eq!(loaded.len(), 1);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn clear_recovery_dir_removes_tmp_and_backup_leftovers() {
        let d = dir();
        let doc = Document::new(2, 2);
        write_recovery_entry(&d, 4, &doc, "Draft".into()).unwrap();
        std::fs::write(d.join(".manifest.json.wooly-tmp-1-0"), b"x").unwrap();
        std::fs::write(d.join("manifest.json.tmp"), b"x").unwrap();
        std::fs::write(d.join(".tab_1.ora.wooly-tmp-1-0"), b"x").unwrap();
        std::fs::write(d.join("manifest.json.corrupt-1-0"), b"x").unwrap();
        clear_recovery_dir(&d);
        let leftovers: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn manifest_only_load_does_not_decode_ora() {
        let d = dir();
        let doc = Document::new(2, 2);
        write_recovery_entry(&d, 6, &doc, "Lazy".into()).unwrap();
        let m = read_manifest(&d);
        std::fs::write(d.join(&m.entries[0].file_name), b"not a zip").unwrap();
        let entries = load_recovery_manifest(&d);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "Lazy");
        assert!(load_recovery_document(&d, &entries[0]).is_none());
        assert!(load_recovery_entries(&d).is_empty());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn write_manifest_rejects_directory_destination() {
        let d = dir();
        std::fs::create_dir_all(d.join("manifest.json")).unwrap();
        let err = write_manifest(&d, &RecoveryManifest::default()).unwrap_err();
        assert!(err.to_string().contains("not a regular file"));
        assert!(d.join("manifest.json").is_dir());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn write_manifest_emits_compact_json() {
        let d = dir();
        std::fs::create_dir_all(&d).unwrap();
        let m = RecoveryManifest {
            entries: vec![RecoveryEntry {
                tab_id: 1,
                file_name: "tab_1_1.ora".into(),
                original_path: Some(PathBuf::from("a.ora")),
                title: "A".into(),
                session_id: 1,
            }],
        };
        write_manifest(&d, &m).unwrap();
        let bytes = std::fs::read(d.join("manifest.json")).unwrap();
        assert_eq!(bytes, serde_json::to_vec(&m).unwrap());
        assert!(!bytes.contains(&b'\n'));
        assert_eq!(read_manifest(&d), m);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn remove_recovery_entry_fast_path_skips_manifest_rewrite() {
        let d = dir();
        let doc = Document::new(2, 2);
        write_recovery_entry(&d, 1, &doc, "A".into()).unwrap();
        write_recovery_entry(&d, 2, &doc, "B".into()).unwrap();
        let manifest_path = d.join("manifest.json");
        let pretty = serde_json::to_vec_pretty(&read_manifest(&d)).unwrap();
        std::fs::write(&manifest_path, &pretty).unwrap();

        let token = recovery_token(&d, 999);
        remove_recovery_entry(&d, 999);
        assert!(!recovery_token_is_current(&d, 999, token));
        assert_eq!(std::fs::read(&manifest_path).unwrap(), pretty);

        let missing = dir();
        let token = recovery_token(&missing, 4);
        remove_recovery_entry(&missing, 4);
        assert!(!recovery_token_is_current(&missing, 4, token));
        assert!(!missing.join("manifest.json").exists());
        let _ = std::fs::remove_dir_all(d);
        let _ = std::fs::remove_dir_all(missing);
    }

    #[test]
    fn write_recovery_entry_skips_rewrite_when_metadata_unchanged() {
        let d = dir();
        let mut doc = Document::new(2, 2);
        doc.path = Some(PathBuf::from("original.ora"));
        write_recovery_entry(&d, 5, &doc, "Same".into()).unwrap();
        let manifest_path = d.join("manifest.json");
        let pretty = serde_json::to_vec_pretty(&read_manifest(&d)).unwrap();
        std::fs::write(&manifest_path, &pretty).unwrap();

        write_recovery_entry(&d, 5, &doc, "Same".into()).unwrap();
        assert_eq!(std::fs::read(&manifest_path).unwrap(), pretty);

        write_recovery_entry(&d, 5, &doc, "Changed".into()).unwrap();
        let compact = std::fs::read(&manifest_path).unwrap();
        assert_ne!(compact, pretty);
        assert_eq!(read_manifest(&d).entries[0].title, "Changed");
        assert!(d.join(format!("tab_{}_5.ora", session_id())).is_file());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn tab_cancel_map_is_bounded_and_cleared_with_dir() {
        let d = dir();
        std::fs::create_dir_all(&d).unwrap();
        let stale = recovery_token(&d, 1);
        remove_recovery_entry(&d, 1);
        assert!(!recovery_token_is_current(&d, 1, stale));

        let never_removed = recovery_token(&d, 999_999);
        for tab_id in 2..=(TAB_CANCEL_CAP as u64 + 5) {
            remove_recovery_entry(&d, tab_id);
        }
        {
            let state = CANCEL_STATE.lock().unwrap();
            assert!(state.tab_cancel.get(&d).unwrap().len() <= TAB_CANCEL_CAP);
        }
        assert!(!recovery_token_is_current(&d, 1, stale));
        assert!(!recovery_token_is_current(&d, 999_999, never_removed));
        let fresh = recovery_token(&d, 1);
        assert!(recovery_token_is_current(&d, 1, fresh));
        let fresh_other = recovery_token(&d, 999_999);
        assert!(recovery_token_is_current(&d, 999_999, fresh_other));

        clear_recovery_dir(&d);
        assert!(!recovery_token_is_current(&d, 1, fresh));
        {
            let state = CANCEL_STATE.lock().unwrap();
            assert!(!state.tab_cancel.contains_key(&d));
            assert!(!state.tab_floor.contains_key(&d));
        }
        let after_clear = recovery_token(&d, 1);
        assert!(recovery_token_is_current(&d, 1, after_clear));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn tokens_are_scoped_to_their_tab() {
        let d = dir();
        std::fs::create_dir_all(&d).unwrap();
        let absent = recovery_token(&d, 2);
        remove_recovery_entry(&d, 1);
        let cancelled = recovery_token(&d, 1);
        assert!(!recovery_token_is_current(&d, 1, absent));
        assert!(!recovery_token_is_current(&d, 2, cancelled));
        assert!(recovery_token_is_current(&d, 2, absent));
        assert!(recovery_token_is_current(&d, 1, cancelled));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn remove_recovery_entry_cleans_empty_manifest_and_broken_symlink() {
        let d = dir();
        std::fs::create_dir_all(&d).unwrap();
        write_manifest(&d, &RecoveryManifest::default()).unwrap();
        assert!(d.join("manifest.json").is_file());
        remove_recovery_entry(&d, 1);
        assert!(!d.join("manifest.json").exists());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(d.join("missing-target"), d.join("manifest.json")).unwrap();
            remove_recovery_entry(&d, 1);
            assert!(std::fs::symlink_metadata(d.join("manifest.json")).is_err());
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn recovery_write_roundtrips_layers_without_preview_entries() {
        let d = dir();
        let mut doc = Document::new(9, 7);
        let raw0: Vec<u8> = (0..9 * 7)
            .flat_map(|i| {
                [
                    ((i * 7) & 0xff) as u8,
                    ((i * 3) & 0xff) as u8,
                    ((i * 5) & 0xff) as u8,
                    255,
                ]
            })
            .collect();
        doc.layers[0].pixels.copy_from_slice(&raw0);
        doc.layers[0].name = "Bg & <0>".into();
        doc.add_layer();
        let mut raw1 = vec![0u8; 9 * 7 * 4];
        for i in 0..9 * 7 {
            let straight = [
                ((i * 17) & 0xff) as u8,
                ((i * 9) & 0xff) as u8,
                ((i * 5) & 0xff) as u8,
                128,
            ];
            let p = crate::document::straight_to_premul(&straight);
            raw1[i * 4..i * 4 + 4].copy_from_slice(&p);
        }
        doc.layers[1].pixels.copy_from_slice(&raw1);
        doc.layers[1].name = "Top".into();
        doc.layers[1].opacity = 0.6;
        doc.layers[1].blend = crate::document::BlendMode::Multiply;
        doc.layers[1].alpha_lock = true;
        doc.layers[1].locked = true;
        doc.layers[1].visible = false;
        doc.path = Some(PathBuf::from("original.ora"));

        write_recovery_entry(&d, 7, &doc, "Draft".into()).unwrap();
        let entry = load_recovery_manifest(&d).remove(0);
        let recovery_path = d.join(&entry.file_name);
        {
            let file = std::fs::File::open(&recovery_path).unwrap();
            let mut zip = zip::ZipArchive::new(file).unwrap();
            for name in [
                "mimetype",
                "data/layer0.png",
                "data/layer1.png",
                "stack.xml",
            ] {
                assert!(zip.by_name(name).is_ok(), "missing {name}");
            }
            assert!(zip.by_name("mergedimage.png").is_err());
            assert!(zip.by_name("Thumbnails/thumbnail.png").is_err());
        }
        let full_path = d.join("full.ora");
        doc.save_ora(&full_path).unwrap();
        assert!(
            std::fs::metadata(&recovery_path).unwrap().len()
                < std::fs::metadata(&full_path).unwrap().len()
        );

        let recovered = load_recovery_document(&d, &entry).unwrap();
        assert_eq!((recovered.width, recovered.height), (9, 7));
        assert_eq!(recovered.path, doc.path);
        assert_eq!(recovered.layers.len(), 2);
        assert_eq!(recovered.layers[0].name, "Bg & <0>");
        assert_eq!(recovered.layers[1].name, "Top");
        assert!((recovered.layers[1].opacity - 0.6).abs() < 1e-6);
        assert_eq!(
            recovered.layers[1].blend,
            crate::document::BlendMode::Multiply
        );
        assert!(recovered.layers[1].alpha_lock && recovered.layers[1].locked);
        assert!(!recovered.layers[1].visible);
        let mut actual0 = vec![0u8; raw0.len()];
        recovered.layers[0].pixels.read_into(0, &mut actual0);
        assert_eq!(actual0, raw0);
        let mut actual1 = vec![0u8; raw1.len()];
        recovered.layers[1].pixels.read_into(0, &mut actual1);
        assert_eq!(actual1, raw1);
        let _ = std::fs::remove_dir_all(d);
    }

    fn bench_pattern_rgba(w: u32, h: u32) -> Vec<u8> {
        let mut raw = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let i = (y * w as usize + x) * 4;
                let a = if (x / 37 + y / 41) % 5 == 0 { 0 } else { 255 };
                raw[i] = ((x * 7 + y * 3) & 0xff) as u8;
                raw[i + 1] = ((x * 3 + y * 11) & 0xff) as u8;
                raw[i + 2] = ((x ^ y) & 0xff) as u8;
                raw[i + 3] = a;
            }
        }
        raw
    }

    #[test]
    #[ignore = "timing harness; run with cargo test --release -- --ignored --nocapture bench_recovery"]
    fn bench_recovery_write_4096() {
        for layers in [1usize, 2] {
            let d = dir();
            std::fs::create_dir_all(&d).unwrap();
            let mut doc = Document::new(4096, 4096);
            doc.layers[0]
                .pixels
                .copy_from_slice(&bench_pattern_rgba(4096, 4096));
            if layers == 2 {
                doc.add_layer();
                doc.layers[1].pixels.fill_color([10, 120, 200, 255]);
            }
            let full_path = d.join("full.ora");
            let mut full_times = Vec::new();
            let mut full_size = 0;
            for run in 0..3 {
                let t = std::time::Instant::now();
                doc.save_ora(&full_path).unwrap();
                let elapsed = t.elapsed();
                full_times.push(elapsed);
                full_size = std::fs::metadata(&full_path).unwrap().len();
                println!(
                    "bench full ora save 4096 {layers} layer(s) run {run}: {elapsed:?} size={full_size}"
                );
            }
            full_times.sort();
            println!(
                "bench full ora save 4096 {layers} layer(s) median: {:?} size={full_size}",
                full_times[1]
            );
            let mut times = Vec::new();
            let mut size = 0;
            for run in 0..3 {
                let token = recovery_token(&d, 1);
                let t = std::time::Instant::now();
                write_recovery_entry_with_token(&d, 1, &doc, "Bench".into(), token).unwrap();
                let elapsed = t.elapsed();
                times.push(elapsed);
                size = std::fs::metadata(d.join(format!("tab_{}_1.ora", session_id())))
                    .unwrap()
                    .len();
                println!(
                    "bench recovery write 4096 {layers} layer(s) run {run}: {elapsed:?} size={size}"
                );
            }
            times.sort();
            println!(
                "bench recovery write 4096 {layers} layer(s) median: {:?} size={size}",
                times[1]
            );
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn clear_recovery_dir_keeps_unrelated_files() {
        let d = dir();
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("tab_1_1.ora"), b"x").unwrap();
        std::fs::write(d.join("manifest.json"), b"x").unwrap();
        std::fs::write(d.join("notes.txt"), b"keep").unwrap();
        clear_recovery_dir(&d);
        assert!(d.join("notes.txt").is_file());
        assert!(!d.join("tab_1_1.ora").exists());
        assert!(!d.join("manifest.json").exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn remove_recovery_entries_batches_and_cancels_tokens() {
        let d = dir();
        let doc = Document::new(4, 4);
        for tab_id in 1..=3 {
            write_recovery_entry(&d, tab_id, &doc, format!("Tab {tab_id}")).unwrap();
        }
        let t1 = recovery_token(&d, 1);
        let t2 = recovery_token(&d, 2);
        let t3 = recovery_token(&d, 3);
        cancel_recovery_tabs(&d, &[1, 3]);
        assert!(!recovery_token_is_current(&d, 1, t1));
        assert!(recovery_token_is_current(&d, 2, t2));
        assert!(!recovery_token_is_current(&d, 3, t3));
        assert_eq!(read_manifest(&d).entries.len(), 3);

        remove_recovery_entries(&d, &[1, 3]);
        let m = read_manifest(&d);
        assert_eq!(m.entries.len(), 1);
        assert_eq!(m.entries[0].tab_id, 2);
        assert!(!d.join(format!("tab_{}_1.ora", session_id())).exists());
        assert!(d.join(format!("tab_{}_2.ora", session_id())).is_file());
        assert!(!d.join(format!("tab_{}_3.ora", session_id())).exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn remove_recovery_entries_noop_when_manifest_missing() {
        let d = dir();
        std::fs::create_dir_all(&d).unwrap();
        remove_recovery_entries(&d, &[1, 2]);
        assert!(!d.join("manifest.json").exists());
        let missing = dir();
        remove_recovery_entries(&missing, &[1]);
        assert!(!missing.join("manifest.json").exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn clear_recovery_dir_splits_cancel_and_purge() {
        let d = dir();
        let doc = Document::new(4, 4);
        write_recovery_entry(&d, 1, &doc, "Draft".into()).unwrap();
        let token = recovery_token(&d, 1);
        cancel_recovery_dir(&d);
        assert!(!recovery_token_is_current(&d, 1, token));
        assert!(d.join("manifest.json").is_file());
        assert!(d.join(format!("tab_{}_1.ora", session_id())).is_file());
        purge_recovery_dir(&d);
        assert!(!d.join("manifest.json").exists());
        assert!(!d.join(format!("tab_{}_1.ora", session_id())).exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn concurrent_recovery_writes_are_serialized() {
        let d = dir();
        std::fs::create_dir_all(&d).unwrap();
        let doc = Document::new(4, 4);
        let handles: Vec<_> = (1..=4u64)
            .map(|tab_id| {
                let d = d.clone();
                let doc = doc.clone();
                std::thread::spawn(move || {
                    for round in 0..5 {
                        let token = recovery_token(&d, tab_id);
                        write_recovery_entry_with_token(
                            &d,
                            tab_id,
                            &doc,
                            format!("Tab {tab_id} round {round}"),
                            token,
                        )
                        .unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let m = read_manifest(&d);
        assert_eq!(m.entries.len(), 4);
        for tab_id in 1..=4u64 {
            let entry = m.entries.iter().find(|e| e.tab_id == tab_id).unwrap();
            assert_eq!(entry.title, format!("Tab {tab_id} round 4"));
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    #[ignore = "timing benchmark; run with --ignored --nocapture bench_recovery_manifest"]
    fn bench_recovery_manifest_removal() {
        let base = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("wp-bench-recovery-{}", std::process::id()));
        let make_dir = |label: &str| {
            let d = base.join(label);
            let _ = std::fs::remove_dir_all(&d);
            d
        };
        let make_entries = |d: &Path, count: u64| {
            let doc = Document::new(64, 64);
            for tab_id in 1..=count {
                write_recovery_entry(d, tab_id, &doc, format!("Tab {tab_id}")).unwrap();
            }
        };
        let d = make_dir("single");
        make_entries(&d, 8);
        let t = std::time::Instant::now();
        remove_recovery_entry(&d, 1);
        let single_ms = t.elapsed().as_secs_f64() * 1000.0;
        let t = std::time::Instant::now();
        remove_recovery_entry(&d, 999);
        let noop_ms = t.elapsed().as_secs_f64() * 1000.0;
        let _ = std::fs::remove_dir_all(&d);

        let d = make_dir("batch8");
        make_entries(&d, 8);
        let t = std::time::Instant::now();
        for tab_id in 1..=8 {
            remove_recovery_entry(&d, tab_id);
        }
        let batch8_ms = t.elapsed().as_secs_f64() * 1000.0;
        let _ = std::fs::remove_dir_all(&d);

        let missing = make_dir("missing");
        let t = std::time::Instant::now();
        remove_recovery_entry(&missing, 1);
        let missing_ms = t.elapsed().as_secs_f64() * 1000.0;
        let _ = std::fs::remove_dir_all(&base);
        println!(
            "BENCH recovery_manifest_removal single_ms={single_ms:.3} noop_ms={noop_ms:.3} batch8_ms={batch8_ms:.3} missing_ms={missing_ms:.3}"
        );
    }
}
