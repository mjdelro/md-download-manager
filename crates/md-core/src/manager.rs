use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Datelike, Local, Utc};
use reqwest::Client;
use tokio::sync::watch;
use tracing::{debug, warn};
use url::Url;
use uuid::Uuid;

use crate::category::Category;
use crate::db::{Database, DEFAULT_QUEUE_ID};
use crate::engine::{infer_filename, resolve_unique_filename};
use crate::error::{CoreError, Result};
use crate::dash::{is_dash_url, run_dash_download};
use crate::hls::{is_hls_url, run_hls_download};
use crate::models::{
    DownloadRecord, DownloadSnapshot, DownloadStatus, EngineConfig, HostRule, QueueRecord,
    ScheduleRule, VerificationStatus,
};
use crate::speed::SpeedLimiter;
use crate::verify::{apply_verification_report, normalize_sha256, verify_downloaded_file};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedownloadMode {
    Overwrite,
    Rename,
}

#[derive(Debug, Clone)]
pub struct AddDownloadRequest {
    pub url: String,
    pub save_dir: PathBuf,
    pub filename: Option<String>,
    pub queue_id: Option<String>,
    pub max_connections: Option<u32>,
    pub expected_sha256: Option<String>,
    pub referer: Option<String>,
    pub cookie: Option<String>,
    pub user_agent: Option<String>,
    pub mirror_urls: Vec<String>,
    pub allow_duplicate: bool,
    pub start_immediately: bool,
}

/// Normalize a URL for duplicate comparison (trims whitespace and removes `#fragment`).
pub fn normalize_url_for_dedup(raw: &str) -> String {
    let trimmed = raw.trim();
    match Url::parse(trimmed) {
        Ok(mut u) => {
            u.set_fragment(None);
            u.to_string()
        }
        Err(_) => trimmed.split('#').next().unwrap_or(trimmed).to_string(),
    }
}

fn build_http_client(config: &EngineConfig) -> Result<Client> {
    let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        // Block silent HTTPS -> HTTP downgrade redirects.
        if let Some(prev) = attempt.previous().last()
            && prev.scheme() == "https" && attempt.url().scheme() == "http" {
                return attempt.error("blocked insecure https -> http redirect downgrade");
            }
        attempt.follow()
    });

    let mut builder = Client::builder()
        .user_agent(&config.user_agent)
        .redirect(redirect_policy)
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(15))
        .http2_adaptive_window(true)
        .http2_initial_stream_window_size(2 * 1024 * 1024)
        .http2_initial_connection_window_size(8 * 1024 * 1024)
        .pool_max_idle_per_host(32);

    if let Some(ref proxy_url) = config.proxy_url {
        let trimmed = proxy_url.trim();
        if !trimmed.is_empty() {
            let mut proxy = reqwest::Proxy::all(trimmed)?;
            if let Some(ref bypass) = config.proxy_bypass
                && !bypass.trim().is_empty() {
                    proxy = proxy.no_proxy(reqwest::NoProxy::from_string(bypass));
                }
            builder = builder.proxy(proxy);
        }
    }

    Ok(builder.build()?)
}

#[derive(Clone)]
pub struct DownloadManager {
    db: Database,
    client: Client,
    config: EngineConfig,
    limiter: SpeedLimiter,
    auto_retry_secs: Arc<std::sync::atomic::AtomicU64>,
    active_cancels: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    // Redownloads/deletes requested while a task was still running; applied once it exits.
    // Lock order: `active_cancels` before `pending_redownloads` before `pending_deletes`.
    pending_redownloads: Arc<Mutex<HashMap<String, RedownloadMode>>>,
    pending_deletes: Arc<Mutex<HashMap<String, DownloadRecord>>>,
    pending_refreshes: Arc<Mutex<HashMap<String, (String, String)>>>,
    pending_resumes: Arc<Mutex<std::collections::HashSet<String>>>,
    snapshots_tx: watch::Sender<Vec<DownloadSnapshot>>,
    snapshots_arc_tx: watch::Sender<Vec<Arc<DownloadSnapshot>>>,
    snapshots_map: Arc<Mutex<HashMap<String, Arc<DownloadSnapshot>>>>,
    queues_cache: Arc<Mutex<Vec<QueueRecord>>>,
    category_extensions: Arc<Mutex<HashMap<Category, Vec<String>>>>,
}

