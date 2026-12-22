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
const MAX_CHECKSUM_BYTES: u64 = 64 * 1024;
const MAX_EXTRACTED_BINARY_BYTES: u64 = 300 * 1024 * 1024;
#[cfg(any(windows, test))]
const WINDOWS_WAIT_RETRIES: u32 = 60;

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
    pub checksum_url: Option<String>,
}

/// Outcome of comparing this build to GitHub's latest release.
#[derive(Debug, Clone)]
pub enum UpdateCheckResult {
    UpdateAvailable(UpdateInfo),
    /// This build matches or is newer than the latest GitHub release tag.
    UpToDate {
        /// Installed package semver (`packaged_version()`).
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

fn asset_matches_version(asset_name: &str, version: &Version) -> bool {
    asset_name.contains(&format!("-{version}-"))
}

#[cfg(any(target_os = "linux", test))]
fn os_release_is_arch_like(text: &str) -> bool {
    let mut id = "";
    let mut id_like = "";
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("ID=") {
            id = value.trim().trim_matches('"');
        } else if let Some(value) = line.strip_prefix("ID_LIKE=") {
            id_like = value.trim().trim_matches('"');
        }
    }
    id.eq_ignore_ascii_case("arch")
        || id_like
            .split_whitespace()
            .any(|part| part.eq_ignore_ascii_case("arch"))
}

#[cfg(target_os = "linux")]
fn linux_asset_compatible() -> bool {
    std::fs::read_to_string("/etc/os-release")
        .map(|text| os_release_is_arch_like(&text))
        .unwrap_or(false)
}

fn pick_checksum_asset<'a>(assets: &'a [GhAsset], asset_name: &str) -> Option<&'a GhAsset> {
    let sidecar = format!("{asset_name}.sha256").to_ascii_lowercase();
    assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase() == sidecar)
        .or_else(|| {
            assets.iter().find(|a| {
                let lower = a.name.to_ascii_lowercase();
                lower == "sha256sums.txt" || lower == "sha256sums"
            })
        })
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

    #[cfg(target_os = "linux")]
    if !linux_asset_compatible() {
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
        return Ok(Some(UpdateCheckResult::UpToDate { version: current }));
    }

    let Some(asset) = pick_asset(&release.assets) else {
        return Ok(None);
    };
    if !asset_matches_version(&asset.name, &remote_ver) {
        bail!(
            "release {} asset {:?} does not match the release version",
            release.tag_name,
            asset.name
        );
    }
    let checksum_url = pick_checksum_asset(&release.assets, &asset.name)
        .map(|a| a.browser_download_url.clone())
        .with_context(|| {
            format!(
                "release {} has no SHA-256 checksum asset for {}",
                release.tag_name, asset.name
            )
        })?;

    Ok(Some(UpdateCheckResult::UpdateAvailable(UpdateInfo {
        version: remote_ver,
        tag_name: release.tag_name.clone(),
        release_page_url: release.html_url,
        download_url: asset.browser_download_url.clone(),
        asset_name: asset.name.clone(),
        checksum_url: Some(checksum_url),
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
    download_bytes_capped(url, MAX_UPDATE_DOWNLOAD_BYTES)
}

fn download_bytes_capped(url: &str, cap: u64) -> Result<Vec<u8>> {
    let response = http_agent()
        .get(url)
        .set("User-Agent", USER_AGENT)
        .set("Accept", "application/octet-stream")
        .call()
        .context("download release asset")?;
    if let Some(len) = response.header("Content-Length") {
        if let Ok(n) = len.parse::<u64>() {
            if n > cap {
                bail!(
                    "release asset Content-Length {n} exceeds download size cap of {cap} bytes"
                );
            }
        }
    }
    read_with_size_cap(response.into_reader(), cap)
}

fn sha256_compress(state: &mut [u32; 8], block: &[u8]) {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut w = [0u32; 64];
    for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*word);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }
    for (dst, add) in state.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
        *dst = dst.wrapping_add(add);
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 digest returned as lowercase hex.
/// Streams full blocks and pads the final block(s) in a fixed 128-byte buffer.
fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let (blocks, rem) = data.as_chunks::<64>();
    for block in blocks {
        sha256_compress(&mut h, block);
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let tail_len = if rem.len() < 56 { 64 } else { 128 };
    tail[tail_len - 8..tail_len].copy_from_slice(&bit_len.to_be_bytes());
    sha256_compress(&mut h, &tail[..64]);
    if tail_len == 128 {
        sha256_compress(&mut h, &tail[64..128]);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_expected_sha256(text: &str, asset_name: &str) -> Result<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if lines.len() == 1 && is_sha256_hex(lines[0]) {
        return Ok(lines[0].to_ascii_lowercase());
    }
    let want = asset_name.replace('\\', "/");
    let want_base = Path::new(&want)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(asset_name);
    for line in lines {
        let Some((digest, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if !is_sha256_hex(digest) {
            continue;
        }
        let name = rest.trim_start().strip_prefix('*').unwrap_or(rest.trim_start());
        let norm = name.replace('\\', "/");
        let base = Path::new(&norm)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(name);
        if name == asset_name || base == want_base {
            return Ok(digest.to_ascii_lowercase());
        }
    }
    bail!("no SHA-256 entry found for {asset_name}");
}

fn verify_download_sha256(bytes: &[u8], checksum_text: &str, asset_name: &str) -> Result<()> {
    let expected = parse_expected_sha256(checksum_text, asset_name)?;
    let actual = sha256_hex(bytes);
    if actual != expected {
        bail!("SHA-256 mismatch for {asset_name}: expected {expected}, got {actual}");
    }
    Ok(())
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

fn copy_capped(mut reader: impl Read, dest: &Path, cap: u64) -> Result<()> {
    let mut out = std::fs::File::create(dest).context("create extracted binary")?;
    let written = std::io::copy(&mut reader.by_ref().take(cap.saturating_add(1)), &mut out)
        .context("write extracted binary")?;
    if written > cap {
        drop(out);
        let _ = std::fs::remove_file(dest);
        bail!("extracted binary exceeds size cap of {cap} bytes");
    }
    out.sync_all().context("sync extracted binary")?;
    Ok(())
}

fn extract_linux_binary(tgz: &[u8], dest: &Path) -> Result<()> {
    extract_linux_binary_capped(tgz, dest, MAX_EXTRACTED_BINARY_BYTES)
}

fn extract_linux_binary_capped(tgz: &[u8], dest: &Path, cap: u64) -> Result<()> {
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
        if entry.size() > cap {
            bail!("wooly-paint binary in release tarball exceeds size cap of {cap} bytes");
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let _ = std::fs::remove_file(dest);
        copy_capped(&mut entry, dest, cap).context("unpack wooly-paint binary")?;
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
    extract_windows_exe_capped(zip_bytes, dest, MAX_EXTRACTED_BINARY_BYTES)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn extract_windows_exe_capped(zip_bytes: &[u8], dest: &Path, cap: u64) -> Result<()> {
    let reader = Cursor::new(zip_bytes);
    let mut archive = zip::ZipArchive::new(reader).context("open release zip")?;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).context("zip entry")?;
        let name = file.name().to_string();
        if name.ends_with('/') || !archive_path_is_safe_binary(&name, "wooly-paint.exe") {
            continue;
        }
        if file.size() > cap {
            bail!("wooly-paint.exe in release zip exceeds size cap of {cap} bytes");
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let _ = std::fs::remove_file(dest);
        copy_capped(&mut file, dest, cap).context("write exe")?;
        return Ok(());
    }
    bail!("no wooly-paint.exe found in release zip");
}

#[cfg(unix)]
fn replace_running_binary(new_binary: &Path, current_exe: &Path) -> Result<()> {
    let parent = current_exe
        .parent()
        .context("current executable has no parent directory")?;
    let staged = parent.join(format!(".wooly-paint.update-{}", std::process::id()));
    let _ = std::fs::remove_file(&staged);
    {
        let mut src = std::fs::File::open(new_binary).context("open new binary")?;
        let mut dst = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
            .context("stage new binary")?;
        std::io::copy(&mut src, &mut dst).context("stage new binary")?;
        dst.sync_all().context("sync staged binary")?;
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
        .context("chmod staged binary")?;
    let backup = parent.join(".wooly-paint.prev");
    let _ = std::fs::remove_file(&backup);
    if current_exe.exists() {
        let backup_result = std::fs::hard_link(current_exe, &backup)
            .or_else(|_| std::fs::copy(current_exe, &backup).map(|_| ()));
        if let Err(err) = backup_result {
            let _ = std::fs::remove_file(&staged);
            return Err(err).context("backup current binary");
        }
    }
    // On Unix, rename atomically replaces the existing file; never move the old binary away first.
    if let Err(err) = std::fs::rename(&staged, current_exe) {
        let _ = std::fs::remove_file(&staged);
        if current_exe.exists() {
            let _ = std::fs::remove_file(&backup);
        }
        return Err(err).context("activate new binary");
    }
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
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
fn windows_updater_script(
    new_exe: &str,
    current_exe: &str,
    pid: u32,
    tmp_dir: &str,
) -> Result<String> {
    let new_s = escape_windows_bat_path(new_exe)?;
    let cur_s = escape_windows_bat_path(current_exe)?;
    let tmp_s = escape_windows_bat_path(tmp_dir)?;
    Ok(format!(
        "@echo off\r\n\
         setlocal DisableDelayedExpansion\r\n\
         set /a tries=0\r\n\
         :waitloop\r\n\
         tasklist /FI \"PID eq {pid}\" 2>nul | find \"{pid}\" >nul\r\n\
         if errorlevel 1 goto replace\r\n\
         set /a tries+=1\r\n\
         if %tries% GEQ {WINDOWS_WAIT_RETRIES} goto replace\r\n\
         ping -n 2 127.0.0.1 >nul\r\n\
         goto waitloop\r\n\
         :replace\r\n\
         copy /Y \"{new_s}\" \"{cur_s}\" >nul 2>&1\r\n\
         if not errorlevel 1 goto ok\r\n\
         echo %DATE% %TIME% Update failed: could not replace \"{cur_s}\" with \"{new_s}\" > \"%TEMP%\\wooly-paint-update.log\"\r\n\
         start \"\" \"{cur_s}\"\r\n\
         exit /b 1\r\n\
         :ok\r\n\
         start \"\" \"{cur_s}\"\r\n\
         del \"%~f0\"\r\n\
         rmdir /s /q \"{tmp_s}\" 2>nul\r\n"
    ))
}

#[cfg(unix)]
fn relaunch_log_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|s| !s.is_empty())
                .map(|home| PathBuf::from(home).join(".local/state"))
        })
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("wooly-paint");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("relaunch.log")
}

#[cfg(unix)]
fn spawn_relaunch_helper_to(exe: &Path, args: &[OsString], log: &Path) -> Result<()> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(r#"sleep 0.5; log="$1"; shift; exec "$@" 2>>"$log""#)
        .arg("_")
        .arg(log)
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

/// Spawn a detached helper that waits briefly, then execs the updated binary.
/// Used after the UI has saved settings and is ready to exit.
#[allow(dead_code)]
pub fn spawn_relaunch_helper(exe: &Path, args: &[OsString]) -> Result<()> {
    #[cfg(unix)]
    {
        spawn_relaunch_helper_to(exe, args, &relaunch_log_path())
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
fn spawn_windows_updater(new_exe: &Path, current_exe: &Path, tmp_dir: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let script = windows_updater_script(
        &new_exe.to_string_lossy(),
        &current_exe.to_string_lossy(),
        std::process::id(),
        &tmp_dir.to_string_lossy(),
    )?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let bat = std::env::temp_dir().join(format!(
        "wooly-paint-self-update-{}-{nanos}.bat",
        std::process::id()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&bat)
        .context("write updater script")?;
    if let Err(err) = std::io::Write::write_all(&mut file, script.as_bytes()) {
        let _ = std::fs::remove_file(&bat);
        return Err(err).context("write updater script");
    }
    drop(file);
    if let Err(err) = Command::new(std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".into()))
        .arg("/C")
        .arg(&bat)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        let _ = std::fs::remove_file(&bat);
        return Err(err).context("spawn updater");
    }
    Ok(())
}

struct TempDirGuard {
    path: PathBuf,
    cleanup: bool,
}

impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            cleanup: true,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(windows)]
    fn disarm(&mut self) {
        self.cleanup = false;
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

fn create_private_temp_dir() -> Result<TempDirGuard> {
    let base = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for attempt in 0..32u32 {
        let candidate = base.join(format!(
            "wooly-paint-update-{}-{nanos}-{attempt}",
            std::process::id()
        ));
        #[cfg(unix)]
        let created = {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&candidate)
        };
        #[cfg(not(unix))]
        let created = std::fs::create_dir(&candidate);
        match created {
            Ok(()) => return Ok(TempDirGuard::new(candidate)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("create update temp dir {}", candidate.display()))
            }
        }
    }
    bail!("could not create a unique update temp directory");
}

/// Download the selected release asset, extract the app binary, and stage/apply the update.
/// Does **not** exit the process: the UI thread should persist settings and then relaunch.
pub fn download_and_apply(info: &UpdateInfo) -> Result<UpdateApplyResult> {
    let checksum_url = info.checksum_url.as_deref().context(
        "release has no SHA-256 checksum asset; refusing to install an unverified update",
    )?;
    let bytes = download_bytes(&info.download_url)?;
    let checksum_bytes = download_bytes_capped(checksum_url, MAX_CHECKSUM_BYTES)
        .context("download release checksum")?;
    let checksum_text =
        std::str::from_utf8(&checksum_bytes).context("parse release checksum as UTF-8")?;
    verify_download_sha256(&bytes, checksum_text, &info.asset_name)?;
    let current = std::env::current_exe().context("current_exe")?;
    let tmp_dir = create_private_temp_dir()?;

    #[cfg(target_os = "linux")]
    {
        let extracted = tmp_dir.path().join("wooly-paint");
        extract_linux_binary(&bytes, &extracted)?;
        replace_running_binary(&extracted, &current)?;
        drop(tmp_dir);
        Ok(UpdateApplyResult::ReadyToRelaunch {
            exe: current,
            args: std::env::args_os().skip(1).collect(),
        })
    }

    #[cfg(target_os = "windows")]
    {
        let mut tmp_dir = tmp_dir;
        let extracted = tmp_dir.path().join("wooly-paint.exe");
        extract_windows_exe(&bytes, &extracted)?;
        spawn_windows_updater(&extracted, &current, tmp_dir.path())?;
        tmp_dir.disarm();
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
            r"C:\Temp\wooly-paint-update-1-2",
        )
        .unwrap();
        assert!(script.contains(r"C:\Temp\100%%done\wooly-paint.exe"));
        assert!(script.contains(r"C:\Apps\wooly & paint\wooly-paint.exe"));
        assert!(script.contains("PID eq 4242"));
        assert!(script.contains("tasklist"));
        assert!(script.contains("goto waitloop"));
        assert!(script.contains("ping -n 2 127.0.0.1 >nul"));
        assert!(!script.contains("timeout /t"));
        assert!(script.contains("if %tries% GEQ 60 goto replace"));
        assert!(script.contains(r#"start "" "C:\Apps\wooly & paint\wooly-paint.exe""#));
        assert!(script.contains("wooly-paint-update.log"));
        assert!(script.contains(r#"rmdir /s /q "C:\Temp\wooly-paint-update-1-2""#));
        assert!(windows_updater_script("bad\"path.exe", "ok.exe", 1, "tmp").is_err());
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

    #[test]
    fn sha256_matches_nist_vectors_and_verifies_checksum_files() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let digest = sha256_hex(b"wooly-release-bytes");
        let sums = format!(
            "0000000000000000000000000000000000000000000000000000000000000000  other.zip\n\
             {} *wooly-paint-2.0.1-linux-arch-x86_64.tar.gz\n",
            digest.to_ascii_uppercase()
        );
        assert!(verify_download_sha256(
            b"wooly-release-bytes",
            &sums,
            "wooly-paint-2.0.1-linux-arch-x86_64.tar.gz"
        )
        .is_ok());
        assert!(verify_download_sha256(
            b"tampered",
            &sums,
            "wooly-paint-2.0.1-linux-arch-x86_64.tar.gz"
        )
        .is_err());
        assert!(verify_download_sha256(b"wooly-release-bytes", &digest, "any.tar.gz").is_ok());
        assert!(parse_expected_sha256(&sums, "missing.zip").is_err());
    }

    #[test]
    fn pick_checksum_asset_prefers_sidecar_then_sha256sums() {
        let assets = vec![
            GhAsset {
                name: "SHA256SUMS.txt".into(),
                browser_download_url: "u_sums".into(),
            },
            GhAsset {
                name: "pkg.tar.gz.sha256".into(),
                browser_download_url: "u_sidecar".into(),
            },
        ];
        assert_eq!(
            pick_checksum_asset(&assets, "pkg.tar.gz").map(|a| a.browser_download_url.as_str()),
            Some("u_sidecar")
        );
        assert_eq!(
            pick_checksum_asset(&assets[..1], "pkg.tar.gz").map(|a| a.browser_download_url.as_str()),
            Some("u_sums")
        );
        assert!(pick_checksum_asset(&[], "pkg.tar.gz").is_none());
    }

    #[test]
    fn asset_version_must_match_release_tag() {
        let v = Version::new(2, 2, 0);
        assert!(asset_matches_version(
            "wooly-paint-2.2.0-linux-arch-x86_64.tar.gz",
            &v
        ));
        assert!(!asset_matches_version(
            "wooly-paint-2.1.0-linux-arch-x86_64.tar.gz",
            &v
        ));
        let pre = Version::parse("2.0.0-alpha.1").unwrap();
        assert!(asset_matches_version(
            "wooly-paint-2.0.0-alpha.1-windows-x86_64.zip",
            &pre
        ));
    }

    #[test]
    fn os_release_detection_accepts_arch_and_arch_like_distros() {
        assert!(os_release_is_arch_like("NAME=\"Arch Linux\"\nID=arch\n"));
        assert!(os_release_is_arch_like(
            "NAME=\"EndeavourOS\"\nID=endeavouros\nID_LIKE=\"arch\"\n"
        ));
        assert!(os_release_is_arch_like(
            "ID=manjaro\nID_LIKE=\"arch linux\"\n"
        ));
        assert!(!os_release_is_arch_like(
            "NAME=\"Ubuntu\"\nID=ubuntu\nID_LIKE=debian\n"
        ));
        assert!(!os_release_is_arch_like(""));
    }

    #[test]
    fn sha256_streaming_matches_boundary_vectors() {
        let cases: &[(usize, &str)] = &[
            (
                0,
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                1,
                "e7cf46a078fed4fafd0b5e3aff144802b853f8ae459a4f0c14add3314b7cc3a6",
            ),
            (
                55,
                "2900465fcb533e05a158fd2b3be0e5e3b03740d83060aa3580e0d98a96bf2384",
            ),
            (
                56,
                "31454ff48ef36af2f08fd511bdc37d9d5855ac23e992e5ff5445cb6b7674a674",
            ),
            (
                63,
                "5f6401b96532c36de4e65beec0409b69b1d181864c8009b7a04f43e5d56350d1",
            ),
            (
                64,
                "94eb5de4943613fd048dc93393ab06877405faa39c11f53e9386083339833e7e",
            ),
            (
                65,
                "fc518669b6eb4b4dd91827ecacef86689c725bd5bab888fd3b26dbb196eec954",
            ),
            (
                119,
                "b0dc41b1a384e2f1203f0351b38fbeaafceef577ce1191d5bfc25da39f721eae",
            ),
            (
                120,
                "5df24dd802ac26132ce608dcb5f09841eef039ee0f152acf98d26d17fe4e88e6",
            ),
            (
                127,
                "0fe729ff19257bd6fec853acc2ea355f6b34b58e6c0f684c3e188fcdfcd9baae",
            ),
            (
                128,
                "0aedd4856f8eba0963627336ad5144a9a7dbe12498e6066f0165fc97d8ddee4c",
            ),
            (
                129,
                "4f1757ae4bffbae86d775b831765b75af154d52f7deaa46dd378051a2d3ad57f",
            ),
            (
                1000,
                "57799de80e3dd6e2ac4d40c41a150d1662f7f87d0d994776a2fdc37c39b0ea4e",
            ),
        ];
        for (len, expected) in cases {
            let data: Vec<u8> = (0..*len).map(|i| ((i * 37 + 11) % 256) as u8).collect();
            assert_eq!(sha256_hex(&data), *expected, "length {len}");
        }
    }

    #[test]
    fn extract_linux_rejects_binary_over_size_cap() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_cap_linux_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let payload = vec![0x41u8; 2048];
        let tgz = make_tgz(&[("pkg/wooly-paint", EntryType::Regular, &payload)]);
        let dest = temp_dir.join("wooly-paint");
        let err = extract_linux_binary_capped(&tgz, &dest, 1024).unwrap_err();
        assert!(err.to_string().contains("size cap"));
        assert!(!dest.exists());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn extract_windows_rejects_exe_over_size_cap() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_cap_windows_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let payload = vec![0x42u8; 2048];
        let mut buffer = Vec::new();
        {
            let mut writer = ZipWriter::new(Cursor::new(&mut buffer));
            writer
                .start_file("bundle/wooly-paint.exe", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(&payload).unwrap();
            writer.finish().unwrap();
        }
        let dest = temp_dir.join("wooly-paint.exe");
        let err = extract_windows_exe_capped(&buffer, &dest, 1024).unwrap_err();
        assert!(err.to_string().contains("size cap"));
        assert!(!dest.exists());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn copy_capped_rejects_stream_over_cap() {
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_copy_cap_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let dest = temp_dir.join("out");
        let err = copy_capped(Cursor::new(vec![1u8; 100]), &dest, 10).unwrap_err();
        assert!(err.to_string().contains("size cap"));
        assert!(!dest.exists());
        copy_capped(Cursor::new(vec![1u8; 10]), &dest, 10).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap().len(), 10);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn private_temp_dir_is_unique_and_cleaned_up() {
        let a = create_private_temp_dir().unwrap();
        let b = create_private_temp_dir().unwrap();
        assert_ne!(a.path(), b.path());
        assert!(a.path().is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(a.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        let path_a = a.path().to_path_buf();
        drop(a);
        assert!(!path_a.exists());
        drop(b);
    }

    #[test]
    fn download_and_apply_requires_checksum_asset() {
        let info = UpdateInfo {
            version: Version::new(9, 9, 9),
            tag_name: "v9.9.9".into(),
            release_page_url: "https://example.com".into(),
            download_url: "https://example.invalid/pkg.tar.gz".into(),
            asset_name: "wooly-paint-9.9.9-linux-arch-x86_64.tar.gz".into(),
            checksum_url: None,
        };
        let err = download_and_apply(&info).unwrap_err();
        assert!(err.to_string().contains("no SHA-256 checksum"));
    }

    #[cfg(unix)]
    #[test]
    fn replace_running_binary_keeps_current_when_backup_fails() {
        let temp_dir = std::env::temp_dir().join(format!(
            "wooly_paint_t10_backup_fail_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let current_exe = temp_dir.join("wooly-paint");
        let new_binary = temp_dir.join("new-wooly-paint");
        let backup = temp_dir.join(".wooly-paint.prev");
        std::fs::write(&current_exe, b"existing").unwrap();
        std::fs::write(&new_binary, b"new_content").unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        assert!(replace_running_binary(&new_binary, &current_exe).is_err());
        assert_eq!(std::fs::read(&current_exe).unwrap(), b"existing");
        let staged = temp_dir.join(format!(".wooly-paint.update-{}", std::process::id()));
        assert!(!staged.exists());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn relaunch_helper_captures_stderr_to_log() {
        use std::os::unix::fs::PermissionsExt;
        let temp_dir =
            std::env::temp_dir().join(format!("wooly_paint_relaunch_log_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let script = temp_dir.join("wooly-paint");
        std::fs::write(&script, "#!/bin/sh\necho boom >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = temp_dir.join("relaunch.log");
        spawn_relaunch_helper_to(&script, &[], &log).unwrap();
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(3) {
            if log.exists()
                && std::fs::read_to_string(&log)
                    .unwrap_or_default()
                    .contains("boom")
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(std::fs::read_to_string(&log).unwrap().contains("boom"));
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
