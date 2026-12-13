//! Optional LLM cleanup of the Markdown extracted from paper PDFs (port of
//! `backend/md_clean.py`).
//!
//! pdfmd extraction already produces good Markdown; what the PDF
//! layout leaves behind is page furniture: repeated running headers and
//! footers, standalone page-number lines, verbatim duplicated lines, and
//! occasional structural damage.
//!
//! When an OpenAI-compatible endpoint is configured (the same ``OPENAI_*``
//! settings as summarization), [`MarkdownCleaner`] sends the extracted body to
//! the model with a conservative "remove furniture only" prompt. The reply is
//! accepted only if it passes structural guardrails (the generation finished
//! cleanly, the length is close to the original, the heading lines survived).
//! Any failure or guard violation returns `None` so the raw Markdown publishes
//! unchanged — cleanup can never lose or alter content.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use paperflow_core::config::Settings;
use regex::Regex;

use crate::llm::{reply_content, reply_finish_reason, LlmClient};

/// Bodies longer than this skip cleanup entirely: they would not fit the
/// model's context window together with its own echo of the document.
pub const MAX_CLEANUP_CHARS: usize = 100_000;

/// The model must echo the document, only smaller by the removed furniture.
const MIN_OUTPUT_RATIO: f64 = 0.80;
const MAX_OUTPUT_RATIO: f64 = 1.05;

/// Heading lines must survive cleanup almost intact.
const HEADING_MIN_FRACTION: f64 = 0.90;

/// Completion budget for the echoed document. With thinking disabled the
/// reply is essentially the input, so this is generous.
pub const MAX_COMPLETION_TOKENS: i64 = 32_000;

/// Timeout for the (much larger than a summary) cleanup call.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(900);

const SYSTEM_PROMPT: &str = concat!(
    "You are a post-processor for Markdown extracted from academic PDFs.\n",
    "The user message contains the complete Markdown body of one paper.\n",
    "Remove only the page furniture left over from the PDF layout:\n",
    "1. Repeated running headers and footers: standalone lines or short blocks\n",
    "   that contain only author names, journal or venue names, the paper title,\n",
    "   or a section name and that reappear on many pages.\n",
    "2. Standalone page-number lines: bare numbers, \"N / M\", \"Page N\", dotted\n",
    "   leaders.\n",
    "3. Lines or paragraphs that are duplicated verbatim more than once.\n",
    "4. Stray non-text extraction artifacts (form feeds, isolated symbols).\n",
    "You may also repair extraction damage that broke Markdown structure: close an\n",
    "unclosed code fence left open by a page break, or fix a malformed table row\n",
    "split across a page break.\n",
    "Never change, add, reorder, merge, summarize, rewrite, paraphrase, translate\n",
    "or invent any content. Preserve every word, number, symbol, citation, heading\n",
    "and reference exactly, and keep all Markdown structure you do not remove.\n",
    "Output only the cleaned Markdown, with no commentary.\n",
);

fn heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\s*#{1,6}\s").unwrap())
}

/// Client for the conservative cleanup pass over extracted Markdown.
pub struct MarkdownCleaner {
    client: LlmClient,
}

impl MarkdownCleaner {
    pub fn new(settings: &Settings) -> Self {
        Self {
            client: LlmClient::new(settings, DEFAULT_TIMEOUT),
        }
    }

    /// Test seam: build over an injected client (the Python constructor took
    /// the HTTP client as an argument, which the tests replaced).
    pub fn with_client(client: LlmClient) -> Self {
        Self { client }
    }

    pub fn is_configured(&self) -> bool {
        self.client.is_configured()
    }