impl DownloadManager {
    pub fn new(db: Database, config: EngineConfig) -> Result<Self> {
        let mut effective_config = config;
        if effective_config.proxy_url.is_none()
            && let Ok(Some(p)) = db.get_setting("proxy_url")
            && !p.trim().is_empty()
        {
            effective_config.proxy_url = Some(p);
        }
        if effective_config.proxy_bypass.is_none()
            && let Ok(Some(b)) = db.get_setting("proxy_bypass")
            && !b.trim().is_empty()
        {
            effective_config.proxy_bypass = Some(b);
        }
        let client = build_http_client(&effective_config)?;

        db.recover_interrupted()?;

        let initial_speed_limit = db
            .get_setting("speed_limit_bps")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let initial_auto_retry = db
            .get_setting("auto_retry_secs")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        let initial_queues = db.list_queues()?;
        let initial_cat_exts = db.load_category_extensions().unwrap_or_default();
        let mut all_segments = db.load_all_segments().unwrap_or_default();
        let initial_snapshots: Vec<DownloadSnapshot> = db
            .list_downloads()?
            .into_iter()
            .map(|r| {
                let segs = all_segments.remove(&r.id).unwrap_or_default();
                record_to_snapshot_with_segments(r, segs)
            })
            .collect();

        let initial_arc_snapshots: Vec<Arc<DownloadSnapshot>> = initial_snapshots
            .iter()
            .cloned()
            .map(Arc::new)
            .collect();
        let map: HashMap<String, Arc<DownloadSnapshot>> = initial_arc_snapshots
            .iter()
            .map(|s| (s.id.clone(), Arc::clone(s)))
            .collect();

        let (snapshots_tx, _) = watch::channel(initial_snapshots);
        let (snapshots_arc_tx, _) = watch::channel(initial_arc_snapshots);

        Ok(Self {
            db,
            client,
            config: effective_config,
            limiter: SpeedLimiter::new(initial_speed_limit),
            auto_retry_secs: Arc::new(std::sync::atomic::AtomicU64::new(initial_auto_retry)),
            active_cancels: Arc::new(Mutex::new(HashMap::new())),
            pending_redownloads: Arc::new(Mutex::new(HashMap::new())),
            pending_deletes: Arc::new(Mutex::new(HashMap::new())),
            pending_refreshes: Arc::new(Mutex::new(HashMap::new())),
            pending_resumes: Arc::new(Mutex::new(std::collections::HashSet::new())),
            snapshots_tx,
            snapshots_arc_tx,
            snapshots_map: Arc::new(Mutex::new(map)),
            queues_cache: Arc::new(Mutex::new(initial_queues)),
            category_extensions: Arc::new(Mutex::new(initial_cat_exts)),
        })
    }

    pub fn get_category_extensions(&self, category: Category) -> Vec<String> {
        let guard = self.category_extensions.lock().expect("cat_exts mutex poisoned");
        let mut list = if let Some(saved) = guard.get(&category) {
            saved.clone()
        } else {
            category
                .default_extensions()
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        };
        list.sort_by_key(|a| a.to_ascii_lowercase());
        list
    }

    pub fn set_category_extensions(&self, category: Category, exts: Vec<String>) -> Result<()> {
        let mut normalized = Vec::new();
        for raw in exts {
            if let Some(ext) = Category::normalize_extension(&raw)
                && !normalized.contains(&ext) {
                    normalized.push(ext);
                }
        }
        normalized.sort_by_key(|a| a.to_ascii_lowercase());
        self.db.save_category_extensions(category, &normalized)?;
        self.category_extensions
            .lock()
            .expect("cat_exts mutex poisoned")
            .insert(category, normalized);
        Ok(())
    }

    pub fn categorize_filename(&self, filename: &str) -> Category {
        let guard = self.category_extensions.lock().expect("cat_exts mutex poisoned");
        Category::from_filename_with_map(filename, &guard)
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        self.db.get_setting(key)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.db.set_setting(key, value)
    }

    pub fn load_all_settings(&self) -> Result<HashMap<String, String>> {
        self.db.load_all_settings()
    }

    pub fn set_speed_limit_bps(&self, limit_bps: Option<u64>) {
        let v = limit_bps.unwrap_or(0);
        self.limiter.set_limit_bps(v);
        let _ = self.db.set_setting("speed_limit_bps", &v.to_string());
    }

    pub fn speed_limit_bps(&self) -> Option<u64> {
        let v = self.limiter.limit_bps();
        if v == 0 { None } else { Some(v) }
    }

    pub fn set_auto_retry_secs(&self, secs: Option<u64>) {
        let v = secs.unwrap_or(0);
        self.auto_retry_secs.store(v, Ordering::Relaxed);
        let _ = self.db.set_setting("auto_retry_secs", &v.to_string());
    }

    pub fn auto_retry_secs(&self) -> Option<u64> {
        let v = self.auto_retry_secs.load(Ordering::Relaxed);
        if v == 0 { None } else { Some(v) }
    }

    pub fn subscribe(&self) -> watch::Receiver<Vec<DownloadSnapshot>> {
        self.snapshots_tx.subscribe()
    }

    /// Zero-copy subscription yielding `Arc<DownloadSnapshot>` entries.
    pub fn subscribe_arc(&self) -> watch::Receiver<Vec<Arc<DownloadSnapshot>>> {
        self.snapshots_arc_tx.subscribe()
    }

