use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use rusqlite::{params, Connection, OptionalExtension};

use crate::category::Category;
use crate::error::{CoreError, Result};
use crate::models::{
    DownloadRecord, DownloadStatus, HostLimit, HostRule, QueueRecord, ScheduleRule, SegmentRecord,
    SegmentState, VerificationStatus,
};

pub const DEFAULT_QUEUE_ID: &str = "default";

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        if let Some(parent) = path.as_ref().parent()
            && !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.init_schema()?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.init_schema()?;
        Ok(db)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS queues (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                max_concurrent INTEGER NOT NULL,
                speed_limit_bps INTEGER,
                schedule_json TEXT NOT NULL,
                enabled INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS downloads (
                id TEXT PRIMARY KEY,
                url TEXT NOT NULL,
                host TEXT NOT NULL,
                filename TEXT NOT NULL,
                save_dir TEXT NOT NULL,
                queue_id TEXT NOT NULL REFERENCES queues(id),
                status TEXT NOT NULL,
                total_bytes INTEGER,
                downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                supports_range INTEGER NOT NULL DEFAULT 0,
                etag TEXT,
                last_modified TEXT,
                max_connections INTEGER NOT NULL,
                speed_limit_bps INTEGER,
                expected_sha256 TEXT,
                actual_sha256 TEXT,
                verification_status TEXT NOT NULL DEFAULT 'none',
                error_message TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS segments (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                download_id TEXT NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
                start_byte INTEGER NOT NULL,
                cursor_byte INTEGER NOT NULL,
                end_byte INTEGER,
                state TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_segments_download_id
                ON segments(download_id);

            CREATE TABLE IF NOT EXISTS host_limits (
                host TEXT PRIMARY KEY,
                effective_max_connections INTEGER NOT NULL,
                last_backoff_at TEXT NOT NULL,
                expires_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS category_extensions (
                category TEXT PRIMARY KEY,
                extensions_json TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS host_rules (
                host TEXT PRIMARY KEY,
                max_concurrent_downloads INTEGER,
                max_connections_per_file INTEGER,
                referer TEXT,
                cookie TEXT,
                user_agent TEXT
            );

            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );",
        )?;

        let default_schedule = serde_json::to_string(&ScheduleRule::default()).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO queues (id, name, max_concurrent, speed_limit_bps, schedule_json, enabled)
             VALUES (?1, ?2, ?3, NULL, ?4, 1)",
            params![DEFAULT_QUEUE_ID, "Default", 3i64, default_schedule],
        )?;

        // Backwards-compatible migrations for existing databases.
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN expected_sha256 TEXT", []);
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN actual_sha256 TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE downloads ADD COLUMN verification_status TEXT NOT NULL DEFAULT 'none'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE downloads ADD COLUMN category TEXT NOT NULL DEFAULT 'general'",
            [],
        );
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN referer TEXT", []);
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN cookie TEXT", []);
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN user_agent TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE downloads ADD COLUMN mirror_urls_json TEXT NOT NULL DEFAULT '[]'",
            [],
        );
        Ok(())
    }

    pub fn upsert_queue(&self, queue: &QueueRecord) -> Result<()> {
        let schedule_json =
            serde_json::to_string(&queue.schedule).unwrap_or_else(|_| "{}".to_string());
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO queues (id, name, max_concurrent, speed_limit_bps, schedule_json, enabled)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                max_concurrent = excluded.max_concurrent,
                speed_limit_bps = excluded.speed_limit_bps,
                schedule_json = excluded.schedule_json,
                enabled = excluded.enabled",
            params![
                queue.id,
                queue.name,
                queue.max_concurrent as i64,
                queue.speed_limit_bps.map(|v| v as i64),
                schedule_json,
                queue.enabled as i64,
            ],
        )?;
        Ok(())
    }

    pub fn list_queues(&self) -> Result<Vec<QueueRecord>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, name, max_concurrent, speed_limit_bps, schedule_json, enabled
             FROM queues ORDER BY name ASC",
        )?;
        let rows = stmt.query_map([], row_to_queue)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(CoreError::from)
    }

    pub fn get_queue(&self, queue_id: &str) -> Result<Option<QueueRecord>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, name, max_concurrent, speed_limit_bps, schedule_json, enabled
             FROM queues WHERE id = ?1",
        )?;
        stmt.query_row(params![queue_id], row_to_queue)
            .optional()
            .map_err(CoreError::from)
    }

    pub fn insert_download(&self, dl: &DownloadRecord) -> Result<()> {
        let mirrors_json = serde_json::to_string(&dl.mirror_urls).unwrap_or_else(|_| "[]".to_string());
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO downloads (
                id, url, host, filename, save_dir, queue_id, status,
                total_bytes, downloaded_bytes, supports_range, etag, last_modified,
                max_connections, speed_limit_bps, expected_sha256, actual_sha256,
                verification_status, category, error_message, created_at, updated_at,
                referer, cookie, user_agent, mirror_urls_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)",
            params![
                dl.id,
                dl.url,
                dl.host,
                dl.filename,
                dl.save_dir.to_string_lossy().to_string(),
                dl.queue_id,
                dl.status.as_str(),
                dl.total_bytes.map(|v| v as i64),
                dl.downloaded_bytes as i64,
                dl.supports_range as i64,
                dl.etag,
                dl.last_modified,
                dl.max_connections as i64,
                dl.speed_limit_bps.map(|v| v as i64),
                dl.expected_sha256,
                dl.actual_sha256,
                dl.verification_status.as_str(),
                dl.category.as_str(),
                dl.error_message,
                dl.created_at.to_rfc3339(),
                dl.updated_at.to_rfc3339(),
                dl.referer,
                dl.cookie,
                dl.user_agent,
                mirrors_json,
            ],
        )?;
        Ok(())
    }

    pub fn update_download(&self, dl: &DownloadRecord) -> Result<()> {
        let mirrors_json = serde_json::to_string(&dl.mirror_urls).unwrap_or_else(|_| "[]".to_string());
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE downloads SET
                url = ?2, host = ?3, filename = ?4, save_dir = ?5, queue_id = ?6,
                status = ?7, total_bytes = ?8, downloaded_bytes = ?9, supports_range = ?10,
                etag = ?11, last_modified = ?12, max_connections = ?13, speed_limit_bps = ?14,
                expected_sha256 = ?15, actual_sha256 = ?16, verification_status = ?17,
                category = ?18, error_message = ?19, updated_at = ?20,
                referer = ?21, cookie = ?22, user_agent = ?23, mirror_urls_json = ?24
             WHERE id = ?1",
            params![
                dl.id,
                dl.url,
                dl.host,
                dl.filename,
                dl.save_dir.to_string_lossy().to_string(),
                dl.queue_id,
                dl.status.as_str(),
                dl.total_bytes.map(|v| v as i64),
                dl.downloaded_bytes as i64,
                dl.supports_range as i64,
                dl.etag,
                dl.last_modified,
                dl.max_connections as i64,
                dl.speed_limit_bps.map(|v| v as i64),
                dl.expected_sha256,
                dl.actual_sha256,
                dl.verification_status.as_str(),
                dl.category.as_str(),
                dl.error_message,
                Utc::now().to_rfc3339(),
                dl.referer,
                dl.cookie,
                dl.user_agent,
                mirrors_json,
            ],
        )?;
        Ok(())
    }

    pub fn touch_download_created_at(&self, id: &str, now: DateTime<Utc>) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let ts = now.to_rfc3339();
        conn.execute(
            "UPDATE downloads SET created_at = ?2, updated_at = ?2 WHERE id = ?1",
            params![id, ts],
        )?;
        Ok(())
    }

    pub fn update_progress(
        &self,
        id: &str,
        downloaded_bytes: u64,
        status: DownloadStatus,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let bytes_i64 = i64::try_from(downloaded_bytes).unwrap_or(i64::MAX);
        conn.execute(
            "UPDATE downloads SET downloaded_bytes = ?2, status = ?3, updated_at = ?4
             WHERE id = ?1 AND status IN ('probing', 'downloading')",
            params![
                id,
                bytes_i64,
                status.as_str(),
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn get_download(&self, id: &str) -> Result<Option<DownloadRecord>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, url, host, filename, save_dir, queue_id, status,
                    total_bytes, downloaded_bytes, supports_range, etag, last_modified,
                    max_connections, speed_limit_bps, expected_sha256, actual_sha256,
                    verification_status, category, error_message, created_at, updated_at,
                    referer, cookie, user_agent, mirror_urls_json
             FROM downloads WHERE id = ?1",
        )?;
        stmt.query_row(params![id], row_to_download)
            .optional()
            .map_err(CoreError::from)
    }

    pub fn list_downloads(&self) -> Result<Vec<DownloadRecord>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, url, host, filename, save_dir, queue_id, status,
                    total_bytes, downloaded_bytes, supports_range, etag, last_modified,
                    max_connections, speed_limit_bps, expected_sha256, actual_sha256,
                    verification_status, category, error_message, created_at, updated_at,
                    referer, cookie, user_agent, mirror_urls_json
             FROM downloads ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], row_to_download)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(CoreError::from)
    }

    pub fn upsert_host_rule(&self, rule: &HostRule) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO host_rules (host, max_concurrent_downloads, max_connections_per_file, referer, cookie, user_agent)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(host) DO UPDATE SET
                max_concurrent_downloads = excluded.max_concurrent_downloads,
                max_connections_per_file = excluded.max_connections_per_file,
                referer = excluded.referer,
                cookie = excluded.cookie,
                user_agent = excluded.user_agent",
            params![
                rule.host.to_ascii_lowercase(),
                rule.max_concurrent_downloads.map(|v| v as i64),
                rule.max_connections_per_file.map(|v| v as i64),
                rule.referer,
                rule.cookie,
                rule.user_agent,
            ],
        )?;
        Ok(())
    }

    pub fn get_host_rule(&self, host: &str) -> Result<Option<HostRule>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT host, max_concurrent_downloads, max_connections_per_file, referer, cookie, user_agent
             FROM host_rules WHERE host = ?1",
        )?;
        stmt.query_row(params![host.to_ascii_lowercase()], row_to_host_rule)
            .optional()
            .map_err(CoreError::from)
    }

    pub fn list_host_rules(&self) -> Result<Vec<HostRule>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT host, max_concurrent_downloads, max_connections_per_file, referer, cookie, user_agent
             FROM host_rules ORDER BY host ASC",
        )?;
        let rows = stmt.query_map([], row_to_host_rule)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(CoreError::from)
    }

    pub fn delete_host_rule(&self, host: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "DELETE FROM host_rules WHERE host = ?1",
            params![host.to_ascii_lowercase()],
        )?;
        Ok(())
    }

    pub fn delete_completed_records(&self) -> Result<usize> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let count = conn.execute("DELETE FROM downloads WHERE status = 'completed'", [])?;
        Ok(count)
    }

    pub fn delete_completed_records_in_category(&self, category: Category) -> Result<usize> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let count = conn.execute(
            "DELETE FROM downloads WHERE status = 'completed' AND category = ?1",
            params![category.as_str()],
        )?;
        Ok(count)
    }

    pub fn load_category_extensions(&self) -> Result<HashMap<Category, Vec<String>>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT category, extensions_json FROM category_extensions",
        )?;
        let rows = stmt.query_map([], |row| {
            let cat_str: String = row.get(0)?;
            let json: String = row.get(1)?;
            Ok((cat_str, json))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (cat_str, json) = row?;
            let cat = Category::parse(&cat_str);
            if let Ok(exts) = serde_json::from_str::<Vec<String>>(&json) {
                map.insert(cat, exts);
            }
        }
        Ok(map)
    }

    pub fn save_category_extensions(&self, category: Category, exts: &[String]) -> Result<()> {
        let json = serde_json::to_string(exts).unwrap_or_else(|_| "[]".to_string());
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO category_extensions (category, extensions_json)
             VALUES (?1, ?2)
             ON CONFLICT(category) DO UPDATE SET extensions_json = excluded.extensions_json",
            params![category.as_str(), json],
        )?;
        Ok(())
    }

    pub fn delete_download(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute("DELETE FROM downloads WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn replace_segments(&self, download_id: &str, segments: &[SegmentRecord]) -> Result<()> {
        let mut conn = self.conn.lock().expect("db mutex poisoned");
        let tx = conn.transaction()?;
        replace_segments_tx(&tx, download_id, segments)?;
        tx.commit()?;
        Ok(())
    }

    /// Persist progress and segment cursors atomically in a single transaction,
    /// only when the download is still actively probing/downloading.
    pub fn checkpoint_progress_and_segments(
        &self,
        download_id: &str,
        downloaded_bytes: u64,
        status: DownloadStatus,
        segments: &[SegmentRecord],
    ) -> Result<()> {
        let mut conn = self.conn.lock().expect("db mutex poisoned");
        let tx = conn.transaction()?;
        let bytes_i64 = i64::try_from(downloaded_bytes).unwrap_or(i64::MAX);
        let changed = tx.execute(
            "UPDATE downloads SET downloaded_bytes = ?2, status = ?3, updated_at = ?4
             WHERE id = ?1 AND status IN ('probing', 'downloading')",
            params![download_id, bytes_i64, status.as_str(), Utc::now().to_rfc3339()],
        )?;
        if changed > 0 {
            checkpoint_segments_tx(&tx, download_id, segments)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Update existing segment rows in place when count matches (avoids DELETE + INSERT churn).
    pub fn checkpoint_segments(&self, download_id: &str, segments: &[SegmentRecord]) -> Result<()> {
        let mut conn = self.conn.lock().expect("db mutex poisoned");
        let tx = conn.transaction()?;
        checkpoint_segments_tx(&tx, download_id, segments)?;
        tx.commit()?;
        Ok(())
    }

    pub fn load_all_segments(&self) -> Result<HashMap<String, Vec<SegmentRecord>>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, download_id, start_byte, cursor_byte, end_byte, state
             FROM segments ORDER BY download_id ASC, start_byte ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SegmentRecord {
                id: row.get(0)?,
                download_id: row.get(1)?,
                start_byte: row.get::<_, i64>(2)?.max(0) as u64,
                cursor_byte: row.get::<_, i64>(3)?.max(0) as u64,
                end_byte: row.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as u64),
                state: SegmentState::parse(&row.get::<_, String>(5)?),
            })
        })?;
        let mut map: HashMap<String, Vec<SegmentRecord>> = HashMap::new();
        for row in rows {
            let seg = row?;
            map.entry(seg.download_id.clone()).or_default().push(seg);
        }
        Ok(map)
    }

    pub fn load_segments(&self, download_id: &str) -> Result<Vec<SegmentRecord>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, download_id, start_byte, cursor_byte, end_byte, state
             FROM segments WHERE download_id = ?1 ORDER BY start_byte ASC",
        )?;
        let rows = stmt.query_map(params![download_id], |row| {
            Ok(SegmentRecord {
                id: row.get(0)?,
                download_id: row.get(1)?,
                start_byte: row.get::<_, i64>(2)?.max(0) as u64,
                cursor_byte: row.get::<_, i64>(3)?.max(0) as u64,
                end_byte: row.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as u64),
                state: SegmentState::parse(&row.get::<_, String>(5)?),
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(CoreError::from)
    }

    pub fn get_host_limit(&self, host: &str) -> Result<Option<HostLimit>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT host, effective_max_connections, last_backoff_at, expires_at
             FROM host_limits WHERE host = ?1",
        )?;
        let limit = stmt
            .query_row(params![host], |row| {
                let last_str: String = row.get(2)?;
                let exp_str: String = row.get(3)?;
                Ok(HostLimit {
                    host: row.get(0)?,
                    effective_max_connections: row.get::<_, i64>(1)?.max(1) as u32,
                    last_backoff_at: parse_dt(&last_str),
                    expires_at: parse_dt(&exp_str),
                })
            })
            .optional()?;

        if let Some(ref l) = limit
            && l.expires_at < Utc::now() {
                conn.execute("DELETE FROM host_limits WHERE host = ?1", params![host])?;
                return Ok(None);
            }
        Ok(limit)
    }

    pub fn record_host_backoff(
        &self,
        host: &str,
        current_max: u32,
        ttl: std::time::Duration,
    ) -> Result<u32> {
        let new_max = (current_max / 2).max(1);
        let now = Utc::now();
        let expires = now + ChronoDuration::from_std(ttl).unwrap_or(ChronoDuration::hours(24));
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO host_limits (host, effective_max_connections, last_backoff_at, expires_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(host) DO UPDATE SET
                effective_max_connections = MIN(host_limits.effective_max_connections, excluded.effective_max_connections),
                last_backoff_at = excluded.last_backoff_at,
                expires_at = excluded.expires_at",
            params![
                host,
                new_max as i64,
                now.to_rfc3339(),
                expires.to_rfc3339(),
            ],
        )?;
        Ok(new_max)
    }

    pub fn list_host_limits(&self) -> Result<Vec<HostLimit>> {
        let now = Utc::now();
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT host, effective_max_connections, last_backoff_at, expires_at
             FROM host_limits ORDER BY host ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let last_str: String = row.get(2)?;
                let exp_str: String = row.get(3)?;
                Ok(HostLimit {
                    host: row.get(0)?,
                    effective_max_connections: row.get::<_, i64>(1)?.max(1) as u32,
                    last_backoff_at: parse_dt(&last_str),
                    expires_at: parse_dt(&exp_str),
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);

        let mut active = Vec::with_capacity(rows.len());
        for l in rows {
            if l.expires_at < now {
                let _ = conn.execute("DELETE FROM host_limits WHERE host = ?1", params![l.host]);
            } else {
                active.push(l);
            }
        }
        Ok(active)
    }

    pub fn clear_host_limit(&self, host: &str) -> Result<usize> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        Ok(conn.execute("DELETE FROM host_limits WHERE host = ?1", params![host])?)
    }

    pub fn clear_all_host_limits(&self) -> Result<usize> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        Ok(conn.execute("DELETE FROM host_limits", [])?)
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare("SELECT value FROM settings WHERE key = ?1")?;
        stmt.query_row(params![key], |row| row.get(0))
            .optional()
            .map_err(CoreError::from)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn load_all_settings(&self) -> Result<HashMap<String, String>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare("SELECT key, value FROM settings")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        Ok(map)
    }

    /// On startup, recover downloads that were mid-flight when the app exited.
    pub fn recover_interrupted(&self) -> Result<usize> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let count = conn.execute(
            "UPDATE downloads SET status = ?1, updated_at = ?2
             WHERE status IN ('probing', 'downloading')",
            params![DownloadStatus::Paused.as_str(), Utc::now().to_rfc3339()],
        )?;
        Ok(count)
    }
}

