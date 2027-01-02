use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use futures_util::future::try_join_all;
use futures_util::StreamExt;
use reqwest::Client;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

use crate::error::{CoreError, Result};

fn updater_client() -> Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let client = Client::builder()
        .user_agent(format!("md-download-manager/{CURRENT_VERSION}"))
        .connect_timeout(std::time::Duration::from_secs(15))
        .build()?;
    let _ = CLIENT.set(client);
    Ok(CLIENT.get().expect("updater client initialized"))
}

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const RELEASES_API_URL: &str =
    "https://api.github.com/repos/mjdelro/md-download-manager/releases?per_page=20";
pub const EXTENSION_RAW_BASE: &str =
    "https://raw.githubusercontent.com/mjdelro/md-download-manager/main/extension";
pub const EXTENSION_FILES: &[&str] = &[
    "manifest.json",
    "background.js",
    "content.js",
    "content.css",
    "popup.html",
    "popup.css",
    "popup.js",
    "icons/icon16.png",
    "icons/icon48.png",
    "icons/icon128.png",
];

use sha2::{Digest, Sha256};

#[derive(Debug, Clone)]
pub struct UpdateAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
    pub sha256sums_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub release_url: String,
    pub notes: String,
    pub update_available: bool,
    pub asset: Option<UpdateAsset>,
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// Compare two version strings (handles leading `v` and optional `-beta`/`-alpha` prerelease).
pub fn is_newer_version(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// Returns `(major, minor, patch, pre_rank, pre_num)` where stable > beta > alpha.
fn parse_version(raw: &str) -> Option<(u64, u64, u64, u8, u64)> {
    let s = raw.trim().trim_start_matches('v').trim_start_matches('V');
    let (core, pre) = match s.split_once('-') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;

    let (pre_rank, pre_num) = match pre {
        None => (3u8, 0u64), // stable release ranks highest
        Some(p) => {
            let pl = p.to_ascii_lowercase();
            let rank = if pl.starts_with("rc") {
                2
            } else if pl.starts_with("beta") {
                1
            } else {
                0
            };
            let digits: String = pl.chars().filter(|c| c.is_ascii_digit()).collect();
            let num = digits.parse::<u64>().unwrap_or(0);
            (rank, num)
        }
    };

    Some((major, minor, patch, pre_rank, pre_num))
}

fn find_sha256sums_url(assets: &[GhAsset]) -> Option<String> {
    assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        .map(|a| a.browser_download_url.clone())
}

pub fn parse_sha256sums(text: &str, filename: &str) -> Option<String> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(raw_name) = parts.next() else {
            continue;
        };
        let name = raw_name.trim_start_matches('*');
        if name == filename && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn pick_platform_asset(assets: &[GhAsset]) -> Option<UpdateAsset> {
    let suffix = if cfg!(target_os = "linux") {
        ".appimage"
    } else if cfg!(target_os = "macos") {
        ".dmg"
    } else if cfg!(target_os = "windows") {
        ".msi"
    } else {
        return None;
    };

    let sha256sums_url = find_sha256sums_url(assets);
    assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with(suffix))
        .map(|a| UpdateAsset {
            name: a.name.clone(),
            download_url: a.browser_download_url.clone(),
            size: a.size,
            sha256sums_url,
        })
}

fn build_update_info(releases: &[GhRelease]) -> Result<UpdateInfo> {
    let latest = releases
        .iter()
        .filter(|r| !r.draft)
        .max_by(|a, b| {
            let va = parse_version(&a.tag_name).unwrap_or((0, 0, 0, 0, 0));
            let vb = parse_version(&b.tag_name).unwrap_or((0, 0, 0, 0, 0));
            va.cmp(&vb)
        })
        .ok_or_else(|| CoreError::NotFound("No releases found.".to_string()))?;

    let latest_version = latest.tag_name.trim_start_matches('v').to_string();
    let update_available = is_newer_version(&latest_version, CURRENT_VERSION);
    let asset = pick_platform_asset(&latest.assets);

    Ok(UpdateInfo {
        current_version: CURRENT_VERSION.to_string(),
        latest_version,
        tag_name: latest.tag_name.clone(),
        release_url: latest.html_url.clone().unwrap_or_default(),
        notes: latest.body.clone().unwrap_or_default().trim().to_string(),
        update_available,
        asset,
    })
}

