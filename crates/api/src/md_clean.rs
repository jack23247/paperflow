//! Optional LLM cleanup of the Markdown extracted from paper PDFs (port of
//! `backend/md_clean.py`).
//!
//! pymupdf4llm/Pdfium extraction already produces good Markdown; what the PDF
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