    pub fn database(&self) -> &Database {
        &self.db
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    pub fn set_host_rule(&self, rule: &HostRule) -> Result<()> {
        self.db.upsert_host_rule(rule)
    }

    pub fn get_host_rule(&self, host: &str) -> Result<Option<HostRule>> {
        self.db.get_host_rule(host)
    }

    pub fn list_host_rules(&self) -> Result<Vec<HostRule>> {
        self.db.list_host_rules()
    }

    pub fn delete_host_rule(&self, host: &str) -> Result<()> {
        self.db.delete_host_rule(host)
    }

    pub fn list_host_limits(&self) -> Result<Vec<crate::models::HostLimit>> {
        self.db.list_host_limits()
    }

    pub fn clear_host_limit(&self, host: &str) -> Result<usize> {
        self.db.clear_host_limit(host)
    }

    pub fn clear_all_host_limits(&self) -> Result<usize> {
        self.db.clear_all_host_limits()
    }

    pub fn find_duplicate_url(&self, url: &str) -> Option<String> {
        let trimmed = url.trim();
        let target = normalize_url_for_dedup(trimmed);
        let map = self.snapshots_map.lock().expect("snapshots mutex poisoned");
        map.values()
            .find(|s| {
                s.url == trimmed
                    || (s.url.trim() == target && !s.url.contains('#'))
                    || normalize_url_for_dedup(&s.url) == target
            })
            .map(|s| s.id.clone())
    }

    pub fn add_download(&self, req: AddDownloadRequest) -> Result<DownloadRecord> {
        let parsed = Url::parse(&req.url)?;
        if !req.allow_duplicate
            && let Some(existing_id) = self.find_duplicate_url(&req.url)
        {
            let now = Utc::now();
            self.db.touch_download_created_at(&existing_id, now)?;
            if let Some(snap) = self
                .snapshots_map
                .lock()
                .expect("snapshots mutex poisoned")
                .get_mut(&existing_id)
            {
                let mut updated = (**snap).clone();
                updated.created_at = now;
                *snap = Arc::new(updated);
            }
            return Err(CoreError::DuplicateUrl { existing_id });
        }
        let host = parsed.host_str().unwrap_or("unknown").to_lowercase();
        let queue_id = req
            .queue_id
            .unwrap_or_else(|| DEFAULT_QUEUE_ID.to_string());
        if self.db.get_queue(&queue_id)?.is_none() {
            return Err(CoreError::QueueNotFound(queue_id));
        }

        let host_rule = self.db.get_host_rule(&host).ok().flatten();
        let raw_filename = req
            .filename
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| infer_filename(&req.url, None));
        let category = self.categorize_filename(&raw_filename);
        let save_dir = category.save_dir_for(&req.save_dir);
        let reserved: std::collections::HashSet<String> = self
            .snapshots_map
            .lock()
            .expect("snapshots mutex poisoned")
            .values()
            .filter(|s| s.save_dir == save_dir && s.status != DownloadStatus::Completed)
            .map(|s| s.filename.to_ascii_lowercase())
            .collect();
        let filename =
            crate::engine::resolve_unique_filename_with_reserved(&save_dir, &raw_filename, &reserved);

        let now = Utc::now();
        let record = DownloadRecord {
            id: Uuid::new_v4().to_string(),
            url: req.url,
            host,
            filename,
            save_dir,
            category,
            queue_id,
            status: DownloadStatus::Queued,
            total_bytes: None,
            downloaded_bytes: 0,
            supports_range: false,
            etag: None,
            last_modified: None,
            max_connections: req
                .max_connections
                .or_else(|| host_rule.as_ref().and_then(|r| r.max_connections_per_file))
                .unwrap_or(self.config.default_max_connections)
                .max(1),
            speed_limit_bps: None,
            expected_sha256: req
                .expected_sha256
                .map(|s| normalize_sha256(&s))
                .filter(|s| !s.is_empty()),
            actual_sha256: None,
            verification_status: VerificationStatus::None,
            referer: req
                .referer
                .filter(|s| !s.trim().is_empty())
                .or_else(|| host_rule.as_ref().and_then(|r| r.referer.clone())),
            cookie: req
                .cookie
                .filter(|s| !s.trim().is_empty())
                .or_else(|| host_rule.as_ref().and_then(|r| r.cookie.clone())),
            user_agent: req
                .user_agent
                .filter(|s| !s.trim().is_empty())
                .or_else(|| host_rule.as_ref().and_then(|r| r.user_agent.clone())),
            mirror_urls: req
                .mirror_urls
                .into_iter()
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .collect(),
            error_message: None,
            created_at: now,
            updated_at: now,
        };

        self.db.insert_download(&record)?;
        self.publish_snapshot(record_to_snapshot(&self.db, record.clone()));

        if req.start_immediately {
            self.start_download(&record.id)?;
        }
        Ok(record)
    }

