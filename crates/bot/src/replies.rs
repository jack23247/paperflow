//! Reply text, URL extraction and the article-ingestion flow.
//!
//! Port of the message constants and reply builders from `bot.main`.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::config::BotSettings;
use crate::error::BotError;
use crate::paperflow::PaperflowClient;

pub const USAGE: &str = "Send me a link to a web article (https://...), a PDF paper, or a \
document (.docx, .pptx, .xlsx, .epub, .md, .txt) and I will add it to Paperflow. Files must be \
20 MB or smaller. I will reply with the reader link once it is ingested. Send /ai to turn the AI \
features on or off.";
/// Python: `HINT = "I could not find ..." + USAGE` (a const expression is
/// not possible with a const suffix, hence the lazy static).
pub static HINT: LazyLock<String> = LazyLock::new(|| {
    format!("I could not find an http(s) link or a supported document in that message. {USAGE}")
});
pub const DENIED: &str = "Sorry, you are not authorized to use this bot.";
pub const CANNOT_REACH: &str =
    "I can't reach the Paperflow backend right now. Please try again later.";
pub const PROCESSING_URL: &str =
    "⏳ Ingesting that article — I'll reply with the reader link when it's ready.";
pub const PROCESSING_PDF: &str = "⏳ Processing that PDF — extraction, summarization and the site \
build can take a few minutes.";
pub const PROCESSING_DOCUMENT: &str = "⏳ Processing that document — conversion and the site \
build can take a few minutes.";
pub const TOO_LARGE: &str = "That file is too large: Telegram can't relay files over 20 MB. \
Please send a smaller file or use the web UI.";
pub const NOT_SUPPORTED: &str = "I can only process article links, PDF papers and \
.docx/.pptx/.xlsx/.epub/.md/.txt documents.";
pub const TELEGRAM_FILE_ERROR: &str = "I couldn't fetch that file from Telegram. Please try again.";

static URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https?://\S+").expect("url regex compiles"));

/// Return the first http(s) URL in `text` (minus trailing punctuation).
pub fn extract_url(text: &str) -> Option<String> {
    let m = URL_RE.find(text)?;
    Some(
        m.as_str()
            .trim_end_matches(|c: char| ".,;:!?)'\"".contains(c))
            .to_string(),
    )
}

/// Full reader URL for an API body (the backend returns a relative path).
pub fn reader_link(settings: &BotSettings, body: &Value) -> String {
    // Python: `str(body.get("reader_url") or "")` — missing/falsy => "".
    let path = body
        .get("reader_url")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if path.starts_with("http://") || path.starts_with("https://") {
        return path.to_string();
    }
    if path.is_empty() {
        return format!("{}/", settings.reader_url);
    }
    format!("{}{}", settings.reader_url, path)
}

pub fn success_reply(settings: &BotSettings, url: &str, body: &Value) -> String {
    let title = body
        .get("title")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .unwrap_or(url);
    format!(
        "✅ Ingested “{title}”.\nRead it: {}",
        reader_link(settings, body)
    )
}

pub fn duplicate_reply(settings: &BotSettings, body: &Value) -> String {
    let existing = body
        .get("existing")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    let title = existing
        .get("title")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .unwrap_or("that article");
    format!(
        "Already in Paperflow: “{title}”.\nRead it: {}",
        reader_link(settings, &existing)
    )
}

pub fn failure_reply(status: u16, body: &Value) -> String {
    let fallback = format!("HTTP {status}");
    let detail = body
        .get("detail")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty())
        .unwrap_or(&fallback);
    if status == 400 {
        format!("Couldn't ingest that article: {detail}")
    } else {
        format!("Paperflow failed to publish the article: {detail}")
    }
}

pub fn paper_success_reply(settings: &BotSettings, body: &Value, filename: &str) -> String {
    let title = body
        .get("title")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .unwrap_or(if filename.is_empty() {
            "that paper"
        } else {
            filename
        });
    format!(
        "✅ Processed “{title}”.\nRead it: {}",
        reader_link(settings, body)
    )
}

pub fn paper_failure_reply(status: u16, body: &Value) -> String {
    let fallback = format!("HTTP {status}");
    let detail = body
        .get("detail")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty())
        .unwrap_or(&fallback);
    if status == 400 {
        format!("Couldn't process that PDF: {detail}")
    } else if status == 413 {
        "That PDF exceeds the Paperflow upload limit.".to_string()
    } else {
        format!("Paperflow failed to publish the paper: {detail}")
    }
}

pub fn document_success_reply(settings: &BotSettings, body: &Value, filename: &str) -> String {
    let title = body
        .get("title")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .unwrap_or(if filename.is_empty() {
            "that document"
        } else {
            filename
        });
    format!(
        "✅ Processed “{title}”.\nRead it: {}",
        reader_link(settings, body)
    )
}

pub fn document_failure_reply(status: u16, body: &Value) -> String {
    let fallback = format!("HTTP {status}");
    let detail = body
        .get("detail")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty())
        .unwrap_or(&fallback);
    if status == 400 {
        format!("Couldn't process that document: {detail}")
    } else if status == 413 {
        "That document exceeds the Paperflow upload limit.".to_string()
    } else {
        format!("Paperflow failed to publish the document: {detail}")
    }
}

/// POST the URL to the backend and build the reply (success / duplicate /
/// failure). A transport failure becomes [`CANNOT_REACH`]; control-flow
/// errors (`Stop`/`Cancelled`) propagate.
pub async fn ingest_and_reply(
    settings: &BotSettings,
    paperflow: &PaperflowClient,
    url: &str,
) -> Result<String, BotError> {
    let (status, body) = match paperflow.add_web_url(url).await {
        Ok(pair) => pair,
        Err(BotError::Transport(_)) => {
            tracing::error!(
                "could not reach Paperflow at {}",
                settings.paperflow_api_url
            );
            return Ok(CANNOT_REACH.to_string());
        }
        Err(other) => return Err(other),
    };
    if status == 201 {
        return Ok(success_reply(settings, url, &body));
    }
    if status == 409 {
        return Ok(duplicate_reply(settings, &body));
    }
    Ok(failure_reply(status, &body))
}