/// Query GitHub Releases for the newest version (including beta pre-releases).
pub async fn check_for_update() -> Result<UpdateInfo> {
    let releases = fetch_releases().await?;
    build_update_info(&releases)
}

/// Check app updates and sync staged browser extensions using a single GitHub Releases request.
pub async fn check_for_update_with_extensions(data_dir: &Path) -> (Result<UpdateInfo>, Option<String>) {
    match fetch_releases().await {
        Ok(releases) => {
            let app_res = build_update_info(&releases);
            let ext_note = sync_installed_extensions_with_releases(data_dir, &releases)
                .await
                .ok()
                .flatten();
            (app_res, ext_note)
        }
        Err(err) => {
            // Still allow extension repo sync even if releases API is rate-limited.
            let ext_note = sync_installed_extensions_with_releases(data_dir, &[])
                .await
                .ok()
                .flatten();
            (Err(err), ext_note)
        }
    }
}

/// Download a release asset into `dest_dir` with progress callbacks.
pub async fn download_update<F>(
    asset: &UpdateAsset,
    dest_dir: &Path,
    mut on_progress: F,
) -> Result<PathBuf>
where
    F: FnMut(u64, u64),
{
    tokio::fs::create_dir_all(dest_dir).await?;
    let safe_name = {
        let mut comps = Path::new(&asset.name).components();
        match (comps.next(), comps.next()) {
            (Some(std::path::Component::Normal(c)), None) => c.to_string_lossy().to_string(),
            _ => {
                return Err(CoreError::InvalidConfig(format!(
                    "Invalid update asset filename: {}",
                    asset.name
                )));
            }
        }
    };
    if !asset.download_url.to_ascii_lowercase().starts_with("https://") {
        return Err(CoreError::InvalidConfig(
            "Update asset URL must use HTTPS".to_string(),
        ));
    }
    let dest = dest_dir.join(&safe_name);
    let tmp_dest = dest_dir.join(format!(".{safe_name}.tmp"));

    let client = updater_client()?;

    let resp = client.get(&asset.download_url).send().await?;
    if !resp.status().is_success() {
        return Err(CoreError::HttpStatus {
            status: resp.status().as_u16(),
            message: "Update download failed".to_string(),
        });
    }

    let total = resp.content_length().unwrap_or(asset.size);
    let mut downloaded: u64 = 0;

    let mut file = tokio::fs::File::create(&tmp_dest).await?;
    let mut hasher = Sha256::new();
    let mut stream = resp.bytes_stream();
    let write_res: Result<()> = async {
        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            hasher.update(&bytes);
            file.write_all(&bytes).await?;
            downloaded += bytes.len() as u64;
            on_progress(downloaded, total);
        }
        file.flush().await?;
        Ok(())
    }
    .await;
    drop(file);
    if let Err(err) = write_res {
        let _ = tokio::fs::remove_file(&tmp_dest).await;
        return Err(err);
    }

    let Some(ref sums_url) = asset.sha256sums_url else {
        let _ = tokio::fs::remove_file(&tmp_dest).await;
        return Err(CoreError::InvalidConfig(format!(
            "Release is missing SHA256SUMS.txt; refusing to install unverified update {safe_name}"
        )));
    };
    if !sums_url.to_ascii_lowercase().starts_with("https://") {
        let _ = tokio::fs::remove_file(&tmp_dest).await;
        return Err(CoreError::InvalidConfig(format!(
            "Update checksum URL must use HTTPS for {safe_name}"
        )));
    }
    let sums_resp = match client.get(sums_url).send().await {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            let _ = tokio::fs::remove_file(&tmp_dest).await;
            return Err(CoreError::InvalidConfig(format!(
                "Failed to fetch SHA256SUMS.txt (HTTP {}) for {safe_name}",
                r.status()
            )));
        }
        Err(err) => {
            let _ = tokio::fs::remove_file(&tmp_dest).await;
            return Err(CoreError::InvalidConfig(format!(
                "Failed to fetch SHA256SUMS.txt for {safe_name}: {err}"
            )));
        }
    };
    let sums_text = match sums_resp.text().await {
        Ok(t) => t,
        Err(err) => {
            let _ = tokio::fs::remove_file(&tmp_dest).await;
            return Err(CoreError::InvalidConfig(format!(
                "Failed to read SHA256SUMS.txt for {safe_name}: {err}"
            )));
        }
    };
    let Some(expected) = parse_sha256sums(&sums_text, &safe_name) else {
        let _ = tokio::fs::remove_file(&tmp_dest).await;
        return Err(CoreError::InvalidConfig(format!(
            "Missing SHA-256 entry for {safe_name} in SHA256SUMS.txt"
        )));
    };
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        let _ = tokio::fs::remove_file(&tmp_dest).await;
        return Err(CoreError::InvalidConfig(format!(
            "Update checksum mismatch for {safe_name} (expected {expected}, got {actual})"
        )));
    }

    tokio::fs::rename(&tmp_dest, &dest).await?;

    #[cfg(unix)]
    if asset.name.to_ascii_lowercase().ends_with(".appimage") {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&dest) {
            let mut perms = meta.permissions();
            perms.set_mode(0o755);
            let _ = std::fs::set_permissions(&dest, perms);
        }
    }

    Ok(dest)
}