    pub fn start_download(&self, id: &str) -> Result<()> {
        let mut record = self
            .db
            .get_download(id)?
            .ok_or_else(|| CoreError::NotFound(id.to_string()))?;

        if record.status == DownloadStatus::Completed {
            return Ok(());
        }

        let (cancel_tx, cancel_rx) = watch::channel(false);
        {
            let mut active = self.active_cancels.lock().expect("active mutex poisoned");
            if active.contains_key(id) {
                return Ok(());
            }
            active.insert(id.to_string(), cancel_tx);
        }

        let existing_segments = match self.db.load_segments(id) {
            Ok(segs) => segs,
            Err(e) => {
                self.active_cancels
                    .lock()
                    .expect("active mutex poisoned")
                    .remove(id);
                return Err(e);
            }
        };
        let host_cap = match self.db.get_host_limit(&record.host) {
            Ok(limit) => limit
                .map(|l| l.effective_max_connections)
                .unwrap_or(record.max_connections),
            Err(e) => {
                self.active_cancels
                    .lock()
                    .expect("active mutex poisoned")
                    .remove(id);
                return Err(e);
            }
        };

        // Persist 'probing' in SQLite so `checkpoint_progress_and_segments` actually writes rows.
        record.status = DownloadStatus::Probing;
        let _ = self.db.update_download(&record);
        self.publish_snapshot(record_to_snapshot(&self.db, record.clone()));

        let manager = self.clone();
        let dl_id = id.to_string();
        let client = self.client.clone();
        let config = self.config.clone();
        let limiter = self.limiter.clone();

        tokio::spawn(async move {
            let mgr_for_snap = manager.clone();

            if is_hls_url(&record.url) || is_dash_url(&record.url) {
                let kind = if is_hls_url(&record.url) { "HLS" } else { "DASH" };
                let res = if is_hls_url(&record.url) {
                    run_hls_download(client, record, limiter, cancel_rx, move |snap| {
                        mgr_for_snap.publish_existing_snapshot(snap);
                    })
                    .await
                } else {
                    run_dash_download(client, record, limiter, cancel_rx, move |snap| {
                        mgr_for_snap.publish_existing_snapshot(snap);
                    })
                    .await
                };
                let updated = match res {
                    Ok(u) => u,
                    Err((err, u)) => {
                        if !matches!(err, CoreError::Paused) {
                            warn!("{kind} download {dl_id} ended with error: {err}");
                        }
                        u
                    }
                };
                let _ = manager.db.update_download(&updated);
                manager.publish_existing_snapshot(record_to_snapshot(&manager.db, updated));
                manager.finish_task(&dl_id);
                let _ = manager.tick_scheduler();
                return;
            }

            let mgr_for_ckpt = manager.clone();
            let mgr_for_probe = manager.clone();
            let ckpt_id = record.id.clone();
            let ckpt_in_flight = Arc::new(AtomicBool::new(false));
            let reserved_filenames: std::collections::HashSet<String> = manager
                .snapshots_map
                .lock()
                .expect("snapshots mutex poisoned")
                .values()
                .filter(|s| {
                    s.id != record.id
                        && s.save_dir == record.save_dir
                        && s.status != DownloadStatus::Completed
                })
                .map(|s| s.filename.to_ascii_lowercase())
                .collect();
            let result = crate::engine::run_download_with_hooks(
                client,
                record,
                existing_segments,
                config.clone(),
                host_cap,
                limiter,
                cancel_rx,
                reserved_filenames,
                move |snap| {
                    mgr_for_snap.publish_existing_snapshot(snap);
                },
                move |dl_bytes, segs| {
                    // Prevent overlapping checkpoints from committing out of order under slow disk I/O.
                    if ckpt_in_flight.swap(true, Ordering::AcqRel) {
                        return;
                    }
                    let db = mgr_for_ckpt.db.clone();
                    let id = ckpt_id.clone();
                    let flag = Arc::clone(&ckpt_in_flight);
                    drop(tokio::task::spawn_blocking(move || {
                        let _ = db.checkpoint_progress_and_segments(
                            &id,
                            dl_bytes,
                            DownloadStatus::Downloading,
                            &segs,
                        );
                        flag.store(false, Ordering::Release);
                    }));
                },
                move |probed_rec| {
                    let mut saved = probed_rec.clone();
                    saved.status = DownloadStatus::Downloading;
                    let _ = mgr_for_probe.db.update_download(&saved);
                },
            )
            .await;

            match result {
                Ok(out) => {
                    if out.rate_limited_count > 0 {
                        let _ = manager.db.record_host_backoff(
                            &out.record.host,
                            host_cap,
                            config.host_limit_ttl,
                        );
                    }
                    let _ = manager.db.update_download(&out.record);
                    let _ = manager.db.replace_segments(&out.record.id, &out.segments);
                    manager.publish_existing_snapshot(record_to_snapshot(&manager.db, out.record));
                }
                Err((err, updated, segments)) => {
                    if matches!(err, CoreError::RateLimited { .. }) {
                        let _ = manager.db.record_host_backoff(
                            &updated.host,
                            host_cap,
                            config.host_limit_ttl,
                        );
                    }
                    if !matches!(err, CoreError::Paused) {
                        warn!("download {dl_id} ended with error: {err}");
                    }
                    let _ = manager.db.update_download(&updated);
                    let _ = manager.db.replace_segments(&updated.id, &segments);
                    manager.publish_existing_snapshot(record_to_snapshot(&manager.db, updated));
                }
            }

            manager.finish_task(&dl_id);
            // Wake scheduler immediately to start next queued item.
            let _ = manager.tick_scheduler();
        });

        Ok(())
    }

