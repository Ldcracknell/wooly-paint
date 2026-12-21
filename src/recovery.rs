use crate::document::Document;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static MANIFEST_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecoveryEntry {
    pub tab_id: u64,
    pub file_name: String,
    pub original_path: Option<PathBuf>,
    pub title: String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecoveryManifest {
    pub entries: Vec<RecoveryEntry>,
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
fn read_manifest(dir: &Path) -> RecoveryManifest {
    std::fs::read(dir.join("manifest.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
fn write_manifest(dir: &Path, m: &RecoveryManifest) -> Result<()> {
    let path = dir.join("manifest.json");
    let tmp = dir.join("manifest.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(m)?)?;
    #[cfg(windows)]
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    std::fs::rename(tmp, path)?;
    Ok(())
}

pub fn write_recovery_entry(dir: &Path, tab_id: u64, doc: &Document, title: String) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    doc.save_ora(&dir.join(format!("tab_{tab_id}.ora")))?;
    let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut m = read_manifest(dir);
    let e = RecoveryEntry {
        tab_id,
        file_name: format!("tab_{tab_id}.ora"),
        original_path: doc.path.clone(),
        title,
    };
    if let Some(old) = m.entries.iter_mut().find(|x| x.tab_id == tab_id) {
        *old = e
    } else {
        m.entries.push(e)
    }
    write_manifest(dir, &m)
}
pub fn remove_recovery_entry(dir: &Path, tab_id: u64) {
    let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    match std::fs::remove_file(dir.join(format!("tab_{tab_id}.ora"))) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(_) => (),
    }
    let mut m = read_manifest(dir);
    m.entries.retain(|e| e.tab_id != tab_id);
    if m.entries.is_empty() {
        let _ = std::fs::remove_file(dir.join("manifest.json"));
    } else {
        let _ = write_manifest(dir, &m);
    }
}
pub fn load_recovery_entries(dir: &Path) -> Vec<(RecoveryEntry, Document)> {
    read_manifest(dir)
        .entries
        .into_iter()
        .filter_map(|e| {
            let p = Path::new(&e.file_name);
            if p.components().count() != 1
                || p.file_name().and_then(|n| n.to_str()) != Some(e.file_name.as_str())
                || e.file_name.contains("..")
            {
                return None;
            }
            let mut d = Document::load_ora(&dir.join(&e.file_name)).ok()?;
            d.path = e.original_path.clone();
            Some((e, d))
        })
        .collect()
}
pub fn clear_recovery_dir(dir: &Path) {
    let _guard = MANIFEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(items) = std::fs::read_dir(dir) {
        for item in items.flatten() {
            if item.path().extension().is_some_and(|e| e == "ora") {
                let _ = std::fs::remove_file(item.path());
            }
        }
    }
    let _ = std::fs::remove_file(dir.join("manifest.json"));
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
        });
        m.entries.push(RecoveryEntry {
            tab_id: 9,
            file_name: "missing.ora".into(),
            original_path: None,
            title: "missing".into(),
        });
        m.entries.push(RecoveryEntry {
            tab_id: 10,
            file_name: "corrupt.ora".into(),
            original_path: None,
            title: "corrupt".into(),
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
}
