use std::fs::{File, OpenOptions};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE, COOKIE, ETAG, IF_RANGE, LAST_MODIFIED, ORIGIN, RANGE, REFERER, RETRY_AFTER,
    USER_AGENT,
};
use reqwest::{Client, RequestBuilder, StatusCode};
use tokio::sync::{watch, mpsc};
use tracing::{debug, warn};
use url::Url;

use crate::error::{CoreError, Result};
use crate::models::{
    DownloadRecord, DownloadSnapshot, DownloadStatus, EngineConfig, RequestHeaders, SegmentRecord,
    SegmentSnapshot, SegmentState,
};
use crate::speed::SpeedLimiter;

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub total_bytes: Option<u64>,
    pub supports_range: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub suggested_filename: Option<String>,
    pub content_type: Option<String>,
    pub final_url: String,
}

const STATE_PENDING: u8 = 0;
const STATE_ACTIVE: u8 = 1;
const STATE_COMPLETED: u8 = 2;
const STATE_FAILED: u8 = 3;

fn encode_state(s: SegmentState) -> u8 {
    match s {
        SegmentState::Pending => STATE_PENDING,
        SegmentState::Active => STATE_ACTIVE,
        SegmentState::Completed => STATE_COMPLETED,
        SegmentState::Failed => STATE_FAILED,
    }
}

fn decode_state(v: u8) -> SegmentState {
    match v {
        STATE_ACTIVE => SegmentState::Active,
        STATE_COMPLETED => SegmentState::Completed,
        STATE_FAILED => SegmentState::Failed,
        _ => SegmentState::Pending,
    }
}

struct LiveSegment {
    id: i64,
    start: u64,
    cursor: AtomicU64,
    /// Highest byte offset currently buffered in memory by the owning worker (not yet flushed).
    buffered_end: AtomicU64,
    /// Exclusive end byte. `u64::MAX` means unbounded (unknown total length).
    end: AtomicU64,
    ewma_bps: AtomicU64,
    state: AtomicU8,
}

impl LiveSegment {
    fn from_record(rec: &SegmentRecord) -> Self {
        Self {
            id: rec.id,
            start: rec.start_byte,
            cursor: AtomicU64::new(rec.cursor_byte),
            buffered_end: AtomicU64::new(rec.cursor_byte),
            end: AtomicU64::new(rec.end_byte.unwrap_or(u64::MAX)),
            ewma_bps: AtomicU64::new(0),
            state: AtomicU8::new(encode_state(rec.state)),
        }
    }

    fn to_record(&self, download_id: &str) -> SegmentRecord {
        let end = self.end.load(Ordering::Acquire);
        SegmentRecord {
            id: self.id,
            download_id: download_id.to_string(),
            start_byte: self.start,
            cursor_byte: self.cursor.load(Ordering::Acquire),
            end_byte: if end == u64::MAX { None } else { Some(end) },
            state: decode_state(self.state.load(Ordering::Acquire)),
        }
    }

    fn to_snapshot(&self) -> SegmentSnapshot {
        let end = self.end.load(Ordering::Acquire);
        SegmentSnapshot {
            id: self.id,
            start_byte: self.start,
            cursor_byte: self.cursor.load(Ordering::Acquire),
            end_byte: if end == u64::MAX { None } else { Some(end) },
            speed_bps: self.ewma_bps.load(Ordering::Relaxed),
            state: decode_state(self.state.load(Ordering::Acquire)),
        }
    }

    fn remaining(&self) -> u64 {
        let end = self.end.load(Ordering::Acquire);
        if end == u64::MAX {
            return 0;
        }
        let cursor = self
            .cursor
            .load(Ordering::Acquire)
            .max(self.buffered_end.load(Ordering::Acquire));
        end.saturating_sub(cursor)
    }

    fn update_ewma(&self, sample_bps: u64) {
        let prev = self.ewma_bps.load(Ordering::Relaxed);
        let next = if prev == 0 {
            sample_bps
        } else {
            ((prev as f64) * 0.65 + (sample_bps as f64) * 0.35) as u64
        };
        self.ewma_bps.store(next, Ordering::Relaxed);
    }
}

struct WriteCmd {
    segment: Arc<LiveSegment>,
    offset: u64,
    data: Vec<u8>,
}

struct SharedState {
    segments: Mutex<Vec<Arc<LiveSegment>>>,
    next_seg_id: AtomicU64,
    bytes_written_total: AtomicU64,
    active_workers: AtomicU64,
    rate_limited: AtomicBool,
    fatal_error: Mutex<Option<CoreError>>,
    writer_error: Arc<Mutex<Option<String>>>,
    writer_tx: Mutex<Option<tokio::sync::mpsc::Sender<WriteCmd>>>,
    writer_join: Mutex<Option<std::thread::JoinHandle<()>>>,
    effective_host_cap: AtomicU64,
    limiter: SpeedLimiter,
    req_headers: RequestHeaders,
    file: Arc<File>,
}

impl SharedState {
    fn spawn_writer(
        file: Arc<File>,
        writer_error: Arc<Mutex<Option<String>>>,
    ) -> std::io::Result<(tokio::sync::mpsc::Sender<WriteCmd>, std::thread::JoinHandle<()>)> {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<WriteCmd>(64);
        let handle = std::thread::Builder::new()
            .name("md-disk-writer".to_string())
            .spawn(move || {
                #[cfg(not(unix))]
                use std::io::{Seek, SeekFrom, Write};
                #[cfg(unix)]
                use std::os::unix::fs::FileExt;

                while let Some(cmd) = rx.blocking_recv() {
                    let res = {
                        #[cfg(unix)]
                        {
                            file.write_all_at(&cmd.data, cmd.offset)
                        }
                        #[cfg(not(unix))]
                        {
                            let mut f = file.as_ref();
                            f.seek(SeekFrom::Start(cmd.offset))
                                .and_then(|_| f.write_all(&cmd.data))
                        }
                    };
                    match res {
                        Ok(()) => {
                            cmd.segment
                                .cursor
                                .fetch_add(cmd.data.len() as u64, Ordering::Release);
                        }
                        Err(err) => {
                            let mut guard = writer_error.lock().expect("writer_error mutex");
                            if guard.is_none() {
                                *guard = Some(err.to_string());
                            }
                            break;
                        }
                    }
                }
            })?;
        Ok((tx, handle))
    }

    async fn enqueue_write(
        &self,
        segment: Arc<LiveSegment>,
        offset: u64,
        data: Vec<u8>,
    ) -> std::io::Result<()> {
        if let Some(msg) = self.writer_error.lock().expect("writer_error mutex").clone() {
            return Err(std::io::Error::other(msg));
        }
        let tx = self
            .writer_tx
            .lock()
            .expect("writer_tx mutex")
            .clone()
            .ok_or_else(|| std::io::Error::other("disk writer already closed"))?;
        tx.send(WriteCmd {
            segment,
            offset,
            data,
        })
        .await
        .map_err(|_| {
            let msg = self
                .writer_error
                .lock()
                .expect("writer_error mutex")
                .clone()
                .unwrap_or_else(|| "disk writer channel closed".to_string());
            std::io::Error::other(msg)
        })
    }

