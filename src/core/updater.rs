//! Pure-Rust native Windows auto-updater backed by GitHub Releases API.
//!
//! Ported and adapted from legacy MioTune's `updater.rs`:
//! - Checks latest GitHub Release JSON and compares SemVer cleanly
//! - Selects the best Windows release asset (`.exe` installer/binary or portable `.zip`)
//! - Streams HTTPS downloads to disk with live progress callback & atomic `.part` rename
//! - Verifies PE (`MZ`) or ZIP (`PK\x03\x04`) magic bytes and minimum file size before launch

use crate::core::CoreError;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

pub const GITHUB_LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/satapornyomlar-dotcom/MioTune-Windows/releases/latest";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseUpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    pub release_url: String,
    pub download_url: Option<String>,
    pub asset_name: Option<String>,
    pub notes: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub percent: u8,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    browser_download_url: String,
}

/// Checks the default MioTune-Windows GitHub Releases endpoint for a newer release.
pub async fn check_github_release(current_version: &str) -> Result<ReleaseUpdateInfo, CoreError> {
    check_github_release_from(GITHUB_LATEST_RELEASE_API, current_version).await
}

/// Checks an explicit GitHub Releases JSON URL (split out so tests can run against a local mock server).
pub async fn check_github_release_from(
    api_url: &str,
    current_version: &str,
) -> Result<ReleaseUpdateInfo, CoreError> {
    let http = Client::builder()
        .timeout(Duration::from_secs(8))
        .user_agent("MioTune-Windows-Updater")
        .build()
        .unwrap_or_else(|_| Client::new());

    let resp = http
        .get(api_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| CoreError::Network(format!("Update check failed: {e}")))?;

    if !resp.status().is_success() {
        return Err(CoreError::Network(format!(
            "GitHub API HTTP {}",
            resp.status()
        )));
    }

    let release: GithubRelease = resp
        .json()
        .await
        .map_err(|e| CoreError::Network(format!("Invalid GitHub release JSON: {e}")))?;

    Ok(parse_release_info(current_version, release))
}

fn parse_release_info(current_version: &str, release: GithubRelease) -> ReleaseUpdateInfo {
    let latest_clean = release.tag_name.trim().trim_start_matches('v').to_string();
    let current_clean = current_version.trim().trim_start_matches('v').to_string();
    let has_update = is_newer_version(&current_clean, &latest_clean);
    let selected = select_best_windows_asset(&release.assets);

    ReleaseUpdateInfo {
        current_version: current_clean,
        latest_version: latest_clean,
        has_update,
        release_url: release.html_url,
        download_url: selected.as_ref().map(|a| a.browser_download_url.clone()),
        asset_name: selected.map(|a| a.name.clone()),
        notes: release.body.unwrap_or_default(),
    }
}

/// Validates that an update/asset download URL is either `https://` with a valid host
/// or a loopback `http://127.0.0.1[:port]/...` endpoint (for local integration tests).
/// Rejects lookalike hosts such as `http://127.0.0.1.evil.com/...` or non-HTTP(S) schemes.
pub fn is_allowed_update_url(raw: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    match parsed.scheme() {
        "https" => parsed.host_str().is_some_and(|h| !h.is_empty()),
        "http" => parsed.host_str() == Some("127.0.0.1"),
        _ => false,
    }
}

/// Selects the preferred Windows asset:
/// 1) Windows installer (`*setup*.exe` or `*installer*.exe`)
/// 2) Standalone `.exe` binary
/// 3) Portable Windows `.zip`
fn select_best_windows_asset(assets: &[GithubAsset]) -> Option<&GithubAsset> {
    let valid: Vec<&GithubAsset> = assets
        .iter()
        .filter(|a| is_allowed_update_url(&a.browser_download_url))
        .collect();

    if let Some(a) = valid.iter().find(|a| {
        let n = a.name.to_ascii_lowercase();
        n.ends_with(".exe") && (n.contains("setup") || n.contains("installer"))
    }) {
        return Some(*a);
    }

    if let Some(a) = valid
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
    {
        return Some(*a);
    }

    if let Some(a) = valid.iter().find(|a| {
        let n = a.name.to_ascii_lowercase();
        n.ends_with(".zip") && (n.contains("win") || n.contains("x64") || n.contains("portable"))
    }) {
        return Some(*a);
    }

    valid
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with(".zip"))
        .copied()
}

