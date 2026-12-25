pub mod api;
pub mod batch;
pub mod category;
pub mod dash;
pub mod db;
pub mod disk;
pub mod engine;
pub mod error;
pub mod extractor;
pub mod hls;
pub mod manager;
pub mod models;
pub mod speed;
pub(crate) mod stream_util;
pub mod updater;
pub mod verify;

pub use api::{
    build_router, build_router_with_show, serve_loopback, serve_loopback_with_show, spawn_loopback,
    spawn_loopback_with_show, DEFAULT_API_PORT,
};
pub use batch::expand_batch_urls;
pub use category::Category;
pub use dash::{is_dash_url, parse_mpd, run_dash_download, DashTrack, ParsedMpd};
pub use db::{Database, DEFAULT_QUEUE_ID};
pub use disk::{available_disk_bytes, check_disk_space, preallocate_file};
pub use error::{CoreError, Result};
pub use extractor::{ExtractedLink, ExtractorRegistry, ExtractorRule, SiteExtractor};
pub use manager::{normalize_url_for_dedup, AddDownloadRequest, DownloadManager, RedownloadMode};
pub use models::{
    DownloadRecord, DownloadSnapshot, DownloadStatus, EngineConfig, HostLimit, HostRule,
    QueueRecord, RequestHeaders, ScheduleRule, SegmentRecord, SegmentSnapshot, SegmentState,
    VerificationStatus,
};
pub use speed::{EtaTracker, SpeedLimiter};
pub use updater::{
    check_extension_update, check_for_update, check_for_update_with_extensions,
    cleanup_stale_extension_tmp, download_extension_from_repo, download_latest_signed_xpi,
    download_update, find_newest_local_xpi_in, is_newer_version, read_local_extension_version,
    sync_installed_extensions, ExtensionUpdateInfo, UpdateAsset, UpdateInfo, CURRENT_VERSION,
};
pub use verify::{
    check_segments_contiguous, compute_file_hashes, compute_file_sha256, normalize_sha256,
    parse_checksum, verify_downloaded_file, ChecksumKind, VerificationReport,
};
