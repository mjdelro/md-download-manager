pub mod api;
pub mod batch;
pub mod category;
pub mod db;
pub mod disk;
pub mod engine;
pub mod error;
pub mod hls;
pub mod manager;
pub mod models;
pub mod speed;
pub mod updater;
pub mod verify;

pub use api::{build_router, serve_loopback, spawn_loopback, DEFAULT_API_PORT};
pub use batch::expand_batch_urls;
pub use category::Category;

pub use db::{Database, DEFAULT_QUEUE_ID};
pub use error::{CoreError, Result};
pub use manager::{normalize_url_for_dedup, AddDownloadRequest, DownloadManager, RedownloadMode};
pub use models::{
    DownloadRecord, DownloadSnapshot, DownloadStatus, EngineConfig, HostLimit, HostRule,
    QueueRecord, RequestHeaders, ScheduleRule, SegmentRecord, SegmentSnapshot, SegmentState,
    VerificationStatus,
};
pub use speed::SpeedLimiter;
pub use updater::{
    check_for_update, download_update, is_newer_version, UpdateAsset, UpdateInfo, CURRENT_VERSION,
};
pub use verify::{
    check_segments_contiguous, compute_file_hashes, compute_file_sha256, normalize_sha256,
    parse_checksum, verify_downloaded_file, ChecksumKind, VerificationReport,
};
