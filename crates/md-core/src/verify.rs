use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::error::Result;
use crate::models::{SegmentRecord, SegmentState};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationReport {
    pub file_size: u64,
    pub sha256: String,
    pub size_ok: bool,
    pub segments_ok: bool,
    pub checksum_ok: Option<bool>,
}

impl VerificationReport {
    pub fn is_ok(&self) -> bool {
        self.size_ok && self.segments_ok && self.checksum_ok.unwrap_or(true)
    }
}

/// Normalize a user-provided checksum string (strips whitespace and optional `sha256:` prefix).
pub fn normalize_sha256(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_prefix = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .unwrap_or(trimmed);
    without_prefix.trim().to_ascii_lowercase()
}

/// Verify segment contiguity (no gaps, no incomplete cursors, covers `[0, expected_total)`).
pub fn check_segments_contiguous(segments: &[SegmentRecord], expected_total: Option<u64>) -> bool {
    if segments.is_empty() {
        return expected_total.unwrap_or(0) == 0;
    }

    let mut sorted: Vec<&SegmentRecord> = segments.iter().collect();
    sorted.sort_by_key(|s| s.start_byte);

    if sorted[0].start_byte != 0 {
        return false;
    }

    let mut prev_end: Option<u64> = None;
    for seg in &sorted {
        if seg.state != SegmentState::Completed {
            return false;
        }
        if let Some(end) = seg.end_byte {
            if seg.cursor_byte != end {
                return false;
            }
            if let Some(p) = prev_end {
                if seg.start_byte != p {
                    return false;
                }
            }
            prev_end = Some(end);
        } else if sorted.len() > 1 {
            return false;
        }
    }

    if let (Some(total), Some(end)) = (expected_total, prev_end) {
        if end != total {
            return false;
        }
    }
    true
}

/// Stream a file in 1 MiB chunks and compute its lowercase hex SHA-256 digest.
pub fn compute_file_sha256(path: &Path) -> Result<(u64, String)> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }

    Ok((size, hex))
}

pub fn verify_downloaded_file(
    path: &Path,
    expected_total: Option<u64>,
    expected_sha256: Option<&str>,
    segments: &[SegmentRecord],
) -> Result<VerificationReport> {
    let file_size = std::fs::metadata(path)?.len();
    let size_ok = expected_total.map(|t| file_size == t).unwrap_or(true);
    let segments_ok = check_segments_contiguous(segments, expected_total);

    // Short-circuit before hashing if file size already mismatches.
    if !size_ok {
        return Ok(VerificationReport {
            file_size,
            sha256: String::new(),
            size_ok: false,
            segments_ok,
            checksum_ok: None,
        });
    }

    let (_, sha256) = compute_file_sha256(path)?;
    let checksum_ok = expected_sha256
        .map(normalize_sha256)
        .filter(|s| !s.is_empty())
        .map(|expected| sha256 == expected);

    Ok(VerificationReport {
        file_size,
        sha256,
        size_ok,
        segments_ok,
        checksum_ok,
    })
}
