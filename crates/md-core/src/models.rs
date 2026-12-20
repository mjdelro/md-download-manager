use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, NaiveTime, Utc, Weekday};
use serde::{Deserialize, Serialize};

use crate::category::Category;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    None,
    Verifying,
    Verified,
    ChecksumVerified,
    Failed,
}

impl VerificationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Verifying => "verifying",
            Self::Verified => "verified",
            Self::ChecksumVerified => "checksum_verified",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "verifying" => Self::Verifying,
            "verified" => Self::Verified,
            "checksum_verified" => Self::ChecksumVerified,
            "failed" => Self::Failed,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    Queued,
    Probing,
    Downloading,
    Paused,
    Completed,
    Failed,
}

impl DownloadStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Probing => "probing",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "probing" => Self::Probing,
            "downloading" => Self::Downloading,
            "paused" => Self::Paused,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            _ => Self::Queued,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentState {
    Pending,
    Active,
    Completed,
    Failed,
}

impl SegmentState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "active" => Self::Active,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentRecord {
    pub id: i64,
    pub download_id: String,
    pub start_byte: u64,
    pub cursor_byte: u64,
    /// Exclusive end byte. `None` only for unknown-length single-stream downloads.
    pub end_byte: Option<u64>,
    pub state: SegmentState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentSnapshot {
    pub id: i64,
    pub start_byte: u64,
    pub cursor_byte: u64,
    pub end_byte: Option<u64>,
    pub speed_bps: u64,
    pub state: SegmentState,
}

impl SegmentSnapshot {
    pub fn downloaded(&self) -> u64 {
        self.cursor_byte.saturating_sub(self.start_byte)
    }

