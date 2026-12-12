//! Text utilities shared by the ingestion pipelines.

use regex::Regex;
use std::sync::OnceLock;

fn slug_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^a-z0-9]+").unwrap())
}

fn multi_dash_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"-{2,}").unwrap())
}

/// Truncate to at most `n` **characters** (Python's `s[:n]` slices by code
/// point, not bytes).
pub fn head(value: &str, n: usize) -> &str {
    match value.char_indices().nth(n) {
        Some((idx, _)) => &value[..idx],
        None => value,
    }
}

/// URL-safe slug for a title (`"paper"` for empty slugs).
///
/// Port of `backend.pdf_extract.slugify`.
pub fn slugify(title: &str) -> String {
    let lowered = title.to_lowercase();
    let mut slug = slug_re().replace_all(&lowered, "-").to_string();
    slug = multi_dash_re().replace_all(&slug, "-").to_string();
    let trimmed: String = slug.trim_matches('-').chars().take(60).collect();
    let trimmed = trimmed.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "paper".to_string()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_basic() {
        assert_eq!(slugify("Hello, World!"), "hello-world");
        assert_eq!(
            slugify("A Fault-Localization Approach"),
            "a-fault-localization-approach"
        );
    }

    #[test]
    fn slugify_empty_and_punct_only() {
        assert_eq!(slugify(""), "paper");
        assert_eq!(slugify("!!!"), "paper");
    }

    #[test]
    fn slugify_truncates_at_60_chars() {
        let long = "a".repeat(50);
        let slug = slugify(&format!("{long}-b"));
        assert!(slug.len() <= 60);
    }
}