    /// Return the cleaned body, or `None` to publish the raw Markdown.
    ///
    /// `None` covers both "cleanup is unavailable" (not configured or the
    /// body is too large) and "the reply failed the guardrails" (truncated,
    /// length drift, lost headings, transport/HTTP/JSON errors).
    pub fn clean(&self, body_markdown: &str) -> Option<String> {
        if !self.client.is_configured() {
            return None;
        }
        let body_chars = body_markdown.chars().count();
        if body_chars > MAX_CLEANUP_CHARS {
            tracing::info!(
                "Markdown cleanup skipped: {body_chars} chars exceeds {MAX_CLEANUP_CHARS}"
            );
            return None;
        }
        if body_markdown.trim().is_empty() {
            return None;
        }

        let payload = serde_json::json!({
            "model": self.client.model(),
            "max_tokens": MAX_COMPLETION_TOKENS,
            "temperature": 0,
            // The endpoint serves a reasoning model. Without this the model
            // spends its whole budget on hidden reasoning and returns an empty
            // (truncated) reply; with it, it echoes the document directly.
            "chat_template_kwargs": {"enable_thinking": false},
            "messages": [
                {"role": "system", "content": SYSTEM_PROMPT},
                {"role": "user", "content": body_markdown},
            ],
        });
        let data = match self.client.chat(&payload) {
            Ok(data) => data,
            Err(exc) => {
                // Any LLM failure must not break ingestion.
                tracing::warn!("Markdown cleanup failed: {exc}");
                return None;
            }
        };

        let text = reply_content(&data);
        let text = text.trim().to_string();
        if text.is_empty() {
            tracing::warn!("Markdown cleanup returned an empty reply");
            return None;
        }
        let finish_reason = reply_finish_reason(&data);
        if finish_reason.as_deref() != Some("stop") {
            tracing::warn!("Markdown cleanup rejected: finish_reason={finish_reason:?}");
            return None;
        }

        let out_chars = text.chars().count();
        let ratio = out_chars as f64 / body_chars as f64;
        if !(MIN_OUTPUT_RATIO..=MAX_OUTPUT_RATIO).contains(&ratio) {
            tracing::warn!(
                "Markdown cleanup rejected: output length ratio {ratio:.3} outside [{MIN_OUTPUT_RATIO:.2}, {MAX_OUTPUT_RATIO:.2}]"
            );
            return None;
        }

        let in_headings = heading_re().find_iter(body_markdown).count();
        if in_headings > 0 {
            let out_headings = heading_re().find_iter(&text).count();
            if (out_headings as f64) < HEADING_MIN_FRACTION * in_headings as f64 {
                tracing::warn!(
                    "Markdown cleanup rejected: heading lines dropped from {in_headings} to {out_headings}"
                );
                return None;
            }
        }
        Some(text)
    }
}

/// The anchor [`cleanup_disclaimer`] points at, and the id the summary at the
/// end of the page carries.
pub const NOTICE_ID: &str = "model-changes";

/// Content lines of a body: trailing whitespace normalized, blank lines
/// dropped.
///
/// Blank lines carry no text, so counting them would let whitespace churn read
/// as an adjustment; the cleanup pass also trims its reply, which would
/// otherwise register as a change on every ingestion.
fn content_lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect()
}

/// How many content lines disappeared and how many appeared, comparing two
/// bodies as multisets of lines.
///
/// A multiset rather than a positional diff because the cleanup contract is
/// removal-only: the interesting number is `removed`, and a non-zero `added`
/// means the model wrote something it was told not to, which the notice then
/// reports instead of hiding.
fn count_changes(original: &str, cleaned: &str) -> (usize, usize) {
    let mut before: HashMap<&str, usize> = HashMap::new();
    for line in content_lines(original) {
        *before.entry(line).or_default() += 1;
    }
    let mut after: HashMap<&str, usize> = HashMap::new();
    for line in content_lines(cleaned) {
        *after.entry(line).or_default() += 1;
    }
    let removed = before.iter().fold(0usize, |total, (line, count)| {
        total + count.saturating_sub(after.get(line).copied().unwrap_or(0))
    });
    let added = after.iter().fold(0usize, |total, (line, count)| {
        total + count.saturating_sub(before.get(line).copied().unwrap_or(0))
    });
    (removed, added)
}

fn lines_word(count: usize) -> &'static str {
    if count == 1 {
        "line"
    } else {
        "lines"
    }
}

/// The disclosure published under "Full Text": what the model was instructed
/// to do, and a link to the measured summary at the very end of the page.
///
/// A paper runs to thousands of lines, so this is the half a reader meets
/// first; the counts sit at the finish and [`NOTICE_ID`] is where they join.
pub fn cleanup_disclaimer() -> String {
    format!(
        "This text was adjusted by an AI model after extraction. It is instructed to remove only \
         page furniture left over from the PDF layout, such as running headers, footers, page \
         numbers and duplicated lines, and never to rewrite, reorder, summarize or invent \
         content. [See the summary of changes at the end.](#{NOTICE_ID})"
    )
}

