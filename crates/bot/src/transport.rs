//! HTTP transport seam (the `httpx.AsyncClient` equivalent).
//!
//! The Telegram and Paperflow clients talk to the network exclusively through
//! [`HttpTransport`], so tests can script replies and transport failures with
//! a fake (mirroring `httpx.MockTransport`) while production runs on
//! [`ReqwestTransport`].

use std::time::Duration;

use serde_json::Value;

/// The HTTP methods the bot uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
}

/// A single HTTP request, client-implementation independent.
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub content_type: Option<String>,
    /// Request body (empty for bodyless posts, like `httpx` `json=None`).
    pub body: Vec<u8>,
    /// Per-request timeout override (`None` => the client default).
    pub timeout: Option<Duration>,
}

/// A raw HTTP response (status + body bytes).
#[derive(Debug, Clone)]
pub struct RawResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

impl RawResponse {
    /// A 200 JSON reply with `body`.
    pub fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            body: serde_json::to_vec(&value).unwrap_or_default(),
        }
    }
}

/// Performs HTTP requests. Implementations must be safe to share across
/// tasks (`Send + Sync`).
#[async_trait::async_trait]
pub trait HttpTransport: Send + Sync {
    async fn request(&self, req: HttpRequest) -> Result<RawResponse, crate::error::BotError>;
}

/// Production transport backed by a shared `reqwest::Client`.
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    /// Build the standard client: 60s request timeout, 10s connect timeout
    /// (the `httpx.Timeout(60.0, connect=10.0)` from the Python entry point).
    pub fn standard() -> Result<Self, crate::error::BotError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| crate::error::BotError::Transport(e.to_string()))?;
        Ok(Self { client })
    }

    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl HttpTransport for ReqwestTransport {
    async fn request(&self, req: HttpRequest) -> Result<RawResponse, crate::error::BotError> {
        let method = match req.method {
            HttpMethod::Get => reqwest::Method::GET,
            HttpMethod::Post => reqwest::Method::POST,
        };
        let mut builder = self.client.request(method, &req.url);
        if let Some(timeout) = req.timeout {
            builder = builder.timeout(timeout);
        }
        if let Some(content_type) = &req.content_type {
            builder = builder.header(reqwest::header::CONTENT_TYPE, content_type.clone());
        }
        if !req.body.is_empty() {
            builder = builder.body(req.body.clone());
        }
        let response = builder
            .send()
            .await
            .map_err(|e| crate::error::BotError::Transport(e.to_string()))?;
        let status = response.status().as_u16();
        let body = response
            .bytes()
            .await
            .map_err(|e| crate::error::BotError::Transport(e.to_string()))?
            .to_vec();
        Ok(RawResponse { status, body })
    }
}

/// The Python `_json_body` helper: parse a response as JSON, anything that
/// is not a JSON object becomes `{}`.
pub fn json_body(bytes: &[u8]) -> Value {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()))
}

/// Build the multipart body for a paper upload, matching the layout `httpx`
/// produces for `files={"file": (filename, data, "application/pdf")}`.
/// Returns the content type (boundary included) and the body bytes.
pub fn upload_multipart(filename: &str, data: &[u8]) -> (String, Vec<u8>) {
    let safe_filename: String = filename
        .chars()
        .map(|c| match c {
            '"' | '\r' | '\n' | '\0' => '_',
            _ => c,
        })
        .collect();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let boundary = format!("----PaperflowBotBoundary{nanos:x}");
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe_filename}\"\r\nContent-Type: application/pdf\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_multipart_sanitizes_filename_header_injection() {
        let (_ct, body) = upload_multipart("evil\"\r\nX-Inject: 1.pdf", b"%PDF");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("filename=\"evil___X-Inject: 1.pdf\""));
        assert!(!text.contains("\r\nX-Inject:"));
    }
}
