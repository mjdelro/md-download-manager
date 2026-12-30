use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{NaiveTime, Weekday};
use md_core::{
    AddDownloadRequest, Database, DownloadManager, DownloadStatus, EngineConfig, ScheduleRule,
    VerificationStatus,
};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Spawn a minimal HTTP/1.1 test server serving deterministic payload bytes.
async fn spawn_test_server(
    payload: Arc<Vec<u8>>,
    support_range: bool,
    throttle_ms_per_chunk: u64,
    rate_limit_after_conns: Option<usize>,
) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let active_conns = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));
    let max_seen_clone = Arc::clone(&max_seen);

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let payload = Arc::clone(&payload);
            let active = Arc::clone(&active_conns);
            let max_seen = Arc::clone(&max_seen_clone);

            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let Ok(n) = socket.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let mut lines = req.lines();
                let request_line = lines.next().unwrap_or("");
                let is_head = request_line.starts_with("HEAD ");

                let mut range_header: Option<String> = None;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("range") {
                            range_header = Some(v.trim().to_string());
                        }
                }

                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(cur, Ordering::SeqCst);

                if let Some(limit) = rate_limit_after_conns
                    && cur > limit {
                        let resp = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = socket.write_all(resp.as_bytes()).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        return;
                    }

                let total = payload.len();
                let (status, start, end) = if support_range {
                    if let Some(r) = range_header {
                        let spec = r.strip_prefix("bytes=").unwrap_or("");
                        let (s, e) = spec.split_once('-').unwrap_or(("0", ""));
                        let start = s.parse::<usize>().unwrap_or(0);
                        let end = if e.is_empty() {
                            total.saturating_sub(1)
                        } else {
                            e.parse::<usize>().unwrap_or(total.saturating_sub(1)).min(total.saturating_sub(1))
                        };
                        ("206 Partial Content", start, end)
                    } else {
                        ("200 OK", 0, total.saturating_sub(1))
                    }
                } else {
                    ("200 OK", 0, total.saturating_sub(1))
                };

                let len = if total == 0 { 0 } else { end - start + 1 };
                let mut headers = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {len}\r\nETag: \"test-etag-v1\"\r\nConnection: close\r\n"
                );
                if support_range {
                    headers.push_str("Accept-Ranges: bytes\r\n");
                    if status.starts_with("206") {
                        headers.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
                    }
                }
                headers.push_str("\r\n");
                if socket.write_all(headers.as_bytes()).await.is_err() {
                    active.fetch_sub(1, Ordering::SeqCst);
                    return;
                }

                if !is_head && len > 0 {
                    let chunk_size = 64 * 1024;
                    let mut pos = start;
                    while pos <= end {
                        let chunk_end = (pos + chunk_size).min(end + 1);
                        if socket.write_all(&payload[pos..chunk_end]).await.is_err() {
                            break;
                        }
                        pos = chunk_end;
                        if throttle_ms_per_chunk > 0 {
                            tokio::time::sleep(Duration::from_millis(throttle_ms_per_chunk)).await;
                        }
                    }
                }

                active.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });

    (format!("http://{addr}/test.bin"), max_seen)
}

fn make_payload(size: usize) -> Vec<u8> {
    (0..size).map(|i| ((i * 31 + 17) % 251) as u8).collect()
}