#[derive(Debug, Clone)]
pub struct ExtensionUpdateInfo {
    pub local_version: Option<String>,
    pub remote_version: Option<String>,
    pub update_available: bool,
    pub signed_xpi_asset: Option<UpdateAsset>,
    pub unsigned_xpi_asset: Option<UpdateAsset>,
}

fn parse_xpi_version(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let rest = lower.strip_prefix("md-download-manager-")?;
    let stem = rest
        .strip_suffix("-signed.xpi")
        .or_else(|| rest.strip_suffix(".xpi"))?;
    if stem.is_empty() {
        return None;
    }
    Some(stem.to_string())
}

/// Remove leftover `*.tmp` files from interrupted extension updates in `ext_dir` and `ext_dir/icons`.
pub fn cleanup_stale_extension_tmp(ext_dir: &Path) -> usize {
    let mut removed = 0;
    for dir in [ext_dir.to_path_buf(), ext_dir.join("icons")] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path.extension().and_then(|e| e.to_str()) == Some("tmp")
                && std::fs::remove_file(&path).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

/// Read the installed extension version from `<ext_dir>/manifest.json`.
pub fn read_local_extension_version(ext_dir: &Path) -> Option<String> {
    let manifest_path = ext_dir.join("manifest.json");
    let raw = std::fs::read_to_string(manifest_path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    val.get("version")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Find the highest-versioned staged XPI inside `dir`.
pub fn find_newest_local_xpi_in(dir: &Path, signed_only: bool) -> Option<(String, PathBuf)> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(String, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let lower = name.to_ascii_lowercase();
        let is_signed = lower.ends_with("-signed.xpi");
        let is_xpi = lower.ends_with(".xpi");
        if signed_only && !is_signed {
            continue;
        }
        if !signed_only && (!is_xpi || is_signed) {
            continue;
        }
        let Some(ver) = parse_xpi_version(&name) else {
            continue;
        };
        let replace = match &best {
            None => true,
            Some((best_ver, _)) => is_newer_version(&ver, best_ver),
        };
        if replace {
            best = Some((ver, path));
        }
    }
    best
}

async fn fetch_releases() -> Result<Vec<GhRelease>> {
    let client = updater_client()?;

    let resp = client
        .get(RELEASES_API_URL)
        .timeout(std::time::Duration::from_secs(12))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?;

    if !resp.status().is_success() {
        return Err(CoreError::HttpStatus {
            status: resp.status().as_u16(),
            message: "GitHub releases request failed".to_string(),
        });
    }

    let text = resp.text().await?;
    serde_json::from_str(&text)
        .map_err(|e| CoreError::InvalidConfig(format!("Failed to parse release info: {e}")))
}

fn pick_newest_xpi_asset(releases: &[GhRelease], signed_only: bool) -> Option<(String, UpdateAsset)> {
    let mut best: Option<(String, UpdateAsset)> = None;
    for rel in releases.iter().filter(|r| !r.draft) {
        for a in &rel.assets {
            let lower = a.name.to_ascii_lowercase();
            let is_signed = lower.ends_with("-signed.xpi");
            let is_xpi = lower.ends_with(".xpi");
            if signed_only && !is_signed {
                continue;
            }
            if !signed_only && (!is_xpi || is_signed) {
                continue;
            }
            let ver = parse_xpi_version(&a.name)
                .unwrap_or_else(|| rel.tag_name.trim_start_matches('v').to_string());
            let replace = match &best {
                None => true,
                Some((best_ver, _)) => is_newer_version(&ver, best_ver),
            };
            if replace {
                best = Some((
                    ver,
                    UpdateAsset {
                        name: a.name.clone(),
                        download_url: a.browser_download_url.clone(),
                        size: a.size,
                        sha256sums_url: find_sha256sums_url(&rel.assets),
                    },
                ));
            }
        }
    }
    best
}

/// Download the latest extension files concurrently from GitHub (`main/extension`) into `dest_dir`.
/// Returns the downloaded extension version string from `manifest.json`.
pub async fn download_extension_from_repo(dest_dir: &Path) -> Result<String> {
    let client = updater_client()?;

    let fetched = try_join_all(EXTENSION_FILES.iter().map(|rel| async move {
        let url = format!("{EXTENSION_RAW_BASE}/{rel}");
        let resp = client
            .get(&url)
            .timeout(std::time::Duration::from_secs(20))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(CoreError::HttpStatus {
                status: resp.status().as_u16(),
                message: format!("Failed to fetch extension file: {rel}"),
            });
        }
        let bytes = resp.bytes().await?;
        Ok::<(&str, Vec<u8>), CoreError>((*rel, bytes.to_vec()))
    }))
    .await?;

    let manifest_bytes = fetched
        .iter()
        .find(|(rel, _)| *rel == "manifest.json")
        .map(|(_, b)| b)
        .ok_or_else(|| {
            CoreError::InvalidConfig("Downloaded extension missing manifest.json.".to_string())
        })?;
    let version = serde_json::from_slice::<serde_json::Value>(manifest_bytes)
        .ok()
        .and_then(|v| {
            v.get("version")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string())
        })
        .ok_or_else(|| {
            CoreError::InvalidConfig("Downloaded extension manifest.json is invalid.".to_string())
        })?;

    // Bytes are already validated in memory; a unique temp name + rename per file keeps
    // concurrent syncs from sharing scratch files or leaving truncated files behind.
    // manifest.json goes last so a partial failure never marks the update as installed.
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let (manifest, rest): (Vec<_>, Vec<_>) =
        fetched.iter().partition(|(rel, _)| *rel == "manifest.json");
    for (rel, bytes) in rest.into_iter().chain(manifest) {
        let target = dest_dir.join(rel);
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let file_name = target.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let tmp = target.with_file_name(format!("{file_name}.{nonce}.tmp"));
        let written = match tokio::fs::write(&tmp, bytes).await {
            Ok(()) => tokio::fs::rename(&tmp, &target).await,
            Err(err) => Err(err),
        };
        if let Err(err) = written {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(err.into());
        }
    }

    Ok(version)
}

