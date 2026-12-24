use std::collections::HashSet;

const MAX_BATCH_URLS: usize = 2_000;

/// Expand multi-line URL text (including `[01-10]` or `[1-5]` numeric ranges)
/// into a deduplicated list of HTTP/HTTPS URLs.
pub fn expand_batch_urls(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut expanded = Vec::new();
        expand_single_pattern(trimmed, &mut expanded, MAX_BATCH_URLS.saturating_sub(out.len()));
        for url in expanded {
            if (url.starts_with("http://") || url.starts_with("https://")) && seen.insert(url.clone()) {
                out.push(url);
                if out.len() >= MAX_BATCH_URLS {
                    return out;
                }
            }
        }
    }
    out
}

fn expand_single_pattern(pattern: &str, out: &mut Vec<String>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    // Search for `[` after the URL authority so IPv6 hosts like `http://[::1]/...` are preserved.
    let search_from = pattern
        .find("://")
        .and_then(|scheme_end| {
            let after_scheme = scheme_end + 3;
            pattern[after_scheme..].find('/').map(|slash| after_scheme + slash)
        })
        .unwrap_or(0);
    let Some(rel_open) = pattern[search_from..].find('[') else {
        out.push(pattern.to_string());
        return;
    };
    let open = search_from + rel_open;
    let Some(rel_close) = pattern[open + 1..].find(']') else {
        out.push(pattern.to_string());
        return;
    };
    let close = open + 1 + rel_close;
    if close <= open + 1 {
        out.push(pattern.to_string());
        return;
    }

    let inner = &pattern[open + 1..close];
    let Some((start_s, end_s)) = inner.split_once('-') else {
        out.push(pattern.to_string());
        return;
    };
    let (Ok(start), Ok(end)) = (start_s.trim().parse::<u32>(), end_s.trim().parse::<u32>()) else {
        out.push(pattern.to_string());
        return;
    };
    if end < start || (end - start) > 500 {
        out.push(pattern.to_string());
        return;
    }

    let width = if start_s.trim().starts_with('0') && start_s.trim().len() > 1 {
        start_s.trim().len()
    } else {
        0
    };

    let prefix = &pattern[..open];
    let suffix = &pattern[close + 1..];
    for n in start..=end {
        if out.len() >= limit {
            return;
        }
        let formatted = if width > 0 {
            format!("{n:0width$}")
        } else {
            n.to_string()
        };
        let next = format!("{prefix}{formatted}{suffix}");
        if next[prefix.len() + formatted.len()..].contains('[') {
            expand_single_pattern(&next, out, limit);
        } else {
            out.push(next);
        }
    }
}
