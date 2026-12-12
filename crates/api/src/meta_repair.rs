//! Optional LLM repair of paper metadata the heuristics left weak (port of
//! `backend/meta_repair.py`).
//!
//! The heuristics in [`crate::pdf_extract`] do well on most PDFs, but galleys
//! and theses often leave the title, author list, year, venue or DOI missing
//! (or stuck on the "Untitled paper" placeholder). When an OpenAI-compatible
//! endpoint is configured (the same ``OPENAI_*`` settings as summarization),
//! [`MetadataRepairer`] sends the first-page text plus the PDF's raw info
//! dictionary to the model and asks for exactly the missing fields as JSON.
//!
//! Each returned value is validated before it is merged: a junk title, an
//! author field that is not a list, a year outside 1900-2030, or a DOI that
//! does not look like a DOI is dropped and the heuristic value is kept. Any
//! failure or a reply that yields no usable value returns `None` so the
//! heuristic metadata publishes unchanged — repair can never degrade it.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

use paperflow_core::config::Settings;
use paperflow_core::models::PaperMetadata;
use paperflow_core::text::head;
use regex::Regex;
use serde_json::Value;

use crate::llm::{reply_content, reply_finish_reason, LlmClient};

/// First-page text sent to the model: the front matter carries everything the
/// repair is after (title, authors, year, venue, DOI).
const MAX_PAGE_CHARS: usize = 6_000;

/// Completion budget for the small JSON reply.
pub const MAX_COMPLETION_TOKENS: i64 = 300;

/// Timeout for the repair call.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);

/// Title values the heuristics leave behind when they find nothing; a model
/// reply that repeats one of them is as useless as the placeholder itself.
const JUNK_TITLES: [&str; 4] = ["untitled paper", "untitled", "unknown", "microsoft word"];

/// Author-name values that are not names.
const JUNK_AUTHORS: [&str; 6] = [
    "unknown",
    "unknown author",
    "unknown authors",
    "none",
    "n/a",
    "unnamed",
];

const SYSTEM_PROMPT: &str = concat!(
    "You are a metadata extractor for academic papers.\n",
    "The user message contains the text of the first page of a PDF, the PDF's\n",
    "embedded metadata fields, and the list of metadata values that could not\n",
    "be determined automatically.\n",
    "Using only the provided text, fill in each missing value. Never invent a\n",
    "value that is not in the text.\n",
    "Reply with a single JSON object whose keys are exactly the missing fields\n",
    "(\"title\", \"authors\", \"year\", \"venue\", \"doi\"). Omit any key you cannot\n",
    "determine. \"authors\" is an array of full author names in publication\n",
    "order; \"year\" is the four-digit publication year; \"doi\" is the DOI in the\n",
    "form 10.xxxx/yyy; \"venue\" is the journal or conference name.\n",
    "Output only the JSON object, with no commentary.\n",
);

fn fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)^```[a-zA-Z0-9]*[ \t]*\n(.*?)\n?[ \t]*```[ \t]*$").unwrap())
}

fn doi_full_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // `\A...\z` is the regex-crate spelling of Python's `\A...\Z` fullmatch.
    RE.get_or_init(|| Regex::new(r#"\A10\.\d{4,9}/[^\s"')\]}<,;]+\z"#).unwrap())
}

fn year_full_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A(19\d{2}|20\d{2})\z").unwrap())
}

/// Whitespace-collapsed string form of a reply value (`""` for null).
fn s(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => collapse_ws(text),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        // Containers have no string form worth sending; the validators drop
        // them the same way the Python port drops unusable values.
        Value::Array(_) | Value::Object(_) => String::new(),
    }
}

