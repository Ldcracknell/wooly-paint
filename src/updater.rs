//! Check GitHub Releases and apply self-updates (Linux x86_64 tarball, Windows x86_64 zip).

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use semver::Version;
use serde::Deserialize;
use std::ffi::OsString;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tar::Archive;

const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_UPDATE_DOWNLOAD_BYTES: u64 = 150 * 1024 * 1024;

fn repo_slug() -> &'static str {
    option_env!("WOOLYPAINT_GITHUB_REPO").unwrap_or("Ldcracknell/wooly-paint")
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

/// Latest release info when a newer semver is published than this build.
#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub version: Version,
    #[allow(dead_code)]
    pub tag_name: String,
    pub release_page_url: String,
    pub download_url: String,
    #[allow(dead_code)]
    pub asset_name: String,
}

/// Outcome of comparing this build to GitHub's latest release.
#[derive(Debug, Clone)]
pub enum UpdateCheckResult {
    UpdateAvailable(UpdateInfo),
    /// Latest GitHub release tag matches or is older than this build.
    UpToDate {
        /// Semver from the release tag (for display).
        version: Version,
    },
}

/// Result of staging a downloaded update. The UI thread should persist settings and exit
/// (or spawn a relaunch helper, then exit) rather than having the updater kill the process.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum UpdateApplyResult {
    /// New binary is in place. Caller should save settings, spawn a relaunch helper, and exit.
    ReadyToRelaunch { exe: PathBuf, args: Vec<OsString> },
    /// Windows helper is waiting for this process to exit before replacing the locked `.exe`.
    ExitForWindowsReplace,
}

pub fn packaged_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("CARGO_PKG_VERSION must be semver")
}

fn parse_release_version(tag: &str) -> Result<Version> {
    let s = tag.strip_prefix('v').unwrap_or(tag);
    Version::parse(s).with_context(|| format!("invalid release tag {tag:?}"))
}

fn pick_asset(assets: &[GhAsset]) -> Option<&GhAsset> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        assets.iter().find(|a| {
            a.name.ends_with(".tar.gz")
                && a.name.contains("linux-arch")
                && a.name.contains("x86_64")
        })
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        assets.iter().find(|a| {
            a.name.ends_with(".zip") && a.name.contains("windows") && a.name.contains("x86_64")
        })
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64")
    )))]
    {
        let _ = assets;
        None
    }
}

/// `GET /repos/.../releases/latest`. Returns `Ok(None)` when unsupported or a newer release exists
/// but has no asset for this platform.
pub fn check_for_update() -> Result<Option<UpdateCheckResult>> {
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64")
    )))]
    {
        return Ok(None);
    }

    let url = format!(
        "https://api.github.com/repos/{}/releases/latest",
        repo_slug()
    );
    let release: GhRelease = http_agent()
        .get(&url)
        .set("Accept", "application/vnd.github+json")
        .set("User-Agent", USER_AGENT)
        .set("X-GitHub-Api-Version", "2022-11-28")
        .call()
        .context("GitHub API request failed")?
        .into_json()
        .context("parse GitHub release JSON")?;

    let remote_ver = parse_release_version(&release.tag_name)?;
    let current = packaged_version();
    if remote_ver <= current {
        return Ok(Some(UpdateCheckResult::UpToDate {
            version: remote_ver,
        }));
    }

    let Some(asset) = pick_asset(&release.assets) else {
        return Ok(None);
    };

    Ok(Some(UpdateCheckResult::UpdateAvailable(UpdateInfo {
        version: remote_ver,
        tag_name: release.tag_name.clone(),
        release_page_url: release.html_url,
        download_url: asset.browser_download_url.clone(),
        asset_name: asset.name.clone(),
    })))
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(HTTP_CONNECT_TIMEOUT)
        .timeout(HTTP_TIMEOUT)
        .build()
}