#[tokio::test]
async fn adaptive_segmented_download_matches_payload() {
    let payload = Arc::new(make_payload(2 * 1024 * 1024));
    let (url, _max_seen) = spawn_test_server(Arc::clone(&payload), true, 15, None).await;

    let tmp = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let config = EngineConfig {
        default_max_connections: 4,
        min_file_size_to_split: 256 * 1024,
        min_split_size: 128 * 1024,
        two_conn_threshold: 1024 * 1024,
        ramp_eval_interval: Duration::from_millis(120),
        marginal_gain_threshold: 0.05,
        snapshot_interval: Duration::from_millis(50),
        ..Default::default()
    };
    let mgr = DownloadManager::new(db, config).unwrap();
    let rec = mgr
        .add_download(AddDownloadRequest {
            url,
            save_dir: tmp.path().to_path_buf(),
            filename: Some("out.bin".to_string()),
            queue_id: None,
            max_connections: Some(4),
            expected_sha256: None,
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            allow_duplicate: true,
            start_immediately: true,
        })
        .unwrap();

    let mut rx = mgr.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(s) = rx.borrow().iter().find(|d| d.id == rec.id) {
            if s.status == DownloadStatus::Completed {
                break;
            }
            if s.status == DownloadStatus::Failed {
                panic!("download failed: {:?}", s.error_message);
            }
        }
        assert!(tokio::time::Instant::now() < deadline, "download timed out");
        let _ = rx.changed().await;
    }

    let bytes = std::fs::read(tmp.path().join("out.bin")).unwrap();
    assert_eq!(bytes.len(), payload.len());
    assert_eq!(bytes, *payload);

    let segs = mgr.database().load_segments(&rec.id).unwrap();
    assert!(segs.len() >= 2, "expected multiple segments, got {}", segs.len());
}

#[tokio::test]
async fn single_connection_fallback_without_range() {
    let payload = Arc::new(make_payload(512 * 1024));
    let (url, _max_seen) = spawn_test_server(Arc::clone(&payload), false, 0, None).await;

    let tmp = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let mgr = DownloadManager::new(db, EngineConfig::default()).unwrap();
    let rec = mgr
        .add_download(AddDownloadRequest {
            url,
            save_dir: tmp.path().to_path_buf(),
            filename: Some("norange.bin".to_string()),
            queue_id: None,
            max_connections: Some(4),
            expected_sha256: None,
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            allow_duplicate: true,
            start_immediately: true,
        })
        .unwrap();

    let mut rx = mgr.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(s) = rx.borrow().iter().find(|d| d.id == rec.id) {
            if s.status == DownloadStatus::Completed {
                break;
            }
            if s.status == DownloadStatus::Failed {
                panic!("download failed: {:?}", s.error_message);
            }
        }
        assert!(tokio::time::Instant::now() < deadline, "download timed out");
        let _ = rx.changed().await;
    }

    let bytes = std::fs::read(tmp.path().join("norange.bin")).unwrap();
    assert_eq!(bytes, *payload);
}

#[test]
fn schedule_rule_handles_overnight_windows() {
    let rule = ScheduleRule {
        enabled: true,
        start_time: Some(NaiveTime::from_hms_opt(23, 0, 0).unwrap()),
        stop_time: Some(NaiveTime::from_hms_opt(6, 0, 0).unwrap()),
        days: vec![Weekday::Mon, Weekday::Tue],
    };

    assert!(rule.is_active_at(Weekday::Mon, NaiveTime::from_hms_opt(23, 30, 0).unwrap()));
    assert!(rule.is_active_at(Weekday::Tue, NaiveTime::from_hms_opt(5, 59, 0).unwrap()));
    assert!(!rule.is_active_at(Weekday::Mon, NaiveTime::from_hms_opt(12, 0, 0).unwrap()));
    assert!(!rule.is_active_at(Weekday::Wed, NaiveTime::from_hms_opt(23, 30, 0).unwrap()));
}

