//! Client for the markitdown converter sidecar (`converter/`).
//!
//! The sidecar converts PDF/DOCX/PPTX/XLSX/EPUB byte streams to Markdown.
//! This module is the Rust side of that HTTP
//! interface and nothing else: it holds no format knowledge of its own and
//! never shells out to Python (AGENTS.md architectural rule).
//!
//! Structure mirrors [`crate::llm`]: a [`ConverterTransport`] seam (tests
//! inject a fake; production uses [`ReqwestConverterTransport`] over a
//! blocking reqwest client, called from the ingestion pipeline's
//! `spawn_blocking` task), a [`ConverterClient`] that owns the URL and maps
//! sidecar replies — and sidecar failures — onto a typed [`ConverterError`].

use std::sync::Arc;
use std::time::Duration;

use paperflow_core::config::Settings;

/// One successful conversion reply from the sidecar.
#[derive(Debug, Clone)]
pub struct Conversion {
    /// The converted Markdown body.
    pub markdown: String,
    /// The title the converter guessed ("" when it has none; PDFs usually
    /// come back empty — the metadata heuristics work on the Markdown).
    pub title: String,
    /// The file extension the sidecar converted (e.g. `.pdf`).
    pub format: String,
}

/// Every way a conversion request can fail. The variants carry what the
/// ingestion layer needs to answer the uploader: content problems
/// ([`ConverterError::Rejected`], [`ConverterError::TooLarge`]) are the
/// file's fault, [`ConverterError::Unreachable`] and
/// [`ConverterError::Failed`] are the service's.
#[derive(Debug, thiserror::Error)]
pub enum ConverterError {
    /// The sidecar could not be reached (connection refused, timeout, I/O).
    #[error("converter unreachable: {0}")]
    Unreachable(String),
    /// The sidecar refused the file: unsupported format (415) or conversion
    /// failure (422). `detail` is the sidecar's own explanation.
    #[error("converter rejected the file: {detail}")]
    Rejected { detail: String },
    /// The file (or an archive inside it) exceeded a size/resource limit
    /// (413).
    #[error("converter request too large: {detail}")]
    TooLarge { detail: String },
    /// Any other non-success status (e.g. a sidecar 500).
    #[error("converter failed (HTTP {status}): {detail}")]
    Failed { status: u16, detail: String },
    /// A 200 reply that did not parse into the documented response shape.
    #[error("converter returned an invalid reply: {0}")]
    BadReply(String),
}

/// The HTTP seam of [`ConverterClient`]: POST raw bytes to the converter and
/// hand back the raw response. `Err` is a transport failure (connection,
/// timeout, I/O) — HTTP statuses are `Ok`, because mapping them onto
/// [`ConverterError`] is the client's job, not the transport's. Tests inject
/// a fake; production uses [`ReqwestConverterTransport`].
pub trait ConverterTransport: Send + Sync {
    /// POST `body` as the raw request body to `{url}?filename={filename}`.
    /// Returns `(status, body)`.
    fn post(&self, url: &str, filename: &str, body: &[u8]) -> Result<(u16, String), String>;
}

/// How long one conversion may take. pdfminer is pure Python and slow by
/// nature (a large PDF can take minutes); the cap matches the sidecar's own
/// 900 s request timeout so neither side gives up before the other.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(900);

/// Production transport: builds a blocking reqwest client per call with the
/// conversion timeout (the pipeline calls it from `spawn_blocking`, like
/// every other outbound HTTP client in this crate). The client is *not*
/// held in the struct: a blocking reqwest client owns an internal tokio
/// runtime, which panics when dropped inside an async context — and tests
/// build the whole app within one. [`crate::web_fetch::ReqwestPageTransport`]
/// uses the same per-call pattern.
pub struct ReqwestConverterTransport;

