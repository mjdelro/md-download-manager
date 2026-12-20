use std::path::{Path, PathBuf};

use futures_util::StreamExt;
use reqwest::Client;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

use crate::error::{CoreError, Result};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const RELEASES_API_URL: &str =
    "https://api.github.com/repos/mjdelro/md-download-manager/releases?per_page=10";

#[derive(Debug, Clone)]
pub struct UpdateAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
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
        _ => latest.trim_start_matches('v') != current.trim_start_matches('v'),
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

    assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with(suffix))
        .map(|a| UpdateAsset {
            name: a.name.clone(),
            download_url: a.browser_download_url.clone(),
            size: a.size,
        })
}

/// Query GitHub Releases for the newest version (including beta pre-releases).
pub async fn check_for_update() -> Result<UpdateInfo> {
    let client = Client::builder()
        .user_agent(format!("md-download-manager/{CURRENT_VERSION}"))
        .timeout(std::time::Duration::from_secs(12))
        .build()?;

    let resp = client
        .get(RELEASES_API_URL)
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
    let releases: Vec<GhRelease> = serde_json::from_str(&text)
        .map_err(|e| CoreError::InvalidConfig(format!("Failed to parse release info: {e}")))?;

    let latest = releases
        .into_iter()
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
        tag_name: latest.tag_name,
        release_url: latest.html_url.unwrap_or_default(),
        notes: latest.body.unwrap_or_default().trim().to_string(),
        update_available,
        asset,
    })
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
    std::fs::create_dir_all(dest_dir)?;
    let dest = dest_dir.join(&asset.name);

    let client = Client::builder()
        .user_agent(format!("md-download-manager/{CURRENT_VERSION}"))
        .connect_timeout(std::time::Duration::from_secs(15))
        .build()?;

    let resp = client.get(&asset.download_url).send().await?;
    if !resp.status().is_success() {
        return Err(CoreError::HttpStatus {
            status: resp.status().as_u16(),
            message: "Update download failed".to_string(),
        });
    }

    let total = resp.content_length().unwrap_or(asset.size);
    let mut downloaded: u64 = 0;

    let mut file = tokio::fs::File::create(&dest).await?;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        file.write_all(&bytes).await?;
        downloaded += bytes.len() as u64;
        on_progress(downloaded, total);
    }
    file.flush().await?;
    drop(file);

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
}
