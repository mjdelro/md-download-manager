use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::stream::{FuturesUnordered, StreamExt};
use reqwest::Client;
use tokio::sync::watch;
use tracing::info;
use url::Url;

use crate::engine::{apply_request_headers, resolve_unique_filename};
use crate::error::{CoreError, Result};
use crate::models::{
    DownloadRecord, DownloadSnapshot, DownloadStatus, RequestHeaders, VerificationStatus,
};
use crate::speed::SpeedLimiter;

const DASH_CONCURRENCY: usize = 12;
const SEGMENT_TIMEOUT: Duration = Duration::from_secs(25);

fn dash_resume_path(dest: &Path) -> PathBuf {
    PathBuf::from(format!("{}.resume", dest.display()))
}

fn read_resume_count(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0)
}

fn write_resume_count(path: &Path, count: usize) {
    let _ = std::fs::write(path, count.to_string());
}

fn jitter_ms(base_ms: u64) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos % (base_ms / 4).max(1)
}

pub fn is_dash_url(url: &str) -> bool {
    let base = url.split('?').next().unwrap_or(url);
    let base = base.split('#').next().unwrap_or(base);
    base.to_ascii_lowercase().ends_with(".mpd")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashTrack {
    pub bandwidth: u64,
    pub mime_type: String,
    pub init_url: Option<String>,
    pub segment_urls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMpd {
    pub video: Option<DashTrack>,
    pub audio: Option<DashTrack>,
}

/// Download a non-DRM DASH (`.mpd`) manifest. Selects the highest-bandwidth video
/// and audio representations and muxes them losslessly via `ffmpeg -c copy` when available.
#[allow(clippy::result_large_err)]
pub async fn run_dash_download<F>(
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
    emit_dash_snapshot(&on_snapshot, &record, 0, 0);

    let req_headers = RequestHeaders {
        referer: record.referer.clone(),
        cookie: record.cookie.clone(),
        user_agent: record.user_agent.clone(),
    };

    let mpd_text = match fetch_text(&client, &record.url, &req_headers).await {
        Ok(t) => t,
        Err(err) => {
            record.status = DownloadStatus::Failed;
            record.error_message = Some(err.to_string());
            return Err((err, record));
        }
    };

    let parsed = match parse_mpd(&mpd_text, &record.url) {
        Ok(p) => p,
        Err(err) => {
            record.status = DownloadStatus::Failed;
            record.error_message = Some(err.to_string());
            return Err((err, record));
        }
    };

    let Some(video_track) = parsed.video else {
        let err = CoreError::InvalidConfig("DASH manifest contained no video track.".to_string());
        record.status = DownloadStatus::Failed;
        record.error_message = Some(err.to_string());
        return Err((err, record));
    };

    if let Err(err) = std::fs::create_dir_all(&record.save_dir) {
        record.status = DownloadStatus::Failed;
        record.error_message = Some(err.to_string());
        return Err((CoreError::Io(err), record));
    }

    let safe_filename = Path::new(&record.filename)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .unwrap_or("stream.mpd")
        .to_string();
    let video_tmp = record.save_dir.join(format!("{safe_filename}.video.mdpart"));
    let audio_tmp = record.save_dir.join(format!("{safe_filename}.audio.mdpart"));
    record.status = DownloadStatus::Downloading;
    record.downloaded_bytes = 0;
    record.total_bytes = None;
    record.error_message = None;

    let total_segs = (video_track.init_url.is_some() as u64)
        + (video_track.segment_urls.len() as u64)
        + parsed
            .audio
            .as_ref()
            .map(|a| (a.init_url.is_some() as u64) + a.segment_urls.len() as u64)
            .unwrap_or(0);
    let done_segs = Arc::new(AtomicU64::new(0));
    let downloaded_bytes = Arc::new(AtomicU64::new(0));
    let base_record = Arc::new(record.clone());
    let snap_cb = Arc::new(on_snapshot);
    let per_dl_limiter = SpeedLimiter::new(record.speed_limit_bps.unwrap_or(0));

    let has_audio = parsed.audio.is_some();
    let dl_res = if let Some(audio_track) = &parsed.audio {
        let video_fut = download_track(
            &client,
            &req_headers,
            &video_track,
            &video_tmp,
            &limiter,
            &per_dl_limiter,
            &cancel_rx,
            Arc::clone(&base_record),
            Arc::clone(&downloaded_bytes),
            Arc::clone(&done_segs),
            total_segs,
            Arc::clone(&snap_cb),
        );
        let audio_fut = download_track(
            &client,
            &req_headers,
            audio_track,
            &audio_tmp,
            &limiter,
            &per_dl_limiter,
            &cancel_rx,
            Arc::clone(&base_record),
            Arc::clone(&downloaded_bytes),
            Arc::clone(&done_segs),
            total_segs,
            Arc::clone(&snap_cb),
        );
        tokio::try_join!(video_fut, audio_fut).map(|_| ())
    } else {
        download_track(
            &client,
            &req_headers,
            &video_track,
            &video_tmp,
            &limiter,
            &per_dl_limiter,
            &cancel_rx,
            Arc::clone(&base_record),
            Arc::clone(&downloaded_bytes),
            Arc::clone(&done_segs),
            total_segs,
            Arc::clone(&snap_cb),
        )
        .await
    };

    record.downloaded_bytes = downloaded_bytes.load(Ordering::Relaxed);
    if let Err(err) = dl_res {
        if matches!(err, CoreError::Paused) {
            // Preserve partial track files and `.resume` sidecars for resumable DASH pause.
            record.status = DownloadStatus::Paused;
        } else {
            // Preserve partial tracks on failure so Retry/Resume can continue from last segment.
            record.status = DownloadStatus::Failed;
            record.error_message = Some(err.to_string());
        }
        emit_dash_snapshot(snap_cb.as_ref(), &record, 0, 0);
        return Err((err, record));
    }

    let base_stem = safe_filename
        .strip_suffix(".mpd")
        .or_else(|| safe_filename.strip_suffix(".MPD"))
        .unwrap_or(&safe_filename);
    let desired_name = format!("{base_stem}.mp4");
    let unique_name = resolve_unique_filename(&record.save_dir, &desired_name);
    let final_mp4 = record.save_dir.join(&unique_name);

    if has_audio {
        let v_in = video_tmp.clone();
        let a_in = audio_tmp.clone();
        let m_out = final_mp4.clone();
        let mux_ok = tokio::task::spawn_blocking(move || mux_with_ffmpeg(&v_in, &a_in, &m_out))
            .await
            .unwrap_or(false);
        if !mux_ok {
            let _ = std::fs::remove_file(&video_tmp);
            let _ = std::fs::remove_file(&audio_tmp);
            let err = CoreError::InvalidConfig(
                "ffmpeg is required to mux DASH video and audio tracks (or muxing failed)."
                    .to_string(),
            );
            record.status = DownloadStatus::Failed;
            record.error_message = Some(err.to_string());
            return Err((err, record));
        }
        let _ = std::fs::remove_file(&video_tmp);
        let _ = std::fs::remove_file(&audio_tmp);
        record.filename = unique_name;
    } else if std::fs::rename(&video_tmp, &final_mp4).is_ok() {
        let _ = std::fs::remove_file(&audio_tmp);
        record.filename = unique_name;
    } else {
        let err = CoreError::InvalidConfig("Failed to finalize DASH output file.".to_string());
        record.status = DownloadStatus::Failed;
        record.error_message = Some(err.to_string());
        return Err((err, record));
    }

    if let Ok(meta) = std::fs::metadata(record.output_path()) {
        record.downloaded_bytes = meta.len();
        record.total_bytes = Some(meta.len());
    }
    record.status = DownloadStatus::Completed;
    record.verification_status = VerificationStatus::Verified;
    emit_dash_snapshot(snap_cb.as_ref(), &record, 0, 0);
    info!("DASH download completed: {}", record.output_path().display());
    Ok(record)
}

#[allow(clippy::too_many_arguments)]
async fn download_track<F>(
    client: &Client,
    headers: &RequestHeaders,
    track: &DashTrack,
    dest: &Path,
    limiter: &SpeedLimiter,
    per_dl_limiter: &SpeedLimiter,
    cancel_rx: &watch::Receiver<bool>,
    base_record: Arc<DownloadRecord>,
    downloaded_bytes: Arc<AtomicU64>,
    done_segs: Arc<AtomicU64>,
    total_segs: u64,
    on_snapshot: Arc<F>,
) -> Result<()>
where
    F: Fn(DownloadSnapshot) + Send + Sync + 'static,
{
    let mut urls = Vec::with_capacity(track.segment_urls.len() + 1);
    if let Some(init) = &track.init_url {
        urls.push(init.clone());
    }
    urls.extend(track.segment_urls.iter().cloned());

    let resume_path = dash_resume_path(dest);
    let resume_from = if dest.exists() && resume_path.exists() {
        read_resume_count(&resume_path).min(urls.len())
    } else {
        0
    };
    if resume_from > 0 {
        let existing_len = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
        downloaded_bytes.fetch_add(existing_len, Ordering::Relaxed);
        done_segs.fetch_add(resume_from as u64, Ordering::Relaxed);
    }

    let file = if resume_from > 0 {
        OpenOptions::new().create(true).append(true).open(dest)?
    } else {
        File::create(dest)?
    };
    let mut out = BufWriter::with_capacity(512 * 1024, file);
    let mut last_tick = Instant::now();
    let mut window_bytes: u64 = 0;
    let mut speed_bps: u64 = 0;

    let mut pending = urls.into_iter().enumerate().skip(resume_from);
    let mut in_flight = FuturesUnordered::new();
    let mut reorder_buf: BTreeMap<usize, axum::body::Bytes> = BTreeMap::new();
    let mut next_write_idx = resume_from;
    let max_reorder_in_flight = DASH_CONCURRENCY * 2;

    let make_fetch = |idx: usize, url: String| {
        let c = client.clone();
        let h = headers.clone();
        async move { (idx, fetch_bytes_with_retry(&c, &url, &h, 3).await) }
    };

    while in_flight.len() < DASH_CONCURRENCY {
        let Some((idx, url)) = pending.next() else {
            break;
        };
        in_flight.push(make_fetch(idx, url));
    }

    while let Some((idx, res)) = in_flight.next().await {
        if *cancel_rx.borrow() {
            let _ = out.flush();
            write_resume_count(&resume_path, next_write_idx);
            return Err(CoreError::Paused);
        }
        let bytes = match res {
            Ok(b) => b,
            Err(err) => {
                let _ = out.flush();
                write_resume_count(&resume_path, next_write_idx);
                return Err(err);
            }
        };
        reorder_buf.insert(idx, bytes);

        while let Some(ready) = reorder_buf.remove(&next_write_idx) {
            let n = ready.len() as u64;
            limiter.consume(n).await;
            per_dl_limiter.consume(n).await;
            if let Err(err) = out.write_all(&ready) {
                let _ = out.flush();
                write_resume_count(&resume_path, next_write_idx);
                return Err(CoreError::Io(err));
            }
            let total_dl = downloaded_bytes.fetch_add(n, Ordering::Relaxed) + n;
            window_bytes += n;
            next_write_idx += 1;
            if next_write_idx % 8 == 0 {
                write_resume_count(&resume_path, next_write_idx);
            }
            let done = done_segs.fetch_add(1, Ordering::Relaxed) + 1;
            if last_tick.elapsed() >= Duration::from_millis(180) || done == total_segs {
                let dt = last_tick.elapsed().as_secs_f64().max(0.01);
                let sample_bps = (window_bytes as f64 / dt) as u64;
                speed_bps = if speed_bps == 0 {
                    sample_bps
                } else {
                    ((speed_bps as f64) * 0.70 + (sample_bps as f64) * 0.30) as u64
                };
                window_bytes = 0;
                last_tick = Instant::now();
                let mut snap_rec = (*base_record).clone();
                snap_rec.status = DownloadStatus::Downloading;
                snap_rec.downloaded_bytes = total_dl;
                snap_rec.total_bytes = total_dl.checked_div(done.max(1)).map(|avg| avg * total_segs);
                emit_dash_snapshot(on_snapshot.as_ref(), &snap_rec, speed_bps, in_flight.len().max(1));
            }
        }

        while in_flight.len() < DASH_CONCURRENCY && reorder_buf.len() < max_reorder_in_flight {
            let Some((next_idx, url)) = pending.next() else {
                break;
            };
            in_flight.push(make_fetch(next_idx, url));
        }
    }
    let _ = tokio::task::spawn_blocking(move || {
        let _ = out.flush();
        if let Ok(inner) = out.into_inner() {
            let _ = inner.sync_data();
        }
    })
    .await;
    let _ = std::fs::remove_file(&resume_path);
    Ok(())
}

fn mux_with_ffmpeg(video: &Path, audio: &Path, out: &Path) -> bool {
    Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(video)
        .arg("-i")
        .arg(audio)
        .args(["-c", "copy"])
        .arg(out)
        .status()
        .is_ok_and(|s| s.success())
}

async fn fetch_text(client: &Client, url: &str, headers: &RequestHeaders) -> Result<String> {
    const MAX_MANIFEST_BYTES: usize = 8 * 1024 * 1024;
    let resp = apply_request_headers(client.get(url), headers).send().await?;
    if !resp.status().is_success() {
        return Err(CoreError::HttpStatus {
            status: resp.status().as_u16(),
            message: format!("Failed to fetch DASH manifest ({url})"),
        });
    }
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_MANIFEST_BYTES as u64)
    {
        return Err(CoreError::InvalidConfig(format!(
            "DASH manifest exceeded {MAX_MANIFEST_BYTES} byte limit ({url})"
        )));
    }
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        if buf.len().saturating_add(bytes.len()) > MAX_MANIFEST_BYTES {
            return Err(CoreError::InvalidConfig(format!(
                "DASH manifest exceeded {MAX_MANIFEST_BYTES} byte limit ({url})"
            )));
        }
        buf.extend_from_slice(&bytes);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn fetch_bytes_with_retry(
    client: &Client,
    url: &str,
    headers: &RequestHeaders,
    max_retries: usize,
) -> Result<axum::body::Bytes> {
    let mut last_err = None;
    for attempt in 0..=max_retries {
        let fut = async {
            let r = apply_request_headers(client.get(url), headers)
                .send()
                .await
                .map_err(|e| (None, CoreError::Http(e)))?;
            if r.status().is_success() {
                return r
                    .bytes()
                    .await
                    .map_err(|e| (None, CoreError::Http(e)));
            }
            let code = r.status().as_u16();
            Err((
                Some(code),
                CoreError::HttpStatus {
                    status: code,
                    message: format!("DASH segment failed ({url})"),
                },
            ))
        };
        match tokio::time::timeout(SEGMENT_TIMEOUT, fut).await {
            Ok(Ok(bytes)) => return Ok(bytes),
            Ok(Err((Some(code), e))) => {
                last_err = Some(e);
                if code == 404 || code == 401 {
                    break;
                }
            }
            Ok(Err((None, e))) => last_err = Some(e),
            Err(_) => {
                last_err = Some(CoreError::HttpStatus {
                    status: 0,
                    message: format!("DASH segment read timeout ({url})"),
                });
            }
        }
        if attempt < max_retries {
            let base_ms = 250 * (attempt as u64 + 1);
            tokio::time::sleep(Duration::from_millis(base_ms + jitter_ms(base_ms))).await;
        }
    }
    Err(last_err.unwrap_or_else(|| CoreError::InvalidConfig("DASH segment fetch failed".to_string())))
}

fn is_drm_protected(xml: &str) -> bool {
    let lower = xml.to_ascii_lowercase();
    let needle = "contentprotection";
    let mut offset = 0;
    while let Some(pos) = lower[offset..].find(needle) {
        let abs = offset + pos;
        let after = lower.as_bytes().get(abs + needle.len()).copied();
        let after_ok = matches!(after, Some(b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/'));
        if after_ok {
            // Walk back over optional namespace prefix (e.g. `cenc:`) to verify `<`.
            let prefix = &lower[..abs];
            if let Some(lt) = prefix.rfind('<') {
                let between = &prefix[lt + 1..];
                if between.is_empty()
                    || (between.ends_with(':')
                        && between[..between.len() - 1]
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
                {
                    return true;
                }
            }
        }
        offset = abs + needle.len();
    }
    false
}

/// Minimal strict MPD parser picking the highest-bandwidth video and audio representations.
/// Rejects DRM-protected manifests (`<ContentProtection`).
pub fn parse_mpd(xml: &str, base_url: &str) -> Result<ParsedMpd> {
    if is_drm_protected(xml) {
        return Err(CoreError::InvalidConfig(
            "DRM-protected DASH streams (<ContentProtection>) are not supported.".to_string(),
        ));
    }

    let base = Url::parse(base_url)
        .map_err(|e| CoreError::InvalidConfig(format!("Invalid MPD base URL: {e}")))?;

    let mut best_video: Option<DashTrack> = None;
    let mut best_audio: Option<DashTrack> = None;

    for adapt_chunk in xml.split("<AdaptationSet").skip(1) {
        let Some(end_idx) = adapt_chunk.find("</AdaptationSet>") else {
            continue;
        };
        let adapt_body = &adapt_chunk[..end_idx];
        let adapt_tag = adapt_body.split('>').next().unwrap_or("");
        let adapt_mime = extract_attr(adapt_tag, "mimeType").unwrap_or_default();
        let adapt_content_type = extract_attr(adapt_tag, "contentType").unwrap_or_default();
        let adapt_direct = adapt_body
            .split("<Representation")
            .next()
            .unwrap_or(adapt_body);
        let adapt_template = extract_tag_attrs(adapt_direct, "SegmentTemplate");

        for rep_chunk in adapt_body.split("<Representation").skip(1) {
            let rep_tag = rep_chunk.split('>').next().unwrap_or("");
            let rep_end = rep_chunk
                .find("</Representation>")
                .unwrap_or(rep_chunk.len());
            let rep_body = &rep_chunk[..rep_end];

            let bandwidth = extract_attr(rep_tag, "bandwidth")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let rep_id = extract_attr(rep_tag, "id").unwrap_or_default();
            let mime = extract_attr(rep_tag, "mimeType").unwrap_or_else(|| adapt_mime.clone());

            let rep_template = extract_tag_attrs(rep_body, "SegmentTemplate").or_else(|| adapt_template.clone());
            let (init_url, segment_urls) = if let Some(tmpl) = &rep_template {
                expand_segment_template(tmpl, rep_body, &base, &rep_id, bandwidth)
            } else if let Some(bu) = extract_inner_text(rep_body, "BaseURL") {
                let resolved = resolve_url(&base, &bu);
                (None, vec![resolved])
            } else {
                continue;
            };

            if segment_urls.is_empty() {
                continue;
            }

            let track = DashTrack {
                bandwidth,
                mime_type: mime.clone(),
                init_url,
                segment_urls,
            };

            let is_video = mime.starts_with("video/") || adapt_content_type == "video";
            let is_audio = mime.starts_with("audio/") || adapt_content_type == "audio";

            if is_video {
                if best_video.as_ref().is_none_or(|b| track.bandwidth > b.bandwidth) {
                    best_video = Some(track);
                }
            } else if is_audio
                && best_audio.as_ref().is_none_or(|b| track.bandwidth > b.bandwidth)
            {
                best_audio = Some(track);
            }
        }
    }

    Ok(ParsedMpd {
        video: best_video,
        audio: best_audio,
    })
}

fn expand_segment_template(
    tmpl_tag: &str,
    scope_body: &str,
    base: &Url,
    rep_id: &str,
    bandwidth: u64,
) -> (Option<String>, Vec<String>) {
    let replace_vars = |s: &str, num: u64, time: u64| -> String {
        s.replace("$RepresentationID$", rep_id)
            .replace("$Bandwidth$", &bandwidth.to_string())
            .replace("$Number$", &num.to_string())
            .replace("$Time$", &time.to_string())
    };

    let init_url = extract_attr(tmpl_tag, "initialization")
        .map(|s| resolve_url(base, &replace_vars(&s, 0, 0)));

    let Some(media_tmpl) = extract_attr(tmpl_tag, "media") else {
        return (init_url, Vec::new());
    };
    let start_number = extract_attr(tmpl_tag, "startNumber")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(1);

    let mut urls = Vec::new();
    if let Some(timeline_start) = scope_body.find("<SegmentTimeline")
        && let Some(timeline_end_rel) = scope_body[timeline_start..].find("</SegmentTimeline>")
    {
        let timeline = &scope_body[timeline_start..timeline_start + timeline_end_rel];
        let mut t: u64 = 0;
        let mut num = start_number;
        for s_chunk in timeline.split("<S ").skip(1) {
            let tag = s_chunk.split('>').next().unwrap_or("");
            if let Some(explicit_t) = extract_attr(tag, "t").and_then(|v| v.parse::<u64>().ok()) {
                t = explicit_t;
            }
            let d = extract_attr(tag, "d")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let r = extract_attr(tag, "r")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0)
                .max(0) as u64;
            const MAX_DASH_SEGMENTS: usize = 100_000;
            for _ in 0..=r {
                if urls.len() >= MAX_DASH_SEGMENTS {
                    break;
                }
                urls.push(resolve_url(base, &replace_vars(&media_tmpl, num, t)));
                num = num.saturating_add(1);
                t = t.saturating_add(d);
            }
        }
    }

    (init_url, urls)
}

fn resolve_url(base: &Url, rel: &str) -> String {
    let trimmed = rel.trim();
    base.join(trimmed)
        .map(|u| u.to_string())
        .unwrap_or_else(|_| trimmed.to_string())
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let name_bytes = name.as_bytes();
    let mut i = 0;
    while i + name_bytes.len() + 2 <= bytes.len() {
        if &bytes[i..i + name_bytes.len()] == name_bytes {
            let boundary_before = i == 0
                || matches!(bytes[i - 1], b' ' | b'\t' | b'\r' | b'\n' | b'/');
            if boundary_before && bytes[i + name_bytes.len()] == b'=' {
                let quote_idx = i + name_bytes.len() + 1;
                let quote = bytes[quote_idx];
                if quote == b'"' || quote == b'\'' {
                    let start = quote_idx + 1;
                    if let Some(rel_end) = tag[start..].find(quote as char) {
                        return Some(tag[start..start + rel_end].to_string());
                    }
                    return None;
                }
            }
        }
        i += 1;
    }
    None
}

fn extract_tag_attrs(body: &str, tag_name: &str) -> Option<String> {
    let needle = format!("<{tag_name}");
    let start = body.find(&needle)?;
    let rest = &body[start..];
    let end = rest.find('>')?;
    Some(rest[..end].to_string())
}

fn extract_inner_text(body: &str, tag_name: &str) -> Option<String> {
    let open = format!("<{tag_name}>");
    let close = format!("</{tag_name}>");
    let start = body.find(&open)? + open.len();
    let rest = &body[start..];
    let end = rest.find(&close)?;
    Some(rest[..end].trim().to_string())
}

fn emit_dash_snapshot<F>(
    on_snapshot: &F,
    record: &DownloadRecord,
    speed_bps: u64,
    active_conns: usize,
) where
    F: Fn(DownloadSnapshot),
{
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
        active_connections: active_conns,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mpd_picks_highest_bandwidth_video_and_audio() {
        let mpd = r#"<MPD>
          <Period>
            <AdaptationSet contentType="video" mimeType="video/mp4">
              <Representation id="v360" bandwidth="500000">
                <BaseURL>video_360.mp4</BaseURL>
              </Representation>
              <Representation id="v1080" bandwidth="4000000">
                <BaseURL>video_1080.mp4</BaseURL>
              </Representation>
            </AdaptationSet>
            <AdaptationSet contentType="audio" mimeType="audio/mp4">
              <Representation id="a128" bandwidth="128000">
                <SegmentTemplate initialization="init_$RepresentationID$.m4s" media="seg_$RepresentationID$_$Number$.m4s" startNumber="1">
                  <SegmentTimeline>
                    <S t="0" d="2000" r="1"/>
                  </SegmentTimeline>
                </SegmentTemplate>
              </Representation>
            </AdaptationSet>
          </Period>
        </MPD>"#;

        let parsed = parse_mpd(mpd, "https://cdn.example.com/stream/manifest.mpd").unwrap();
        let v = parsed.video.expect("video track");
        assert_eq!(v.bandwidth, 4_000_000);
        assert_eq!(v.segment_urls, vec!["https://cdn.example.com/stream/video_1080.mp4"]);

        let a = parsed.audio.expect("audio track");
        assert_eq!(a.init_url.as_deref(), Some("https://cdn.example.com/stream/init_a128.m4s"));
        assert_eq!(
            a.segment_urls,
            vec![
                "https://cdn.example.com/stream/seg_a128_1.m4s",
                "https://cdn.example.com/stream/seg_a128_2.m4s",
            ]
        );
    }

    #[test]
    fn parse_mpd_rejects_drm_content_protection() {
        let drm = r#"<MPD><Period><AdaptationSet><ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011"/></AdaptationSet></Period></MPD>"#;
        assert!(parse_mpd(drm, "https://example.com/drm.mpd").is_err());
    }
}