#[tokio::test]
async fn pause_and_resume_preserves_progress_and_completes() {
    let payload = Arc::new(make_payload(2 * 1024 * 1024));
    let (url, _max_seen) = spawn_test_server(Arc::clone(&payload), true, 40, None).await;

    let tmp = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let config = EngineConfig {
        default_max_connections: 4,
        min_file_size_to_split: 256 * 1024,
        min_split_size: 128 * 1024,
        two_conn_threshold: 1024 * 1024,
        ramp_eval_interval: Duration::from_millis(100),
        marginal_gain_threshold: 0.05,
        snapshot_interval: Duration::from_millis(40),
        ..Default::default()
    };
    let mgr = DownloadManager::new(db, config).unwrap();
    let rec = mgr
        .add_download(AddDownloadRequest {
            url,
            save_dir: tmp.path().to_path_buf(),
            filename: Some("paused.bin".to_string()),
            queue_id: None,
            max_connections: Some(2),
            expected_sha256: None,
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            allow_duplicate: true,
            start_immediately: true,
        })
        .unwrap();

    // Wait until some bytes have been downloaded, then pause.
    let mut rx = mgr.subscribe();
    let pause_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(s) = rx.borrow().iter().find(|d| d.id == rec.id)
            && s.downloaded_bytes >= 128 * 1024 && s.status == DownloadStatus::Downloading {
                break;
            }
        assert!(tokio::time::Instant::now() < pause_deadline, "never made progress before pause");
        let _ = rx.changed().await;
    }

    mgr.pause_download(&rec.id).unwrap();

    let paused_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let bytes_when_paused;
    loop {
        if let Some(s) = rx.borrow().iter().find(|d| d.id == rec.id)
            && s.status == DownloadStatus::Paused {
                bytes_when_paused = s.downloaded_bytes;
                break;
            }
        assert!(tokio::time::Instant::now() < paused_deadline, "download did not pause in time");
        let _ = rx.changed().await;
    }

    assert!(bytes_when_paused > 0, "expected partial progress before pause");
    assert!(
        bytes_when_paused < payload.len() as u64,
        "download finished before pause could take effect ({bytes_when_paused} / {})",
        payload.len()
    );

    let persisted = mgr.database().get_download(&rec.id).unwrap().unwrap();
    assert_eq!(persisted.status, DownloadStatus::Paused);
    assert!(persisted.downloaded_bytes > 0);

    let segs_paused = mgr.database().load_segments(&rec.id).unwrap();
    assert!(!segs_paused.is_empty(), "expected persisted segments when paused");

    // Resume and verify full byte-for-byte completion.
    mgr.resume_download(&rec.id).unwrap();

    let done_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(s) = rx.borrow().iter().find(|d| d.id == rec.id) {
            if s.status == DownloadStatus::Completed {
                break;
            }
            if s.status == DownloadStatus::Failed {
                panic!("download failed after resume: {:?}", s.error_message);
            }
        }
        assert!(tokio::time::Instant::now() < done_deadline, "download timed out after resume");
        let _ = rx.changed().await;
    }

    let bytes = std::fs::read(tmp.path().join("paused.bin")).unwrap();
    assert_eq!(bytes.len(), payload.len());
    assert_eq!(bytes, *payload);
}

#[tokio::test]
async fn redownload_while_active_restarts_and_completes() {
    let payload = Arc::new(make_payload(2 * 1024 * 1024));
    let (url, _max_seen) = spawn_test_server(Arc::clone(&payload), true, 40, None).await;

    let tmp = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let config = EngineConfig {
        default_max_connections: 4,
        min_file_size_to_split: 256 * 1024,
        min_split_size: 128 * 1024,
        two_conn_threshold: 1024 * 1024,
        ramp_eval_interval: Duration::from_millis(100),
        marginal_gain_threshold: 0.05,
        snapshot_interval: Duration::from_millis(40),
        ..Default::default()
    };
    let mgr = DownloadManager::new(db, config).unwrap();
    let rec = mgr
        .add_download(AddDownloadRequest {
            url,
            save_dir: tmp.path().to_path_buf(),
            filename: Some("redl.bin".to_string()),
            queue_id: None,
            max_connections: Some(2),
            expected_sha256: None,
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            allow_duplicate: true,
            start_immediately: true,
        })
        .unwrap();

    let mut rx = mgr.subscribe();
    let progress_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(s) = rx.borrow().iter().find(|d| d.id == rec.id)
            && s.downloaded_bytes >= 128 * 1024
            && s.status == DownloadStatus::Downloading
        {
            break;
        }
        assert!(tokio::time::Instant::now() < progress_deadline, "never made progress");
        let _ = tokio::time::timeout(Duration::from_millis(250), rx.changed()).await;
    }

    // The running task must not clobber the reset or leave the download paused.
    mgr.redownload_with_mode(&rec.id, md_core::RedownloadMode::Overwrite)
        .unwrap();

    let done_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(s) = rx.borrow().iter().find(|d| d.id == rec.id) {
            if s.status == DownloadStatus::Completed {
                break;
            }
            if s.status == DownloadStatus::Failed {
                panic!("redownload failed: {:?}", s.error_message);
            }
        }
        assert!(
            tokio::time::Instant::now() < done_deadline,
            "redownload never completed (stuck as {:?})",
            rx.borrow().iter().find(|d| d.id == rec.id).map(|s| s.status)
        );
        let _ = tokio::time::timeout(Duration::from_millis(250), rx.changed()).await;
    }

    let bytes = std::fs::read(tmp.path().join("redl.bin")).unwrap();
    assert_eq!(bytes, *payload);
    assert!(!tmp.path().join("redl.bin.mdpart").exists());
}

