use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256};

use crate::error::Result;
use crate::models::{SegmentRecord, SegmentState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecksumKind {
    Sha256,
    Blake3,
    Sha1,
    Md5,
    Crc32,
}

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

/// Parse an expected checksum string with optional algorithm prefix (`sha256:`, `blake3:`, `sha1:`, `md5:`, `crc32:`).
/// Infers algorithm from hex length when no prefix is given (64=SHA-256, 40=SHA-1, 32=MD5, 8=CRC32).
pub fn parse_checksum(raw: &str) -> Option<(ChecksumKind, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("sha256:") {
        return Some((ChecksumKind::Sha256, rest.trim().to_string()));
    }
    if let Some(rest) = lower.strip_prefix("blake3:").or_else(|| lower.strip_prefix("b3:")) {
        return Some((ChecksumKind::Blake3, rest.trim().to_string()));
    }
    if let Some(rest) = lower.strip_prefix("sha1:") {
        return Some((ChecksumKind::Sha1, rest.trim().to_string()));
    }
    if let Some(rest) = lower.strip_prefix("md5:") {
        return Some((ChecksumKind::Md5, rest.trim().to_string()));
    }
    if let Some(rest) = lower.strip_prefix("crc32:") {
        return Some((ChecksumKind::Crc32, rest.trim().to_string()));
    }

    let hex_only = lower.chars().all(|c| c.is_ascii_hexdigit());
    if !hex_only {
        return None;
    }
    match lower.len() {
        64 => Some((ChecksumKind::Sha256, lower)),
        40 => Some((ChecksumKind::Sha1, lower)),
        32 => Some((ChecksumKind::Md5, lower)),
        8 => Some((ChecksumKind::Crc32, lower)),
        _ => None,
    }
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
            if let Some(p) = prev_end
                && seg.start_byte != p {
                    return false;
                }
            prev_end = Some(end);
        } else if sorted.len() > 1 {
            return false;
        } else if let Some(total) = expected_total
            && seg.cursor_byte != total
        {
            return false;
        }
    }

    if let (Some(total), Some(end)) = (expected_total, prev_end)
        && end != total {
            return false;
        }
    true
}

fn to_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            if c & 1 != 0 {
                c = (c >> 1) ^ 0xEDB8_8320;
            } else {
                c >>= 1;
            }
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        let idx = ((crc ^ b as u32) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    crc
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

    Ok((size, to_hex(&hasher.finalize())))
}

