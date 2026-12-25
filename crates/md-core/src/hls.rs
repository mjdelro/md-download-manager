use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use futures_util::stream::{self, StreamExt};
use reqwest::Client;
use tokio::sync::watch;
use tracing::info;
use url::Url;

const SEGMENT_TIMEOUT: Duration = Duration::from_secs(25);

fn has_ffmpeg() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

fn jitter_ms(base_ms: u64) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos % (base_ms / 4).max(1)
}

use crate::engine::apply_request_headers;
use crate::error::{CoreError, Result};
use crate::models::{
    DownloadRecord, DownloadSnapshot, DownloadStatus, RequestHeaders, VerificationStatus,
};
use crate::speed::SpeedLimiter;

pub fn is_hls_url(url: &str) -> bool {
    let base = url.split('?').next().unwrap_or(url);
    base.to_ascii_lowercase().ends_with(".m3u8")
}

/// Download a non-DRM HLS (`.m3u8`) playlist into a single output file.
/// Remuxes to `.mp4` with `ffmpeg -c copy` if `ffmpeg` is available on `PATH`,
/// otherwise keeps the concatenated MPEG-TS stream cleanly.
#[allow(clippy::result_large_err)]
pub async fn run_hls_download<F>(
    client: Client,
    mut record: DownloadRecord,
    limiter: SpeedLimiter,
    cancel_rx: watch::Receiver<bool>,
    on_snapshot: F,
) -> std::result::Result<DownloadRecord, (CoreError, DownloadRecord)>
where
    F: Fn(DownloadSnapshot) + Send + Sync + 'static,
{
    record.status = DownloadStatus::Probing;
    emit_hls_snapshot(&on_snapshot, &record, 0, 0);

    let req_headers = RequestHeaders {
        referer: record.referer.clone(),
        cookie: record.cookie.clone(),
        user_agent: record.user_agent.clone(),
    };

    let (playlist_url, segment_urls) =
        match resolve_media_playlist(&client, &record.url, &req_headers, 0).await {
        Ok(res) => res,
        Err(err) => {
            record.status = DownloadStatus::Failed;
            record.error_message = Some(err.to_string());
            return Err((err, record));
        }
    };

    if segment_urls.is_empty() {
        let err = CoreError::HttpStatus {
            status: 0,
            message: format!("HLS playlist contained no downloadable segments ({playlist_url})"),
        };
        record.status = DownloadStatus::Failed;
        record.error_message = Some(err.to_string());
        return Err((err, record));
    }

    if let Err(err) = std::fs::create_dir_all(&record.save_dir) {
        record.status = DownloadStatus::Failed;
        record.error_message = Some(err.to_string());
        return Err((CoreError::Io(err), record));
    }

    // Ensure output filename ends in .ts (or .mp4 if ffmpeg is available).
    let ffmpeg_ok = tokio::task::spawn_blocking(has_ffmpeg)
        .await
        .unwrap_or(false);

    let stem = Path::new(&record.filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("stream")
        .to_string();
    let ts_path = record.save_dir.join(format!("{stem}.ts"));
    let final_path = if ffmpeg_ok {
        record.save_dir.join(format!("{stem}.mp4"))
    } else {
        ts_path.clone()
    };
    record.filename = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&record.filename)
        .to_string();

    let mut out_file = match File::create(&ts_path) {
        Ok(f) => BufWriter::with_capacity(512 * 1024, f),
        Err(err) => {
            record.status = DownloadStatus::Failed;
            record.error_message = Some(err.to_string());
            return Err((CoreError::Io(err), record));
        }
    };

    let total_segs = segment_urls.len() as u64;
    record.status = DownloadStatus::Downloading;
    record.downloaded_bytes = 0;
    record.total_bytes = None;
    record.error_message = None;

    let mut last_tick = Instant::now();
    let mut window_bytes: u64 = 0;
    let mut speed_bps: u64 = 0;

    // Fetch up to 8 HLS segments concurrently while writing in exact playback order.
    const HLS_CONCURRENCY: usize = 8;
    let mut seg_stream = stream::iter(segment_urls.into_iter().enumerate().map(|(idx, seg_url)| {
        let client = client.clone();
        let headers = req_headers.clone();
        async move { (idx, fetch_segment_with_retry(&client, &seg_url, &headers, 3).await) }
    }))
    .buffered(HLS_CONCURRENCY);

    while let Some((idx, res)) = seg_stream.next().await {
        if *cancel_rx.borrow() {
            record.status = DownloadStatus::Paused;
            emit_hls_snapshot(&on_snapshot, &record, 0, 0);
            return Err((CoreError::Paused, record));
        }

        let bytes = match res {
            Ok(b) => b,
            Err(err) => {
                drop(out_file);
                let _ = std::fs::remove_file(&ts_path);
                record.status = DownloadStatus::Failed;
                record.error_message = Some(format!("HLS segment {}/{}: {err}", idx + 1, total_segs));
                emit_hls_snapshot(&on_snapshot, &record, 0, 0);
                return Err((err, record));
            }
        };

        limiter.consume(bytes.len() as u64).await;
        if let Err(err) = out_file.write_all(&bytes) {
            record.status = DownloadStatus::Failed;
            record.error_message = Some(err.to_string());
            return Err((CoreError::Io(err), record));
        }

        let written = bytes.len() as u64;
        record.downloaded_bytes += written;
        window_bytes += written;

        let done_segs = (idx as u64) + 1;
        record.total_bytes = Some((record.downloaded_bytes / done_segs) * total_segs);

        if last_tick.elapsed() >= Duration::from_millis(180) || done_segs == total_segs {
            let dt = last_tick.elapsed().as_secs_f64().max(0.01);
            let sample_bps = (window_bytes as f64 / dt) as u64;
            speed_bps = if speed_bps == 0 {
                sample_bps
            } else {
                ((speed_bps as f64) * 0.70 + (sample_bps as f64) * 0.30) as u64
            };
            window_bytes = 0;
            last_tick = Instant::now();
            emit_hls_snapshot(&on_snapshot, &record, speed_bps, HLS_CONCURRENCY);
        }
    }

    let _ = tokio::task::spawn_blocking(move || {
        let _ = out_file.flush();
        if let Ok(inner) = out_file.into_inner() {
            let _ = inner.sync_data();
        }
    })
    .await;

    // Optional lossless remux to .mp4 via ffmpeg when installed.
    if ffmpeg_ok && final_path != ts_path {
        record.verification_status = VerificationStatus::Verifying;
        emit_hls_snapshot(&on_snapshot, &record, 0, 0);
        let ts_in = ts_path.clone();
        let mp4_out = final_path.clone();
        let remux = tokio::task::spawn_blocking(move || {
            Command::new("ffmpeg")
                .args(["-y", "-loglevel", "error", "-i"])
                .arg(&ts_in)
                .args(["-c", "copy", "-bsf:a", "aac_adtstoasc"])
                .arg(&mp4_out)
                .status()
        })
        .await;

        match remux {
            Ok(Ok(s)) if s.success() => {
                let _ = std::fs::remove_file(&ts_path);
                if let Ok(meta) = std::fs::metadata(&final_path) {
                    record.downloaded_bytes = meta.len();
                    record.total_bytes = Some(meta.len());
                }
                record.verification_status = VerificationStatus::Verified;
                info!("HLS remuxed to {}", final_path.display());
            }
            _ => {
                // Keep the raw .ts file safely if remux fails.
                record.filename = ts_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&record.filename)
                    .to_string();
                record.total_bytes = Some(record.downloaded_bytes);
                record.verification_status = VerificationStatus::Verified;
            }
        }
    } else {
        record.total_bytes = Some(record.downloaded_bytes);
        record.verification_status = VerificationStatus::Verified;
    }

    record.status = DownloadStatus::Completed;
    emit_hls_snapshot(&on_snapshot, &record, 0, 0);
    Ok(record)
}