#[tokio::test]
async fn rate_limit_429_backs_off_and_records_host_cap() {
    let payload = Arc::new(make_payload(2 * 1024 * 1024));
    // Allow only 1 concurrent connection; any 2nd simultaneous connection gets 429.
    let (url, max_seen) = spawn_test_server(Arc::clone(&payload), true, 25, Some(1)).await;

    let tmp = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let config = EngineConfig {
        default_max_connections: 4,
        min_file_size_to_split: 256 * 1024,
        min_split_size: 128 * 1024,
        two_conn_threshold: 1024 * 1024,
        ramp_eval_interval: Duration::from_millis(100),
        marginal_gain_threshold: 0.05,
        snapshot_interval: Duration::from_millis(40),
        ..Default::default()
    };
    let mgr = DownloadManager::new(db, config).unwrap();
    let rec = mgr
        .add_download(AddDownloadRequest {
            url,
            save_dir: tmp.path().to_path_buf(),
            filename: Some("ratelimited.bin".to_string()),
            queue_id: None,
            max_connections: Some(4),
            expected_sha256: None,
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            allow_duplicate: true,
            start_immediately: true,
        })
        .unwrap();

    let mut rx = mgr.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(s) = rx.borrow().iter().find(|d| d.id == rec.id) {
            if s.status == DownloadStatus::Completed {
                break;
            }
            if s.status == DownloadStatus::Failed {
                panic!("download should recover from 429, failed with: {:?}", s.error_message);
            }
        }
        assert!(tokio::time::Instant::now() < deadline, "rate-limited download timed out");
        let _ = rx.changed().await;
    }

    assert!(
        max_seen.load(Ordering::SeqCst) >= 2,
        "test server should have seen a 2nd connection to trigger 429"
    );

    // Output must still be complete and intact.
    let bytes = std::fs::read(tmp.path().join("ratelimited.bin")).unwrap();
    assert_eq!(bytes.len(), payload.len());
    assert_eq!(bytes, *payload);

    // Host cap must be persisted as halved (4 -> 2).
    let host_limit = mgr
        .database()
        .get_host_limit("127.0.0.1")
        .unwrap()
        .expect("expected host limit to be recorded after 429");
    assert_eq!(host_limit.effective_max_connections, 2);
}

#[tokio::test]
async fn verification_checks_sha256_match_and_mismatch() {
    let payload = Arc::new(make_payload(512 * 1024));
    let (url, _max_seen) = spawn_test_server(Arc::clone(&payload), true, 0, None).await;

    let tmp = tempdir().unwrap();
    let expected_path = tmp.path().join("expected.bin");
    std::fs::write(&expected_path, &*payload).unwrap();
    let (_, expected_hex) = md_core::compute_file_sha256(&expected_path).unwrap();

    // 1. Matching SHA-256 -> ChecksumVerified
    let db = Database::open_in_memory().unwrap();
    let mgr = DownloadManager::new(db, EngineConfig::default()).unwrap();
    let ok_rec = mgr
        .add_download(AddDownloadRequest {
            url: url.clone(),
            save_dir: tmp.path().to_path_buf(),
            filename: Some("ok.bin".to_string()),
            queue_id: None,
            max_connections: Some(2),
            expected_sha256: Some(format!("sha256:{}", expected_hex.to_uppercase())),
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            allow_duplicate: true,
            start_immediately: true,
        })
        .unwrap();

    let mut rx = mgr.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(s) = rx.borrow().iter().find(|d| d.id == ok_rec.id)
            && s.status == DownloadStatus::Completed
                && s.verification_status != VerificationStatus::None
                && s.verification_status != VerificationStatus::Verifying
            {
                assert_eq!(s.verification_status, VerificationStatus::ChecksumVerified);
                assert_eq!(s.actual_sha256.as_deref(), Some(expected_hex.as_str()));
                break;
            }
        assert!(tokio::time::Instant::now() < deadline, "ok verify timed out");
        let _ = rx.changed().await;
    }

    // 2. Mismatched SHA-256 -> DownloadStatus::Failed + VerificationStatus::Failed
    let bad_rec = mgr
        .add_download(AddDownloadRequest {
            url,
            save_dir: tmp.path().to_path_buf(),
            filename: Some("bad.bin".to_string()),
            queue_id: None,
            max_connections: Some(2),
            expected_sha256: Some("0".repeat(64)),
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            allow_duplicate: true,
            start_immediately: true,
        })
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(s) = rx.borrow().iter().find(|d| d.id == bad_rec.id)
            && s.status == DownloadStatus::Failed
            && s.verification_status != VerificationStatus::None
            && s.verification_status != VerificationStatus::Verifying
        {
            assert_eq!(s.verification_status, VerificationStatus::Failed);
            assert!(s.error_message.as_deref().unwrap_or("").contains("mismatch"));
            break;
        }
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!rem.is_zero(), "bad verify timed out");
        tokio::time::timeout(rem, rx.changed())
            .await
            .expect("bad verify timed out")
            .expect("snapshot channel closed");
    }
}