    async fn flush_writer(&self, timeout: Duration) -> std::io::Result<()> {
        // Closing the sender signals the writer thread to drain all queued writes and exit.
        let _ = self.writer_tx.lock().expect("writer_tx mutex").take();
        let handle = self.writer_join.lock().expect("writer_join mutex").take();
        if let Some(handle) = handle {
            let join_task = tokio::task::spawn_blocking(move || handle.join());
            match tokio::time::timeout(timeout, join_task).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(_))) => {
                    return Err(std::io::Error::other("disk writer thread panicked"));
                }
                Ok(Err(err)) => {
                    return Err(std::io::Error::other(format!(
                        "disk writer join task failed: {err}"
                    )));
                }
                Err(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "disk writer flush timed out",
                    ));
                }
            }
        }
        if let Some(msg) = self.writer_error.lock().expect("writer_error mutex").take() {
            return Err(std::io::Error::other(msg));
        }
        Ok(())
    }

    fn total_downloaded(&self) -> u64 {
        let segs = self.segments.lock().expect("segments mutex poisoned");
        segs.iter()
            .map(|s| s.cursor.load(Ordering::Acquire).saturating_sub(s.start))
            .sum()
    }

    fn snapshots(&self) -> Vec<SegmentSnapshot> {
        let segs = self.segments.lock().expect("segments mutex poisoned");
        let mut out: Vec<SegmentSnapshot> = segs.iter().map(|s| s.to_snapshot()).collect();
        out.sort_by_key(|s| s.start_byte);
        out
    }

    fn records(&self, download_id: &str) -> Vec<SegmentRecord> {
        let segs = self.segments.lock().expect("segments mutex poisoned");
        let mut out: Vec<SegmentRecord> = segs.iter().map(|s| s.to_record(download_id)).collect();
        out.sort_by_key(|s| s.start_byte);
        out
    }

    fn steal_segment(&self, min_split_size: u64) -> Option<Arc<LiveSegment>> {
        let mut segs = self.segments.lock().expect("segments mutex poisoned");
        let threshold = min_split_size.saturating_mul(2);

        // Pick the active segment with longest estimated remaining time,
        // falling back to largest remaining byte range when speed is unknown.
        let mut best_idx: Option<usize> = None;
        let mut best_score: f64 = -1.0;

        for (idx, seg) in segs.iter().enumerate() {
            if decode_state(seg.state.load(Ordering::Acquire)) != SegmentState::Active {
                continue;
            }
            let remaining = seg.remaining();
            if remaining < threshold {
                continue;
            }
            let bps = seg.ewma_bps.load(Ordering::Relaxed);
            let score = if bps > 0 {
                (remaining as f64 / bps as f64) + (remaining as f64 * 1e-12)
            } else {
                remaining as f64
            };
            if score > best_score {
                best_score = score;
                best_idx = Some(idx);
            }
        }

        let idx = best_idx?;
        let victim = &segs[idx];
        let old_end = victim.end.load(Ordering::Acquire);
        let cursor = victim
            .cursor
            .load(Ordering::Acquire)
            .max(victim.buffered_end.load(Ordering::Acquire));
        let remaining = old_end.saturating_sub(cursor);
        if remaining < threshold {
            return None;
        }
        let mid = cursor + remaining / 2;
        victim.end.store(mid, Ordering::Release);

        let new_id = self.next_seg_id.fetch_add(1, Ordering::Relaxed) as i64;
        let stolen = Arc::new(LiveSegment {
            id: new_id,
            start: mid,
            cursor: AtomicU64::new(mid),
            buffered_end: AtomicU64::new(mid),
            end: AtomicU64::new(old_end),
            ewma_bps: AtomicU64::new(0),
            state: AtomicU8::new(STATE_PENDING),
        });
        segs.push(Arc::clone(&stolen));
        Some(stolen)
    }

    fn record_fatal(&self, err: CoreError) {
        let mut guard = self.fatal_error.lock().expect("fatal_error mutex poisoned");
        if guard.is_none() {
            *guard = Some(err);
        }
    }
}

pub enum WorkerEvent {
    Completed(i64),
    RateLimited {
        seg_id: i64,
        retry_after_secs: Option<u64>,
    },
    Failed(i64, CoreError),
    Paused,
}

pub struct EngineOutput {
    pub record: DownloadRecord,
    pub segments: Vec<SegmentRecord>,
    pub rate_limited_count: u32,
}

fn hosts_share_cookie_scope(a: &str, b: &str) -> bool {
    let (Ok(ua), Ok(ub)) = (Url::parse(a), Url::parse(b)) else {
        return false;
    };
    let (Some(ha), Some(hb)) = (ua.host_str(), ub.host_str()) else {
        return false;
    };
    ua.scheme().eq_ignore_ascii_case(ub.scheme()) && ha.eq_ignore_ascii_case(hb)
}

pub(crate) fn apply_request_headers(
    mut req: RequestBuilder,
    headers: &RequestHeaders,
) -> RequestBuilder {
    // Request identity encoding so byte-range offsets always match raw file bytes.
    req = req.header(ACCEPT, "*/*").header(ACCEPT_ENCODING, "identity");
    if let Some(ref r) = headers.referer {
        let trimmed = r.trim();
        if !trimmed.is_empty() {
            req = req.header(REFERER, trimmed);
            if let Ok(parsed) = Url::parse(trimmed)
                && let Some(host) = parsed.host_str() {
                    let origin = match parsed.port() {
                        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                        None => format!("{}://{host}", parsed.scheme()),
                    };
                    req = req.header(ORIGIN, origin);
                }
        }
    }
    if let Some(ref c) = headers.cookie
        && !c.trim().is_empty() {
            req = req.header(COOKIE, c.trim());
        }
    if let Some(ref ua) = headers.user_agent
        && !ua.trim().is_empty() {
            req = req.header(USER_AGENT, ua.trim());
        }
    req
}

pub async fn probe_url(client: &Client, url: &str) -> Result<ProbeResult> {
    probe_url_with_headers(client, url, &RequestHeaders::default()).await
}

async fn verify_overlap_window(
    client: &Client,
    url: &str,
    req_headers: &RequestHeaders,
    file: &File,
    start: u64,
    end: u64,
) -> Result<bool> {
    let len = (end.saturating_sub(start)) as usize;
    if len == 0 {
        return Ok(true);
    }
    let file_clone = file.try_clone()?;
    let disk_buf = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            file_clone.read_exact_at(&mut buf, start)?;
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};
            let mut f = file_clone;
            f.seek(SeekFrom::Start(start))?;
            f.read_exact(&mut buf)?;
        }
        Ok(buf)
    })
    .await
    .map_err(|e| CoreError::Io(std::io::Error::other(e)))??;

    let req = apply_request_headers(
        client.get(url).header(RANGE, format!("bytes={start}-{}", end - 1)),
        req_headers,
    );
    let resp = req.send().await?;
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        return Ok(true);
    }
    let remote = resp.bytes().await?;
    if remote.len() != disk_buf.len() {
        return Ok(false);
    }
    Ok(remote.as_ref() == disk_buf.as_slice())
}

pub async fn probe_url_with_headers(
    client: &Client,
    url: &str,
    req_headers: &RequestHeaders,
) -> Result<ProbeResult> {
    let (probe, _resp) = probe_url_with_stream(client, url, req_headers).await?;
    Ok(probe)
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) async fn probe_url_with_stream(
    client: &Client,
    url: &str,
    req_headers: &RequestHeaders,
) -> Result<(ProbeResult, Option<reqwest::Response>)> {
    // Try HEAD first.
    let head_resp = tokio::time::timeout(
        PROBE_TIMEOUT,
        apply_request_headers(client.head(url), req_headers).send(),
    )
    .await;
    if let Ok(Ok(resp)) = head_resp
        && resp.status().is_success() {
            let final_url = resp.url().to_string();
            let headers = resp.headers();
            let total_bytes = headers
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            let accept_ranges = headers
                .get(ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.eq_ignore_ascii_case("bytes"))
                .unwrap_or(false);
            let etag = header_string(headers, ETAG);
            let last_modified = header_string(headers, LAST_MODIFIED);
            let suggested_filename = parse_content_disposition(headers);
            let content_type = header_string(headers, CONTENT_TYPE);

            if total_bytes.is_some_and(|n| n > 0) {
                return Ok((
                    ProbeResult {
                        total_bytes,
                        supports_range: accept_ranges,
                        etag,
                        last_modified,
                        suggested_filename,
                        content_type,
                        final_url,
                    },
                    None,
                ));
            }
        }

    // Fallback: GET with Range: bytes=0-0 (handles servers/presigned URLs that reject HEAD).
    let range_resp = tokio::time::timeout(
        PROBE_TIMEOUT,
        apply_request_headers(client.get(url).header(RANGE, "bytes=0-0"), req_headers).send(),
    )
    .await
    .map_err(|_| CoreError::HttpStatus {
        status: 0,
        message: "probe timed out waiting for response headers".to_string(),
    })??;

    let status = range_resp.status();
    if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
        return Err(CoreError::RateLimited {
            retry_after_secs: parse_retry_after(range_resp.headers()),
        });
    }

    // Second fallback: plain GET without Range (some CDNs reject HEAD and Range: bytes=0-0
    // with 400/403/405/416/501 even though a normal GET succeeds).
    let resp = if matches!(
        status,
        StatusCode::BAD_REQUEST
            | StatusCode::FORBIDDEN
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::RANGE_NOT_SATISFIABLE
            | StatusCode::NOT_IMPLEMENTED
    ) {
        let plain = tokio::time::timeout(
            PROBE_TIMEOUT,
            apply_request_headers(client.get(url), req_headers).send(),
        )
        .await
        .map_err(|_| CoreError::HttpStatus {
            status: 0,
            message: "probe timed out waiting for response headers".to_string(),
        })??;
        let p_status = plain.status();
        if p_status == StatusCode::TOO_MANY_REQUESTS || p_status == StatusCode::SERVICE_UNAVAILABLE {
            return Err(CoreError::RateLimited {
                retry_after_secs: parse_retry_after(plain.headers()),
            });
        }
        if !p_status.is_success() {
            return Err(CoreError::HttpStatus {
                status: p_status.as_u16(),
                message: p_status.canonical_reason().unwrap_or("error").to_string(),
            });
        }
        plain
    } else if !status.is_success() && status != StatusCode::PARTIAL_CONTENT {
        return Err(CoreError::HttpStatus {
            status: status.as_u16(),
            message: status.canonical_reason().unwrap_or("error").to_string(),
        });
    } else {
        range_resp
    };

    let status = resp.status();

    let final_url = resp.url().to_string();
    let headers = resp.headers();
    let supports_range = status == StatusCode::PARTIAL_CONTENT;
    let total_bytes = if supports_range {
        parse_content_range_total(headers)
    } else {
        headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
    };
    let etag = header_string(headers, ETAG);
    let last_modified = header_string(headers, LAST_MODIFIED);
    let suggested_filename = parse_content_disposition(headers);
    let content_type = header_string(headers, CONTENT_TYPE);

    // Reuse any 200 OK response stream (whether from an ignored Range: bytes=0-0
    // or from the plain-GET fallback) so streaming endpoints are not fetched twice.
    let reusable_resp = if status == StatusCode::OK && !supports_range {
        Some(resp)
    } else {
        None
    };

    Ok((
        ProbeResult {
            total_bytes,
            supports_range,
            etag,
            last_modified,
            suggested_filename,
            content_type,
            final_url,
        },
        reusable_resp,
    ))
}