    /// Unregister a task after its final state is persisted, then apply any deferred delete or redownload.
    fn finish_task(&self, id: &str) {
        let (pending_redownload, pending_delete, pending_refresh, pending_resume) = {
            let mut active = self.active_cancels.lock().expect("active mutex poisoned");
            active.remove(id);
            let redl = self
                .pending_redownloads
                .lock()
                .expect("pending mutex poisoned")
                .remove(id);
            let del = self
                .pending_deletes
                .lock()
                .expect("pending_deletes mutex poisoned")
                .remove(id);
            let refr = self
                .pending_refreshes
                .lock()
                .expect("pending_refreshes mutex poisoned")
                .remove(id);
            let resm = self
                .pending_resumes
                .lock()
                .expect("pending_resumes mutex poisoned")
                .remove(id);
            (redl, del, refr, resm)
        };
        if let Some(rec) = pending_delete {
            remove_download_files(&rec);
            return;
        }
        if let Some((new_url, host)) = pending_refresh
            && let Err(err) = self.apply_refresh_url(id, &new_url, &host)
        {
            warn!("deferred refresh_url {id} failed: {err}");
            return;
        }
        if let Some(mode) = pending_redownload {
            if let Err(err) = self.redownload_with_mode(id, mode) {
                warn!("deferred redownload {id} failed: {err}");
            }
            return;
        }
        if pending_resume
            && let Err(err) = self.start_download(id)
        {
            warn!("deferred resume {id} failed: {err}");
        }
    }

    pub fn active_count(&self) -> usize {
        self.active_cancels
            .lock()
            .expect("active mutex poisoned")
            .len()
    }

    /// Cancel all active downloads and wait briefly for tasks to flush and checkpoint.
    /// Call from the UI/main thread during exit, not from inside a Tokio worker thread.
    pub fn shutdown(&self, timeout: Duration) {
        {
            let active = self.active_cancels.lock().expect("active mutex poisoned");
            self.pending_redownloads
                .lock()
                .expect("pending mutex poisoned")
                .clear();
            for tx in active.values() {
                let _ = tx.send(true);
            }
        }
        let deadline = std::time::Instant::now() + timeout;
        while self.active_count() > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn pause_download(&self, id: &str) -> Result<()> {
        let sender = {
            let active = self.active_cancels.lock().expect("active mutex poisoned");
            active.get(id).cloned()
        };
        if let Some(tx) = sender {
            let _ = tx.send(true);
            return Ok(());
        }

        if let Some(mut record) = self.db.get_download(id)?
            && matches!(
                record.status,
                DownloadStatus::Queued | DownloadStatus::Probing | DownloadStatus::Downloading
            )
        {
            record.status = DownloadStatus::Paused;
            self.db.update_download(&record)?;
            self.publish_snapshot(record_to_snapshot(&self.db, record));
        }
        Ok(())
    }

    pub fn resume_download(&self, id: &str) -> Result<()> {
        {
            let active = self.active_cancels.lock().expect("active mutex poisoned");
            if active.contains_key(id) {
                self.pending_resumes
                    .lock()
                    .expect("pending_resumes mutex poisoned")
                    .insert(id.to_string());
                return Ok(());
            }
        }
        if let Some(mut record) = self.db.get_download(id)? {
            if record.status == DownloadStatus::Paused || record.status == DownloadStatus::Failed {
                record.status = DownloadStatus::Queued;
                record.error_message = None;
                self.db.update_download(&record)?;
                self.publish_snapshot(record_to_snapshot(&self.db, record));
            }
            self.start_download(id)?;
        }
        Ok(())
    }

    pub fn pause_all(&self) -> Result<()> {
        for mut dl in self.db.list_downloads()? {
            if !matches!(
                dl.status,
                DownloadStatus::Queued | DownloadStatus::Probing | DownloadStatus::Downloading
            ) {
                continue;
            }
            let sender = self
                .active_cancels
                .lock()
                .expect("active mutex poisoned")
                .get(&dl.id)
                .cloned();
            if let Some(tx) = sender {
                let _ = tx.send(true);
            } else {
                dl.status = DownloadStatus::Paused;
                let _ = self.db.update_download(&dl);
                self.publish_snapshot(record_to_snapshot(&self.db, dl));
            }
        }
        Ok(())
    }

    pub fn resume_all(&self) -> Result<()> {
        for mut dl in self.db.list_downloads()? {
            if dl.status == DownloadStatus::Paused {
                dl.status = DownloadStatus::Queued;
                dl.error_message = None;
                let _ = self.db.update_download(&dl);
                self.publish_snapshot(record_to_snapshot(&self.db, dl));
            }
        }
        self.tick_scheduler()
    }

    /// Re-run integrity verification (file size, segment contiguity, SHA-256) in the background.
    pub fn verify_download(&self, id: &str) -> Result<()> {
        let mut record = self
            .db
            .get_download(id)?
            .ok_or_else(|| CoreError::NotFound(id.to_string()))?;

        record.verification_status = VerificationStatus::Verifying;
        record.error_message = None;
        self.db.update_download(&record)?;
        self.publish_snapshot(record_to_snapshot(&self.db, record.clone()));

        let segments = self.db.load_segments(id)?;
        let mgr = self.clone();

        tokio::spawn(async move {
            let path = record.output_path();
            let expected_total = record.total_bytes;
            let expected_sha = record.expected_sha256.clone();
            let res = tokio::task::spawn_blocking(move || {
                verify_downloaded_file(&path, expected_total, expected_sha.as_deref(), &segments)
            })
            .await;

            apply_verification_report(&mut record, res);

            let _ = mgr.db.update_download(&record);
            mgr.publish_snapshot(record_to_snapshot(&mgr.db, record));
        });

        Ok(())
    }

    pub fn remove_download(&self, id: &str, delete_file: bool) -> Result<()> {
        let record = self.db.get_download(id)?;
        let deferred_delete = {
            let active = self.active_cancels.lock().expect("active mutex poisoned");
            self.pending_redownloads
                .lock()
                .expect("pending mutex poisoned")
                .remove(id);
            if let Some(tx) = active.get(id) {
                if delete_file
                    && let Some(ref r) = record
                {
                    self.pending_deletes
                        .lock()
                        .expect("pending_deletes mutex poisoned")
                        .insert(id.to_string(), r.clone());
                }
                let _ = tx.send(true);
                true
            } else {
                false
            }
        };
        self.db.delete_download(id)?;
        if delete_file
            && !deferred_delete
            && let Some(ref r) = record
        {
            remove_download_files(r);
        }
        {
            let mut map = self.snapshots_map.lock().expect("snapshots mutex poisoned");
            map.remove(id);
            self.broadcast_map(&map);
        }
        Ok(())
    }

    /// Remove orphaned partial/resume sidecar files older than `max_age` under `root_dir`
    /// and its immediate subdirectories, skipping anything referenced by a non-completed download.
    pub fn cleanup_orphaned_partials(
        &self,
        root_dir: &std::path::Path,
        max_age: Duration,
    ) -> Result<usize> {
        let mut keep = std::collections::HashSet::new();
        for dl in self.db.list_downloads()? {
            if dl.status != DownloadStatus::Completed {
                for p in download_partial_paths(&dl) {
                    keep.insert(p);
                }
            }
        }
        for dl in self
            .pending_deletes
            .lock()
            .expect("pending_deletes mutex poisoned")
            .values()
        {
            for p in download_partial_paths(dl) {
                keep.insert(p);
            }
        }

        let mut dirs = vec![root_dir.to_path_buf()];
        if let Ok(entries) = std::fs::read_dir(root_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    dirs.push(p);
                }
            }
        }