#[tokio::test]
async fn loopback_api_ping_and_add_download() {
    let payload = Arc::new(make_payload(64 * 1024));
    let (dl_url, _max_seen) = spawn_test_server(Arc::clone(&payload), true, 0, None).await;

    let tmp = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let mgr = DownloadManager::new(db, EngineConfig::default()).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = listener.local_addr().unwrap();
    let router = md_core::build_router(mgr.clone(), tmp.path().to_path_buf());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::new();
    let ping_text = client
        .get(format!("http://{api_addr}/ping"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let ping: serde_json::Value = serde_json::from_str(&ping_text).unwrap();
    assert_eq!(ping["ok"], true);
    assert_eq!(ping["app"], "md-download-manager");

    let add_body = serde_json::json!({
        "url": dl_url,
        "filename": "from_ext.bin",
        "start_immediately": true
    })
    .to_string();
    let add_resp = client
        .post(format!("http://{api_addr}/add"))
        .header("content-type", "application/json")
        .body(add_body)
        .send()
        .await
        .unwrap();
    assert_eq!(add_resp.status(), reqwest::StatusCode::CREATED);
    let created_text = add_resp.text().await.unwrap();
    let created: serde_json::Value = serde_json::from_str(&created_text).unwrap();
    let id = created["id"].as_str().unwrap().to_string();

    let mut rx = mgr.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(s) = rx.borrow().iter().find(|d| d.id == id)
            && s.status == DownloadStatus::Completed {
                break;
            }
        assert!(tokio::time::Instant::now() < deadline, "api download timed out");
        let _ = rx.changed().await;
    }

    let bytes = std::fs::read(tmp.path().join("from_ext.bin")).unwrap();
    assert_eq!(bytes, *payload);
}

#[test]
fn category_detection_and_batch_range_expansion() {
    use md_core::{expand_batch_urls, Category};

    assert_eq!(Category::from_filename("archive.zip"), Category::Compressed);
    assert_eq!(Category::from_filename("track.wav"), Category::Music);
    assert_eq!(Category::from_filename("movie.mp4"), Category::Video);
    assert_eq!(Category::from_filename("ubuntu.iso"), Category::Programs);
    assert_eq!(Category::from_filename("report.pdf"), Category::Documents);
    assert_eq!(Category::from_filename("blob.bin"), Category::General);

    let expanded = expand_batch_urls(
        "https://example.com/part[01-03].zip\nhttps://example.com/single.wav\nnot-a-url",
    );
    assert_eq!(
        expanded,
        vec![
            "https://example.com/part01.zip",
            "https://example.com/part02.zip",
            "https://example.com/part03.zip",
            "https://example.com/single.wav",
        ]
    );
}

#[tokio::test]
async fn duplicate_url_detection_and_host_rules() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let mgr = DownloadManager::new(db, EngineConfig::default()).unwrap();

    // Save & retrieve a HostRule
    let rule = md_core::HostRule {
        host: "cdn.example.com".to_string(),
        max_concurrent_downloads: Some(2),
        max_connections_per_file: Some(4),
        referer: Some("https://example.com/".to_string()),
        cookie: Some("session=abc".to_string()),
        user_agent: Some("CustomUA/1.0".to_string()),
    };
    mgr.set_host_rule(&rule).unwrap();
    let loaded = mgr.get_host_rule("cdn.example.com").unwrap().unwrap();
    assert_eq!(loaded.max_connections_per_file, Some(4));
    assert_eq!(loaded.referer.as_deref(), Some("https://example.com/"));

    let first = mgr
        .add_download(AddDownloadRequest {
            url: "https://cdn.example.com/file.bin#top".to_string(),
            save_dir: dir.path().to_path_buf(),
            filename: Some("file.bin".to_string()),
            queue_id: None,
            max_connections: None,
            expected_sha256: None,
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            allow_duplicate: false,
            start_immediately: false,
        })
        .unwrap();
    assert_eq!(first.max_connections, 4);
    assert_eq!(first.referer.as_deref(), Some("https://example.com/"));

    // Same URL without fragment triggers DuplicateUrl and bumps created_at while keeping the original entry.
    let before_dup = first.created_at;
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    let dup = mgr.add_download(AddDownloadRequest {
        url: "https://cdn.example.com/file.bin".to_string(),
        save_dir: dir.path().to_path_buf(),
        filename: None,
        queue_id: None,
        max_connections: None,
        expected_sha256: None,
        referer: None,
        cookie: None,
        user_agent: None,
        mirror_urls: Vec::new(),
        allow_duplicate: false,
        start_immediately: false,
    });
    assert!(matches!(dup, Err(md_core::CoreError::DuplicateUrl { .. })));
    let after_dup = mgr
        .list_snapshots()
        .into_iter()
        .find(|s| s.id == first.id)
        .unwrap();
    assert!(after_dup.created_at > before_dup);
    assert_eq!(after_dup.filename, first.filename);

    // Explicitly allowing duplicates succeeds
    let allowed = mgr.add_download(AddDownloadRequest {
        url: "https://cdn.example.com/file.bin".to_string(),
        save_dir: dir.path().to_path_buf(),
        filename: None,
        queue_id: None,
        max_connections: None,
        expected_sha256: None,
        referer: None,
        cookie: None,
        user_agent: None,
        mirror_urls: Vec::new(),
        allow_duplicate: true,
        start_immediately: false,
    });
    assert!(allowed.is_ok());
}

