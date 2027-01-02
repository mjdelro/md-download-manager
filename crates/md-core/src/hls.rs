use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use futures_util::stream::{FuturesUnordered, StreamExt};
use reqwest::header::RANGE;
use reqwest::Client;
use tokio::sync::watch;
use tracing::info;
use url::Url;

use crate::engine::{apply_request_headers, emit_snapshot, resolve_unique_filename};
use crate::error::{CoreError, Result};
use crate::models::{
    DownloadRecord, DownloadSnapshot, DownloadStatus, RequestHeaders, VerificationStatus,
};
use crate::speed::SpeedLimiter;
use crate::stream_util::{
    fetch_manifest_text, flush_and_sync_writer, jitter_ms, read_resume_count,
    resume_path as hls_resume_path, write_resume_count, SEGMENT_TIMEOUT,
};

const HLS_CONCURRENCY: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq)]
struct HlsSegment {
    url: String,
    /// Optional inclusive HTTP byte range `(start, end)` from `#EXT-X-BYTERANGE`.
    byte_range: Option<(u64, u64)>,
}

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
    let default_ts = record.save_dir.join(format!("{stem}.ts"));
    let default_resume = hls_resume_path(&default_ts);
    let ts_path = if default_ts.exists()
        && default_resume.exists()
        && read_resume_count(&default_resume, &record.url) > 0
    {
        default_ts
    } else {
        let ts_name = resolve_unique_filename(&record.save_dir, &format!("{stem}.ts"));
        record.save_dir.join(&ts_name)
    };
    let resume_path = hls_resume_path(&ts_path);
    let final_path = if ffmpeg_ok {
        let mp4_name = resolve_unique_filename(&record.save_dir, &format!("{stem}.mp4"));
        record.save_dir.join(mp4_name)
    } else {
        ts_path.clone()
    };
    record.filename = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&record.filename)
        .to_string();

    let total_segs = segment_urls.len() as u64;
    let resume_from = if ts_path.exists() && resume_path.exists() {
        read_resume_count(&resume_path, &record.url).min(segment_urls.len())
    } else {
        0
    };

    let out_file_raw = if resume_from > 0 {
        OpenOptions::new().create(true).append(true).open(&ts_path)
    } else {
        File::create(&ts_path)
    };
    let mut out_file = match out_file_raw {
        Ok(f) => BufWriter::with_capacity(512 * 1024, f),
        Err(err) => {
            record.status = DownloadStatus::Failed;
            record.error_message = Some(err.to_string());
            return Err((CoreError::Io(err), record));
        }
    };

    record.status = DownloadStatus::Downloading;
    record.downloaded_bytes = std::fs::metadata(&ts_path).map(|m| m.len()).unwrap_or(0);
    record.total_bytes = None;
    record.error_message = None;

    let mut last_tick = Instant::now();
    let mut window_bytes: u64 = 0;
    let mut speed_bps: u64 = 0;

    // Fetch up to HLS_CONCURRENCY segments concurrently using FuturesUnordered + reorder buffer
    // to eliminate head-of-line stalling while preserving exact playback order on disk.
    let mut pending = segment_urls.into_iter().enumerate().skip(resume_from);
    let mut in_flight = FuturesUnordered::new();
    let mut reorder_buf: BTreeMap<usize, axum::body::Bytes> = BTreeMap::new();
    let mut next_write_idx = resume_from;

    let max_reorder_in_flight = HLS_CONCURRENCY * 2;
    let make_fetch = |idx: usize, seg: HlsSegment| {
        let client = client.clone();
        let headers = req_headers.clone();
        async move { (idx, fetch_segment_with_retry(&client, &seg, &headers, 3).await) }
    };
    while in_flight.len() < HLS_CONCURRENCY {
        let Some((idx, seg)) = pending.next() else {
            break;
        };
        in_flight.push(make_fetch(idx, seg));
    }

    let mut cancel_watch = cancel_rx.clone();
    loop {
        let (idx, res) = tokio::select! {
            _ = cancel_watch.changed() => {
                if *cancel_watch.borrow() {
                    let _ = out_file.flush();
                    write_resume_count(&resume_path, &record.url, next_write_idx);
                    record.status = DownloadStatus::Paused;
                    emit_hls_snapshot(&on_snapshot, &record, 0, 0);
                    return Err((CoreError::Paused, record));
                }
                continue;
            }
            next = in_flight.next() => match next {
                Some(pair) => pair,
                None => break,
            },
        };

        let bytes = match res {
            Ok(b) => b,
            Err(err) => {
                let _ = out_file.flush();
                write_resume_count(&resume_path, &record.url, next_write_idx);
                record.status = DownloadStatus::Failed;
                record.error_message = Some(format!("HLS segment {}/{}: {err}", idx + 1, total_segs));
                emit_hls_snapshot(&on_snapshot, &record, 0, 0);
                return Err((err, record));
            }
        };

        reorder_buf.insert(idx, bytes);

        // Drain contiguous completed segments in exact playback order.
        while let Some(ready) = reorder_buf.remove(&next_write_idx) {
            let len = ready.len() as u64;
            limiter.consume(len).await;
            if let Err(err) = out_file.write_all(&ready) {
                let _ = out_file.flush();
                write_resume_count(&resume_path, &record.url, next_write_idx);
                record.status = DownloadStatus::Failed;
                record.error_message = Some(err.to_string());
                return Err((CoreError::Io(err), record));
            }
            record.downloaded_bytes += len;
            window_bytes += len;
            next_write_idx += 1;
            if next_write_idx % 8 == 0 {
                let _ = out_file.flush();
                write_resume_count(&resume_path, &record.url, next_write_idx);
            }
            let done_segs = next_write_idx as u64;
            record.total_bytes = Some((record.downloaded_bytes / done_segs.max(1)) * total_segs);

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
                emit_hls_snapshot(&on_snapshot, &record, speed_bps, in_flight.len().max(1));
            }
        }

        // Refill worker pool while bounding reorder buffer RAM.
        while in_flight.len() < HLS_CONCURRENCY && reorder_buf.len() < max_reorder_in_flight {
            let Some((next_idx, seg)) = pending.next() else {
                break;
            };
            in_flight.push(make_fetch(next_idx, seg));
        }
    }

    flush_and_sync_writer(out_file).await;
    if *cancel_rx.borrow() {
        write_resume_count(&resume_path, &record.url, next_write_idx);
        record.status = DownloadStatus::Paused;
        emit_hls_snapshot(&on_snapshot, &record, 0, 0);
        return Err((CoreError::Paused, record));
    }
    let _ = std::fs::remove_file(&resume_path);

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
) -> Result<(String, Vec<HlsSegment>)> {
    if depth > 3 {
        return Err(CoreError::HttpStatus {
            status: 0,
            message: "HLS playlist redirect depth exceeded".to_string(),
        });
    }
    let (final_url, body) = fetch_manifest_text(client, url_str, req_headers, "HLS playlist").await?;
    let base = Url::parse(&final_url)?;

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

    // Media playlist: collect optional EXT-X-MAP init segment (fMP4 HLS) + all segment URIs
    // (including #EXT-X-BYTERANGE:<length>[@<offset>] byte-range segments).
    let mut segments = Vec::new();
    let mut pending_byterange: Option<(u64, Option<u64>)> = None;
    let mut next_offset_by_url: HashMap<String, u64> = HashMap::new();

    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let mut map_uri: Option<String> = None;
            if let Some(pos) = rest.find("URI=") {
                let raw_uri = &rest[pos + 4..];
                let uri = if let Some(stripped) = raw_uri.strip_prefix('"') {
                    stripped.split('"').next().unwrap_or("")
                } else {
                    raw_uri.split(',').next().unwrap_or("")
                };
                if !uri.is_empty()
                    && let Ok(resolved) = base.join(uri)
                {
                    map_uri = Some(resolved.to_string());
                }
            }
            let map_range = rest.find("BYTERANGE=").and_then(|pos| {
                let raw = &rest[pos + 10..];
                let val = if let Some(stripped) = raw.strip_prefix('"') {
                    stripped.split('"').next().unwrap_or("")
                } else {
                    raw.split(',').next().unwrap_or("")
                };
                parse_byterange_spec(val).and_then(|(len, off)| {
                    let start = off.unwrap_or(0);
                    len.checked_sub(1).map(|l| (start, start.saturating_add(l)))
                })
            });
            if let Some(url) = map_uri {
                segments.push(HlsSegment {
                    url,
                    byte_range: map_range,
                });
            }
            continue;
        }
        if let Some(spec) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_byterange = parse_byterange_spec(spec);
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Ok(resolved) = base.join(line) {
            let url = resolved.to_string();
            let byte_range = pending_byterange.take().and_then(|(len, explicit_off)| {
                let start = explicit_off
                    .or_else(|| next_offset_by_url.get(&url).copied())
                    .unwrap_or(0);
                let end = start.checked_add(len.checked_sub(1)?)?;
                next_offset_by_url.insert(url.clone(), end.saturating_add(1));
                Some((start, end))
            });
            segments.push(HlsSegment { url, byte_range });
        }
    }
    Ok((url_str.to_string(), segments))
}