impl ConverterTransport for ReqwestConverterTransport {
    fn post(&self, url: &str, filename: &str, body: &[u8]) -> Result<(u16, String), String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .build()
            .map_err(|e| e.to_string())?;
        // The query pairing URL-encodes the filename (uploads carry real
        // names with spaces, umlauts, ...).
        let response = client
            .post(url)
            .query(&[("filename", filename)])
            .body(body.to_vec())
            .send()
            .map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        let text = response.text().map_err(|e| e.to_string())?;
        Ok((status, text))
    }
}

/// Client for `POST {base_url}/convert?filename=<name>`.
pub struct ConverterClient {
    base_url: String,
    transport: Arc<dyn ConverterTransport>,
}

impl ConverterClient {
    pub fn new(settings: &Settings) -> Self {
        Self::with_transport(&settings.converter_url, Arc::new(ReqwestConverterTransport))
    }

    /// Test seam: build over an injected transport (mirrors
    /// [`crate::llm::LlmClient::with_transport`]).
    pub fn with_transport(base_url: &str, transport: Arc<dyn ConverterTransport>) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            transport,
        }
    }

    fn endpoint(&self) -> String {
        format!("{}/convert", self.base_url)
    }

    /// Convert one byte stream. `filename` only carries the extension the
    /// sidecar allowlists on — the bytes are the content, and the sidecar
    /// never treats the name as a path or URL.
    pub fn convert(&self, filename: &str, bytes: &[u8]) -> Result<Conversion, ConverterError> {
        let (status, body) = self
            .transport
            .post(&self.endpoint(), filename, bytes)
            .map_err(ConverterError::Unreachable)?;
        let detail = || error_detail(&body);
        match status {
            200 => {
                let value: serde_json::Value = serde_json::from_str(&body)
                    .map_err(|e| ConverterError::BadReply(e.to_string()))?;
                let markdown = value
                    .get("markdown")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ConverterError::BadReply("missing 'markdown' field".into()))?
                    .to_string();
                Ok(Conversion {
                    markdown,
                    title: value
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    format: value
                        .get("format")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                })
            }
            413 => Err(ConverterError::TooLarge { detail: detail() }),
            415 | 422 => Err(ConverterError::Rejected { detail: detail() }),
            other => Err(ConverterError::Failed {
                status: other,
                detail: detail(),
            }),
        }
    }
}