async fn resolve_media_playlist(
    client: &Client,
    url_str: &str,
    req_headers: &RequestHeaders,
    depth: u8,
) -> Result<(String, Vec<String>)> {
    if depth > 3 {
        return Err(CoreError::HttpStatus {
            status: 0,
            message: "HLS playlist redirect depth exceeded".to_string(),
        });
    }
    let resp = apply_request_headers(client.get(url_str), req_headers)
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(CoreError::HttpStatus {
            status: resp.status().as_u16(),
            message: "failed to fetch HLS playlist".to_string(),
        });
    }
    let base = Url::parse(resp.url().as_str())?;
    const MAX_MANIFEST_BYTES: usize = 8 * 1024 * 1024;
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_MANIFEST_BYTES as u64)
    {
        return Err(CoreError::InvalidConfig(format!(
            "HLS playlist exceeded {MAX_MANIFEST_BYTES} byte limit ({url_str})"
        )));
    }
    let mut body_bytes = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        if body_bytes.len().saturating_add(bytes.len()) > MAX_MANIFEST_BYTES {
            return Err(CoreError::InvalidConfig(format!(
                "HLS playlist exceeded {MAX_MANIFEST_BYTES} byte limit ({url_str})"
            )));
        }
        body_bytes.extend_from_slice(&bytes);
    }
    let body = String::from_utf8_lossy(&body_bytes).into_owned();

    // Check for encrypted DRM stream: reject if ANY #EXT-X-KEY tag lacks METHOD=NONE.
    for line in body.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let is_none = rest
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("METHOD=NONE"));
            if !is_none {
                return Err(CoreError::HttpStatus {
                    status: 0,
                    message: "encrypted HLS stream is not supported".to_string(),
                });
            }
        }
    }

    if body.contains("#EXT-X-BYTERANGE") {
        return Err(CoreError::InvalidConfig(
            "HLS byte-range playlists (#EXT-X-BYTERANGE) are not yet supported.".to_string(),
        ));
    }

    let lines: Vec<&str> = body.lines().map(str::trim).collect();

    // Master playlist: select highest-BANDWIDTH variant.
    if body.contains("#EXT-X-STREAM-INF") {
        let mut best_bw: u64 = 0;
        let mut best_url: Option<String> = None;
        let mut i = 0;
        while i < lines.len() {
            if let Some(info) = lines[i].strip_prefix("#EXT-X-STREAM-INF:") {
                let bw = info
                    .split(',')
                    .find_map(|p| p.trim().strip_prefix("BANDWIDTH="))
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                if let Some(next) = lines.get(i + 1)
                    && !next.is_empty() && !next.starts_with('#')
                        && let Ok(resolved) = base.join(next)
                            && (bw >= best_bw || best_url.is_none()) {
                                best_bw = bw;
                                best_url = Some(resolved.to_string());
                            }
            }
            i += 1;
        }
        if let Some(variant) = best_url {
            return Box::pin(resolve_media_playlist(client, &variant, req_headers, depth + 1)).await;
        }
    }

    // Media playlist: collect optional EXT-X-MAP init segment (fMP4 HLS) + all segment URIs.
    let mut segments = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            if let Some(pos) = rest.find("URI=") {
                let raw_uri = &rest[pos + 4..];
                let uri = if let Some(stripped) = raw_uri.strip_prefix('"') {
                    stripped.split('"').next().unwrap_or("")
                } else {
                    raw_uri.split(',').next().unwrap_or("")
                };
                if !uri.is_empty()
                    && let Ok(resolved) = base.join(uri) {
                        segments.push(resolved.to_string());
                    }
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Ok(resolved) = base.join(line) {
            segments.push(resolved.to_string());
        }
    }
    Ok((url_str.to_string(), segments))
}