    pub fn total(&self) -> Option<u64> {
        self.end_byte.map(|end| end.saturating_sub(self.start_byte))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub id: String,
    pub url: String,
    pub host: String,
    pub filename: String,
    pub save_dir: PathBuf,
    pub category: Category,
    pub queue_id: String,
    pub status: DownloadStatus,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub supports_range: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub max_connections: u32,
    pub speed_limit_bps: Option<u64>,
    pub expected_sha256: Option<String>,
    pub actual_sha256: Option<String>,
    pub verification_status: VerificationStatus,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub cookie: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub mirror_urls: Vec<String>,
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl DownloadRecord {
    pub fn output_path(&self) -> PathBuf {
        self.save_dir.join(&self.filename)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadSnapshot {
    pub id: String,
    pub filename: String,
    pub save_dir: PathBuf,
    pub category: Category,
    pub url: String,
    pub queue_id: String,
    pub status: DownloadStatus,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub speed_bps: u64,
    pub active_connections: usize,
    pub supports_range: bool,
    pub expected_sha256: Option<String>,
    pub actual_sha256: Option<String>,
    pub verification_status: VerificationStatus,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub cookie: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub mirror_urls: Vec<String>,
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub segments: Vec<SegmentSnapshot>,
}

impl DownloadSnapshot {
    pub fn progress_fraction(&self) -> f32 {
        match self.total_bytes {
            Some(total) if total > 0 => (self.downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0) as f32,
            _ if self.status == DownloadStatus::Completed => 1.0,
            _ => 0.0,
        }
    }

    pub fn eta_secs(&self) -> Option<u64> {
        let total = self.total_bytes?;
        if self.speed_bps == 0 || self.downloaded_bytes >= total {
            return None;
        }
        Some((total - self.downloaded_bytes) / self.speed_bps)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleRule {
    pub enabled: bool,
    /// Optional start time (local wall clock, HH:MM:SS).
    pub start_time: Option<NaiveTime>,
    /// Optional stop time (local wall clock, HH:MM:SS).
    pub stop_time: Option<NaiveTime>,
    /// Empty means every day.
    pub days: Vec<Weekday>,
}

impl ScheduleRule {
    pub fn is_active_at(&self, weekday: Weekday, time: NaiveTime) -> bool {
        if !self.enabled {
            return true;
        }
        if !self.days.is_empty() && !self.days.contains(&weekday) {
            return false;
        }
        match (self.start_time, self.stop_time) {
            (None, None) => true,
            (Some(start), None) => time >= start,
            (None, Some(stop)) => time < stop,
            (Some(start), Some(stop)) if start <= stop => time >= start && time < stop,
            // Overnight window (e.g. 23:00 -> 06:00).
            (Some(start), Some(stop)) => time >= start || time < stop,
        }
    }
}

impl Default for ScheduleRule {
    fn default() -> Self {
        Self {
            enabled: false,
            start_time: None,
            stop_time: None,
            days: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueRecord {
    pub id: String,
    pub name: String,
    pub max_concurrent: u32,
    pub speed_limit_bps: Option<u64>,
    pub schedule: ScheduleRule,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostLimit {
    pub host: String,
    pub effective_max_connections: u32,
    pub last_backoff_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostRule {
    pub host: String,
    pub max_concurrent_downloads: Option<u32>,
    pub max_connections_per_file: Option<u32>,
    pub referer: Option<String>,
    pub cookie: Option<String>,
    pub user_agent: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RequestHeaders {
    pub referer: Option<String>,
    pub cookie: Option<String>,
    pub user_agent: Option<String>,
}

impl RequestHeaders {
    pub fn resolve(dl: &DownloadRecord, rule: Option<&HostRule>) -> Self {
        Self {
            referer: dl
                .referer
                .clone()
                .or_else(|| rule.and_then(|r| r.referer.clone())),
            cookie: dl
                .cookie
                .clone()
                .or_else(|| rule.and_then(|r| r.cookie.clone())),
            user_agent: dl
                .user_agent
                .clone()
                .or_else(|| rule.and_then(|r| r.user_agent.clone())),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Default max connections per download.
    pub default_max_connections: u32,
    /// Minimum file size before considering multi-connection splitting.
    pub min_file_size_to_split: u64,
    /// Minimum remaining bytes required to bisect a segment.
    pub min_split_size: u64,
    /// File size threshold where probing can start directly with 2 connections.
    pub two_conn_threshold: u64,
    /// Interval between adaptive ramp-up evaluations.
    pub ramp_eval_interval: Duration,
    /// Required relative throughput improvement (e.g. 0.12 = 12%) to open another connection.
    pub marginal_gain_threshold: f64,
    /// Interval between UI snapshot emissions.
    pub snapshot_interval: Duration,
    /// Per-segment retry attempts on transient errors.
    pub max_segment_retries: u32,
    /// TTL for learned host connection caps after a 429/503.
    pub host_limit_ttl: Duration,
    /// User-Agent header sent with requests.
    pub user_agent: String,
    /// Optional HTTP/HTTPS/SOCKS5 proxy URL (e.g. `http://127.0.0.1:8080` or `socks5://127.0.0.1:1080`).
    pub proxy_url: Option<String>,
    /// Optional comma-separated hosts to bypass the proxy (e.g. `localhost,127.0.0.1`).
    pub proxy_bypass: Option<String>,
    /// Verify a 4 KiB overlap window when resuming without ETag/Last-Modified.
    pub verify_resume_overlap: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            default_max_connections: 8,
            min_file_size_to_split: 4 * 1024 * 1024,
            min_split_size: 1024 * 1024,
            two_conn_threshold: 50 * 1024 * 1024,
            ramp_eval_interval: Duration::from_millis(750),
            marginal_gain_threshold: 0.12,
            snapshot_interval: Duration::from_millis(100),
            max_segment_retries: 5,
            host_limit_ttl: Duration::from_secs(24 * 3600),
            user_agent: "MD-Download-Manager/0.2".to_string(),
            proxy_url: None,
            proxy_bypass: None,
            verify_resume_overlap: true,
        }
    }
}

impl EngineConfig {
    pub fn effective_min_split_size(&self, total_bytes: u64) -> u64 {
        let scaled = (total_bytes / 64).min(16 * 1024 * 1024);
        self.min_split_size.max(scaled)
    }
}
