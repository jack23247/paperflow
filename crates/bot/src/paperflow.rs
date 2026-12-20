//! Thin client for the Paperflow ingestion endpoints. Calls always return
//! `(status, json-object body)`; a non-JSON or non-object body becomes `{}`.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::error::BotError;
use crate::poll::LONG_REQUEST_TIMEOUT;
use crate::transport::{json_body, upload_multipart, HttpMethod, HttpRequest, HttpTransport};

/// The Paperflow backend client.
pub struct PaperflowClient {
    api_url: String,
    transport: Arc<dyn HttpTransport>,
}

impl PaperflowClient {
    pub fn new(api_url: impl Into<String>, transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            api_url: api_url.into().trim_end_matches('/').to_string(),
            transport,
        }
    }

    /// Ask the backend to fetch and publish a web article.
    pub async fn add_web_url(&self, url: &str) -> Result<(u16, Value), BotError> {
        let resp = self
            .transport
            .request(HttpRequest {
                method: HttpMethod::Post,
                url: format!("{}/api/web", self.api_url),
                content_type: Some("application/json".to_string()),
                body: serde_json::to_vec(&json!({ "url": url })).unwrap_or_default(),
                timeout: None,
            })
            .await?;
        Ok((resp.status, json_body(&resp.body)))
    }

    /// Upload a PDF paper (multipart `file` field, long request timeout —
    /// extraction, summarization and the site build can take minutes).
    pub async fn upload_paper(
        &self,
        filename: &str,
        data: &[u8],
    ) -> Result<(u16, Value), BotError> {
        let (content_type, body) = upload_multipart(filename, data);
        let resp = self
            .transport
            .request(HttpRequest {
                method: HttpMethod::Post,
                url: format!("{}/api/papers/upload", self.api_url),
                content_type: Some(content_type),
                body,
                timeout: Some(LONG_REQUEST_TIMEOUT),
            })
            .await?;
        Ok((resp.status, json_body(&resp.body)))
    }

    /// Upload an office document / markdown / text (multipart `file` field,
    /// long request timeout — conversion and the site build can take minutes).
    /// Byte-identical re-uploads answer 409; different bytes get a suffixed
    /// slug.
    pub async fn upload_document(
        &self,
        filename: &str,
        data: &[u8],
    ) -> Result<(u16, Value), BotError> {
        let (content_type, body) = upload_multipart(filename, data);
        let resp = self
            .transport
            .request(HttpRequest {
                method: HttpMethod::Post,
                url: format!("{}/api/documents/upload", self.api_url),
                content_type: Some(content_type),
                body,
                timeout: Some(LONG_REQUEST_TIMEOUT),
            })
            .await?;
        Ok((resp.status, json_body(&resp.body)))
    }

    /// Read the AI panel (`GET /api/system/ai`): whether a model is configured,
    /// whether it is answering, and the state of every pass.
    pub async fn ai_status(&self) -> Result<(u16, Value), BotError> {
        let resp = self
            .transport
            .request(HttpRequest {
                method: HttpMethod::Get,
                url: format!("{}/api/system/ai", self.api_url),
                content_type: None,
                body: Vec::new(),
                timeout: None,
            })
            .await?;
        Ok((resp.status, json_body(&resp.body)))
    }

    /// Switch one AI pass (`POST /api/system/ai`, JSON form). The backend
    /// rebuilds the site before answering and its reply carries the
    /// refreshed panel.
    pub async fn set_ai_pass(&self, key: &str, enabled: bool) -> Result<(u16, Value), BotError> {
        let resp = self
            .transport
            .request(HttpRequest {
                method: HttpMethod::Post,
                url: format!("{}/api/system/ai", self.api_url),
                content_type: Some("application/json".to_string()),
                body: serde_json::to_vec(&json!({ key: enabled })).unwrap_or_default(),
                // The rebuild runs before the reply, so this is not a quick call.
                timeout: Some(LONG_REQUEST_TIMEOUT),
            })
            .await?;
        Ok((resp.status, json_body(&resp.body)))
    }
}
