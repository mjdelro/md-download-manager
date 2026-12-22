use std::sync::Arc;
use std::time::Duration;

use md_core::{
    AddDownloadRequest, Database, DownloadManager, DownloadStatus, EngineConfig, RedownloadMode,
};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

async fn spawn_fast_server(payload: Arc<Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let data = Arc::clone(&payload);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = socket.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let is_head = req.starts_with("HEAD ");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                if !is_head {
                    for chunk in data.chunks(32 * 1024) {
                        if socket.write_all(chunk).await.is_err() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
            });
        }
    });
    format!("http://127.0.0.1:{}/item.bin", addr.port())
}

/// Deterministic randomized interleaving test exercising concurrent
/// add / pause / resume / redownload / remove / scheduler ticks.
#[tokio::test]
async fn state_machine_random_ops_maintain_invariants() {
    let payload = Arc::new(vec![0xABu8; 192 * 1024]);
    let url = spawn_fast_server(Arc::clone(&payload)).await;
    let tmp = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let mgr = DownloadManager::new(
        db,
        EngineConfig {
            default_max_connections: 2,
            min_file_size_to_split: 64 * 1024,
            min_split_size: 32 * 1024,
            snapshot_interval: Duration::from_millis(20),
            ..Default::default()
        },
    )
    .unwrap();

    let mut rng = XorShift(0xCAFE_BABE_1234_5678);
    let mut ids: Vec<String> = Vec::new();

    for step in 0..160 {
        let op = rng.next() % 10;
        if ids.is_empty() || op < 2 {
            let rec = mgr
                .add_download(AddDownloadRequest {
                    url: format!("{url}?seq={step}"),
                    save_dir: tmp.path().to_path_buf(),
                    filename: Some(format!("fuzz_{step}.bin")),
                    queue_id: None,
                    max_connections: Some(2),
                    expected_sha256: None,
                    referer: None,
                    cookie: None,
                    user_agent: None,
                    mirror_urls: Vec::new(),
                    allow_duplicate: true,
                    start_immediately: rng.next().is_multiple_of(2),
                })
                .unwrap();
            ids.push(rec.id);
        } else {
            let idx = (rng.next() as usize) % ids.len();
            let id = ids[idx].clone();
            match op {
                2 | 3 => {
                    let _ = mgr.pause_download(&id);
                }
                4 | 5 => {
                    let _ = mgr.resume_download(&id);
                }
                6 => {
                    let mode = if rng.next().is_multiple_of(2) {
                        RedownloadMode::Overwrite
                    } else {
                        RedownloadMode::Rename
                    };
                    let _ = mgr.redownload_with_mode(&id, mode);
                }
                7 => {
                    let _ = mgr.tick_scheduler();
                }
                8 if mgr.remove_download(&id, true).is_ok() => {
                    ids.swap_remove(idx);
                }
                _ => {}
            }
        }

        if step % 15 == 0 {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    // Wait briefly for in-flight tasks to settle cleanly.
    tokio::time::sleep(Duration::from_millis(250)).await;

    let snaps = mgr.list_snapshots();
    let db_rows = mgr.database().list_downloads().unwrap();
    let snap_ids: std::collections::HashSet<&str> = snaps.iter().map(|s| s.id.as_str()).collect();
    let db_ids: std::collections::HashSet<&str> = db_rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(snap_ids, db_ids, "snapshot IDs must match persisted DB IDs exactly");

    for s in &snaps {
        if s.status == DownloadStatus::Completed
            && let Some(total) = s.total_bytes
        {
            assert_eq!(s.downloaded_bytes, total, "completed download bytes mismatch");
        }
    }

    mgr.shutdown(Duration::from_secs(3));
    assert_eq!(mgr.active_count(), 0, "all tasks must exit cleanly on shutdown");
}
