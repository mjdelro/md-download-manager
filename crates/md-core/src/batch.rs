/// Expand multi-line URL text (including `[01-10]` or `[1-5]` numeric ranges)
/// into a deduplicated list of HTTP/HTTPS URLs.
pub fn expand_batch_urls(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let expanded = expand_single_pattern(trimmed);
        for url in expanded {
            if (url.starts_with("http://") || url.starts_with("https://")) && !out.contains(&url) {
                out.push(url);
            }
        }
    }
    out
}

fn expand_single_pattern(pattern: &str) -> Vec<String> {
    let (Some(open), Some(close)) = (pattern.find('['), pattern.find(']')) else {
        return vec![pattern.to_string()];
    };
    if close <= open + 1 {
        return vec![pattern.to_string()];
    }

    let inner = &pattern[open + 1..close];
    let Some((start_s, end_s)) = inner.split_once('-') else {
        return vec![pattern.to_string()];
    };
    let (Ok(start), Ok(end)) = (start_s.trim().parse::<u32>(), end_s.trim().parse::<u32>()) else {
        return vec![pattern.to_string()];
    };
    if end < start || (end - start) > 500 {
        return vec![pattern.to_string()];
    }

    let width = if start_s.trim().starts_with('0') && start_s.trim().len() > 1 {
        start_s.trim().len()
    } else {
        0
    };

    let prefix = &pattern[..open];
    let suffix = &pattern[close + 1..];
    let mut results = Vec::with_capacity((end - start + 1) as usize);
    for n in start..=end {
        let formatted = if width > 0 {
            format!("{n:0width$}")
        } else {
            n.to_string()
        };
        let next = format!("{prefix}{formatted}{suffix}");
        // Recursively expand any additional `[a-b]` bracket in the suffix.
        if next.contains('[') && next.contains(']') {
            results.extend(expand_single_pattern(&next));
        } else {
            results.push(next);
        }
    }
    results
}