fn read_with_size_cap(mut reader: impl Read, cap: u64) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut limited = reader.by_ref().take(cap.saturating_add(1));
    limited
        .read_to_end(&mut buf)
        .context("read release asset")?;
    if buf.len() as u64 > cap {
        bail!("release asset exceeds download size cap of {cap} bytes");
    }
    Ok(buf)
}

fn download_bytes(url: &str) -> Result<Vec<u8>> {
    let response = http_agent()
        .get(url)
        .set("User-Agent", USER_AGENT)
        .set("Accept", "application/octet-stream")
        .call()
        .context("download release asset")?;
    if let Some(len) = response.header("Content-Length") {
        if let Ok(n) = len.parse::<u64>() {
            if n > MAX_UPDATE_DOWNLOAD_BYTES {
                bail!(
                    "release asset Content-Length {n} exceeds download size cap of {MAX_UPDATE_DOWNLOAD_BYTES} bytes"
                );
            }
        }
    }
    read_with_size_cap(response.into_reader(), MAX_UPDATE_DOWNLOAD_BYTES)
}

fn archive_path_is_safe_binary(path: &str, expected_name: &str) -> bool {
    if path.is_empty() || path.contains('\0') {
        return false;
    }
    let normalized = path.replace('\\', "/");
    if normalized.split('/').any(|part| part == "..") {
        return false;
    }
    Path::new(&normalized).file_name().and_then(|n| n.to_str()) == Some(expected_name)
}

fn extract_linux_binary(tgz: &[u8], dest: &Path) -> Result<()> {
    let dec = GzDecoder::new(Cursor::new(tgz));
    let mut archive = Archive::new(dec);
    for entry in archive.entries().context("read tarball")? {
        let mut entry = entry.context("tar entry")?;
        let path = entry.path().context("tar path")?;
        let path_str = path.to_string_lossy();
        if !archive_path_is_safe_binary(&path_str, "wooly-paint") {
            continue;
        }
        if !entry.header().entry_type().is_file() {
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let _ = std::fs::remove_file(dest);
        entry.unpack(dest).context("unpack wooly-paint binary")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(dest, mode).context("chmod +x")?;
        }
        return Ok(());
    }
    bail!("no wooly-paint binary found in release tarball");
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn extract_windows_exe(zip_bytes: &[u8], dest: &Path) -> Result<()> {
    let reader = Cursor::new(zip_bytes);
    let mut archive = zip::ZipArchive::new(reader).context("open release zip")?;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).context("zip entry")?;
        let name = file.name().to_string();
        if name.ends_with('/') || !archive_path_is_safe_binary(&name, "wooly-paint.exe") {
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let _ = std::fs::remove_file(dest);
        let mut out = std::fs::File::create(dest).context("create temp exe")?;
        std::io::copy(&mut file, &mut out).context("write exe")?;
        return Ok(());
    }
    bail!("no wooly-paint.exe found in release zip");
}

#[cfg(unix)]
fn replace_running_binary(new_binary: &Path, current_exe: &Path) -> Result<()> {
    let parent = current_exe
        .parent()
        .context("current executable has no parent directory")?;
    let staged = parent.join(".wooly-paint.update");
    let _ = std::fs::remove_file(&staged);
    std::fs::copy(new_binary, &staged).context("stage new binary")?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
        .context("chmod staged binary")?;
    let backup = parent.join(".wooly-paint.prev");
    let _ = std::fs::remove_file(&backup);
    if current_exe.exists() {
        std::fs::rename(current_exe, &backup).context("backup current binary")?;
    }
    std::fs::rename(&staged, current_exe).context("activate new binary")?;
    Ok(())
}

#[cfg(any(windows, test))]
fn escape_windows_bat_path(path: &str) -> Result<String> {
    if path.is_empty()
        || path.contains('"')
        || path.contains('\n')
        || path.contains('\r')
        || path.contains('\0')
    {
        bail!("refusing updater path with unsafe characters");
    }
    // `%` is expanded even inside quotes; doubling keeps the literal character.
    Ok(path.replace('%', "%%"))
}