fn collapse_ws(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// String form of a scalar reply value (`None` for lists/objects).
fn as_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some(String::new()),
        Value::String(text) => Some(text.trim().to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// The metadata fields the heuristics left missing or at a junk default.
pub fn weak_fields(meta: &PaperMetadata) -> Vec<&'static str> {
    let mut weak: Vec<&'static str> = Vec::new();
    let title_junk = JUNK_TITLES.contains(&meta.title.to_lowercase().as_str());
    if meta.title.is_empty() || title_junk {
        weak.push("title");
    }
    if meta.authors.is_empty() {
        weak.push("authors");
    }
    if meta.year.is_empty() {
        weak.push("year");
    }
    if meta.venue.is_empty() {
        weak.push("venue");
    }
    if meta.doi.is_empty() {
        weak.push("doi");
    }
    weak
}

/// Validate one reply value; `None` means "keep the heuristic value".
fn validate(name: &str, raw: &Value) -> Option<Validated> {
    match name {
        "title" => {
            let title = as_text(raw)?;
            if title.is_empty() || JUNK_TITLES.contains(&title.to_lowercase().as_str()) {
                return None;
            }
            Some(Validated::Title(head(&title, 200).to_string()))
        }
        "authors" => {
            let list = raw.as_array()?;
            let names: Vec<String> = list
                .iter()
                .map(s)
                .filter(|name| {
                    !name.is_empty() && !JUNK_AUTHORS.contains(&name.to_lowercase().as_str())
                })
                .take(10)
                .collect();
            if names.is_empty() {
                None
            } else {
                Some(Validated::Authors(names))
            }
        }
        "year" => {
            let year = as_text(raw)?;
            if !year_full_re().is_match(&year) {
                return None;
            }
            let parsed: u32 = year.parse().ok()?;
            if !(1900..=2030).contains(&parsed) {
                return None;
            }
            Some(Validated::Year(year))
        }
        "venue" => {
            let venue = as_text(raw)?;
            if venue.is_empty() {
                return None;
            }
            Some(Validated::Venue(head(&venue, 120).to_string()))
        }
        "doi" => {
            let doi = as_text(raw).unwrap_or_default();
            // Python's `rstrip(".,;:")`: trim any of those chars from the
            // end (a &str pattern to trim_end_matches would be a substring).
            let doi = doi.trim_end_matches(['.', ',', ';', ':']);
            if !doi.is_empty() && doi_full_re().is_match(doi) {
                Some(Validated::Doi(doi.to_string()))
            } else {
                None
            }
        }
        _ => None,
    }
}

enum Validated {
    Title(String),
    Authors(Vec<String>),
    Year(String),
    Venue(String),
    Doi(String),
}

/// Drop a surrounding ```json ... ``` fence if the model added one.
fn strip_code_fence(text: &str) -> &str {
    let trimmed = text.trim();
    match fence_re().captures(trimmed) {
        Some(caps) => caps.get(1).map(|m| m.as_str()).unwrap_or(trimmed),
        None => trimmed,
    }
}

fn build_user_prompt(
    first_page: &str,
    raw_meta: &BTreeMap<String, String>,
    missing: &[&str],
) -> String {
    let mut lines = vec![
        "Text of the first page:".to_string(),
        first_page.to_string(),
        String::new(),
        "Embedded PDF metadata fields:".to_string(),
    ];
    for key in ["title", "author", "subject", "creationDate"] {
        if let Some(value) = raw_meta.get(key).filter(|value| !value.is_empty()) {
            lines.push(format!("{key}: {value}"));
        }
    }
    lines.push(String::new());
    lines.push(format!(
        "Missing metadata fields to recover: {}. Reply with a JSON object containing only those keys.",
        missing.join(", ")
    ));
    lines.join("\n")
}

/// Client for the LLM repair pass over weak paper metadata.
pub struct MetadataRepairer {
    client: LlmClient,
}

impl MetadataRepairer {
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

    /// Return repaired metadata, or `None` to keep the heuristic values.
    ///
    /// `None` covers both "repair is unavailable" (not configured, no weak
    /// fields, empty first page) and "the reply failed validation" (truncated,
    /// bad JSON, unusable field values).
    ///
    /// The Python port opened the PDF itself; this one receives the first-page
    /// text and the raw info dictionary the caller already extracted, so a
    /// large PDF is never opened twice in one process.
    pub fn repair(
        &self,
        first_page: &str,
        raw_meta: &BTreeMap<String, String>,
        meta: &PaperMetadata,
    ) -> Option<PaperMetadata> {
        if !self.client.is_configured() {
            return None;
        }
        let missing = weak_fields(meta);
        if missing.is_empty() {
            return None;
        }
        if first_page.trim().is_empty() {
            tracing::info!("Metadata repair skipped: no text on the first page");
            return None;
        }

        let user = build_user_prompt(head(first_page, MAX_PAGE_CHARS), raw_meta, &missing);
        let payload = serde_json::json!({
            "model": self.client.model(),
            "max_tokens": MAX_COMPLETION_TOKENS,
            "temperature": 0,
            // The endpoint serves a reasoning model. Without this the model
            // spends its whole budget on hidden reasoning and returns an empty
            // (truncated) reply; with it, it answers the question directly.
            "chat_template_kwargs": {"enable_thinking": false},
            "messages": [
                {"role": "system", "content": SYSTEM_PROMPT},
                {"role": "user", "content": user},
            ],
        });
        let data = match self.client.chat(&payload) {
            Ok(data) => data,
            Err(exc) => {
                // Any LLM failure must not break ingestion.
                tracing::warn!("Metadata repair failed: {exc}");
                return None;
            }
        };

        let text = reply_content(&data);
        let text = text.trim().to_string();
        if text.is_empty() {
            tracing::warn!("Metadata repair returned an empty reply");
            return None;
        }
        let finish_reason = reply_finish_reason(&data);
        if finish_reason.as_deref() != Some("stop") {
            tracing::warn!("Metadata repair rejected: finish_reason={finish_reason:?}");
            return None;
        }

        let reply: Value = match serde_json::from_str(strip_code_fence(&text)) {
            Ok(reply) => reply,
            Err(_) => {
                tracing::warn!(
                    "Metadata repair rejected: reply is not valid JSON: {:?}",
                    head(&text, 200)
                );
                return None;
            }
        };
        if !reply.is_object() {
            tracing::warn!("Metadata repair rejected: reply is not a JSON object");
            return None;
        }
        self.merge(meta, &missing, &reply)
    }

    /// Apply the reply's values, one field at a time.
    ///
    /// Each value is validated; invalid ones are dropped so the heuristic
    /// value is kept. Returns `None` when no usable value came back.
    fn merge(
        &self,
        meta: &PaperMetadata,
        missing: &[&'static str],
        reply: &Value,
    ) -> Option<PaperMetadata> {
        let mut updates: Vec<Validated> = Vec::new();
        for name in missing {
            let Some(value) = reply.get(*name) else {
                continue;
            };
            match validate(name, value) {
                Some(validated) => updates.push(validated),
                None => tracing::warn!("Metadata repair dropped unusable {name} value: {value}"),
            }
        }
        if updates.is_empty() {
            tracing::warn!("Metadata repair returned no usable values: {reply}");
            return None;
        }
        let mut repaired = meta.clone();
        for validated in updates {
            match validated {
                Validated::Title(title) => repaired.title = title,
                Validated::Authors(authors) => repaired.authors = authors,
                Validated::Year(year) => repaired.year = year,
                Validated::Venue(venue) => repaired.venue = venue,
                Validated::Doi(doi) => repaired.doi = doi,
            }
        }
        Some(repaired)
    }
}
