//! Shared OpenAI-compatible chat-completions client (the `OPENAI_*` settings
//! used by summarization, Markdown cleanup and metadata repair).
//!
//! Port of the client plumbing each Python module (`backend/summarize.py`,
//! `backend/md_clean.py`, `backend/meta_repair.py`) carried around: base URL
//! normalization, Bearer auth and the fail-soft contract (every failure is
//! logged and reported as `None` so ingestion never breaks on an LLM hiccup).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use paperflow_core::config::Settings;

/// The HTTP seam of [`LlmClient`] (mirrors the bot's `HttpTransport`): every
/// transport, HTTP-status and JSON failure surfaces as `Err`, which callers
/// map to their fail-soft `None`. Tests inject a fake; production uses
/// [`ReqwestTransport`].
pub trait ChatTransport: Send + Sync {
    fn post(
        &self,
        url: &str,
        payload: &serde_json::Value,
        headers: &BTreeMap<String, String>,
    ) -> Result<serde_json::Value, String>;
}

/// Production transport: a blocking reqwest client with a fixed timeout.
pub struct ReqwestTransport {
    http: reqwest::blocking::Client,
}

impl ReqwestTransport {
    pub fn new(timeout: Duration) -> Self {
        Self {
            http: reqwest::blocking::Client::builder()
                .timeout(timeout)
                .build()
                .unwrap_or_default(),
        }
    }
}

impl ChatTransport for ReqwestTransport {
    fn post(
        &self,
        url: &str,
        payload: &serde_json::Value,
        headers: &BTreeMap<String, String>,
    ) -> Result<serde_json::Value, String> {
        let mut request = self.http.post(url).json(payload);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = request.send().map_err(|e| e.to_string())?;
        if !response.status().is_success() {
            return Err(format!("HTTP status {}", response.status()));
        }
        response.json().map_err(|e| e.to_string())
    }
}

/// The model used when `OPENAI_MODEL` is unset. Shared with
/// [`crate::ai`] so the management page reports the model that would really be
/// called rather than a copy of the fallback.
pub const DEFAULT_MODEL: &str = "gpt-4o-mini";

/// Client for `POST {base_url}/chat/completions`.
pub struct LlmClient {
    base_url: String,
    api_key: String,
    model: String,
    transport: Arc<dyn ChatTransport>,
}

impl LlmClient {
    pub fn new(settings: &Settings, timeout: Duration) -> Self {
        Self::with_transport(settings, Arc::new(ReqwestTransport::new(timeout)))
    }

    /// Test seam: build over an injected transport (the Python modules took
    /// the HTTP client as a constructor argument, which the tests replaced).
    pub fn with_transport(settings: &Settings, transport: Arc<dyn ChatTransport>) -> Self {
        Self {
            base_url: settings.openai_base_url.trim_end_matches('/').to_string(),
            api_key: settings.openai_api_key.clone(),
            model: if settings.openai_model.is_empty() {
                DEFAULT_MODEL.to_string()
            } else {
                settings.openai_model.clone()
            },
            transport,
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.base_url.is_empty()
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// The API root, normalized: a bare ``host[:port]`` gains the conventional
    /// ``/v1`` so operators can point at a plain server address.
    fn root(&self) -> String {
        let mut base = self.base_url.clone();
        let has_path = reqwest::Url::parse(&base)
            .map(|url| !url.path().trim_matches('/').is_empty())
            .unwrap_or(false);
        if !has_path {
            base.push_str("/v1");
        }
        base
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.root())
    }

    /// The OpenAI-compatible model-list URL. Used to probe reachability without
    /// spending tokens on a completion (see [`crate::ai`]).
    pub fn models_url(&self) -> String {
        format!("{}/models", self.root())
    }

    /// POST one chat-completions payload. `Err` covers every transport,
    /// HTTP-status and JSON failure (callers map it to their fail-soft `None`).
    pub fn chat(&self, payload: &serde_json::Value) -> Result<serde_json::Value, String> {
        let mut headers = BTreeMap::new();
        // An empty key sends no Authorization header (the gateway rejects
        // "Bearer ").
        if !self.api_key.is_empty() {
            headers.insert(
                "Authorization".to_string(),
                format!("Bearer {}", self.api_key),
            );
        }
        self.transport.post(&self.endpoint(), payload, &headers)
    }
}

/// `choices[0].message.content` of a chat-completions reply ("" when absent).
pub fn reply_content(data: &serde_json::Value) -> String {
    data.pointer("/choices/0/message/content")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string()
}

/// `choices[0].finish_reason` of a chat-completions reply (None when absent).
pub fn reply_finish_reason(data: &serde_json::Value) -> Option<String> {
    data.pointer("/choices/0/finish_reason")
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_with(base_url: &str) -> Settings {
        let mut settings = Settings::from_env().unwrap();
        settings.openai_base_url = base_url.to_string();
        settings
    }

    #[test]
    fn bare_host_gets_v1_suffix() {
        let client = LlmClient::new(
            &settings_with("http://localhost:1234"),
            Duration::from_secs(1),
        );
        assert_eq!(
            client.endpoint(),
            "http://localhost:1234/v1/chat/completions"
        );
    }

    #[test]
    fn explicit_path_is_kept() {
        let client = LlmClient::new(
            &settings_with("https://api.example.com/v1/"),
            Duration::from_secs(1),
        );
        assert_eq!(
            client.endpoint(),
            "https://api.example.com/v1/chat/completions"
        );
    }

    #[test]
    fn empty_base_url_is_not_configured() {
        let client = LlmClient::new(&settings_with(""), Duration::from_secs(1));
        assert!(!client.is_configured());
    }
}
