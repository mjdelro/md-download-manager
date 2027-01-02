use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::Client;

use crate::engine::apply_request_headers;
use crate::error::{CoreError, Result};
use crate::models::RequestHeaders;

pub(crate) const SEGMENT_TIMEOUT: Duration = Duration::from_secs(25);
pub(crate) const MAX_MANIFEST_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn resume_path(dest: &Path) -> PathBuf {
    PathBuf::from(format!("{}.resume", dest.display()))
}

pub(crate) fn read_resume_count(path: &Path, expected_url: &str) -> usize {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return 0;
    };
    let mut lines = raw.lines();
    let Some(saved_url) = lines.next() else {
        return 0;
    };
    if saved_url != expected_url {
        return 0;
    }
    lines
        .next()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0)
}

pub(crate) fn write_resume_count(path: &Path, url: &str, count: usize) {
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    if std::fs::write(&tmp, format!("{url}\n{count}")).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

pub(crate) fn jitter_ms(base_ms: u64) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos % (base_ms / 4).max(1)
}

pub(crate) fn find_ffmpeg() -> Option<PathBuf> {
    use std::process::{Command, Stdio};
    use std::sync::OnceLock;

    static CACHED: OnceLock<Option<PathBuf>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            #[allow(unused_mut)]
            let mut candidates = vec![PathBuf::from("ffmpeg")];
            #[cfg(target_os = "macos")]
            {
                candidates.push(PathBuf::from("/opt/homebrew/bin/ffmpeg"));
                candidates.push(PathBuf::from("/usr/local/bin/ffmpeg"));
            }
            candidates.into_iter().find(|bin| {
                Command::new(bin)
                    .arg("-version")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            })
        })
        .clone()
}

pub(crate) async fn flush_and_sync_writer(mut out: std::io::BufWriter<std::fs::File>) {
    let _ = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let _ = out.flush();
        if let Ok(inner) = out.into_inner() {
            let _ = inner.sync_data();
        }
    })
    .await;
}

pub(crate) async fn fetch_manifest_text(
    client: &Client,
    url: &str,
    headers: &RequestHeaders,
    label: &str,
) -> Result<(String, String)> {
    let resp = apply_request_headers(client.get(url), headers)
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(CoreError::HttpStatus {
            status: resp.status().as_u16(),
            message: format!("failed to fetch {label} ({url})"),
        });
    }
    let final_url = resp.url().to_string();
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_MANIFEST_BYTES as u64)
    {
        return Err(CoreError::InvalidConfig(format!(
            "{label} exceeded {MAX_MANIFEST_BYTES} byte limit ({url})"
        )));
    }
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        if buf.len().saturating_add(bytes.len()) > MAX_MANIFEST_BYTES {
            return Err(CoreError::InvalidConfig(format!(
                "{label} exceeded {MAX_MANIFEST_BYTES} byte limit ({url})"
            )));
        }
        buf.extend_from_slice(&bytes);
    }
    Ok((final_url, String::from_utf8_lossy(&buf).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_count_guards_against_url_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stream.ts.resume");
        write_resume_count(&path, "https://example.com/a.m3u8", 42);
        assert_eq!(read_resume_count(&path, "https://example.com/a.m3u8"), 42);
        assert_eq!(read_resume_count(&path, "https://example.com/b.m3u8"), 0);
    }
}