/// Download the newest Mozilla-signed `.xpi` from GitHub Releases into `dest_dir`.
pub async fn download_latest_signed_xpi(dest_dir: &Path) -> Result<Option<(String, PathBuf)>> {
    let releases = fetch_releases().await?;
    let Some((ver, asset)) = pick_newest_xpi_asset(&releases, true) else {
        return Ok(None);
    };
    let path = download_update(&asset, dest_dir, |_, _| {}).await?;
    Ok(Some((ver, path)))
}

async fn fetch_remote_extension_version() -> Option<String> {
    let client = updater_client().ok()?;
    let resp = client
        .get(format!("{EXTENSION_RAW_BASE}/manifest.json"))
        .timeout(std::time::Duration::from_secs(12))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().await.ok()?;
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| {
            v.get("version")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string())
        })
}

/// Check GitHub for newer extension files / signed XPI relative to what is staged in `data_dir`.
pub async fn check_extension_update(data_dir: &Path) -> Result<ExtensionUpdateInfo> {
    let releases = fetch_releases().await.unwrap_or_default();
    let ext_dir = data_dir.join("extension");
    let local_version = read_local_extension_version(&ext_dir);
    let remote_version = fetch_remote_extension_version().await;
    let signed_xpi_asset = pick_newest_xpi_asset(&releases, true).map(|(_, a)| a);
    let unsigned_xpi_asset = pick_newest_xpi_asset(&releases, false).map(|(_, a)| a);

    let update_available = match (&remote_version, &local_version) {
        (Some(rem), Some(loc)) => is_newer_version(rem, loc),
        _ => false,
    };

    Ok(ExtensionUpdateInfo {
        local_version,
        remote_version,
        update_available,
        signed_xpi_asset,
        unsigned_xpi_asset,
    })
}

