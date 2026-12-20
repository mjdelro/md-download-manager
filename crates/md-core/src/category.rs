use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Compressed,
    Documents,
    Music,
    Programs,
    Video,
    General,
}

impl Category {
    pub const ALL: [Self; 6] = [
        Self::Compressed,
        Self::Documents,
        Self::Music,
        Self::Programs,
        Self::Video,
        Self::General,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compressed => "compressed",
            Self::Documents => "documents",
            Self::Music => "music",
            Self::Programs => "programs",
            Self::Video => "video",
            Self::General => "general",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Compressed => "Compressed",
            Self::Documents => "Documents",
            Self::Music => "Music",
            Self::Programs => "Programs",
            Self::Video => "Video",
            Self::General => "General",
        }
    }

    pub fn folder_name(self) -> &'static str {
        match self {
            Self::Compressed => "Compressed",
            Self::Documents => "Documents",
            Self::Music => "Music",
            Self::Programs => "Programs",
            Self::Video => "Video",
            Self::General => "",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "compressed" => Self::Compressed,
            "documents" => Self::Documents,
            "music" => Self::Music,
            "programs" => Self::Programs,
            "video" => Self::Video,
            _ => Self::General,
        }
    }

    pub fn default_extensions(self) -> &'static [&'static str] {
        match self {
            Self::Compressed => &["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst", "tgz", "tbz2"],
            Self::Documents => &[
                "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "csv", "epub",
                "rtf", "odt",
            ],
            Self::Music => &["mp3", "wav", "flac", "ogg", "opus", "aac", "m4a", "wma", "aiff"],
            Self::Programs => &[
                "exe", "msi", "dmg", "pkg", "deb", "rpm", "appimage", "flatpak", "apk", "iso",
                "img", "sh",
            ],
            Self::Video => &[
                "mp4", "mkv", "webm", "avi", "mov", "flv", "wmv", "m4v", "ts", "m3u8",
            ],
            Self::General => &[],
        }
    }

    /// Normalize a single user-entered extension (strips leading dots, whitespace, lowercases).
    pub fn normalize_extension(raw: &str) -> Option<String> {
        let cleaned = raw.trim().trim_start_matches('.').to_ascii_lowercase();
        if cleaned.is_empty()
            || !cleaned
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '+')
        {
            None
        } else {
            Some(cleaned)
        }
    }

    /// Infer category from a filename extension using default mappings.
    pub fn from_filename(filename: &str) -> Self {
        let ext = Path::new(filename)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        for cat in [
            Self::Compressed,
            Self::Documents,
            Self::Music,
            Self::Programs,
            Self::Video,
        ] {
            if cat.default_extensions().contains(&ext.as_str()) {
                return cat;
            }
        }
        Self::General
    }

    /// Infer category using custom extension overrides (falling back to defaults per category).
    pub fn from_filename_with_map(
        filename: &str,
        custom: &HashMap<Category, Vec<String>>,
    ) -> Self {
        let ext = Path::new(filename)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext.is_empty() {
            return Self::General;
        }

        for cat in [
            Self::Compressed,
            Self::Documents,
            Self::Music,
            Self::Programs,
            Self::Video,
        ] {
            if let Some(list) = custom.get(&cat) {
                if list.iter().any(|e| e.eq_ignore_ascii_case(&ext)) {
                    return cat;
                }
            } else if cat.default_extensions().contains(&ext.as_str()) {
                return cat;
            }
        }
        Self::General
    }

    /// Append the category subfolder when `base_dir` doesn't already end with it.
    pub fn save_dir_for(self, base_dir: &Path) -> PathBuf {
        let sub = self.folder_name();
        if sub.is_empty() {
            return base_dir.to_path_buf();
        }
        if base_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.eq_ignore_ascii_case(sub))
            .unwrap_or(false)
        {
            base_dir.to_path_buf()
        } else {
            base_dir.join(sub)
        }
    }
}
