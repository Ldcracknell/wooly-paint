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
static CLEAR_EPOCH: LazyLock<Mutex<HashMap<PathBuf, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static TAB_CANCEL: LazyLock<Mutex<HashMap<(PathBuf, u64), u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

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
        let _ = write_manifest(dir, &manifest);
    }
    manifest
}

fn read_manifest(dir: &Path) -> RecoveryManifest {
    let path = dir.join("manifest.json");
    match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(m) => m,
            Err(_) => rebuild_manifest_after_corruption(dir, &path),
        },
        Err(_) => RecoveryManifest::default(),
    }
}

fn write_manifest(dir: &Path, m: &RecoveryManifest) -> Result<()> {
    use std::io::Write;
    let path = dir.join("manifest.json");
    let n = MANIFEST_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".manifest.json.wooly-tmp-{}-{n}",
        std::process::id()
    ));
    let result = (|| -> Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(m)?)?;
        file.sync_all()?;
        if path.exists() && !path.is_file() {
            anyhow::bail!("manifest path {} is not a regular file", path.display());
        }
        std::fs::rename(&tmp, &path)?;
        #[cfg(not(windows))]
        if let Ok(dir_file) = std::fs::File::open(dir) {
            let _ = dir_file.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Capture the cancellation state for a recovery write to `tab_id` in `dir`.
pub fn recovery_token(dir: &Path, tab_id: u64) -> RecoveryToken {
    let key = dir.to_path_buf();
    let clear_epoch = *CLEAR_EPOCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .unwrap_or(&0);
    let tab_cancel = *TAB_CANCEL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(key, tab_id))
        .unwrap_or(&0);
    RecoveryToken {
        clear_epoch,
        tab_cancel,
    }
}

fn token_is_current(dir: &Path, tab_id: u64, token: RecoveryToken) -> bool {
    let key = dir.to_path_buf();
    let clear_epoch = *CLEAR_EPOCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .unwrap_or(&0);
    if clear_epoch != token.clear_epoch {
        return false;
    }
    let current = *TAB_CANCEL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(key, tab_id))
        .unwrap_or(&0);
    current == token.tab_cancel
}

pub fn recovery_token_is_current(dir: &Path, tab_id: u64, token: RecoveryToken) -> bool {
    token_is_current(dir, tab_id, token)
}

pub fn write_recovery_entry_with_token(
    dir: &Path,
    tab_id: u64,
    doc: &Document,
    title: String,
    token: RecoveryToken,
) -> Result<()> {
    if !token_is_current(dir, tab_id, token) {
        anyhow::bail!("recovery write cancelled");
    }
    std::fs::create_dir_all(dir)?;
    let session = session_id();
    let file_name = format!("tab_{session}_{tab_id}.ora");
    let file_path = dir.join(&file_name);
    doc.save_ora(&file_path)?;
    let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !token_is_current(dir, tab_id, token) {
        let _ = std::fs::remove_file(&file_path);
        anyhow::bail!("recovery write cancelled");
    }
    let mut m = read_manifest(dir);
    let e = RecoveryEntry {
        tab_id,
        file_name: file_name.clone(),
        original_path: doc.path.clone(),
        title,
        session_id: session,
    };
    if let Some(old) = m
        .entries
        .iter_mut()
        .find(|x| x.session_id == session && x.tab_id == tab_id)
    {
        *old = e
    } else {
        m.entries.push(e)
    }
    if let Err(err) = write_manifest(dir, &m) {
        let _ = std::fs::remove_file(&file_path);
        return Err(err);
    }
    Ok(())
}

pub fn remove_recovery_entry(dir: &Path, tab_id: u64) {
    let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    *TAB_CANCEL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry((dir.to_path_buf(), tab_id))
        .or_insert(0) += 1;
    let session = session_id();
    let mut m = read_manifest(dir);
    let mut removed_files = Vec::new();
    m.entries.retain(|e| {
        let remove = e.session_id == session && e.tab_id == tab_id;
        if remove && valid_entry_file_name(&e.file_name) {
            removed_files.push(e.file_name.clone());
        }
        !remove
    });
    for name in removed_files {
        let _ = std::fs::remove_file(dir.join(name));
    }
    if m.entries.is_empty() {
        let _ = std::fs::remove_file(dir.join("manifest.json"));
    } else {
        let _ = write_manifest(dir, &m);
    }
}

/// Load only manifest metadata without decoding any ORA archives.
pub fn load_recovery_manifest(dir: &Path) -> Vec<RecoveryEntry> {
    let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    read_manifest(dir)
        .entries
        .into_iter()
        .filter(|e| valid_entry_file_name(&e.file_name))
        .collect()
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

pub fn load_recovery_entries(dir: &Path) -> Vec<(RecoveryEntry, Document)> {
    load_recovery_manifest(dir)
        .into_iter()
        .filter_map(|e| {
            let d = load_recovery_document(dir, &e)?;
            Some((e, d))
        })
        .collect()
}

pub fn clear_recovery_dir(dir: &Path) {
    let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    *CLEAR_EPOCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(dir.to_path_buf())
        .or_insert(0) += 1;
    if let Ok(items) = std::fs::read_dir(dir) {
        for item in items.flatten() {
            let path = item.path();
            if !path.is_file() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let is_recovery_file = path
                .extension()
                .is_some_and(|e| e == "ora" || e == "tmp")
                || name.starts_with("manifest.json")
                || name.contains(".wooly-tmp-");
            if is_recovery_file {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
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
}
