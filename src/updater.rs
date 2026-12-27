//! App-configured wrapper over [`wooly_updater`] for GitHub Releases self-updates.

use anyhow::Result;
use std::ffi::OsString;
use std::path::Path;
use wooly_updater::UpdateConfig;

pub use wooly_updater::{UpdateApplyResult, UpdateCheckResult, UpdateInfo, Version};

fn repo_slug() -> &'static str {
    option_env!("WOOLYPAINT_GITHUB_REPO").unwrap_or("Ldcracknell/wooly-paint")
}

pub fn packaged_version() -> Version {
    wooly_updater::parse_packaged_version(env!("CARGO_PKG_VERSION"))
}

pub fn config() -> UpdateConfig {
    UpdateConfig::new("wooly-paint", "wooly-paint", repo_slug(), packaged_version())
}

/// `GET /repos/.../releases/latest`. Returns `Ok(Some(UpdateCheckResult::ManualUpdateAvailable { .. }))`
/// when a newer release exists but self-update is unsupported or no matching asset is available.
pub fn check_for_update() -> Result<Option<UpdateCheckResult>> {
    wooly_updater::check_for_update(&config())
}

/// Download the selected release asset, extract the app binary, and stage/apply the update.
/// Does **not** exit the process: the UI thread should persist settings and then relaunch.
pub fn download_and_apply(info: &UpdateInfo) -> Result<UpdateApplyResult> {
    wooly_updater::download_and_apply(&config(), info)
}

/// Spawn a detached helper that waits briefly, then execs the updated binary.
/// Used after the UI has saved settings and is ready to exit.
pub fn spawn_relaunch_helper(exe: &Path, args: &[OsString]) -> Result<()> {
    wooly_updater::spawn_relaunch_helper(&config(), exe, args)
}

/// Read and delete any failure log written by the Windows self-updater helper on a previous boot.
pub fn take_windows_update_failure_log() -> Option<String> {
    wooly_updater::take_windows_update_failure_log(&config())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t07_packaged_version_parses_cargo_pkg_version() {
        let expected = Version::parse(env!("CARGO_PKG_VERSION")).expect("semver");
        assert_eq!(packaged_version(), expected);
    }

    #[test]
    fn config_sets_wooly_paint_identity() {
        let cfg = config();
        assert_eq!(cfg.app_slug, "wooly-paint");
        assert_eq!(cfg.bin_name, "wooly-paint");
        assert_eq!(cfg.repo_slug, repo_slug());
        assert_eq!(cfg.current_version, packaged_version());
        assert_eq!(cfg.windows_bin_name(), "wooly-paint.exe");
        assert_eq!(cfg.windows_update_log_name(), "wooly-paint-update.log");
        assert_eq!(
            cfg.user_agent(),
            format!("wooly-paint/{}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn download_and_apply_rejects_missing_checksum() {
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

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn windows_update_failure_log_is_none_off_windows() {
        assert!(take_windows_update_failure_log().is_none());
    }
}