/// Streams a Windows update package (`.exe` or `.zip`) to `updates_dir` with progress reporting
/// and header integrity validation (PE `MZ` for `.exe`, `PK\x03\x04` for `.zip`).
pub async fn download_update_with_progress<F>(
    url: &str,
    asset_name: Option<&str>,
    updates_dir: &Path,
    mut on_progress: F,
) -> Result<PathBuf, CoreError>
where
    F: FnMut(UpdateDownloadProgress),
{
    let trimmed = url.trim();
    if !is_allowed_update_url(trimmed) {
        return Err(CoreError::InvalidInput(
            "Update download URL must use https://".into(),
        ));
    }

    let safe_name = sanitize_asset_filename(asset_name, trimmed);
    let is_zip = safe_name.to_ascii_lowercase().ends_with(".zip");

    let http = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(240))
        .user_agent("MioTune-Windows-Updater")
        .build()
        .unwrap_or_else(|_| Client::new());

    let mut resp = http
        .get(trimmed)
        .send()
        .await
        .map_err(|e| CoreError::Network(format!("Update download failed: {e}")))?;

    if !resp.status().is_success() {
        return Err(CoreError::Network(format!(
            "Update download returned HTTP {}",
            resp.status()
        )));
    }

    let total_bytes = resp.content_length().unwrap_or(0);
    tokio::fs::create_dir_all(updates_dir)
        .await
        .map_err(|e| CoreError::Storage(format!("Could not create updates dir: {e}")))?;

    let final_path = updates_dir.join(&safe_name);
    let part_path = updates_dir.join(format!("{safe_name}.part"));
    let _ = tokio::fs::remove_file(&part_path).await;

    let mut file = tokio::fs::File::create(&part_path)
        .await
        .map_err(|e| CoreError::Storage(format!("Could not create update temp file: {e}")))?;

    let mut downloaded: u64 = 0;
    let mut magic_buf: Vec<u8> = Vec::with_capacity(4);
    let mut last_emit = Instant::now();

    on_progress(UpdateDownloadProgress {
        downloaded_bytes: 0,
        total_bytes,
        percent: 0,
    });

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| CoreError::Network(format!("Download interrupted: {e}")))?
    {
        if magic_buf.len() < 4 {
            let need = 4 - magic_buf.len();
            magic_buf.extend_from_slice(&chunk[..chunk.len().min(need)]);
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| CoreError::Storage(format!("Failed writing update file: {e}")))?;
        downloaded += chunk.len() as u64;

        if last_emit.elapsed() >= Duration::from_millis(120) {
            last_emit = Instant::now();
            let percent = downloaded
                .saturating_mul(100)
                .checked_div(total_bytes)
                .map_or(0, |p| p.min(99) as u8);
            on_progress(UpdateDownloadProgress {
                downloaded_bytes: downloaded,
                total_bytes,
                percent,
            });
        }
    }

    file.flush()
        .await
        .map_err(|e| CoreError::Storage(format!("Failed flushing update file: {e}")))?;
    drop(file);

    // Validate header magic so HTML error pages / truncated payloads are rejected safely
    let valid_magic = if is_zip {
        magic_buf.len() >= 4 && magic_buf.as_slice() == b"PK\x03\x04"
    } else {
        magic_buf.len() >= 2 && &magic_buf[..2] == b"MZ"
    };
    if downloaded < 1024 || !valid_magic {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(CoreError::Network(
            "Downloaded file failed Windows executable/archive integrity check.".into(),
        ));
    }

    let _ = tokio::fs::remove_file(&final_path).await;
    tokio::fs::rename(&part_path, &final_path)
        .await
        .map_err(|e| CoreError::Storage(format!("Failed finalizing update file: {e}")))?;

    on_progress(UpdateDownloadProgress {
        downloaded_bytes: downloaded,
        total_bytes: total_bytes.max(downloaded),
        percent: 100,
    });

    Ok(final_path)
}