fn replace_segments_tx(
    tx: &rusqlite::Transaction<'_>,
    download_id: &str,
    segments: &[SegmentRecord],
) -> Result<()> {
    tx.execute("DELETE FROM segments WHERE download_id = ?1", params![download_id])?;
    let mut stmt = tx.prepare_cached(
        "INSERT INTO segments (download_id, start_byte, cursor_byte, end_byte, state)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for seg in segments {
        stmt.execute(params![
            download_id,
            seg.start_byte as i64,
            seg.cursor_byte as i64,
            seg.end_byte.map(|v| v as i64),
            seg.state.as_str(),
        ])?;
    }
    Ok(())
}

fn checkpoint_segments_tx(
    tx: &rusqlite::Transaction<'_>,
    download_id: &str,
    segments: &[SegmentRecord],
) -> Result<()> {
    let existing_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM segments WHERE download_id = ?1",
        params![download_id],
        |row| row.get(0),
    )?;
    if existing_count as usize == segments.len() && !segments.is_empty() {
        let mut all_updated = true;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE segments SET cursor_byte = ?2, end_byte = ?3, state = ?4
                 WHERE download_id = ?1 AND start_byte = ?5",
            )?;
            for seg in segments {
                let changed = stmt.execute(params![
                    download_id,
                    i64::try_from(seg.cursor_byte).unwrap_or(i64::MAX),
                    seg.end_byte.map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                    seg.state.as_str(),
                    i64::try_from(seg.start_byte).unwrap_or(i64::MAX),
                ])?;
                if changed == 0 {
                    all_updated = false;
                    break;
                }
            }
        }
        if all_updated {
            return Ok(());
        }
    }
    replace_segments_tx(tx, download_id, segments)
}