#[test]
fn multi_format_checksum_verification() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hello.txt");
    std::fs::write(&path, b"hello").unwrap();

    // Known hashes for "hello":
    // MD5:   5d41402abc4b2a76b9719d911017c592
    // SHA-1: aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d
    // CRC32: 3610a686
    let segs = vec![md_core::SegmentRecord {
        id: 1,
        download_id: "d".to_string(),
        start_byte: 0,
        cursor_byte: 5,
        end_byte: Some(5),
        state: md_core::SegmentState::Completed,
    }];

    let r_md5 = md_core::verify_downloaded_file(
        &path,
        Some(5),
        Some("5d41402abc4b2a76b9719d911017c592"),
        &segs,
    )
    .unwrap();
    assert_eq!(r_md5.checksum_ok, Some(true));

    let r_sha1 = md_core::verify_downloaded_file(
        &path,
        Some(5),
        Some("sha1:aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d"),
        &segs,
    )
    .unwrap();
    assert_eq!(r_sha1.checksum_ok, Some(true));

    let r_crc = md_core::verify_downloaded_file(&path, Some(5), Some("crc32:3610a686"), &segs)
        .unwrap();
    assert_eq!(r_crc.checksum_ok, Some(true));

    let b3_expected = format!("blake3:{}", blake3::hash(b"hello").to_hex());
    let r_b3 = md_core::verify_downloaded_file(&path, Some(5), Some(&b3_expected), &segs).unwrap();
    assert_eq!(r_b3.checksum_ok, Some(true));
    let r_b3_bad = md_core::verify_downloaded_file(
        &path,
        Some(5),
        Some("blake3:0000000000000000000000000000000000000000000000000000000000000000"),
        &segs,
    )
    .unwrap();
    assert_eq!(r_b3_bad.checksum_ok, Some(false));

    let r_bad = md_core::verify_downloaded_file(&path, Some(5), Some("crc32:deadbeef"), &segs)
        .unwrap();
    assert_eq!(r_bad.checksum_ok, Some(false));
}

