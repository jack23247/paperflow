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

/// Ligatures and the typographic punctuation that has a plain equivalent.
///
/// Guillemets, primes and mathematical symbols are absent on purpose: they are
/// chosen by the author rather than left behind by a word processor, and there
/// is no ASCII character that means the same thing.
fn folded(ch: char) -> Option<&'static str> {
    Some(match ch {
        // Ligatures, including the two with no single-letter equivalent.
        '\u{fb00}' => "ff",
        '\u{fb01}' => "fi",
        '\u{fb02}' => "fl",
        '\u{fb03}' => "ffi",
        '\u{fb04}' => "ffl",
        '\u{fb05}' | '\u{fb06}' => "st",
        // Quotes and apostrophes, in every form a word processor reaches for.
        '\u{2018}' | '\u{2019}' | '\u{201b}' | '\u{201a}' => "'",
        '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{201f}' => "\"",
        // Hyphens, dashes and the minus sign.
        '\u{2010}'..='\u{2015}' | '\u{2212}' => "-",
        '\u{2026}' => "...",
        // Space widths that are not a plain space: a no-break space survives
        // extraction as itself and defeats justified text.
        '\u{00a0}'
        | '\u{1680}'
        | '\u{2000}'..='\u{200a}'
        | '\u{202f}'
        | '\u{205f}'
        | '\u{3000}' => " ",
        _ => return None,
    })
}

/// Characters that carry no visible glyph, or that a bidi control would let an
/// upload reorder the page with.
fn invisible(ch: char) -> bool {
    // The newline and the tab are what Markdown is written in.
    if ch == '\n' || ch == '\t' {
        return false;
    }
    matches!(ch,
        // C0 and C1 controls.
        '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}'
        // Soft hyphen, zero-width and bidi marks, word joiner.
        | '\u{00ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
        | '\u{180e}' | '\u{034f}'
        // Interlinear annotations, non-characters and the replacement char.
        | '\u{fff9}'..='\u{fffb}' | '\u{fffe}' | '\u{ffff}' | '\u{fffd}'
        // Private use, where an embedded font parks glyphs it invented.
        | '\u{e000}'..='\u{f8ff}'
        // Tag characters, used to hide text from spell checkers and search.
        | '\u{e0001}' | '\u{e0020}'..='\u{e007f}'
        // Supplementary private use.
        | '\u{f0000}'..='\u{ffffd}' | '\u{100000}'..='\u{10fffd}'
    )
}

/// Markdown with invisible characters removed and typographic punctuation
/// folded to ASCII.
///
/// Every generated document goes through this on the way out, so the character
/// set of a page never depends on which ingestion produced it. Markdown
/// structure survives: the newline, the tab and the pipe that separate tables
/// are left alone.
///
/// Deliberately kept: accented letters, non-Latin scripts and mathematical
/// symbols. Those are content, and folding them would rewrite the paper rather
/// than clean it up — a paper in Greek stays in Greek.
pub fn strip_unicode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if let Some(replacement) = folded(ch) {
            out.push_str(replacement);
            continue;
        }
        // The separators a word processor uses for a line break become a
        // newline: dropping them would run two lines together.
        if ch == '\u{2028}' || ch == '\u{2029}' {
            out.push('\n');
            continue;
        }
        if invisible(ch) {
            continue;
        }
        out.push(ch);
    }
    out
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

    #[test]
    fn ligatures_become_their_letters() {
        assert_eq!(strip_unicode("ﬁle ﬂag oﬀ ﬃ ﬄ"), "file flag off ffi ffl");
        assert_eq!(strip_unicode("\u{fb05}\u{fb06}"), "stst");
    }

    #[test]
    fn curly_quotes_become_straight_ones() {
        assert_eq!(
            strip_unicode("“quoted” and ‘single’"),
            "\"quoted\" and 'single'"
        );
        assert_eq!(strip_unicode("don’t"), "don't");
    }

    #[test]
    fn dashes_and_the_ellipsis_become_ascii() {
        assert_eq!(strip_unicode("a — b – c"), "a - b - c");
        assert_eq!(strip_unicode("wait…"), "wait...");
        assert_eq!(strip_unicode("non\u{2011}breaking"), "non-breaking");
    }

    #[test]
    fn exotic_spaces_become_a_plain_space() {
        assert_eq!(strip_unicode("a\u{00a0}b"), "a b");
        assert_eq!(strip_unicode("a\u{2009}b"), "a b");
        assert_eq!(strip_unicode("a\u{3000}b"), "a b");
    }

    #[test]
    fn invisible_characters_are_dropped() {
        assert_eq!(strip_unicode("a\u{200b}b"), "ab");
        assert_eq!(strip_unicode("\u{feff}title"), "title");
        assert_eq!(strip_unicode("soft\u{00ad}hyphen"), "softhyphen");
        assert_eq!(strip_unicode("bell\u{0007}char"), "bellchar");
        assert_eq!(strip_unicode("\u{e000}private"), "private");
        assert_eq!(strip_unicode("bad\u{fffd}char"), "badchar");
        assert_eq!(strip_unicode("left\u{202e}to right"), "leftto right");
    }

    #[test]
    fn the_characters_markdown_is_written_in_survive() {
        // Dropping these would flatten every document.
        let table = "# Head\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";
        assert_eq!(strip_unicode(table), table);
        assert_eq!(strip_unicode("a\tb"), "a\tb");
    }

    #[test]
    fn line_separators_become_newlines_rather_than_vanishing() {
        assert_eq!(strip_unicode("a\u{2028}b"), "a\nb");
    }

    #[test]
    fn content_that_is_meant_to_be_there_is_left_alone() {
        // Accents, non-Latin scripts and mathematics are content, not litter.
        assert_eq!(strip_unicode("café naïve"), "café naïve");
        assert_eq!(strip_unicode("日本語の論文"), "日本語の論文");
        assert_eq!(strip_unicode("α β γ"), "α β γ");
        assert_eq!(strip_unicode("a × b ≤ c ± d°"), "a × b ≤ c ± d°");
    }

    #[test]
    fn plain_ascii_passes_through_unchanged() {
        let plain = "# Title\n\nSome *body* with a `code span`.\n";
        assert_eq!(strip_unicode(plain), plain);
    }

    #[test]
    fn an_empty_document_stays_empty() {
        assert_eq!(strip_unicode(""), "");
    }
}