pub fn infer_filename(url_str: &str, suggested: Option<&str>) -> String {
    if let Some(name) = suggested {
        let sanitized = sanitize_filename(name);
        if !sanitized.is_empty() {
            return sanitized;
        }
    }
    if let Ok(parsed) = Url::parse(url_str)
        && let Some(last) = parsed.path_segments().and_then(|mut s| s.next_back()) {
            let decoded = url_decode_simple(last);
            let sanitized = sanitize_filename(&decoded);
            if !sanitized.is_empty() {
                return sanitized;
            }
        }
    "download.bin".to_string()
}

fn sanitize_filename(raw: &str) -> String {
    let base = raw
        .trim()
        .trim_matches('"')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw);
    base.chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect::<String>()
        .trim_matches('.')
        .trim()
        .to_string()
}

fn url_decode_simple(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn header_string(headers: &reqwest::header::HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_content_range_total(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let value = headers.get(CONTENT_RANGE)?.to_str().ok()?;
    let total = value.split('/').nth(1)?;
    if total == "*" {
        None
    } else {
        total.trim().parse::<u64>().ok()
    }
}

fn parse_content_disposition(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let value = headers.get(CONTENT_DISPOSITION)?.to_str().ok()?;
    let mut plain_name: Option<String> = None;
    let mut ext_name: Option<String> = None;

    for part in value.split(';') {
        let part = part.trim();
        let lower = part.to_ascii_lowercase();
        if lower.starts_with("filename*=") {
            let rest = &part[10..];
            // RFC 5987: UTF-8''encoded-name
            let val = rest.split("''").nth(1).unwrap_or(rest);
            let decoded = url_decode_simple(val.trim().trim_matches('"'));
            if !decoded.trim().is_empty() {
                ext_name = Some(decoded);
            }
        } else if lower.starts_with("filename=") {
            let rest = &part[9..];
            let decoded = url_decode_simple(rest.trim().trim_matches('"'));
            if !decoded.trim().is_empty() {
                plain_name = Some(decoded);
            }
        }
    }

    // Prefer RFC 5987 filename*= over plain filename=.
    ext_name.or(plain_name)
}

pub fn resolve_unique_filename(save_dir: &std::path::Path, filename: &str) -> String {
    let empty = std::collections::HashSet::new();
    resolve_unique_filename_with_reserved(save_dir, filename, &empty)
}

pub fn resolve_unique_filename_with_reserved(
    save_dir: &std::path::Path,
    filename: &str,
    reserved_lower: &std::collections::HashSet<String>,
) -> String {
    let available = |name: &str| {
        !reserved_lower.contains(&name.to_ascii_lowercase())
            && !save_dir.join(name).exists()
            && !save_dir.join(format!("{name}.mdpart")).exists()
    };
    if available(filename) {
        return filename.to_string();
    }
    let path = std::path::Path::new(filename);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(filename);
    let ext = path.extension().and_then(|e| e.to_str());

    for n in 1..1000u32 {
        let alt = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        if available(&alt) {
            return alt;
        }
    }
    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
    match ext {
        Some(e) => format!("{stem}-{short_id}.{e}"),
        None => format!("{stem}-{short_id}"),
    }
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

#[allow(clippy::too_many_arguments, clippy::result_large_err)]
pub async fn run_download<F, C>(
    client: Client,
    record: DownloadRecord,
    existing_segments: Vec<SegmentRecord>,
    config: EngineConfig,
    host_cap: u32,
    limiter: SpeedLimiter,
    cancel_rx: watch::Receiver<bool>,
    on_snapshot: F,
    on_checkpoint: C,
) -> std::result::Result<EngineOutput, (CoreError, DownloadRecord, Vec<SegmentRecord>)>
where
    F: Fn(DownloadSnapshot) + Send + Sync + 'static,
    C: Fn(u64, Vec<SegmentRecord>) + Send + Sync + 'static,
{
    let empty_reserved = std::collections::HashSet::new();
    run_download_with_hooks(
        client,
        record,
        existing_segments,
        config,
        host_cap,
        limiter,
        cancel_rx,
        empty_reserved,
        on_snapshot,
        on_checkpoint,
        |_| {},
    )
    .await
}

#[allow(clippy::too_many_arguments, clippy::result_large_err)]
pub async fn run_download_with_hooks<F, C, P>(
    client: Client,
    mut record: DownloadRecord,
    existing_segments: Vec<SegmentRecord>,
    config: EngineConfig,
    host_cap: u32,
    limiter: SpeedLimiter,
    mut cancel_rx: watch::Receiver<bool>,
    reserved_filenames: std::collections::HashSet<String>,
    on_snapshot: F,
    on_checkpoint: C,
    on_probed: P,
) -> std::result::Result<EngineOutput, (CoreError, DownloadRecord, Vec<SegmentRecord>)>
where
    F: Fn(DownloadSnapshot) + Send + Sync + 'static,
    C: Fn(u64, Vec<SegmentRecord>) + Send + Sync + 'static,
    P: Fn(&DownloadRecord) + Send + Sync + 'static,
{
    let orig_url = record.url.clone();
    let mut req_headers = RequestHeaders {
        referer: record.referer.clone(),
        cookie: record.cookie.clone(),
        user_agent: record.user_agent.clone(),
    };

    // Probe if we haven't probed yet (or total_bytes unknown).
    let mut initial_probe_resp: Option<reqwest::Response> = None;
    if record.total_bytes.is_none() || existing_segments.is_empty() {
        record.status = DownloadStatus::Probing;
        emit_snapshot(&on_snapshot, &record, 0, 0, Vec::new());

        let mut candidates = vec![record.url.clone()];
        for m in &record.mirror_urls {
            if !m.trim().is_empty() && !candidates.contains(m) {
                candidates.push(m.clone());
            }
        }

        let mut last_err: Option<CoreError> = None;
        let mut probed: Option<(String, ProbeResult)> = None;
        let orig_host = reqwest::Url::parse(&orig_url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
        for cand_url in candidates {
            let cand_host = reqwest::Url::parse(&cand_url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
            let mut probe_headers = req_headers.clone();
            if cand_host != orig_host {
                probe_headers.cookie = None;
            }
            match probe_url_with_stream(&client, &cand_url, &probe_headers).await {
                Ok((probe, resp)) => {
                    if cand_host != orig_host {
                        req_headers.cookie = None;
                        record.cookie = None;
                    }
                    initial_probe_resp = resp;
                    probed = Some((cand_url, probe));
                    break;
                }
                Err(CoreError::HttpStatus { status: 403, .. }) if probe_headers.user_agent.is_some() => {
                    // Some hosts reject spoofed browser User-Agents without matching TLS fingerprints
                    // (e.g. bot/JA3 checks). Retry once using the engine's default User-Agent.
                    debug!("403 with forwarded User-Agent on {cand_url}; retrying with default UA");
                    let mut fallback_headers = probe_headers;
                    fallback_headers.user_agent = None;
                    match probe_url_with_stream(&client, &cand_url, &fallback_headers).await {
                        Ok((probe, resp)) => {
                            req_headers.user_agent = None;
                            record.user_agent = None;
                            if cand_host != orig_host {
                                req_headers.cookie = None;
                                record.cookie = None;
                            }
                            initial_probe_resp = resp;
                            probed = Some((cand_url, probe));
                            break;
                        }
                        Err(err) => {
                            warn!("probe fallback (default UA) failed for {cand_url}: {err}");
                            last_err = Some(err);
                        }
                    }
                }
                Err(err) => {
                    warn!("probe failed for {cand_url}: {err}");
                    last_err = Some(err);
                }
            }
        }

        match probed {
            Some((working_url, probe)) => {
                // Guard against silently saving an HTML/JSON/XML error page as a binary/media file
                // (common on hosts like Gofile when auth cookies/referer are missing or expired).
                let ct = probe
                    .content_type
                    .as_deref()
                    .map(|c| c.split(';').next().unwrap_or(c).trim().to_ascii_lowercase())
                    .unwrap_or_default();
                let lower_name = record.filename.to_ascii_lowercase();
                let is_html = ct == "text/html";
                let expects_html = lower_name.ends_with(".html") || lower_name.ends_with(".htm");
                let is_json_or_xml =
                    ct == "application/json" || ct == "application/xml" || ct == "text/xml";
                let expects_data = lower_name.ends_with(".json") || lower_name.ends_with(".xml");
                if (is_html && !expects_html) || (is_json_or_xml && !expects_data) {
                    let err = CoreError::InvalidConfig(format!(
                        "Server returned {ct} instead of the file (auth cookie or referer may be missing or expired)."
                    ));
                    record.status = DownloadStatus::Failed;
                    record.error_message = Some(err.to_string());
                    return Err((err, record, existing_segments));
                }

                if working_url != record.url {
                    debug!("switched download {} to mirror {}", record.id, working_url);
                    // Avoid leaking cookies from the original host onto an unrelated mirror host.
                    if !hosts_share_cookie_scope(&orig_url, &working_url) {
                        req_headers.cookie = None;
                    }
                    record.url = working_url;
                }
                record.total_bytes = probe.total_bytes;
                record.supports_range = probe.supports_range;
                record.etag = probe.etag;
                record.last_modified = probe.last_modified;

                // Update filename from Content-Disposition or redirected final URL when
                // the current name looks auto-inferred (or is missing an extension).
                let current_looks_generic = record.filename == "download.bin"
                    || !record.filename.contains('.')
                    || record.filename == infer_filename(&record.url, None);

                if current_looks_generic {
                    let server_name = probe.suggested_filename.as_deref();
                    let next_name = infer_filename(&probe.final_url, server_name);
                    if next_name != "download.bin" && next_name != record.filename {
                        let new_cat = crate::category::Category::from_filename(&next_name);
                        record.category = new_cat;
                        record.filename = resolve_unique_filename_with_reserved(
                            &record.save_dir,
                            &next_name,
                            &reserved_filenames,
                        );
                    }
                }
                on_probed(&record);
            }
            None => {
                let err = last_err.unwrap_or_else(|| CoreError::InvalidConfig("no valid url".to_string()));
                record.status = DownloadStatus::Failed;
                record.error_message = Some(err.to_string());
                return Err((err, record, existing_segments));
            }
        }
    }

    // Pre-flight disk space check when total length is known.
    let final_path = record.output_path();
    let part_path = record.part_path();
    let work_path = if !existing_segments.is_empty() && final_path.exists() && !part_path.exists() {
        final_path.clone()
    } else {
        part_path.clone()
    };
    let on_disk_bytes = std::fs::metadata(&work_path).map(|m| m.len()).unwrap_or(0);
    if let Some(total) = record.total_bytes {
        let already: u64 = existing_segments
            .iter()
            .map(|s| s.cursor_byte.saturating_sub(s.start_byte))
            .sum::<u64>()
            .max(on_disk_bytes);
        let remaining = total.saturating_sub(already);
        if let Err((required, available)) = crate::disk::check_disk_space(&record.save_dir, remaining) {
            let err = CoreError::InsufficientDiskSpace { required, available };
            record.status = DownloadStatus::Failed;
            record.error_message = Some(err.to_string());
            return Err((err, record, existing_segments));
        }
    }

    if let Err(err) = std::fs::create_dir_all(&record.save_dir) {
        record.status = DownloadStatus::Failed;
        record.error_message = Some(err.to_string());
        return Err((CoreError::Io(err), record, existing_segments));
    }

    // If we had saved resume segments but the partial file was deleted externally,
    // restart cleanly from byte 0 rather than writing past a sparse hole of zeros.
    let mut existing_segments = existing_segments;
    if !existing_segments.is_empty() && !work_path.exists() {
        warn!(
            "partial file {} missing on resume; restarting from byte 0",
            work_path.display()
        );
        existing_segments.clear();
        record.downloaded_bytes = 0;
    }

    // Write to `<filename>.mdpart` during transfer and atomically rename on completion.
    // If resuming a legacy partial file already at `<filename>`, keep using it seamlessly.
    let file = match OpenOptions::new()
        .create(true)
        .write(true)
        .read(true)
        .truncate(false)
        .open(&work_path)
    {
        Ok(f) => f,
        Err(err) => {
            record.status = DownloadStatus::Failed;
            record.error_message = Some(err.to_string());
            return Err((CoreError::Io(err), record, existing_segments));
        }
    };

    if let Some(total) = record.total_bytes
        && let Err(err) = crate::disk::preallocate_file(&file, total) {
            record.status = DownloadStatus::Failed;
            record.error_message = Some(err.to_string());
            return Err((CoreError::Io(err), record, existing_segments));
        }

    // Resume integrity fallback: when no ETag/Last-Modified validator is present,
    // verify an overlapping 4 KiB window on disk against the server before appending.
    if config.verify_resume_overlap
        && !existing_segments.is_empty()
        && record.supports_range
        && record.etag.is_none()
        && record.last_modified.is_none()
        && let Some(seg) = existing_segments
            .iter()
            .find(|s| s.cursor_byte.saturating_sub(s.start_byte) >= 4096)
        {
            let check_end = seg.cursor_byte;
            let check_start = check_end - 4096;
            if let Ok(matched) =
                verify_overlap_window(&client, &record.url, &req_headers, &file, check_start, check_end).await
                && !matched {
                    let err = CoreError::RemoteChanged;
                    record.status = DownloadStatus::Failed;
                    record.error_message = Some(err.to_string());
                    return Err((err, record, existing_segments));
                }
        }

    let initial_segments: Vec<Arc<LiveSegment>> = if !existing_segments.is_empty() && record.supports_range {
        existing_segments
            .iter()
            .map(|s| Arc::new(LiveSegment::from_record(s)))
            .collect()
    } else {
        vec![Arc::new(LiveSegment {
            id: 1,
            start: 0,
            cursor: AtomicU64::new(0),
            buffered_end: AtomicU64::new(0),
            end: AtomicU64::new(record.total_bytes.unwrap_or(u64::MAX)),
            ewma_bps: AtomicU64::new(0),
            state: AtomicU8::new(STATE_PENDING),
        })]
    };

    let max_id = initial_segments.iter().map(|s| s.id as u64).max().unwrap_or(0);
    let initial_downloaded: u64 = initial_segments
        .iter()
        .map(|s| s.cursor.load(Ordering::Acquire).saturating_sub(s.start))
        .sum();

    let effective_cap = record.max_connections.min(host_cap.max(1)).max(1);
    let file_arc = Arc::new(file);
    let writer_error = Arc::new(Mutex::new(None));
    let (writer_tx, writer_join) =
        match SharedState::spawn_writer(Arc::clone(&file_arc), Arc::clone(&writer_error)) {
            Ok(pair) => pair,
            Err(err) => {
                record.status = DownloadStatus::Failed;
                record.error_message = Some(format!("failed to start disk writer: {err}"));
                return Err((CoreError::Io(err), record, existing_segments));
            }
        };
    let shared = Arc::new(SharedState {
        segments: Mutex::new(initial_segments.clone()),
        next_seg_id: AtomicU64::new(max_id + 1),
        bytes_written_total: AtomicU64::new(initial_downloaded),
        active_workers: AtomicU64::new(0),
        rate_limited: AtomicBool::new(false),
        fatal_error: Mutex::new(None),
        writer_error,
        writer_tx: Mutex::new(Some(writer_tx)),
        writer_join: Mutex::new(Some(writer_join)),
        effective_host_cap: AtomicU64::new(effective_cap as u64),
        limiter,
        req_headers,
        file: file_arc,
    });

    record.status = DownloadStatus::Downloading;
    record.error_message = None;

    let (evt_tx, mut evt_rx) = mpsc::channel::<WorkerEvent>(128);
    let can_split = record.supports_range
        && record
            .total_bytes
            .map(|t| t >= config.min_file_size_to_split)
            .unwrap_or(false);
    let min_split_size = record
        .total_bytes
        .map(|t| config.effective_min_split_size(t))
        .unwrap_or(config.min_split_size);

    // RFC 9110 §13.1.5: If-Range requires a strong validator; ignore weak ETags (W/"...").
    let strong_etag = record
        .etag
        .as_deref()
        .filter(|e| !e.trim_start().starts_with("W/"))
        .map(str::to_string);
    let validator = strong_etag.or_else(|| record.last_modified.clone());

    // Spawn workers for any incomplete existing segments up to effective_cap.
    let mut initial_pending: Vec<Arc<LiveSegment>> = initial_segments
        .into_iter()
        .filter(|s| decode_state(s.state.load(Ordering::Acquire)) != SegmentState::Completed)
        .collect();

    let mut queued_segments: Vec<Arc<LiveSegment>> = Vec::new();
    let max_initial = if can_split {
        if record.total_bytes.unwrap_or(0) >= config.two_conn_threshold {
            2.min(effective_cap as usize)
        } else {
            1
        }
    } else {
        1
    };

    // Pre-split large range-capable downloads so `two_conn_threshold` actually launches 2 workers.
    if can_split
        && initial_pending.len() == 1
        && effective_cap >= 2
        && record.total_bytes.unwrap_or(0) >= config.two_conn_threshold
    {
        let first = &initial_pending[0];
        let old_end = first.end.load(Ordering::Acquire);
        let cur = first.cursor.load(Ordering::Acquire);
        if old_end != u64::MAX && old_end.saturating_sub(cur) >= min_split_size.saturating_mul(2) {
            let mid = cur + (old_end - cur) / 2;
            first.end.store(mid, Ordering::Release);
            let new_id = shared.next_seg_id.fetch_add(1, Ordering::Relaxed) as i64;
            let second = Arc::new(LiveSegment {
                id: new_id,
                start: mid,
                cursor: AtomicU64::new(mid),
                buffered_end: AtomicU64::new(mid),
                end: AtomicU64::new(old_end),
                ewma_bps: AtomicU64::new(0),
                state: AtomicU8::new(STATE_PENDING),
            });
            shared.segments.lock().expect("segments mutex poisoned").push(Arc::clone(&second));
            initial_pending.push(second);
        }
    }

    // Always resume existing split segments if present; otherwise start gently.
    let spawn_now = if initial_pending.len() > 1 {
        initial_pending.len().min(effective_cap as usize)
    } else {
        max_initial.min(initial_pending.len())
    };

    let worker_cancel_rx = cancel_rx.clone();
    let launch = |seg: Arc<LiveSegment>, supports_range: bool, initial_resp: Option<reqwest::Response>| {
        spawn_worker(
            client.clone(),
            record.url.clone(),
            validator.clone(),
            supports_range,
            seg,
            Arc::clone(&shared),
            config.max_segment_retries,
            worker_cancel_rx.clone(),
            evt_tx.clone(),
            initial_resp,
        );
    };

    for i in 0..spawn_now {
        if let Some(seg) = initial_pending.first().cloned() {
            initial_pending.remove(0);
            let pre_resp = if i == 0 && !record.supports_range {
                initial_probe_resp.take()
            } else {
                None
            };
            launch(seg, record.supports_range, pre_resp);
        }
    }
    drop(initial_probe_resp);
    queued_segments.extend(initial_pending);

    // If resuming a single segment on a large file, consider ramping up after eval window.
    let mut prev_eval_bytes = shared.bytes_written_total.load(Ordering::Relaxed);
    let mut prev_eval_time = Instant::now();
    let mut prev_ramp_bps: Option<f64> = None;
    let mut ramp_stall_ticks: u32 = 0;
    let mut rate_limited_count: u32 = 0;
    let mut last_rate_limit_at: Option<Instant> = None;
    let mut retry_not_before: Option<Instant> = None;

    let mut snap_tick = tokio::time::interval(config.snapshot_interval);
    let mut ramp_tick = tokio::time::interval(config.ramp_eval_interval);
    let mut checkpoint_tick = tokio::time::interval(Duration::from_secs(3));
    // Consume immediate initial ticks.
    snap_tick.tick().await;
    ramp_tick.tick().await;
    checkpoint_tick.tick().await;

    let mut last_snap_bytes = prev_eval_bytes;
    let mut last_snap_time = Instant::now();
    let mut last_byte_progress = Instant::now();
    let mut smoothed_total_bps: f64 = 0.0;

    loop {
        tokio::select! {
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    break;
                }
            }
            Some(evt) = evt_rx.recv() => {
                match evt {
                    WorkerEvent::Completed(_seg_id) => {
                        let active = shared.active_workers.load(Ordering::Relaxed) as u32;
                        let cap = shared.effective_host_cap.load(Ordering::Relaxed) as u32;
                        let can_dispatch_retry = retry_not_before
                            .map(|t| Instant::now() >= t)
                            .unwrap_or(true);
                        if can_dispatch_retry && active < cap
                            && let Some(next) = queued_segments.pop() {
                                launch(next, record.supports_range, None);
                                continue;
                            }
                        if queued_segments.is_empty()
                            && can_split
                            && !shared.rate_limited.load(Ordering::Relaxed)
                        {
                            // Dynamic work-stealing: finish the slowest/largest active segment.
                            if let Some(stolen) = shared.steal_segment(min_split_size) {
                                debug!("work-stole segment {} ({}..{:?})", stolen.id, stolen.start, stolen.end.load(Ordering::Relaxed));
                                launch(stolen, true, None);
                            }
                        }
                    }
                    WorkerEvent::RateLimited { seg_id, retry_after_secs } => {
                        const MAX_RATE_LIMIT_RETRIES: u32 = 12;
                        rate_limited_count += 1;
                        if rate_limited_count > MAX_RATE_LIMIT_RETRIES {
                            shared.record_fatal(CoreError::HttpStatus {
                                status: 429,
                                message: format!(
                                    "rate limited too many times ({rate_limited_count} retries)"
                                ),
                            });
                            continue;
                        }
                        shared.rate_limited.store(true, Ordering::Relaxed);
                        last_rate_limit_at = Some(Instant::now());
                        let cur = shared.effective_host_cap.load(Ordering::Relaxed) as u32;
                        let new_cap = (cur / 2).max(1);
                        shared.effective_host_cap.store(new_cap as u64, Ordering::Relaxed);
                        let delay = Duration::from_secs(retry_after_secs.unwrap_or(1).min(10));
                        retry_not_before = Some(Instant::now() + delay);
                        warn!("rate limited on segment {seg_id}; halving host cap {cur} -> {new_cap} (retry_after={retry_after_secs:?}s)");
                        if let Some(seg) = find_segment(&shared, seg_id) {
                            seg.state.store(STATE_PENDING, Ordering::Release);
                            queued_segments.push(seg);
                        }
                    }
                    WorkerEvent::Failed(seg_id, err) => {
                        warn!("segment {seg_id} failed: {err}");
                        shared.record_fatal(err);
                    }
                    WorkerEvent::Paused => {}
                }
            }
            _ = ramp_tick.tick() => {
                if !can_split {
                    continue;
                }
                if shared.rate_limited.load(Ordering::Relaxed) {
                    // Allow adaptive ramp-up/work-stealing to resume after a quiet recovery window.
                    if let Some(last) = last_rate_limit_at
                        && last.elapsed() >= Duration::from_secs(15)
                    {
                        shared.rate_limited.store(false, Ordering::Relaxed);
                        last_rate_limit_at = None;
                        prev_ramp_bps = None;
                        ramp_stall_ticks = 0;
                        debug!("rate-limit cooldown elapsed; re-enabling adaptive work-stealing");
                    } else {
                        continue;
                    }
                }
                let now = Instant::now();
                let dt = now.duration_since(prev_eval_time).as_secs_f64();
                let cur_bytes = shared.bytes_written_total.load(Ordering::Relaxed);
                if dt < 0.2 {
                    continue;
                }
                let sample_bps = (cur_bytes.saturating_sub(prev_eval_bytes) as f64) / dt;
                prev_eval_bytes = cur_bytes;
                prev_eval_time = now;

                let active = shared.active_workers.load(Ordering::Relaxed) as u32;
                let cap = shared.effective_host_cap.load(Ordering::Relaxed) as u32;
                if active >= cap {
                    continue;
                }

                // Stall detector: if a worker is crawling at < 15% of median active speed,
                // steal half of its remaining bytes so it doesn't hold up completion.
                if active >= 2 {
                    let mut speeds: Vec<u64> = shared
                        .segments
                        .lock()
                        .expect("segments mutex")
                        .iter()
                        .filter(|s| decode_state(s.state.load(Ordering::Acquire)) == SegmentState::Active)
                        .map(|s| s.ewma_bps.load(Ordering::Relaxed))
                        .filter(|&v| v > 0)
                        .collect();
                    if speeds.len() >= 2 {
                        speeds.sort_unstable();
                        let median = speeds[speeds.len() / 2];
                        let has_stall = speeds[0] < (median * 15 / 100);
                        if has_stall
                            && let Some(stolen) = shared.steal_segment(min_split_size) {
                                debug!("stall-detector stole segment {} (min={} < 15% of median={})", stolen.id, speeds[0], median);
                                launch(stolen, true, None);
                                continue;
                            }
                    }
                }

                // Ramp up only if the previous split increased aggregate throughput
                // by at least marginal_gain_threshold (diminishing returns guard).
                let should_ramp = should_ramp_up(
                    active,
                    sample_bps,
                    &mut prev_ramp_bps,
                    &mut ramp_stall_ticks,
                    config.marginal_gain_threshold,
                );

                if should_ramp
                    && let Some(stolen) = shared.steal_segment(min_split_size) {
                        prev_ramp_bps = Some(sample_bps);
                        ramp_stall_ticks = 0;
                        debug!("adaptive ramp-up: opening worker {} (baseline {:.0} B/s, active={})", stolen.id, sample_bps, active + 1);
                        launch(stolen, true, None);
                    }
            }
            _ = snap_tick.tick() => {
                let now = Instant::now();
                let dt = now.duration_since(last_snap_time).as_secs_f64().max(0.001);
                let cur_bytes = shared.bytes_written_total.load(Ordering::Relaxed);
                if cur_bytes > last_snap_bytes {
                    last_byte_progress = now;
                    let instant_bps = (cur_bytes - last_snap_bytes) as f64 / dt;
                    smoothed_total_bps = if smoothed_total_bps == 0.0 {
                        instant_bps
                    } else {
                        smoothed_total_bps * 0.6 + instant_bps * 0.4
                    };
                } else if now.duration_since(last_byte_progress) >= Duration::from_secs(2) {
                    // Clear stale readings during a stall so the UI matches the "--" ETA.
                    smoothed_total_bps = 0.0;
                    for seg in shared.segments.lock().expect("segments mutex").iter() {
                        seg.ewma_bps.store(0, Ordering::Relaxed);
                    }
                }
                last_snap_bytes = cur_bytes;
                last_snap_time = now;

                record.downloaded_bytes = shared.total_downloaded();
                emit_snapshot(
                    &on_snapshot,
                    &record,
                    smoothed_total_bps as u64,
                    shared.active_workers.load(Ordering::Relaxed) as usize,
                    shared.snapshots(),
                );
            }
            _ = checkpoint_tick.tick() => {
                // Periodically persist segment cursors so crash/kill -9 loses at most ~3s of progress.
                let dl_bytes = shared.total_downloaded();
                on_checkpoint(dl_bytes, shared.records(&record.id));
            }
        }

        // Dispatch any queued (including rate-limit-retried) segments once backoff expires.
        if !*cancel_rx.borrow() && !queued_segments.is_empty() {
            let ready = retry_not_before
                .map(|t| Instant::now() >= t)
                .unwrap_or(true);
            if ready {
                retry_not_before = None;
                let cap = shared.effective_host_cap.load(Ordering::Relaxed) as u32;
                while (shared.active_workers.load(Ordering::Relaxed) as u32) < cap {
                    let Some(next) = queued_segments.pop() else {
                        break;
                    };
                    launch(next, record.supports_range, None);
                }
            }
        }

        if shared.active_workers.load(Ordering::Relaxed) == 0 && queued_segments.is_empty() {
            break;
        }
        if shared.fatal_error.lock().expect("fatal_error mutex").is_some()
            && shared.active_workers.load(Ordering::Relaxed) == 0
        {
            break;
        }
    }

    // Drain any remaining running workers if paused.
    let paused = *cancel_rx.borrow();
    if paused {
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while shared.active_workers.load(Ordering::Relaxed) > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }

    let remaining_workers = shared.active_workers.load(Ordering::Relaxed);
    if paused && remaining_workers > 0 {
        warn!(
            "pause drain timed out with {remaining_workers} active worker(s); \
             deferring writer close until workers exit"
        );
    } else if let Err(err) = shared.flush_writer(Duration::from_secs(60)).await {
        shared.record_fatal(CoreError::Io(err));
    }

    let final_segments = shared.records(&record.id);
    record.downloaded_bytes = shared.total_downloaded();

    let sync_file = Arc::clone(&shared.file);
    match tokio::task::spawn_blocking(move || sync_file.sync_data()).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!("file sync warning: {err}"),
        Err(err) => warn!("file sync join warning: {err}"),
    }

    if let Some(err) = shared.fatal_error.lock().expect("fatal_error mutex").take() {
        record.status = DownloadStatus::Failed;
        record.error_message = Some(err.to_string());
        emit_snapshot(&on_snapshot, &record, 0, 0, shared.snapshots());
        return Err((err, record, final_segments));
    }

    if paused {
        record.status = DownloadStatus::Paused;
        emit_snapshot(&on_snapshot, &record, 0, 0, shared.snapshots());
        return Err((CoreError::Paused, record, final_segments));
    }

    let all_done = final_segments
        .iter()
        .all(|s| s.state == SegmentState::Completed);

    if all_done {
        record.error_message = None;
        if let Some(total) = record.total_bytes {
            record.downloaded_bytes = total;
        }
        // Atomically move `.mdpart` to final filename before verification.
        if work_path != final_path
            && let Err(err) = std::fs::rename(&work_path, &final_path) {
                record.status = DownloadStatus::Failed;
                record.error_message = Some(format!("failed to finalize file: {err}"));
                return Err((CoreError::Io(err), record, final_segments));
            }

        record.verification_status = crate::models::VerificationStatus::Verifying;
        emit_snapshot(&on_snapshot, &record, 0, 0, shared.snapshots());

        let path = final_path.clone();
        let expected_total = record.total_bytes;
        let expected_sha = record.expected_sha256.clone();
        let segs_for_verify = final_segments.clone();

        let verify_res = tokio::task::spawn_blocking(move || {
            crate::verify::verify_downloaded_file(
                &path,
                expected_total,
                expected_sha.as_deref(),
                &segs_for_verify,
            )
        })
        .await;

        crate::verify::apply_verification_report(&mut record, verify_res);

        if record.verification_status == crate::models::VerificationStatus::Failed {
            let msg = record
                .error_message
                .clone()
                .unwrap_or_else(|| "file verification failed".to_string());
            let err = CoreError::HttpStatus {
                status: 0,
                message: msg,
            };
            record.status = DownloadStatus::Failed;
            emit_snapshot(&on_snapshot, &record, 0, 0, shared.snapshots());
            return Err((err, record, final_segments));
        }

        record.status = DownloadStatus::Completed;
        emit_snapshot(&on_snapshot, &record, 0, 0, shared.snapshots());
        Ok(EngineOutput {
            record,
            segments: final_segments,
            rate_limited_count,
        })
    } else {
        let err = CoreError::HttpStatus {
            status: 0,
            message: "download stopped with incomplete segments".to_string(),
        };
        record.status = DownloadStatus::Failed;
        record.error_message = Some(err.to_string());
        emit_snapshot(&on_snapshot, &record, 0, 0, shared.snapshots());
        Err((err, record, final_segments))
    }
}

fn find_segment(shared: &SharedState, seg_id: i64) -> Option<Arc<LiveSegment>> {
    let segs = shared.segments.lock().expect("segments mutex poisoned");
    segs.iter().find(|s| s.id == seg_id).cloned()
}

pub(crate) fn emit_snapshot<F: Fn(DownloadSnapshot)>(
    on_snapshot: &F,
    record: &DownloadRecord,
    speed_bps: u64,
    active_connections: usize,
    segments: Vec<SegmentSnapshot>,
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
        supports_range: record.supports_range,
        expected_sha256: record.expected_sha256.clone(),
        actual_sha256: record.actual_sha256.clone(),
        verification_status: record.verification_status,
        referer: record.referer.clone(),
        cookie: record.cookie.clone(),
        user_agent: record.user_agent.clone(),
        mirror_urls: record.mirror_urls.clone(),
        error_message: record.error_message.clone(),
        created_at: record.created_at,
        segments,
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_worker(
    client: Client,
    url: String,
    validator: Option<String>,
    supports_range: bool,
    segment: Arc<LiveSegment>,
    shared: Arc<SharedState>,
    max_retries: u32,
    mut cancel_rx: watch::Receiver<bool>,
    evt_tx: mpsc::Sender<WorkerEvent>,
    initial_resp: Option<reqwest::Response>,
) {
    segment.state.store(STATE_ACTIVE, Ordering::Release);
    shared.active_workers.fetch_add(1, Ordering::Relaxed);

    tokio::spawn(async move {
        let result = download_segment(
            &client,
            &url,
            validator.as_deref(),
            supports_range,
            segment.clone(),
            &shared,
            max_retries,
            &mut cancel_rx,
            initial_resp,
        )
        .await;

        shared.active_workers.fetch_sub(1, Ordering::Relaxed);

        match result {
            Ok(()) => {
                segment.state.store(STATE_COMPLETED, Ordering::Release);
                segment.ewma_bps.store(0, Ordering::Relaxed);
                let _ = evt_tx.send(WorkerEvent::Completed(segment.id)).await;
            }
            Err(CoreError::Paused) => {
                segment.state.store(STATE_PENDING, Ordering::Release);
                segment.ewma_bps.store(0, Ordering::Relaxed);
                let _ = evt_tx.send(WorkerEvent::Paused).await;
            }
            Err(CoreError::RateLimited { retry_after_secs }) => {
                segment.ewma_bps.store(0, Ordering::Relaxed);
                let _ = evt_tx
                    .send(WorkerEvent::RateLimited {
                        seg_id: segment.id,
                        retry_after_secs,
                    })
                    .await;
            }
            Err(err) => {
                segment.state.store(STATE_FAILED, Ordering::Release);
                segment.ewma_bps.store(0, Ordering::Relaxed);
                let _ = evt_tx.send(WorkerEvent::Failed(segment.id, err)).await;
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn download_segment(
    client: &Client,
    url: &str,
    validator: Option<&str>,
    supports_range: bool,
    segment: Arc<LiveSegment>,
    shared: &SharedState,
    max_retries: u32,
    cancel_rx: &mut watch::Receiver<bool>,
    mut initial_resp: Option<reqwest::Response>,
) -> Result<()> {
    let mut attempt: u32 = 0;

    loop {
        if *cancel_rx.borrow() {
            return Err(CoreError::Paused);
        }

        let start = segment.cursor.load(Ordering::Acquire).max(segment.buffered_end.load(Ordering::Acquire));
        let end = segment.end.load(Ordering::Acquire);
        if end != u64::MAX && start >= end {
            return Ok(());
        }

        let (resp, sent_range) = if let Some(pre) = initial_resp.take() {
            (pre, false)
        } else {
            let mut req = apply_request_headers(client.get(url), &shared.req_headers);
            let sent_range = if supports_range && end != u64::MAX {
                req = req.header(RANGE, format!("bytes={start}-{}", end - 1));
                if let Some(v) = validator {
                    req = req.header(IF_RANGE, v);
                }
                true
            } else if supports_range && start > 0 {
                req = req.header(RANGE, format!("bytes={start}-"));
                if let Some(v) = validator {
                    req = req.header(IF_RANGE, v);
                }
                true
            } else {
                false
            };

            let resp = match tokio::time::timeout(PROBE_TIMEOUT, req.send()).await {
                Ok(Ok(r)) => r,
                Ok(Err(err)) => {
                    attempt += 1;
                    if attempt > max_retries {
                        return Err(CoreError::Http(err));
                    }
                    backoff_sleep(attempt, cancel_rx).await?;
                    continue;
                }
                Err(_) => {
                    attempt += 1;
                    if attempt > max_retries {
                        return Err(CoreError::InvalidConfig(
                            "request timed out waiting for response headers".to_string(),
                        ));
                    }
                    backoff_sleep(attempt, cancel_rx).await?;
                    continue;
                }
            };
            (resp, sent_range)
        };

        let status = resp.status();
        if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
            return Err(CoreError::RateLimited {
                retry_after_secs: parse_retry_after(resp.headers()),
            });
        }
        // Many CDNs reject parallel Range connections with 403 instead of 429;
        // back off the host cap and retry cleanly when multiple workers are active.
        if status == StatusCode::FORBIDDEN
            && supports_range
            && shared.active_workers.load(Ordering::Relaxed) > 1
        {
            return Err(CoreError::RateLimited {
                retry_after_secs: Some(2),
            });
        }

        if status == StatusCode::OK && !sent_range && !supports_range && segment.start == 0 {
            // Non-range retries restart from byte 0; reset cursor so we overwrite instead of appending.
            segment.cursor.store(0, Ordering::Release);
            segment.buffered_end.store(0, Ordering::Release);
        } else if sent_range && status == StatusCode::OK {
            // Server ignored Range/If-Range (file changed or range disallowed mid-flight).
            if start > 0 || segment.start > 0 {
                return Err(CoreError::RemoteChanged);
            }
        } else if !status.is_success() && status != StatusCode::PARTIAL_CONTENT {
            if status.is_server_error() && attempt < max_retries {
                attempt += 1;
                backoff_sleep(attempt, cancel_rx).await?;
                continue;
            }
            return Err(CoreError::HttpStatus {
                status: status.as_u16(),
                message: status.canonical_reason().unwrap_or("error").to_string(),
            });
        }

        const BASE_WRITE_BUF: usize = 256 * 1024;
        const FAST_WRITE_BUF: usize = 1024 * 1024;
        let mut write_buf: Vec<u8> = Vec::with_capacity(BASE_WRITE_BUF);
        let mut buf_start = segment
            .cursor
            .load(Ordering::Acquire)
            .max(segment.buffered_end.load(Ordering::Acquire));

        let mut stream = resp.bytes_stream();
        let mut window_bytes: u64 = 0;
        let mut window_start = Instant::now();
        let mut stream_err: Option<String> = None;

        loop {
            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        let _ = flush_limited(shared, &mut write_buf, buf_start, &segment, BASE_WRITE_BUF).await;
                        return Err(CoreError::Paused);
                    }
                }
                item_res = tokio::time::timeout(Duration::from_secs(20), stream.next()) => {
                    let item = match item_res {
                        Ok(Some(it)) => it,
                        Ok(None) => break,
                        Err(_) => {
                            stream_err = Some("read timeout (stalled socket)".to_string());
                            break;
                        }
                    };
                    let chunk = match item {
                        Ok(c) => c,
                        Err(e) => {
                            stream_err = Some(e.to_string());
                            break;
                        }
                    };

                    let cur = buf_start + write_buf.len() as u64;
                    let cur_end = segment.end.load(Ordering::Acquire);
                    if cur_end != u64::MAX && cur >= cur_end {
                        let _ = flush_limited(shared, &mut write_buf, buf_start, &segment, BASE_WRITE_BUF).await?;
                        return Ok(());
                    }

                    let slice = if cur_end != u64::MAX {
                        let allowed = usize::try_from(cur_end - cur).unwrap_or(usize::MAX);
                        if chunk.len() > allowed {
                            &chunk[..allowed]
                        } else {
                            &chunk[..]
                        }
                    } else {
                        &chunk[..]
                    };

                    if !slice.is_empty() {
                        if write_buf.is_empty() {
                            buf_start = segment
                                .cursor
                                .load(Ordering::Acquire)
                                .max(segment.buffered_end.load(Ordering::Acquire));
                        }
                        write_buf.extend_from_slice(slice);
                        let new_buf_end = buf_start + write_buf.len() as u64;
                        segment.buffered_end.fetch_max(new_buf_end, Ordering::Release);
                        let written = slice.len() as u64;
                        shared.bytes_written_total.fetch_add(written, Ordering::Relaxed);
                        window_bytes += written;
                        if supports_range {
                            attempt = 0;
                        }

                        let target_buf = if segment.ewma_bps.load(Ordering::Relaxed) > 20 * 1024 * 1024 {
                            FAST_WRITE_BUF
                        } else {
                            BASE_WRITE_BUF
                        };
                        if write_buf.len() >= target_buf {
                            let dropped =
                                flush_limited(shared, &mut write_buf, buf_start, &segment, BASE_WRITE_BUF).await?;
                            buf_start = new_buf_end.saturating_sub(dropped);
                        }

                        let elapsed = window_start.elapsed();
                        if elapsed >= Duration::from_millis(200) {
                            let bps = (window_bytes as f64 / elapsed.as_secs_f64()) as u64;
                            segment.update_ewma(bps);
                            window_bytes = 0;
                            window_start = Instant::now();
                        }
                    }

                    let new_cur = buf_start + write_buf.len() as u64;
                    if cur_end != u64::MAX && new_cur >= cur_end {
                        let _ = flush_limited(shared, &mut write_buf, buf_start, &segment, BASE_WRITE_BUF).await?;
                        return Ok(());
                    }
                }
            }
        }

        let _ = flush_limited(shared, &mut write_buf, buf_start, &segment, BASE_WRITE_BUF).await?;

        if let Some(err_msg) = stream_err {
            attempt += 1;
            if attempt > max_retries {
                return Err(CoreError::HttpStatus {
                    status: 0,
                    message: err_msg,
                });
            }
            backoff_sleep(attempt, cancel_rx).await?;
            continue;
        }

        // Stream ended cleanly. Check if we reached our assigned end.
        let final_cur = segment
            .cursor
            .load(Ordering::Acquire)
            .max(segment.buffered_end.load(Ordering::Acquire));
        let final_end = segment.end.load(Ordering::Acquire);
        if final_end == u64::MAX || final_cur >= final_end {
            return Ok(());
        }

        // Premature EOF on a known range: retry.
        attempt += 1;
        if attempt > max_retries {
            return Err(CoreError::HttpStatus {
                status: 0,
                message: format!("premature EOF at byte {final_cur} of {final_end}"),
            });
        }
        backoff_sleep(attempt, cancel_rx).await?;
    }
}

async fn flush_limited(
    shared: &SharedState,
    write_buf: &mut Vec<u8>,
    buf_start: u64,
    segment: &Arc<LiveSegment>,
    base_cap: usize,
) -> std::io::Result<u64> {
    let flushed = write_buf.len() as u64;
    if flushed == 0 {
        return Ok(0);
    }
    shared.limiter.consume(flushed).await;

    let cur_end = segment.end.load(Ordering::Acquire);
    let dropped = if cur_end != u64::MAX {
        if buf_start >= cur_end {
            let d = write_buf.len() as u64;
            write_buf.clear();
            subtract_bytes_written(&shared.bytes_written_total, d);
            return Ok(d);
        }
        let max_len = usize::try_from(cur_end - buf_start).unwrap_or(usize::MAX);
        if write_buf.len() > max_len {
            let d = (write_buf.len() - max_len) as u64;
            write_buf.truncate(max_len);
            d
        } else {
            0
        }
    } else {
        0
    };

    let data = std::mem::replace(write_buf, Vec::with_capacity(base_cap));
    shared
        .enqueue_write(Arc::clone(segment), buf_start, data)
        .await?;
    if dropped > 0 {
        subtract_bytes_written(&shared.bytes_written_total, dropped);
    }
    Ok(dropped)
}

fn subtract_bytes_written(counter: &AtomicU64, amount: u64) {
    let mut cur = counter.load(Ordering::Relaxed);
    loop {
        let next = cur.saturating_sub(amount);
        match counter.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

fn should_ramp_up(
    active: u32,
    sample_bps: f64,
    prev_ramp_bps: &mut Option<f64>,
    ramp_stall_ticks: &mut u32,
    marginal_gain_threshold: f64,
) -> bool {
    if sample_bps <= 0.0 {
        return false;
    }
    if active == 1 {
        *ramp_stall_ticks = 0;
        return true;
    }
    match *prev_ramp_bps {
        None => {
            *ramp_stall_ticks = 0;
            true
        }
        Some(base) if base <= 0.0 => {
            *ramp_stall_ticks = 0;
            true
        }
        Some(base) => {
            if (sample_bps - base) / base >= marginal_gain_threshold {
                *ramp_stall_ticks = 0;
                true
            } else {
                // Avoid permanently latching on an early burst baseline.
                *ramp_stall_ticks += 1;
                if *ramp_stall_ticks >= 2 && sample_bps < base {
                    *prev_ramp_bps = Some(sample_bps);
                    *ramp_stall_ticks = 0;
                }
                false
            }
        }
    }
}

async fn backoff_sleep(attempt: u32, cancel_rx: &mut watch::Receiver<bool>) -> Result<()> {
    let base_ms = 250u64.saturating_mul(1u64 << attempt.min(5)).min(8_000);
    // Add deterministic-free sub-second jitter (~0..25%) to avoid thundering-herd retries.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let jitter_ms = nanos % (base_ms / 4).max(1);
    let delay = Duration::from_millis((base_ms + jitter_ms).min(10_000));
    tokio::select! {
        _ = tokio::time::sleep(delay) => Ok(()),
        _ = cancel_rx.changed() => {
            if *cancel_rx.borrow() {
                Err(CoreError::Paused)
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_ramp_up_unlatches_after_burst_dip() {
        let mut prev = Some(50.0);
        let mut stalls = 0;

        assert!(!should_ramp_up(2, 0.0, &mut prev, &mut stalls, 0.12));
        assert!(should_ramp_up(1, 10.0, &mut prev, &mut stalls, 0.12));

        // First lower tick does not immediately reset baseline.
        assert!(!should_ramp_up(2, 20.0, &mut prev, &mut stalls, 0.12));
        assert_eq!(prev, Some(50.0));
        // Second lower tick resets baseline to steady state so future gain can ramp.
        assert!(!should_ramp_up(2, 20.0, &mut prev, &mut stalls, 0.12));
        assert_eq!(prev, Some(20.0));
        assert!(should_ramp_up(2, 23.0, &mut prev, &mut stalls, 0.12));
    }

    #[tokio::test]
    async fn flush_writer_times_out_when_writer_hangs() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let file = Arc::new(tmp.reopen().unwrap());
        let (tx, _rx) = mpsc::channel::<WriteCmd>(1);
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let _ = release_rx.recv();
        });
        let shared = SharedState {
            segments: Mutex::new(Vec::new()),
            next_seg_id: AtomicU64::new(1),
            bytes_written_total: AtomicU64::new(0),
            active_workers: AtomicU64::new(0),
            rate_limited: AtomicBool::new(false),
            fatal_error: Mutex::new(None),
            writer_error: Arc::new(Mutex::new(None)),
            writer_tx: Mutex::new(Some(tx)),
            writer_join: Mutex::new(Some(handle)),
            effective_host_cap: AtomicU64::new(1),
            limiter: SpeedLimiter::new(0),
            req_headers: RequestHeaders::default(),
            file,
        };
        let err = shared
            .flush_writer(Duration::from_millis(50))
            .await
            .expect_err("expected timeout");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        let _ = release_tx.send(());
    }

    #[test]
    fn resolve_unique_filename_avoids_reserved_inflight_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut reserved = std::collections::HashSet::new();
        reserved.insert("setup.exe".to_string());
        assert_eq!(
            resolve_unique_filename_with_reserved(dir.path(), "SETUP.EXE", &reserved),
            "SETUP (1).EXE"
        );
    }
}