#[tokio::test]
async fn loopback_api_blocks_untrusted_web_origins() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let mgr = DownloadManager::new(db, EngineConfig::default()).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = md_core::build_router(mgr, dir.path().to_path_buf());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::new();
    let evil = client
        .get(format!("http://{addr}/ping"))
        .header("Origin", "https://evil.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(evil.status(), reqwest::StatusCode::FORBIDDEN);

    let ext = client
        .get(format!("http://{addr}/ping"))
        .header("Origin", "moz-extension://12345678-1234-1234-1234-1234567890ab")
        .send()
        .await
        .unwrap();
    assert_eq!(ext.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn ignored_range_reuses_probe_response_without_double_get() {
    let payload: Arc<Vec<u8>> = Arc::new((0..(256 * 1024)).map(|i| (i % 251) as u8).collect());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let get_count = Arc::new(AtomicUsize::new(0));
    let get_count_srv = Arc::clone(&get_count);
    let payload_srv = Arc::clone(&payload);

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let payload = Arc::clone(&payload_srv);
            let get_count = Arc::clone(&get_count_srv);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = socket.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("HEAD ") {
                    let _ = socket
                        .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                get_count.fetch_add(1, Ordering::SeqCst);
                // Ignore Range: bytes=0-0 and stream 200 OK without Content-Length.
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = socket.write_all(&payload).await;
            });
        }
    });

    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let mgr = DownloadManager::new(db, EngineConfig::default()).unwrap();
    let rec = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/stream.zip"),
            save_dir: dir.path().to_path_buf(),
            filename: Some("stream.zip".to_string()),
            queue_id: None,
            max_connections: Some(8),
            expected_sha256: None,
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            allow_duplicate: true,
            start_immediately: true,
        })
        .unwrap();

    let mut rx = mgr.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(s) = rx.borrow().iter().find(|s| s.id == rec.id)
            && matches!(s.status, DownloadStatus::Completed | DownloadStatus::Failed)
        {
            assert_eq!(s.status, DownloadStatus::Completed, "err: {:?}", s.error_message);
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "download timed out");
        rx.changed().await.unwrap();
    }

    assert_eq!(get_count.load(Ordering::SeqCst), 1, "should reuse 200 OK from ignored Range probe");
    let got = std::fs::read(rec.output_path()).unwrap();
    assert_eq!(got.len(), payload.len());
    assert_eq!(got.as_slice(), payload.as_slice());
}

#[tokio::test]
async fn two_conn_threshold_presplits_initial_segment() {
    let payload: Arc<Vec<u8>> = Arc::new((0..(6 * 1024 * 1024)).map(|i| (i % 251) as u8).collect());
    let (url, max_seen) = spawn_test_server(Arc::clone(&payload), true, 1, None).await;

    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let config = EngineConfig {
        default_max_connections: 4,
        min_file_size_to_split: 1024 * 1024,
        min_split_size: 512 * 1024,
        two_conn_threshold: 4 * 1024 * 1024,
        // Disable ramp-up to prove both connections started immediately from pre-split.
        ramp_eval_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    };
    let mgr = DownloadManager::new(db, config).unwrap();
    let rec = mgr
        .add_download(AddDownloadRequest {
            url,
            save_dir: dir.path().to_path_buf(),
            filename: Some("big.bin".to_string()),
            queue_id: None,
            max_connections: Some(4),
            expected_sha256: None,
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            allow_duplicate: true,
            start_immediately: true,
        })
        .unwrap();

    let mut rx = mgr.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(s) = rx.borrow().iter().find(|s| s.id == rec.id)
            && matches!(s.status, DownloadStatus::Completed | DownloadStatus::Failed)
        {
            assert_eq!(s.status, DownloadStatus::Completed, "err: {:?}", s.error_message);
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "download timed out");
        rx.changed().await.unwrap();
    }

    assert!(
        max_seen.load(Ordering::SeqCst) >= 2,
        "expected >= 2 concurrent connections from two_conn_threshold pre-split, got {}",
        max_seen.load(Ordering::SeqCst)
    );
    let got = std::fs::read(rec.output_path()).unwrap();
    assert_eq!(got.len(), payload.len());
    assert_eq!(got.as_slice(), payload.as_slice());
}