/// The measured summary published at the very end of the page, or `None` when
/// the cleanup pass adjusted nothing.
///
/// The counts are measured by comparing the two bodies rather than asked of the
/// model. The cleanup prompt requires the reply to be *only* the cleaned
/// Markdown, so the model cannot also report what it did, and a comparison
/// cannot be talked into understating.
///
/// The heading is raw HTML because the anchor has to reach the page: comrak
/// does not derive ids from headings, and the site generator renders with raw
/// HTML enabled. The text is ASCII on purpose, since generated Markdown goes
/// through [`paperflow_core::text::strip_unicode`], which folds typographic
/// punctuation.
pub fn cleanup_summary(original: &str, cleaned: &str) -> Option<String> {
    let (removed, added) = count_changes(original, cleaned);
    if removed == 0 && added == 0 {
        return None;
    }
    let mut changes = Vec::new();
    if removed > 0 {
        changes.push(format!("- {removed} {} removed", lines_word(removed)));
    }
    if added > 0 {
        changes.push(format!("- {added} {} added", lines_word(added)));
    }
    let mut out = vec![
        format!("<h3 id=\"{NOTICE_ID}\">Summary of changes</h3>"),
        String::new(),
        "Measured by comparing the cleaned text with the extracted one, not reported by the \
         model."
            .to_string(),
        String::new(),
    ];
    out.extend(changes);
    Some(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unchanged_body_gets_no_summary() {
        let body = "# Intro\n\nSome text.\n";
        assert_eq!(cleanup_summary(body, body), None);
    }

    #[test]
    fn a_trim_or_blank_line_change_is_not_an_adjustment() {
        // The pass trims its reply, and blank lines carry no text.
        let original = "\n\n# Intro\n\nSome text.\n   \n\n";
        let cleaned = "# Intro\n\nSome text.\n";
        assert_eq!(cleanup_summary(original, cleaned), None);
    }

    #[test]
    fn removed_furniture_is_counted() {
        let original = "Journal of Testing\n\n# Intro\n\nSome text.\n\n7\n\nPage 8\n";
        let cleaned = "# Intro\n\nSome text.\n";
        let summary = cleanup_summary(original, cleaned).expect("a summary");
        assert!(summary.contains("- 3 lines removed"), "{summary}");
        assert!(!summary.contains("added"), "{summary}");
    }

    #[test]
    fn a_single_line_uses_the_singular() {
        let summary = cleanup_summary("a\nb\nc", "a\nb").expect("a summary");
        assert!(summary.contains("- 1 line removed"), "{summary}");
    }

    #[test]
    fn added_lines_are_reported_rather_than_hidden() {
        // Repairing an unclosed code fence adds a line; the summary says so.
        let summary = cleanup_summary("a\nb", "a\nb\n```").expect("a summary");
        assert!(summary.contains("- 1 line added"), "{summary}");
    }

    #[test]
    fn a_repeated_line_removed_once_is_counted_once() {
        let original = "dup\ndup\nkept\n";
        let cleaned = "dup\nkept\n";
        let summary = cleanup_summary(original, cleaned).expect("a summary");
        assert!(summary.contains("- 1 line removed"), "{summary}");
    }

    #[test]
    fn the_summary_carries_the_anchor_and_stays_ascii() {
        let summary = cleanup_summary("a\nfurniture\n", "a\n").expect("a summary");
        // Raw HTML because comrak derives no ids from headings, and the
        // disclaimer's link has to resolve.
        assert!(
            summary.starts_with("<h3 id=\"model-changes\">Summary of changes</h3>\n"),
            "{summary}"
        );
        assert!(summary.contains("Measured by comparing"), "{summary}");
        assert!(summary.is_ascii(), "the summary must be ASCII: {summary}");
    }

    #[test]
    fn the_disclaimer_links_to_the_summary() {
        let disclaimer = cleanup_disclaimer();
        assert!(
            disclaimer.contains(&format!("](#{NOTICE_ID})")),
            "{disclaimer}"
        );
        assert!(
            disclaimer.contains("adjusted by an AI model"),
            "{disclaimer}"
        );
        assert!(
            disclaimer.contains("never to rewrite, reorder, summarize or invent content"),
            "{disclaimer}"
        );
        assert!(
            disclaimer.is_ascii(),
            "the disclaimer must be ASCII: {disclaimer}"
        );
    }

    #[test]
    fn the_two_halves_agree_on_the_anchor() {
        // The link and the target are built from one constant; this fails if
        // either half ever drifts.
        let disclaimer = cleanup_disclaimer();
        let summary = cleanup_summary("a\nfurniture\n", "a\n").expect("a summary");
        assert!(
            disclaimer.contains(&format!("(#{NOTICE_ID})")),
            "{disclaimer}"
        );
        assert!(
            summary.contains(&format!("id=\"{NOTICE_ID}\"")),
            "{summary}"
        );
    }
}