#[cfg(any(windows, test))]
fn windows_updater_script(new_exe: &str, current_exe: &str, pid: u32) -> Result<String> {
    let new_s = escape_windows_bat_path(new_exe)?;
    let cur_s = escape_windows_bat_path(current_exe)?;
    Ok(format!(
        "@echo off\r\n\
         setlocal DisableDelayedExpansion\r\n\
         :waitloop\r\n\
         tasklist /FI \"PID eq {pid}\" 2>nul | find \"{pid}\" >nul\r\n\
         if not errorlevel 1 (\r\n\
           timeout /t 1 /nobreak >nul\r\n\
           goto waitloop\r\n\
         )\r\n\
         copy /Y \"{new_s}\" \"{cur_s}\"\r\n\
         if errorlevel 1 exit /b 1\r\n\
         start \"\" \"{cur_s}\"\r\n\
         del \"%~f0\"\r\n"
    ))
}

/// Spawn a detached helper that waits briefly, then execs the updated binary.
/// Used after the UI has saved settings and is ready to exit.
#[allow(dead_code)]
pub fn spawn_relaunch_helper(exe: &Path, args: &[OsString]) -> Result<()> {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(r#"sleep 0.5; exec "$@""#)
            .arg("_")
            .arg(exe);
        for arg in args {
            cmd.arg(arg);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("spawn relaunch helper")?;
        Ok(())
    }
    #[cfg(windows)]
    {
        Command::new(exe)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("spawn relaunch")?;
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (exe, args);
        bail!("relaunch is only supported on Linux and Windows");
    }
}

#[cfg(windows)]
fn spawn_windows_updater(new_exe: &Path, current_exe: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let script = windows_updater_script(
        &new_exe.to_string_lossy(),
        &current_exe.to_string_lossy(),
        std::process::id(),
    )?;
    let bat = std::env::temp_dir().join("wooly-paint-self-update.bat");
    std::fs::write(&bat, script).context("write updater script")?;
    Command::new(std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".into()))
        .arg("/C")
        .arg(&bat)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("spawn updater")?;
    Ok(())
}

/// Download the selected release asset, extract the app binary, and stage/apply the update.
/// Does **not** exit the process: the UI thread should persist settings and then relaunch.
pub fn download_and_apply(info: &UpdateInfo) -> Result<UpdateApplyResult> {
    let bytes = download_bytes(&info.download_url)?;
    let current = std::env::current_exe().context("current_exe")?;
    let tmp_dir = std::env::temp_dir().join("wooly-paint-update");
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).context("temp dir")?;

    #[cfg(target_os = "linux")]
    {
        let extracted = tmp_dir.join("wooly-paint");
        extract_linux_binary(&bytes, &extracted)?;
        replace_running_binary(&extracted, &current)?;
        Ok(UpdateApplyResult::ReadyToRelaunch {
            exe: current,
            args: std::env::args_os().skip(1).collect(),
        })
    }

    #[cfg(target_os = "windows")]
    {
        let extracted = tmp_dir.join("wooly-paint.exe");
        extract_windows_exe(&bytes, &extracted)?;
        spawn_windows_updater(&extracted, &current)?;
        Ok(UpdateApplyResult::ExitForWindowsReplace)
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = (bytes, current, tmp_dir);
        bail!("self-update is only supported on Linux and Windows x86_64");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    use tar::{Builder, EntryType, Header};
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    #[test]
    fn t07_packaged_version_parses_cargo_pkg_version() {
        let expected = Version::parse(env!("CARGO_PKG_VERSION")).expect("semver");
        assert_eq!(packaged_version(), expected);
    }

    #[test]
    fn t07_parse_release_version_accepts_valid_formats() {
        assert_eq!(
            parse_release_version("v1.2.3").unwrap(),
            Version::new(1, 2, 3)
        );
        assert_eq!(
            parse_release_version("1.2.3").unwrap(),
            Version::new(1, 2, 3)
        );
        assert_eq!(
            parse_release_version("v2.0.0-alpha.1").unwrap(),
            Version::parse("2.0.0-alpha.1").unwrap()
        );
    }

    #[test]
    fn t07_parse_release_version_rejects_invalid_tags() {
        assert!(parse_release_version("").is_err());
        assert!(parse_release_version("v1.2").is_err());
        assert!(parse_release_version("not-a-version").is_err());
    }

    #[test]
    fn t07_pick_asset_linux_x86_64() {
        let assets = vec![
            GhAsset {
                name: "other.tar.gz".to_string(),
                browser_download_url: "url1".to_string(),
            },
            GhAsset {
                name: "wooly-paint-1.2.3-linux-arch-x86_64.tar.gz".to_string(),
                browser_download_url: "url2".to_string(),
            },
        ];
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            assert_eq!(
                pick_asset(&assets).map(|a| a.name.as_str()),
                Some("wooly-paint-1.2.3-linux-arch-x86_64.tar.gz")
            );
            assert!(pick_asset(&assets[..1]).is_none());
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = assets;
        }
    }

    #[test]
    fn t07_pick_asset_windows_x86_64() {
        let assets = vec![
            GhAsset {
                name: "other.zip".to_string(),
                browser_download_url: "url1".to_string(),
            },
            GhAsset {
                name: "wooly-paint-1.2.3-windows-x86_64.zip".to_string(),
                browser_download_url: "url2".to_string(),
            },
        ];
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        {
            assert_eq!(
                pick_asset(&assets).map(|a| a.name.as_str()),
                Some("wooly-paint-1.2.3-windows-x86_64.zip")
            );
            assert!(pick_asset(&assets[..1]).is_none());
        }
        #[cfg(not(all(target_os = "windows", target_arch = "x86_64")))]
        {
            let _ = assets;
        }
    }

    fn make_tgz(entries: &[(&str, EntryType, &[u8])]) -> Vec<u8> {
        let mut tar_buf = Vec::new();
        {
            let mut builder = Builder::new(&mut tar_buf);
            for (path, etype, data) in entries {
                let mut header = Header::new_gnu();
                header.set_entry_type(*etype);
                header.set_size(if *etype == EntryType::Directory {
                    0
                } else {
                    data.len() as u64
                });
                header.set_mode(if *etype == EntryType::Directory {
                    0o755
                } else {
                    0o644
                });
                header.set_cksum();
                if *etype == EntryType::Directory {
                    builder
                        .append_data(&mut header, *path, std::io::empty())
                        .unwrap();
                } else {
                    builder.append_data(&mut header, *path, *data).unwrap();
                }
            }
            builder.finish().unwrap();
        }
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar_buf).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn t08_extract_linux_binary_nested_file() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t08_nested_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let payload = b"FAKE_ELF_BINARY_DATA";
        let tgz = make_tgz(&[("wooly-paint-1.2.3/wooly-paint", EntryType::Regular, payload)]);
        let dest = temp_dir.join("wooly-paint");
        extract_linux_binary(&tgz, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), payload);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::metadata(&dest).unwrap().permissions();
            assert_eq!(perms.mode() & 0o777, 0o755);
        }
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t08_extract_linux_binary_skip_directory() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t08_skip_dir_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let payload = b"REAL_BIN";
        let tgz = make_tgz(&[
            ("dir/wooly-paint", EntryType::Directory, b""),
            ("pkg/wooly-paint", EntryType::Regular, payload),
        ]);
        let dest = temp_dir.join("wooly-paint");
        extract_linux_binary(&tgz, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t08_extract_linux_binary_missing_file() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t08_missing_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let tgz = make_tgz(&[("other-file", EntryType::Regular, b"nope")]);
        let dest = temp_dir.join("wooly-paint");
        let err = extract_linux_binary(&tgz, &dest).unwrap_err();
        assert!(err.to_string().contains("no wooly-paint binary"));
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t09_extract_windows_exe_nested_file() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t09_nested_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let exe_content = b"WOOLY_PAINT_EXE_DATA";
        let mut buffer = Vec::new();
        {
            let mut writer = ZipWriter::new(Cursor::new(&mut buffer));
            writer
                .add_directory("bundle/", SimpleFileOptions::default())
                .unwrap();
            writer
                .start_file("bundle/wooly-paint.exe", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(exe_content).unwrap();
            writer.finish().unwrap();
        }
        let dest = temp_dir.join("wooly-paint.exe");
        extract_windows_exe(&buffer, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), exe_content);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t09_extract_windows_exe_skip_dir() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t09_skip_dir_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut buffer = Vec::new();
        {
            let mut writer = ZipWriter::new(Cursor::new(&mut buffer));
            writer
                .add_directory("bundle/wooly-paint.exe/", SimpleFileOptions::default())
                .unwrap();
            writer.finish().unwrap();
        }
        let dest = temp_dir.join("wooly-paint.exe");
        assert!(extract_windows_exe(&buffer, &dest).is_err());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t09_extract_windows_exe_missing() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t09_missing_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut buffer = Vec::new();
        {
            let mut writer = ZipWriter::new(Cursor::new(&mut buffer));
            writer
                .start_file("bundle/other.exe", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"OTHER").unwrap();
            writer.finish().unwrap();
        }
        let dest = temp_dir.join("wooly-paint.exe");
        let err = extract_windows_exe(&buffer, &dest).unwrap_err();
        assert!(err.to_string().contains("no wooly-paint.exe"));
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn t10_replace_existing_binary() {
        use std::os::unix::fs::PermissionsExt;
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_t10_replace_existing_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let current_exe = temp_dir.join("wooly-paint");
        let new_binary = temp_dir.join("new-wooly-paint");
        let staged = temp_dir.join(".wooly-paint.update");
        let backup = temp_dir.join(".wooly-paint.prev");

        std::fs::write(&current_exe, b"existing").unwrap();
        std::fs::set_permissions(&current_exe, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&new_binary, b"new_content").unwrap();

        replace_running_binary(&new_binary, &current_exe).unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), b"existing");
        assert!(!staged.exists());
        assert_eq!(std::fs::read(&current_exe).unwrap(), b"new_content");
        assert_eq!(
            std::fs::metadata(&current_exe)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn t10_replace_nonexistent_binary() {
        use std::os::unix::fs::PermissionsExt;
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_t10_replace_nonexistent_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let current_exe = temp_dir.join("wooly-paint");
        let new_binary = temp_dir.join("new-wooly-paint");
        let staged = temp_dir.join(".wooly-paint.update");
        let backup = temp_dir.join(".wooly-paint.prev");

        std::fs::write(&new_binary, b"new_content").unwrap();
        replace_running_binary(&new_binary, &current_exe).unwrap();
        assert!(!backup.exists());
        assert!(!staged.exists());
        assert_eq!(std::fs::read(&current_exe).unwrap(), b"new_content");
        assert_eq!(
            std::fs::metadata(&current_exe)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t11_archive_path_requires_exact_binary_name_and_rejects_traversal() {
        assert!(archive_path_is_safe_binary("wooly-paint", "wooly-paint"));
        assert!(archive_path_is_safe_binary(
            "wooly-paint-1.2.3/wooly-paint",
            "wooly-paint"
        ));
        assert!(archive_path_is_safe_binary(
            "bundle/wooly-paint.exe",
            "wooly-paint.exe"
        ));
        assert!(!archive_path_is_safe_binary(
            "bundle/notwooly-paint.exe",
            "wooly-paint.exe"
        ));
        assert!(!archive_path_is_safe_binary(
            "bundle/evil-wooly-paint.exe",
            "wooly-paint.exe"
        ));
        assert!(!archive_path_is_safe_binary(
            "../wooly-paint",
            "wooly-paint"
        ));
        assert!(!archive_path_is_safe_binary(
            "pkg/../../wooly-paint.exe",
            "wooly-paint.exe"
        ));
        assert!(!archive_path_is_safe_binary(
            "wooly-paint.sh",
            "wooly-paint"
        ));
    }

    #[test]
    fn t11_extract_linux_rejects_path_traversal_and_similar_names() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_t11_linux_match_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let tgz = make_tgz(&[("pkg/not-wooly-paint", EntryType::Regular, b"OTHER")]);
        let dest = temp_dir.join("wooly-paint");
        let err = extract_linux_binary(&tgz, &dest).unwrap_err();
        assert!(err.to_string().contains("no wooly-paint binary"));
        assert!(!dest.exists());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t11_extract_windows_rejects_suffix_and_traversal() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_t11_windows_match_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut buffer = Vec::new();
        {
            let mut writer = ZipWriter::new(Cursor::new(&mut buffer));
            writer
                .start_file("bundle/notwooly-paint.exe", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"FAKE").unwrap();
            writer
                .start_file("../wooly-paint.exe", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"TRAVERSAL").unwrap();
            writer.finish().unwrap();
        }
        let dest = temp_dir.join("wooly-paint.exe");
        let err = extract_windows_exe(&buffer, &dest).unwrap_err();
        assert!(err.to_string().contains("no wooly-paint.exe"));
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn t11_download_size_cap_rejects_oversized_payload() {
        let data = vec![7u8; 32];
        let err = read_with_size_cap(Cursor::new(data), 16).unwrap_err();
        assert!(err.to_string().contains("download size cap"));
        let ok = read_with_size_cap(Cursor::new(vec![1u8; 16]), 16).unwrap();
        assert_eq!(ok.len(), 16);
    }

    #[test]
    fn t11_windows_bat_escapes_percent_and_waits_for_pid() {
        let script = windows_updater_script(
            r"C:\Temp\100%done\wooly-paint.exe",
            r"C:\Apps\wooly & paint\wooly-paint.exe",
            4242,
        )
        .unwrap();
        assert!(script.contains(r"C:\Temp\100%%done\wooly-paint.exe"));
        assert!(script.contains(r"C:\Apps\wooly & paint\wooly-paint.exe"));
        assert!(script.contains("PID eq 4242"));
        assert!(script.contains("tasklist"));
        assert!(script.contains("goto waitloop"));
        assert!(!script.contains("ping 127.0.0.1"));
        assert!(script.contains(r#"start "" "C:\Apps\wooly & paint\wooly-paint.exe""#));
        assert!(windows_updater_script("bad\"path.exe", "ok.exe", 1).is_err());
    }

    #[test]
    fn t11_http_agent_builds_with_timeouts() {
        let _agent = http_agent();
        assert_eq!(MAX_UPDATE_DOWNLOAD_BYTES, 150 * 1024 * 1024);
    }

    #[test]
    fn t11_update_apply_result_exposes_relaunch_info() {
        let ready = UpdateApplyResult::ReadyToRelaunch {
            exe: PathBuf::from("/tmp/wooly-paint"),
            args: vec![OsString::from("file.ora")],
        };
        match ready {
            UpdateApplyResult::ReadyToRelaunch { exe, args } => {
                assert_eq!(exe, PathBuf::from("/tmp/wooly-paint"));
                assert_eq!(args, vec![OsString::from("file.ora")]);
            }
            UpdateApplyResult::ExitForWindowsReplace => panic!("unexpected variant"),
        }
        match UpdateApplyResult::ExitForWindowsReplace {
            UpdateApplyResult::ExitForWindowsReplace => {}
            UpdateApplyResult::ReadyToRelaunch { .. } => panic!("unexpected variant"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn t11_spawn_relaunch_helper_execs_after_delay() {
        use std::os::unix::fs::PermissionsExt;
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_t11_relaunch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let marker = temp_dir.join("relaunched");
        let script = temp_dir.join("wooly-paint");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho ok > '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        spawn_relaunch_helper(&script, &[]).unwrap();
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(3) {
            if marker.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "ok");
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