#[tokio::test]
async fn cleanup_orphaned_partials_skips_active_and_unrelated_files() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let mgr = DownloadManager::new(db, EngineConfig::default()).unwrap();

    let rec = mgr
        .add_download(AddDownloadRequest {
            url: "https://example.com/keep.bin".to_string(),
            save_dir: dir.path().to_path_buf(),
            filename: Some("keep.bin".to_string()),
            queue_id: None,
            max_connections: Some(1),
            expected_sha256: None,
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            allow_duplicate: true,
            start_immediately: false,
        })
        .unwrap();

    std::fs::create_dir_all(&rec.save_dir).unwrap();
    let kept_part = rec.part_path();
    let orphan_part = dir.path().join("abandoned.zip.mdpart");
    let orphan_hls = dir.path().join("abandoned.mp4.resume");
    let user_resume = dir.path().join("my_cv.resume");
    let final_file = dir.path().join("keep.zip");
    for p in [&kept_part, &orphan_part, &orphan_hls, &user_resume, &final_file] {
        std::fs::write(p, b"data").unwrap();
    }

    let removed = mgr
        .cleanup_orphaned_partials(dir.path(), Duration::from_secs(0))
        .unwrap();
    assert_eq!(removed, 2);
    assert!(kept_part.exists(), "queued download partial must be preserved");
    assert!(user_resume.exists(), "unrelated .resume file must be preserved");
    assert!(final_file.exists(), "normal file must be preserved");
    assert!(!orphan_part.exists());
    assert!(!orphan_hls.exists());
}

#[tokio::test]
async fn remove_active_download_deletes_partial_after_worker_exits() {
    let payload: Arc<Vec<u8>> = Arc::new((0..(4 * 1024 * 1024)).map(|i| (i % 251) as u8).collect());
    let (url, _) = spawn_test_server(Arc::clone(&payload), true, 15, None).await;

    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let mgr = DownloadManager::new(db, EngineConfig::default()).unwrap();
    let rec = mgr
        .add_download(AddDownloadRequest {
            url,
            save_dir: dir.path().to_path_buf(),
            filename: Some("cancel_me.bin".to_string()),
            queue_id: None,
            max_connections: Some(2),
            expected_sha256: None,
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            allow_duplicate: true,
            start_immediately: true,
        })
        .unwrap();

    // Wait briefly until the partial file exists on disk.
    let part = rec.part_path();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !part.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(part.exists(), "expected partial file to be created while downloading");

    mgr.remove_download(&rec.id, true).unwrap();

    let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while mgr.active_count() > 0 && tokio::time::Instant::now() < exit_deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(mgr.active_count(), 0);
    assert!(!part.exists(), "partial file should be removed after worker exits");
    assert!(!rec.output_path().exists());
}

#[tokio::test]
async fn loopback_api_rejects_escape_save_dir() {
    let dir = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let mgr = DownloadManager::new(db, EngineConfig::default()).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = md_core::build_router(mgr, dir.path().to_path_buf());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::new();
    let traversal = client
        .post(format!("http://{addr}/add"))
        .header("Content-Type", "application/json")
        .body(
            serde_json::json!({
                "url": "https://example.com/a.bin",
                "save_dir": "../escape",
                "start_immediately": false
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(traversal.status(), reqwest::StatusCode::BAD_REQUEST);

    let abs_outside = client
        .post(format!("http://{addr}/add"))
        .header("Content-Type", "application/json")
        .body(
            serde_json::json!({
                "url": "https://example.com/a.bin",
                "save_dir": outside.path().to_string_lossy(),
                "start_immediately": false
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(abs_outside.status(), reqwest::StatusCode::BAD_REQUEST);
}