fn parse_byterange_spec(spec: &str) -> Option<(u64, Option<u64>)> {
    let trimmed = spec.trim();
    if let Some((len_s, off_s)) = trimmed.split_once('@') {
        let len = len_s.trim().parse::<u64>().ok()?;
        let off = off_s.trim().parse::<u64>().ok()?;
        Some((len, Some(off)))
    } else {
        let len = trimmed.parse::<u64>().ok()?;
        Some((len, None))
    }
}

async fn fetch_segment_with_retry(
    client: &Client,
    seg: &HlsSegment,
    req_headers: &RequestHeaders,
    max_retries: u32,
) -> Result<axum::body::Bytes> {
    let mut attempt = 0;
    loop {
        let fut = async {
            let mut req = apply_request_headers(client.get(&seg.url), req_headers);
            if let Some((start, end)) = seg.byte_range {
                req = req.header(RANGE, format!("bytes={start}-{end}"));
            }
            let resp = req
                .send()
                .await
                .map_err(|e| (None, CoreError::Http(e)))?;
            if resp.status().is_success() || resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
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
    emit_snapshot(on_snapshot, record, speed_bps, active_connections, Vec::new());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_byterange_handles_explicit_and_implicit_offset() {
        assert_eq!(parse_byterange_spec("1024@512"), Some((1024, Some(512))));
        assert_eq!(parse_byterange_spec("2048"), Some((2048, None)));
        assert_eq!(parse_byterange_spec("invalid"), None);
    }
}