fn row_to_queue(row: &rusqlite::Row<'_>) -> rusqlite::Result<QueueRecord> {
    let schedule_json: String = row.get(4)?;
    Ok(QueueRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        max_concurrent: row.get::<_, i64>(2)?.max(1) as u32,
        speed_limit_bps: row.get::<_, Option<i64>>(3)?.map(|v| v.max(0) as u64),
        schedule: serde_json::from_str(&schedule_json).unwrap_or_default(),
        enabled: row.get::<_, i64>(5)? != 0,
    })
}

fn row_to_host_rule(row: &rusqlite::Row<'_>) -> rusqlite::Result<HostRule> {
    Ok(HostRule {
        host: row.get(0)?,
        max_concurrent_downloads: row.get::<_, Option<i64>>(1)?.map(|v| v.max(1) as u32),
        max_connections_per_file: row.get::<_, Option<i64>>(2)?.map(|v| v.max(1) as u32),
        referer: row.get(3)?,
        cookie: row.get(4)?,
        user_agent: row.get(5)?,
    })
}

fn row_to_download(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadRecord> {
    let created_str: String = row.get(19)?;
    let updated_str: String = row.get(20)?;
    let filename: String = row.get(3)?;
    let raw_cat: String = row.get(17)?;
    let category = Category::parse(&raw_cat);
    let mirrors_json: String = row.get(24)?;
    let mirror_urls: Vec<String> = serde_json::from_str(&mirrors_json).unwrap_or_default();
    Ok(DownloadRecord {
        id: row.get(0)?,
        url: row.get(1)?,
        host: row.get(2)?,
        filename,
        save_dir: PathBuf::from(row.get::<_, String>(4)?),
        category,
        queue_id: row.get(5)?,
        status: DownloadStatus::parse(&row.get::<_, String>(6)?),
        total_bytes: row.get::<_, Option<i64>>(7)?.map(|v| v.max(0) as u64),
        downloaded_bytes: row.get::<_, i64>(8)?.max(0) as u64,
        supports_range: row.get::<_, i64>(9)? != 0,
        etag: row.get(10)?,
        last_modified: row.get(11)?,
        max_connections: row.get::<_, i64>(12)?.max(1) as u32,
        speed_limit_bps: row.get::<_, Option<i64>>(13)?.map(|v| v.max(0) as u64),
        expected_sha256: row.get(14)?,
        actual_sha256: row.get(15)?,
        verification_status: VerificationStatus::parse(&row.get::<_, String>(16)?),
        referer: row.get(21)?,
        cookie: row.get(22)?,
        user_agent: row.get(23)?,
        mirror_urls,
        error_message: row.get(18)?,
        created_at: parse_dt(&created_str),
        updated_at: parse_dt(&updated_str),
    })
}

fn parse_dt(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_roundtrip_and_batch_segments() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.get_setting("proxy_url").unwrap(), None);
        db.set_setting("proxy_url", "http://127.0.0.1:8080").unwrap();
        db.set_setting("speed_limit_bps", "1048576").unwrap();
        db.set_setting("proxy_url", "socks5://127.0.0.1:1080").unwrap();

        assert_eq!(
            db.get_setting("proxy_url").unwrap().as_deref(),
            Some("socks5://127.0.0.1:1080")
        );
        let all = db.load_all_settings().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all.get("speed_limit_bps").map(String::as_str), Some("1048576"));

        let now = Utc::now();
        let dl = DownloadRecord {
            id: "dl-1".to_string(),
            url: "https://example.com/a.bin".to_string(),
            host: "example.com".to_string(),
            filename: "a.bin".to_string(),
            save_dir: PathBuf::from("/tmp"),
            category: Category::General,
            queue_id: DEFAULT_QUEUE_ID.to_string(),
            status: DownloadStatus::Downloading,
            total_bytes: Some(1000),
            downloaded_bytes: 0,
            supports_range: true,
            etag: None,
            last_modified: None,
            max_connections: 4,
            speed_limit_bps: None,
            expected_sha256: None,
            actual_sha256: None,
            verification_status: VerificationStatus::None,
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            error_message: None,
            created_at: now,
            updated_at: now,
        };
        db.insert_download(&dl).unwrap();
        let segs = vec![SegmentRecord {
            id: 1,
            download_id: "dl-1".to_string(),
            start_byte: 0,
            cursor_byte: 500,
            end_byte: Some(1000),
            state: SegmentState::Active,
        }];
        db.checkpoint_progress_and_segments("dl-1", 500, DownloadStatus::Downloading, &segs)
            .unwrap();
        let loaded = db.load_all_segments().unwrap();
        assert_eq!(loaded.get("dl-1").unwrap()[0].cursor_byte, 500);
        assert_eq!(db.get_download("dl-1").unwrap().unwrap().downloaded_bytes, 500);

        // Once paused, a late checkpoint must NOT overwrite newer segment state.
        let mut paused = dl.clone();
        paused.status = DownloadStatus::Paused;
        paused.downloaded_bytes = 500;
        db.update_download(&paused).unwrap();
        let stale_segs = vec![SegmentRecord {
            id: 1,
            download_id: "dl-1".to_string(),
            start_byte: 0,
            cursor_byte: 100,
            end_byte: Some(1000),
            state: SegmentState::Active,
        }];
        db.checkpoint_progress_and_segments("dl-1", 100, DownloadStatus::Downloading, &stale_segs)
            .unwrap();
        assert_eq!(db.load_segments("dl-1").unwrap()[0].cursor_byte, 500);
    }

    #[test]
    fn host_limits_list_and_clear() {
        let db = Database::open_in_memory().unwrap();
        db.record_host_backoff("a.example.com", 8, std::time::Duration::from_secs(600))
            .unwrap();
        db.record_host_backoff("b.example.com", 8, std::time::Duration::from_secs(600))
            .unwrap();
        let limits = db.list_host_limits().unwrap();
        assert_eq!(limits.len(), 2);
        assert_eq!(limits[0].host, "a.example.com");
        assert_eq!(limits[0].effective_max_connections, 4);

        assert_eq!(db.clear_host_limit("a.example.com").unwrap(), 1);
        assert_eq!(db.list_host_limits().unwrap().len(), 1);

        assert_eq!(db.clear_all_host_limits().unwrap(), 1);
        assert!(db.list_host_limits().unwrap().is_empty());
    }

    #[test]
    fn delete_completed_records_in_category_scopes_correctly() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let make = |id: &str, category: Category, status: DownloadStatus| DownloadRecord {
            id: id.to_string(),
            url: format!("https://example.com/{id}"),
            host: "example.com".to_string(),
            filename: id.to_string(),
            save_dir: PathBuf::from("/tmp"),
            category,
            queue_id: DEFAULT_QUEUE_ID.to_string(),
            total_bytes: Some(10),
            downloaded_bytes: if status == DownloadStatus::Completed { 10 } else { 0 },
            status,
            supports_range: true,
            etag: None,
            last_modified: None,
            max_connections: 4,
            speed_limit_bps: None,
            expected_sha256: None,
            actual_sha256: None,
            verification_status: VerificationStatus::None,
            referer: None,
            cookie: None,
            user_agent: None,
            mirror_urls: Vec::new(),
            error_message: None,
            created_at: now,
            updated_at: now,
        };
        db.insert_download(&make("music-done", Category::Music, DownloadStatus::Completed))
            .unwrap();
        db.insert_download(&make("music-paused", Category::Music, DownloadStatus::Paused))
            .unwrap();
        db.insert_download(&make("video-done", Category::Video, DownloadStatus::Completed))
            .unwrap();

        assert_eq!(db.delete_completed_records_in_category(Category::Music).unwrap(), 1);
        assert!(db.get_download("music-done").unwrap().is_none());
        assert!(db.get_download("music-paused").unwrap().is_some());
        assert!(db.get_download("video-done").unwrap().is_some());
    }
}