async fn sync_installed_extensions_with_releases(
    data_dir: &Path,
    releases: &[GhRelease],
) -> Result<Option<String>> {
    let ext_dir = data_dir.join("extension");
    let has_staged_ext = ext_dir.join("manifest.json").is_file();
    let local_signed = find_newest_local_xpi_in(data_dir, true);

    if !has_staged_ext && local_signed.is_none() {
        return Ok(None);
    }

    let mut updated_notes = Vec::new();

    if has_staged_ext {
        let local_ver = read_local_extension_version(&ext_dir);
        let remote_ver = fetch_remote_extension_version().await;
        if let (Some(rem), Some(loc)) = (&remote_ver, &local_ver)
            && is_newer_version(rem, loc)
            && let Ok(new_ver) = download_extension_from_repo(&ext_dir).await
        {
            updated_notes.push(format!("Browser extension updated to v{new_ver}."));
        }
    }

    if let (Some((local_ver, _)), Some((remote_ver, asset))) =
        (&local_signed, pick_newest_xpi_asset(releases, true))
        && is_newer_version(&remote_ver, local_ver)
        && download_update(&asset, data_dir, |_, _| {}).await.is_ok()
    {
        updated_notes.push(format!("Signed Firefox XPI updated to v{remote_ver}."));
    }

    if updated_notes.is_empty() {
        Ok(None)
    } else {
        Ok(Some(updated_notes.join(" ")))
    }
}

/// Automatically update staged extensions in `data_dir` when newer versions exist on GitHub.
/// Does nothing if no extension has been staged yet.
pub async fn sync_installed_extensions(data_dir: &Path) -> Result<Option<String>> {
    let releases = fetch_releases().await.unwrap_or_default();
    sync_installed_extensions_with_releases(data_dir, &releases).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_handles_beta_tags() {
        assert!(is_newer_version("0.2.1-beta", "0.2.0-beta"));
        assert!(is_newer_version("v0.2.1-beta", "0.2.0-beta"));
        assert!(is_newer_version("0.2.1", "0.2.1-beta"));
        assert!(!is_newer_version("0.2.0-beta", "0.2.1-beta"));
        assert!(!is_newer_version("0.2.1-beta", "0.2.1-beta"));
    }

    #[test]
    fn parse_xpi_version_extracts_signed_and_unsigned() {
        assert_eq!(
            parse_xpi_version("md-download-manager-0.2.2-signed.xpi").as_deref(),
            Some("0.2.2")
        );
        assert_eq!(
            parse_xpi_version("md-download-manager-0.2.3.xpi").as_deref(),
            Some("0.2.3")
        );
    }

    #[test]
    fn parse_sha256sums_matches_exact_asset_name() {
        let h = "3e08d7515bc2485ee09d2f3a1111111111111111111111111111111111111111";
        let sums = format!(
            "{h}  MDDownloadManager-0.3.5-x86_64.AppImage\n\
             {h} *md-download-manager-0.2.9-signed.xpi\n"
        );
        assert_eq!(
            parse_sha256sums(&sums, "MDDownloadManager-0.3.5-x86_64.AppImage").as_deref(),
            Some(h)
        );
        assert_eq!(
            parse_sha256sums(&sums, "md-download-manager-0.2.9-signed.xpi").as_deref(),
            Some(h)
        );
        assert_eq!(parse_sha256sums(&sums, "missing.AppImage"), None);
    }
}