        let now = std::time::SystemTime::now();
        let mut removed = 0usize;
        for dir in dirs {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() || keep.contains(&path) {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !is_partial_sidecar_name(name) {
                    continue;
                }
                let is_stale = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|mtime| now.duration_since(mtime).ok())
                    .is_some_and(|age| age >= max_age);
                if is_stale && std::fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    /// Remove all completed downloads from history WITHOUT deleting any files on disk.
    pub fn clear_completed(&self) -> Result<usize> {
        let removed = self.db.delete_completed_records()?;
        {
            let mut map = self.snapshots_map.lock().expect("snapshots mutex poisoned");
            map.retain(|_, s| s.status != DownloadStatus::Completed);
            self.broadcast_map(&map);
        }
        Ok(removed)
    }

    /// Remove completed downloads in a single category from history WITHOUT deleting any files on disk.
    pub fn clear_completed_in_category(&self, category: Category) -> Result<usize> {
        let removed = self.db.delete_completed_records_in_category(category)?;
        {
            let mut map = self.snapshots_map.lock().expect("snapshots mutex poisoned");
            map.retain(|_, s| !(s.status == DownloadStatus::Completed && s.category == category));
            self.broadcast_map(&map);
        }
        Ok(removed)
    }

    /// Delete all download records in a category, optionally removing their files on disk.
    pub fn delete_category(&self, category: Category, delete_files: bool) -> Result<usize> {
        let targets: Vec<DownloadRecord> = self
            .db
            .list_downloads()?
            .into_iter()
            .filter(|d| d.category == category)
            .collect();
        let count = targets.len();
        for dl in targets {
            let _ = self.remove_download(&dl.id, delete_files);
        }
        Ok(count)
    }

    /// Update an expired/signed URL while preserving existing segments and partial file on disk.
    pub fn refresh_url(&self, id: &str, new_url: &str) -> Result<()> {
        let trimmed = new_url.trim().to_string();
        let parsed = Url::parse(&trimmed)?;
        let host = parsed.host_str().unwrap_or("unknown").to_lowercase();
        let deferred = {
            let active = self.active_cancels.lock().expect("active mutex poisoned");
            if let Some(tx) = active.get(id) {
                self.pending_refreshes
                    .lock()
                    .expect("pending_refreshes mutex poisoned")
                    .insert(id.to_string(), (trimmed.clone(), host.clone()));
                let _ = tx.send(true);
                true
            } else {
                false
            }
        };
        if deferred {
            return Ok(());
        }
        self.apply_refresh_url(id, &trimmed, &host)
    }

    fn apply_refresh_url(&self, id: &str, new_url: &str, host: &str) -> Result<()> {
        let mut record = self
            .db
            .get_download(id)?
            .ok_or_else(|| CoreError::NotFound(id.to_string()))?;
        record.url = new_url.to_string();
        record.host = host.to_string();
        record.error_message = None;
        record.status = DownloadStatus::Queued;
        self.db.update_download(&record)?;
        self.publish_snapshot(record_to_snapshot(&self.db, record));
        self.start_download(id)?;
        Ok(())
    }

    /// Reset progress & segments and re-download the same URL from scratch.
    /// Defaults to `RedownloadMode::Rename` to avoid accidental overwrites.
    pub fn redownload(&self, id: &str) -> Result<()> {
        self.redownload_with_mode(id, RedownloadMode::Rename)
    }

    pub fn redownload_with_mode(&self, id: &str, mode: RedownloadMode) -> Result<()> {
        // A running task would overwrite this reset with its final state, so defer until it exits.
        {
            let active = self.active_cancels.lock().expect("active mutex poisoned");
            if let Some(tx) = active.get(id) {
                self.pending_redownloads
                    .lock()
                    .expect("pending mutex poisoned")
                    .insert(id.to_string(), mode);
                let _ = tx.send(true);
                return Ok(());
            }
        }

        let mut record = self
            .db
            .get_download(id)?
            .ok_or_else(|| CoreError::NotFound(id.to_string()))?;

        match mode {
            RedownloadMode::Overwrite => {
                for path in [record.output_path(), record.part_path()] {
                    if path.exists() {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
            RedownloadMode::Rename => {
                record.filename = resolve_unique_filename(&record.save_dir, &record.filename);
            }
        }

        let now = Utc::now();
        record.created_at = now;
        record.updated_at = now;
        record.downloaded_bytes = 0;
        record.total_bytes = None;
        record.etag = None;
        record.last_modified = None;
        record.actual_sha256 = None;
        record.verification_status = VerificationStatus::None;
        record.error_message = None;
        record.status = DownloadStatus::Queued;
        self.db.replace_segments(id, &[])?;
        self.db.update_download(&record)?;
        self.db.touch_download_created_at(id, now)?;
        self.publish_snapshot(record_to_snapshot(&self.db, record));
        self.start_download(id)?;
        Ok(())
    }

    pub fn upsert_queue(&self, queue: &QueueRecord) -> Result<()> {
        self.db.upsert_queue(queue)?;
        if let Ok(fresh) = self.db.list_queues() {
            *self.queues_cache.lock().expect("queues mutex poisoned") = fresh;
        }
        Ok(())
    }

    pub fn list_queues(&self) -> Result<Vec<QueueRecord>> {
        Ok(self.queues_cache.lock().expect("queues mutex poisoned").clone())
    }

    pub fn create_queue(&self, name: &str, max_concurrent: u32, schedule: ScheduleRule) -> Result<QueueRecord> {
        let q = QueueRecord {
            id: Uuid::new_v4().to_string(),
            name: name.to_string(),
            max_concurrent: max_concurrent.max(1),
            speed_limit_bps: None,
            schedule,
            enabled: true,
        };
        self.upsert_queue(&q)?;
        Ok(q)
    }

    /// Evaluate queue schedules and concurrency limits, starting or pausing downloads accordingly.
    pub fn tick_scheduler(&self) -> Result<()> {
        let now_local = Local::now();
        let weekday = now_local.weekday();
        let time = now_local.time();

        let queues = self.db.list_queues()?;
        let downloads = self.db.list_downloads()?;

        for queue in queues {
            let active_in_queue: Vec<&DownloadRecord> = downloads
                .iter()
                .filter(|d| {
                    d.queue_id == queue.id
                        && matches!(d.status, DownloadStatus::Probing | DownloadStatus::Downloading)
                })
                .collect();

            let within_window = queue.enabled && queue.schedule.is_active_at(weekday, time);
            if !within_window {
                for dl in active_in_queue {
                    debug!("scheduler pausing {} (queue '{}' outside window)", dl.id, queue.name);
                    let _ = self.pause_download(&dl.id);
                }
                continue;
            }

            let mut running_count = active_in_queue.len() as u32;
            if running_count >= queue.max_concurrent {
                continue;
            }

            let mut queued_in_queue: Vec<&DownloadRecord> = downloads
                .iter()
                .filter(|d| d.queue_id == queue.id && d.status == DownloadStatus::Queued)
                .collect();
            // Start oldest queued downloads first (FIFO) so batches run in order (e.g. ep 1..10).
            queued_in_queue.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
            for dl in queued_in_queue {
                if running_count >= queue.max_concurrent {
                    break;
                }
                debug!("scheduler starting {} in queue '{}'", dl.id, queue.name);
                if self.start_download(&dl.id).is_ok() {
                    running_count += 1;
                }
            }

            if let Some(retry_secs) = self.auto_retry_secs()
                && running_count < queue.max_concurrent
            {
                let now_utc = Utc::now();
                for dl in downloads
                    .iter()
                    .filter(|d| d.queue_id == queue.id && d.status == DownloadStatus::Failed)
                {
                    if running_count >= queue.max_concurrent {
                        break;
                    }
                    if (now_utc - dl.updated_at).num_seconds() >= retry_secs as i64 {
                        debug!(
                            "auto-retrying failed download {} after {}s",
                            dl.id, retry_secs
                        );
                        if self.resume_download(&dl.id).is_ok() {
                            running_count += 1;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Start a background task that evaluates queue schedules periodically.
    pub fn spawn_scheduler_loop(&self, interval: Duration) -> tokio::task::JoinHandle<()> {
        let mgr = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            loop {
                tick.tick().await;
                let m = mgr.clone();
                let _ = tokio::task::spawn_blocking(move || m.tick_scheduler()).await;
            }
        })
    }

    pub fn list_snapshots(&self) -> Vec<DownloadSnapshot> {
        let map = self.snapshots_map.lock().expect("snapshots mutex poisoned");
        let mut list: Vec<DownloadSnapshot> = map.values().map(|s| (**s).clone()).collect();
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.id.cmp(&b.id)));
        list
    }

    fn broadcast_map(&self, map: &HashMap<String, Arc<DownloadSnapshot>>) {
        let arc_list: Vec<Arc<DownloadSnapshot>> = map.values().cloned().collect();
        let _ = self.snapshots_arc_tx.send(arc_list.clone());
        if self.snapshots_tx.receiver_count() > 0 {
            let list = arc_list.iter().map(|s| (**s).clone()).collect();
            let _ = self.snapshots_tx.send(list);
        }
    }

    fn publish_snapshot(&self, snap: DownloadSnapshot) {
        let arc_snap = Arc::new(snap);
        let mut map = self.snapshots_map.lock().expect("snapshots mutex poisoned");
        map.insert(arc_snap.id.clone(), arc_snap);
        self.broadcast_map(&map);
    }

    /// Update an existing snapshot without resurrecting a download deleted while a task was exiting.
    fn publish_existing_snapshot(&self, snap: DownloadSnapshot) {
        let arc_snap = Arc::new(snap);
        let mut map = self.snapshots_map.lock().expect("snapshots mutex poisoned");
        if !map.contains_key(&arc_snap.id) {
            return;
        }
        map.insert(arc_snap.id.clone(), arc_snap);
        self.broadcast_map(&map);
    }
}

fn record_to_snapshot(db: &Database, r: DownloadRecord) -> DownloadSnapshot {
    let segs = db.load_segments(&r.id).unwrap_or_default();
    record_to_snapshot_with_segments(r, segs)
}

fn download_partial_paths(r: &DownloadRecord) -> [PathBuf; 6] {
    [
        r.part_path(),
        PathBuf::from(format!("{}.resume", r.output_path().display())),
        r.save_dir.join(format!("{}.video.mdpart", r.filename)),
        r.save_dir.join(format!("{}.video.mdpart.resume", r.filename)),
        r.save_dir.join(format!("{}.audio.mdpart", r.filename)),
        r.save_dir.join(format!("{}.audio.mdpart.resume", r.filename)),
    ]
}

fn remove_download_files(r: &DownloadRecord) {
    let path = r.output_path();
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    for p in download_partial_paths(r) {
        if p.exists() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn is_partial_sidecar_name(name: &str) -> bool {
    name.ends_with(".mdpart")
        || name.ends_with(".mdpart.resume")
        || name.ends_with(".ts.resume")
        || name.ends_with(".mp4.resume")
        || name.ends_with(".mkv.resume")
        || name.ends_with(".webm.resume")
        || name.ends_with(".m4a.resume")
}

fn record_to_snapshot_with_segments(
    r: DownloadRecord,
    segs: Vec<crate::models::SegmentRecord>,
) -> DownloadSnapshot {
    let segments = segs
        .into_iter()
        .map(|s| crate::models::SegmentSnapshot {
            id: s.id,
            start_byte: s.start_byte,
            cursor_byte: s.cursor_byte,
            end_byte: s.end_byte,
            speed_bps: 0,
            state: s.state,
        })
        .collect();

    DownloadSnapshot {
        id: r.id,
        filename: r.filename,
        save_dir: r.save_dir,
        category: r.category,
        url: r.url,
        queue_id: r.queue_id,
        status: r.status,
        total_bytes: r.total_bytes,
        downloaded_bytes: r.downloaded_bytes,
        speed_bps: 0,
        active_connections: 0,
        supports_range: r.supports_range,
        expected_sha256: r.expected_sha256,
        actual_sha256: r.actual_sha256,
        verification_status: r.verification_status,
        referer: r.referer,
        cookie: r.cookie,
        user_agent: r.user_agent,
        mirror_urls: r.mirror_urls,
        error_message: r.error_message,
        created_at: r.created_at,
        segments,
    }
}
