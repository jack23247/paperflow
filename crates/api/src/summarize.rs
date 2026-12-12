//! Optional LLM summarization via an OpenAI-compatible chat-completions
//! endpoint (port of `backend/summarize.py`).
//!
//! The endpoint (base URL, API key, model name) is operator-configured
//! through environment variables. Any failure (network, HTTP, JSON, empty
//! reply) is logged and reported as `None` so a paper still publishes
//! without a summary.

use std::time::Duration;

use paperflow_core::config::Settings;
use paperflow_core::text::head;

use crate::llm::{reply_content, LlmClient};

/// Input text is truncated to this many characters before the call.
pub const MAX_INPUT_CHARS: usize = 24_000;

const SYSTEM_PROMPT: &str = "You summarize academic papers for an E-ink reader. Reply in \
Markdown with a short '## Key Takeaways' bullet list, then a single paragraph of abstract, \
background and conclusions. Do not invent facts not present in the text.";

/// Client for ``POST {base_url}/chat/completions``.
pub struct Summarizer {
    client: LlmClient,
}

impl Summarizer {
    pub fn new(settings: &Settings) -> Self {
        Self {
            client: LlmClient::new(settings, Duration::from_secs(60)),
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

    /// Return a Markdown summary, or `None` on any failure.
    pub fn summarize(&self, title: &str, full_text: &str) -> Option<String> {
        if !self.client.is_configured() {
            return None;
        }
        let payload = serde_json::json!({
            "model": self.client.model(),
            // The endpoint serves a reasoning model. Without this the model
            // spends its whole budget on hidden reasoning and returns an empty
            // (truncated) reply; with it, it writes the summary directly.
            "chat_template_kwargs": {"enable_thinking": false},
            "messages": [
                {"role": "system", "content": SYSTEM_PROMPT},
                {
                    "role": "user",
                    "content": format!("Paper title: {title}\n\n{}", head(full_text, MAX_INPUT_CHARS)),
                },
            ],
        });
        let data = match self.client.chat(&payload) {
            Ok(data) => data,
            Err(exc) => {
                // Any LLM failure must not break ingestion.
                tracing::warn!("Summarization failed: {exc}");
                return None;
            }
        };
        let text = reply_content(&data);
        let text = text.trim();
        if text.is_empty() {
            tracing::warn!("Summarization returned an empty reply");
            return None;
        }
        Some(text.to_string())
    }
}