/// Launches a downloaded Windows `.exe` installer/binary or reveals a `.zip` in Explorer.
/// For Inno Setup installers (`*Setup*.exe` / `*installer*.exe`), passes `/SILENT /CLOSEAPPLICATIONS`
/// so updating from `v0.1.0 -> v0.1.1` installs cleanly and auto-relaunches the new version.
pub fn launch_downloaded_update(path: &Path) -> Result<(), CoreError> {
    if !path.is_file() {
        return Err(CoreError::Storage("Downloaded update file not found".into()));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let file_name_lower = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    #[cfg(target_os = "windows")]
    {
        if ext == "exe" {
            let mut cmd = std::process::Command::new(path);
            if file_name_lower.contains("setup") || file_name_lower.contains("installer") {
                cmd.args(["/SILENT", "/CLOSEAPPLICATIONS", "/NOCANCEL"]);
            }
            cmd.spawn()
                .map_err(|e| CoreError::Storage(format!("Failed launching installer: {e}")))?;
        } else {
            std::process::Command::new("explorer.exe")
                .arg(format!("/select,{}", path.display()))
                .spawn()
                .map_err(|e| CoreError::Storage(format!("Failed opening Explorer: {e}")))?;
        }
        Ok(())
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (ext, file_name_lower);
        Ok(())
    }
}

/// Opens a validated `https://` URL (such as the GitHub Release page) directly via Win32
/// `ShellExecuteW` without invoking `cmd.exe` (immune to shell metacharacter injection).
pub fn open_url_in_browser(url: &str) {
    let trimmed = url.trim();
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return;
    };
    if parsed.scheme() != "https" || parsed.host_str().is_none_or(str::is_empty) {
        return;
    }
    let safe_url = parsed.as_str();
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::{PCWSTR, w};

        let wide_url: Vec<u16> = safe_url.encode_utf16().chain(std::iter::once(0)).collect();
        #[allow(unsafe_code)]
        unsafe {
            let _ = ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide_url.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = safe_url;
    }
}

fn sanitize_asset_filename(asset_name: Option<&str>, url: &str) -> String {
    let raw = asset_name
        .filter(|s| !s.trim().is_empty())
        .or_else(|| url.rsplit('/').next().filter(|s| !s.is_empty()))
        .unwrap_or("MioTune-Windows-update.exe");

    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    if cleaned.is_empty() || cleaned.starts_with('.') {
        "MioTune-Windows-update.exe".to_string()
    } else {
        cleaned
    }
}

/// Parses a SemVer string (`"v1.2.3"`, `"1.2.3-beta.1"`) into `(major, minor, patch, is_prerelease)`.
pub fn parse_semver(v: &str) -> (u64, u64, u64, bool) {
    let trimmed = v.trim().trim_start_matches(['v', 'V']);
    let (core, has_pre) = match trimmed.split_once('-') {
        Some((c, pre)) => (c, !pre.trim().is_empty()),
        None => (trimmed, false),
    };
    let mut parts = core.split('.');
    let major = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (major, minor, patch, has_pre)
}

/// Returns `true` when `latest` is strictly newer than `current` (stable release > same-version prerelease).
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let (c_maj, c_min, c_pat, c_pre) = parse_semver(current);
    let (l_maj, l_min, l_pat, l_pre) = parse_semver(latest);
    match (l_maj, l_min, l_pat).cmp(&(c_maj, c_min, c_pat)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => c_pre && !l_pre,
    }
}