async fn fetch_segment_with_retry(
    client: &Client,
    url: &str,
    req_headers: &RequestHeaders,
    max_retries: u32,
) -> Result<axum::body::Bytes> {
    let mut attempt = 0;
    loop {
        let fut = async {
            let resp = apply_request_headers(client.get(url), req_headers)
                .send()
                .await
                .map_err(|e| (None, CoreError::Http(e)))?;
            if resp.status().is_success() {
                let bytes = resp
                    .bytes()
                    .await
                    .map_err(|e| (None, CoreError::Http(e)))?;
                return Ok::<_, (Option<u16>, CoreError)>(bytes);
            }
            let status = resp.status();
            let retryable = status.is_server_error()
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || status == reqwest::StatusCode::FORBIDDEN;
            Err((
                Some(status.as_u16()),
                if retryable {
                    CoreError::HttpStatus {
                        status: status.as_u16(),
                        message: "segment fetch failed (retryable)".to_string(),
                    }
                } else {
                    CoreError::HttpStatus {
                        status: status.as_u16(),
                        message: "segment fetch failed".to_string(),
                    }
                },
            ))
        };

        match tokio::time::timeout(SEGMENT_TIMEOUT, fut).await {
            Ok(Ok(bytes)) => return Ok(bytes),
            Ok(Err((Some(code), err)))
                if attempt < max_retries
                    && (code >= 500 || code == 429 || code == 403) =>
            {
                let _ = err;
                attempt += 1;
                let base_ms = 500 * attempt as u64;
                tokio::time::sleep(Duration::from_millis(base_ms + jitter_ms(base_ms))).await;
            }
            Ok(Err((_, err))) if attempt >= max_retries => return Err(err),
            Ok(Err((Some(_), err))) => return Err(err),
            Ok(Err((None, err))) => {
                attempt += 1;
                if attempt > max_retries {
                    return Err(err);
                }
                let base_ms = 250 * attempt as u64;
                tokio::time::sleep(Duration::from_millis(base_ms + jitter_ms(base_ms))).await;
            }
            Err(_) if attempt < max_retries => {
                attempt += 1;
                let base_ms = 300 * attempt as u64;
                tokio::time::sleep(Duration::from_millis(base_ms + jitter_ms(base_ms))).await;
            }
            Err(_) => {
                return Err(CoreError::HttpStatus {
                    status: 0,
                    message: "HLS segment read timeout".to_string(),
                });
            }
        }
    }
}

fn emit_hls_snapshot<F: Fn(DownloadSnapshot)>(
    on_snapshot: &F,
    record: &DownloadRecord,
    speed_bps: u64,
    active_connections: usize,
) {
    on_snapshot(DownloadSnapshot {
        id: record.id.clone(),
        filename: record.filename.clone(),
        save_dir: record.save_dir.clone(),
        category: record.category,
        url: record.url.clone(),
        queue_id: record.queue_id.clone(),
        status: record.status,
        total_bytes: record.total_bytes,
        downloaded_bytes: record.downloaded_bytes,
        speed_bps,
        active_connections,
        supports_range: false,
        expected_sha256: record.expected_sha256.clone(),
        actual_sha256: record.actual_sha256.clone(),
        verification_status: record.verification_status,
        referer: record.referer.clone(),
        cookie: record.cookie.clone(),
        user_agent: record.user_agent.clone(),
        mirror_urls: record.mirror_urls.clone(),
        error_message: record.error_message.clone(),
        created_at: record.created_at,
        segments: Vec::new(),
    });
}
