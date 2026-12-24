use std::path::Path;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::{CoreError, Result};

/// Normalized output returned by a sandboxed site extractor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractedLink {
    pub url: String,
    pub filename: Option<String>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    pub mirror_urls: Vec<String>,
}

/// Extension boundary for site extractors (declarative JSON rules today; WASM backends can implement this trait later).
pub trait SiteExtractor: Send + Sync {
    fn name(&self) -> &str;
    fn matches(&self, url: &Url) -> bool;
    fn extract(&self, url: &Url) -> Option<ExtractedLink>;
}

/// Safe, declarative host rule loaded from `extractors.json` (no shell execution, no arbitrary code).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExtractorRule {
    pub name: String,
    /// Exact host or suffix match (e.g. `"example.com"` matches `"cdn.example.com"`).
    pub host_pattern: String,
    /// Optional path substring required to match.
    #[serde(default)]
    pub path_contains: Option<String>,
    /// Optional query parameter whose value should be appended/used as the filename.
    #[serde(default)]
    pub filename_param: Option<String>,
    /// Optional Referer header to apply for matched hosts.
    #[serde(default)]
    pub referer: Option<String>,
    /// Optional User-Agent override for matched hosts.
    #[serde(default)]
    pub user_agent: Option<String>,
    /// Optional host rewrite (e.g. `"old.cdn.example"` -> `"fast.cdn.example"`).
    #[serde(default)]
    pub rewrite_host: Option<String>,
    /// Optional extra mirror hosts to populate `mirror_urls`.
    #[serde(default)]
    pub mirror_hosts: Vec<String>,
}

impl SiteExtractor for ExtractorRule {
    fn name(&self) -> &str {
        &self.name
    }

    fn matches(&self, url: &Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let host_l = host.to_ascii_lowercase();
        let pat_l = self.host_pattern.trim().trim_start_matches('.').to_ascii_lowercase();
        if pat_l.is_empty() {
            return false;
        }
        let host_ok = host_l == pat_l || host_l.ends_with(&format!(".{pat_l}"));
        if !host_ok {
            return false;
        }
        if let Some(sub) = &self.path_contains
            && !sub.is_empty()
            && !url.path().contains(sub.as_str())
        {
            return false;
        }
        true
    }

    fn extract(&self, url: &Url) -> Option<ExtractedLink> {
        if !self.matches(url) {
            return None;
        }

        let mut target = url.clone();
        if let Some(new_host) = &self.rewrite_host
            && !new_host.trim().is_empty()
            && target.set_host(Some(new_host.trim())).is_err()
        {
            return None;
        }

        let filename = self.filename_param.as_deref().and_then(|param| {
            url.query_pairs()
                .find(|(k, _)| k == param)
                .and_then(|(_, v)| {
                    let s = v.trim();
                    if s.is_empty() || s.contains('/') || s.contains('\\') || s.contains('\0') {
                        return None;
                    }
                    let name = std::path::Path::new(s).file_name()?.to_str()?;
                    if name.is_empty() || name == "." || name == ".." {
                        None
                    } else {
                        Some(name.to_string())
                    }
                })
        });

        let mut mirror_urls: Vec<String> = Vec::new();
        for mirror_host in &self.mirror_hosts {
            let trimmed = mirror_host.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut m = url.clone();
            if m.set_host(Some(trimmed)).is_ok() {
                let s = m.to_string();
                if s != target.as_str() && !mirror_urls.contains(&s) {
                    mirror_urls.push(s);
                }
            }
        }

        Some(ExtractedLink {
            url: target.to_string(),
            filename,
            referer: self.referer.clone(),
            user_agent: self.user_agent.clone(),
            mirror_urls,
        })
    }
}

/// Registry holding loaded declarative extractors.
#[derive(Default)]
pub struct ExtractorRegistry {
    extractors: Vec<Box<dyn SiteExtractor>>,
}

impl ExtractorRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<E: SiteExtractor + 'static>(&mut self, extractor: E) {
        self.extractors.push(Box::new(extractor));
    }

    pub fn len(&self) -> usize {
        self.extractors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.extractors.is_empty()
    }

    /// Load declarative rules from a JSON array string (rejects invalid JSON loudly).
    pub fn from_json_str(raw: &str) -> Result<Self> {
        let rules: Vec<ExtractorRule> = serde_json::from_str(raw)
            .map_err(|e| CoreError::InvalidConfig(format!("Invalid extractor rules JSON: {e}")))?;
        let mut reg = Self::new();
        for rule in rules {
            reg.register(rule);
        }
        Ok(reg)
    }

    /// Load rules from `path` if it exists; returns an empty registry if missing.
    pub fn load_file(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Ok(Self::new());
        }
        let raw = std::fs::read_to_string(path)?;
        Self::from_json_str(&raw)
    }

    /// Return the first matching extractor output for `raw_url`.
    pub fn resolve(&self, raw_url: &str) -> Option<ExtractedLink> {
        let parsed = Url::parse(raw_url).ok()?;
        for ext in &self.extractors {
            if let Some(out) = ext.extract(&parsed) {
                return Some(out);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_extractor_matches_subdomain_rewrites_and_adds_mirrors() {
        let json = r#"[
            {
                "name": "Example CDN",
                "host_pattern": "example.com",
                "path_contains": "/dl/",
                "filename_param": "name",
                "referer": "https://example.com/",
                "rewrite_host": "fast.example.com",
                "mirror_hosts": ["m1.example.com", "m2.example.com"]
            }
        ]"#;
        let reg = ExtractorRegistry::from_json_str(json).unwrap();
        let res = reg
            .resolve("https://cdn.example.com/dl/blob?name=archive.zip&t=1")
            .expect("should match");
        assert_eq!(res.url, "https://fast.example.com/dl/blob?name=archive.zip&t=1");
        assert_eq!(res.filename.as_deref(), Some("archive.zip"));
        assert_eq!(res.referer.as_deref(), Some("https://example.com/"));
        assert_eq!(res.mirror_urls.len(), 2);

        // Non-matching path returns None.
        assert!(reg.resolve("https://cdn.example.com/other/file").is_none());
        // Unrelated host returns None.
        assert!(reg.resolve("https://notexample.org/dl/file").is_none());
    }

    #[test]
    fn invalid_json_is_rejected() {
        assert!(ExtractorRegistry::from_json_str("{not json").is_err());
    }
}