/// Stream a file once using a pipelined reader thread (double-buffered 1 MiB chunks)
/// to overlap disk I/O with SHA-256 plus optional BLAKE3, SHA-1, MD5, or CRC32 hashing.
pub fn compute_file_hashes(path: &Path, extra: Option<ChecksumKind>) -> Result<(u64, String, Option<String>)> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();

    let (tx, rx) = std::sync::mpsc::sync_channel::<std::io::Result<Vec<u8>>>(2);
    let reader_handle = std::thread::Builder::new()
        .name("md-hash-reader".to_string())
        .spawn(move || {
            let mut reader = BufReader::with_capacity(1024 * 1024, file);
            loop {
                let mut buf = vec![0u8; 1024 * 1024];
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.truncate(n);
                        if tx.send(Ok(buf)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        })
        .ok();

    let mut sha256 = Sha256::new();
    let mut blake3_h = (extra == Some(ChecksumKind::Blake3)).then(blake3::Hasher::new);
    let mut sha1 = (extra == Some(ChecksumKind::Sha1)).then(Sha1::new);
    let mut md5 = (extra == Some(ChecksumKind::Md5)).then(Md5::new);
    let mut crc: u32 = 0xFFFF_FFFF;
    let do_crc = extra == Some(ChecksumKind::Crc32);

    while let Ok(chunk_res) = rx.recv() {
        let chunk = chunk_res?;
        let slice = chunk.as_slice();
        sha256.update(slice);
        if let Some(ref mut h) = blake3_h {
            h.update(slice);
        }
        if let Some(ref mut h) = sha1 {
            h.update(slice);
        }
        if let Some(ref mut h) = md5 {
            h.update(slice);
        }
        if do_crc {
            crc = crc32_update(crc, slice);
        }
    }

    if let Some(handle) = reader_handle {
        let _ = handle.join();
    }

    let sha256_hex = to_hex(&sha256.finalize());
    let extra_hex = match extra {
        Some(ChecksumKind::Sha256) => Some(sha256_hex.clone()),
        Some(ChecksumKind::Blake3) => blake3_h.map(|h| h.finalize().to_hex().to_string()),
        Some(ChecksumKind::Sha1) => sha1.map(|h| to_hex(&h.finalize())),
        Some(ChecksumKind::Md5) => md5.map(|h| to_hex(&h.finalize())),
        Some(ChecksumKind::Crc32) => Some(format!("{:08x}", !crc)),
        None => None,
    };

    Ok((size, sha256_hex, extra_hex))
}

pub fn verify_downloaded_file(
    path: &Path,
    expected_total: Option<u64>,
    expected_checksum: Option<&str>,
    segments: &[SegmentRecord],
) -> Result<VerificationReport> {
    let file_size = std::fs::metadata(path)?.len();
    let size_ok = expected_total.map(|t| file_size == t).unwrap_or(true);
    // Stream downloads (HLS/DASH) complete without byte-range SegmentRecords.
    let segments_ok = if segments.is_empty() {
        true
    } else {
        check_segments_contiguous(segments, expected_total)
    };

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

    let parsed = expected_checksum.and_then(parse_checksum);
    let extra_kind = parsed.as_ref().map(|(k, _)| *k);
    let (_, sha256, extra_hex) = compute_file_hashes(path, extra_kind)?;
    let checksum_ok = match (parsed, extra_hex) {
        (Some((_, expected)), Some(actual)) => Some(actual == expected),
        _ => None,
    };

    Ok(VerificationReport {
        file_size,
        sha256,
        size_ok,
        segments_ok,
        checksum_ok,
    })
}

/// Apply the outcome of a verification task onto a `DownloadRecord`.
pub(crate) fn apply_verification_report(
    record: &mut crate::models::DownloadRecord,
    res: std::result::Result<Result<VerificationReport>, tokio::task::JoinError>,
) {
    use crate::models::VerificationStatus;
    match res {
        Ok(Ok(report)) => {
            record.actual_sha256 = Some(report.sha256.clone());
            if !report.size_ok {
                record.verification_status = VerificationStatus::Failed;
                record.error_message = Some(format!(
                    "size mismatch: expected {:?} bytes, got {} bytes",
                    record.total_bytes, report.file_size
                ));
            } else if !report.segments_ok {
                record.verification_status = VerificationStatus::Failed;
                record.error_message =
                    Some("segment integrity check failed (gap or incomplete range)".to_string());
            } else if report.checksum_ok == Some(false) {
                record.verification_status = VerificationStatus::Failed;
                record.error_message = Some(format!(
                    "SHA-256 mismatch (got {})",
                    &report.sha256[..report.sha256.len().min(16)]
                ));
            } else if report.checksum_ok == Some(true) {
                record.verification_status = VerificationStatus::ChecksumVerified;
            } else {
                record.verification_status = VerificationStatus::Verified;
            }
        }
        Ok(Err(e)) => {
            record.verification_status = VerificationStatus::Failed;
            record.error_message = Some(format!("verification error: {e}"));
        }
        Err(e) => {
            record.verification_status = VerificationStatus::Failed;
            record.error_message = Some(format!("verification task failed: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipelined_hashes_match_known_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.bin");
        // Multi-chunk (>2 MiB) payload to exercise the double-buffered reader thread.
        let data = vec![b'A'; 2 * 1024 * 1024 + 123];
        std::fs::write(&path, &data).unwrap();

        let expected_sha256 = to_hex(&Sha256::digest(&data));
        let expected_blake3 = blake3::hash(&data).to_hex().to_string();

        let (sz, sha, b3) = compute_file_hashes(&path, Some(ChecksumKind::Blake3)).unwrap();
        assert_eq!(sz, data.len() as u64);
        assert_eq!(sha, expected_sha256);
        assert_eq!(b3.as_deref(), Some(expected_blake3.as_str()));

        let (_, _, crc) = compute_file_hashes(&path, Some(ChecksumKind::Crc32)).unwrap();
        assert_eq!(crc.as_deref().map(str::len), Some(8));
    }

    #[test]
    fn verify_downloaded_file_allows_empty_segments_for_streams() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stream.mp4");
        std::fs::write(&path, b"hello stream").unwrap();
        let report = verify_downloaded_file(&path, Some(12), None, &[]).unwrap();
        assert!(report.size_ok);
        assert!(report.segments_ok);
    }
}