/// The sidecar's error replies carry `{"detail": "..."}`; anything else
/// (proxies, panics mid-write) falls back to a truncated raw body.
fn error_detail(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("detail").and_then(|d| d.as_str()).map(str::to_string))
        .unwrap_or_else(|| {
            let trimmed = body.trim();
            if trimmed.is_empty() {
                "empty response body".to_string()
            } else {
                trimmed.chars().take(500).collect()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records the requests it sees and replies from a scripted outcome.
    struct FakeTransport {
        outcome: Result<(u16, String), String>,
    }

    impl ConverterTransport for FakeTransport {
        fn post(&self, url: &str, filename: &str, body: &[u8]) -> Result<(u16, String), String> {
            // The seam contract: URL points at /convert, the filename is
            // handed over verbatim, the body is the raw bytes.
            assert!(url.ends_with("/convert"), "unexpected URL: {url}");
            assert!(!filename.is_empty());
            assert!(!body.is_empty());
            self.outcome.clone()
        }
    }

    fn client_for(outcome: Result<(u16, String), String>) -> ConverterClient {
        ConverterClient::with_transport(
            "http://converter:8000/",
            Arc::new(FakeTransport { outcome }),
        )
    }

    const OK_REPLY: &str =
        r##"{"markdown": "# Title\n\nBody.", "title": "Title", "format": ".pdf"}"##;

    #[test]
    fn successful_conversion_is_parsed() {
        let client = client_for(Ok((200, OK_REPLY.to_string())));
        let conversion = client.convert("paper.pdf", b"bytes").unwrap();
        assert_eq!(conversion.markdown, "# Title\n\nBody.");
        assert_eq!(conversion.title, "Title");
        assert_eq!(conversion.format, ".pdf");
    }

    #[test]
    fn optional_reply_fields_default_to_empty() {
        let client = client_for(Ok((200, r#"{"markdown": "x"}"#.to_string())));
        let conversion = client.convert("a.docx", b"bytes").unwrap();
        assert_eq!(conversion.markdown, "x");
        assert_eq!(conversion.title, "");
        assert_eq!(conversion.format, "");
    }

    #[test]
    fn sidecar_rejections_map_to_typed_errors() {
        let cases = [
            (
                (415, r#"{"detail": "unsupported format .exe"}"#.to_string()),
                "unsupported format .exe",
            ),
            (
                (422, r#"{"detail": "File conversion failed"}"#.to_string()),
                "File conversion failed",
            ),
        ];
        for (reply, expected) in cases {
            let client = client_for(Ok(reply));
            let err = client.convert("x.pdf", b"bytes").unwrap_err();
            match err {
                ConverterError::Rejected { detail } => assert_eq!(detail, expected),
                other => panic!("expected Rejected, got {other:?}"),
            }
        }
    }

    #[test]
    fn oversized_and_failed_replies_map_to_typed_errors() {
        let client = client_for(Ok((413, r#"{"detail": "body too large"}"#.to_string())));
        assert!(matches!(
            client.convert("x.pdf", b"bytes").unwrap_err(),
            ConverterError::TooLarge { .. }
        ));

        let client = client_for(Ok((
            500,
            r#"{"detail": "internal conversion error"}"#.to_string(),
        )));
        let err = client.convert("x.pdf", b"bytes").unwrap_err();
        match err {
            ConverterError::Failed { status, detail } => {
                assert_eq!(status, 500);
                assert_eq!(detail, "internal conversion error");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn transport_failures_are_unreachable() {
        let client = client_for(Err("connection refused".to_string()));
        let err = client.convert("x.pdf", b"bytes").unwrap_err();
        match err {
            ConverterError::Unreachable(msg) => assert_eq!(msg, "connection refused"),
            other => panic!("expected Unreachable, got {other:?}"),
        }
    }

    #[test]
    fn malformed_replies_are_bad_reply() {
        // Not JSON at all.
        let client = client_for(Ok((200, "<html>proxy error</html>".to_string())));
        assert!(matches!(
            client.convert("x.pdf", b"bytes").unwrap_err(),
            ConverterError::BadReply(_)
        ));
        // JSON but no markdown field.
        let client = client_for(Ok((200, r#"{"title": "x"}"#.to_string())));
        let err = client.convert("x.pdf", b"bytes").unwrap_err();
        match err {
            ConverterError::BadReply(msg) => assert!(msg.contains("markdown")),
            other => panic!("expected BadReply, got {other:?}"),
        }
    }

    #[test]
    fn error_detail_falls_back_to_raw_body() {
        assert_eq!(error_detail(r#"{"detail": "why"}"#), "why");
        assert_eq!(error_detail("plain text"), "plain text");
        assert_eq!(error_detail("   "), "empty response body");
        let long = "x".repeat(1200);
        assert_eq!(error_detail(&long).chars().count(), 500);
    }

    #[test]
    fn base_url_trailing_slash_is_normalized() {
        let client = ConverterClient::with_transport(
            "http://converter:8000/",
            Arc::new(FakeTransport {
                outcome: Ok((200, OK_REPLY.to_string())),
            }),
        );
        assert_eq!(client.endpoint(), "http://converter:8000/convert");
    }

    #[test]
    fn settings_provide_the_converter_url() {
        let mut settings = Settings::from_env().unwrap();
        settings.converter_url = "http://converter.local:9000".to_string();
        let client = ConverterClient::new(&settings);
        assert_eq!(client.endpoint(), "http://converter.local:9000/convert");
    }
}
