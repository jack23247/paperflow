//! Minimal client for the Telegram Bot API (long polling).
//!
//! Port of `bot.main.TelegramApi`.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::error::BotError;
use crate::poll::{LONG_REQUEST_TIMEOUT, POLL_TIMEOUT};
use crate::transport::{HttpMethod, HttpRequest, HttpTransport};

/// The Bot API client. All calls go through the injected transport.
pub struct TelegramApi {
    token: String,
    api_base: String,
    transport: Arc<dyn HttpTransport>,
}

impl TelegramApi {
    pub fn new(
        token: impl Into<String>,
        api_base: impl Into<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        Self {
            token: token.into(),
            api_base: api_base.into().trim_end_matches('/').to_string(),
            transport,
        }
    }

    /// Call one Bot API JSON-RPC method and return its `result`.
    ///
    /// An empty payload sends no body (like `httpx` `json=None`). HTTP 429
    /// raises [`BotError::RateLimited`]; a non-JSON body or an `ok:false`
    /// envelope raises [`BotError::Api`].
    pub async fn call(&self, method: &str, payload: Value) -> Result<Value, BotError> {
        let url = format!("{}/bot{}/{}", self.api_base, self.token, method);
        let has_payload = payload.as_object().is_some_and(|o| !o.is_empty());
        let (content_type, body) = if has_payload {
            (
                Some("application/json".to_string()),
                serde_json::to_vec(&payload).unwrap_or_default(),
            )
        } else {
            (None, Vec::new())
        };
        let resp = self
            .transport
            .request(HttpRequest {
                method: HttpMethod::Post,
                url,
                content_type,
                body,
                timeout: None,
            })
            .await?;
        if resp.status == 429 {
            return Err(BotError::rate_limited(retry_after(&resp.body)));
        }
        let data: Value = serde_json::from_slice(&resp.body).map_err(|_| {
            BotError::Api(format!(
                "{method}: non-JSON response (HTTP {})",
                resp.status
            ))
        })?;
        if !data.is_object() || !truthy(data.get("ok")) {
            let description = data
                .as_object()
                .and_then(|o| o.get("description"))
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty());
            let fallback = format!("HTTP {}", resp.status);
            let detail = description.unwrap_or(&fallback);
            return Err(BotError::Api(format!("{method}: {detail}")));
        }
        Ok(data.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Long-poll for updates, optionally confirming everything up to
    /// `offset - 1`. Non-object entries are filtered out.
    pub async fn get_updates(&self, offset: Option<i64>) -> Result<Vec<Value>, BotError> {
        let mut payload = serde_json::Map::new();
        payload.insert("timeout".to_string(), json!(POLL_TIMEOUT));
        if let Some(offset) = offset {
            payload.insert("offset".to_string(), json!(offset));
        }
        let result = self.call("getUpdates", Value::Object(payload)).await?;
        let Some(items) = result.as_array() else {
            return Ok(Vec::new());
        };
        Ok(items
            .iter()
            .filter(|item| item.is_object())
            .cloned()
            .collect())
    }

    /// Send a chat message. A failed reply must never take the poll loop
    /// down: API-level errors are logged and swallowed, but transport-level
    /// failures (and control-flow errors) propagate.
    pub async fn send_message(&self, chat_id: i64, text: &str) -> Result<(), BotError> {
        let payload = json!({ "chat_id": chat_id, "text": text });
        match self.call("sendMessage", payload).await {
            Ok(_) => Ok(()),
            Err(err @ (BotError::Api(_) | BotError::RateLimited { .. })) => {
                tracing::error!("could not deliver reply to chat {chat_id}: {err}");
                Ok(())
            }
            Err(other) => Err(other),
        }
    }

    /// Send a chat message carrying an inline keyboard, returning the sent
    /// message (the caller needs its `message_id` to edit it later).
    ///
    /// `rows` is the `inline_keyboard` array: one entry per visual row, each a
    /// list of button objects.
    pub async fn send_message_with_keyboard(
        &self,
        chat_id: i64,
        text: &str,
        rows: &Value,
    ) -> Result<Value, BotError> {
        let payload = json!({
            "chat_id": chat_id,
            "text": text,
            "reply_markup": { "inline_keyboard": rows },
        });
        self.call("sendMessage", payload).await
    }

    /// Replace the text and keyboard of a message the bot sent.
    ///
    /// An empty `rows` clears the keyboard, which is how a panel that stopped
    /// being switchable takes its buttons away.
    pub async fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        rows: &Value,
    ) -> Result<(), BotError> {
        let payload = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
            "reply_markup": { "inline_keyboard": rows },
        });
        self.call("editMessageText", payload).await.map(|_| ())
    }

    /// Acknowledge an inline-keyboard press, stopping its loading spinner.
    ///
    /// `text` is optional and shows as a brief notice to the user; Telegram
    /// caps it at 200 characters.
    pub async fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: &str,
    ) -> Result<(), BotError> {
        let mut payload = serde_json::Map::new();
        payload.insert("callback_query_id".to_string(), json!(callback_query_id));
        if !text.is_empty() {
            payload.insert("text".to_string(), json!(text));
        }
        self.call("answerCallbackQuery", Value::Object(payload))
            .await
            .map(|_| ())
    }

    /// Return the `file_path` for a Bot API file reference.
    pub async fn get_file(&self, file_id: &str) -> Result<String, BotError> {
        let result = self.call("getFile", json!({ "file_id": file_id })).await?;
        let path = result.get("file_path").and_then(Value::as_str);
        match path {
            Some(path) if !path.is_empty() => Ok(path.to_string()),
            _ => Err(BotError::Api(format!(
                "getFile: missing file_path in result {result}"
            ))),
        }
    }

    /// Download a Bot API file (a GET, not one of the JSON-RPC methods).
    pub async fn download_file(&self, file_path: &str) -> Result<Vec<u8>, BotError> {
        let url = format!("{}/file/bot{}/{}", self.api_base, self.token, file_path);
        let resp = self
            .transport
            .request(HttpRequest {
                method: HttpMethod::Get,
                url,
                content_type: None,
                body: Vec::new(),
                timeout: Some(LONG_REQUEST_TIMEOUT),
            })
            .await?;
        if resp.status >= 400 {
            return Err(BotError::Api(format!(
                "file download failed: HTTP {}",
                resp.status
            )));
        }
        Ok(resp.body)
    }
}

/// Read `parameters.retry_after` from a 429 body, defaulting to 5s.
///
/// Mirrors the Python `int(params.get("retry_after", 5))` with its
/// ValueError/TypeError fallback: numbers truncate, numeric strings parse,
/// anything else falls back to 5.
fn retry_after(body: &[u8]) -> i64 {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return 5;
    };
    let Some(raw) = value.get("parameters").and_then(|p| p.get("retry_after")) else {
        return 5;
    };
    match raw {
        Value::Number(n) => n
            .as_i64()
            .unwrap_or_else(|| n.as_f64().map_or(5, |f| f as i64)),
        Value::Bool(b) => *b as i64,
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(5),
        _ => 5,
    }
}

/// Python truthiness for JSON values: `None`/`False`/`0`/`""`/`[]`/`{}` are
/// falsy, everything else truthy.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_defaults() {
        assert_eq!(retry_after(b"slow down"), 5);
        assert_eq!(retry_after(b"[1,2]"), 5);
        assert_eq!(retry_after(br#"{"ok": false}"#), 5);
        assert_eq!(retry_after(br#"{"parameters": {}}"#), 5);
        assert_eq!(retry_after(br#"{"parameters": {"retry_after": 12}}"#), 12);
        assert_eq!(retry_after(br#"{"parameters": {"retry_after": "7"}}"#), 7);
        assert_eq!(retry_after(br#"{"parameters": {"retry_after": 9.9}}"#), 9);
        assert_eq!(retry_after(br#"{"parameters": {"retry_after": null}}"#), 5);
    }

    #[test]
    fn truthy_matches_python() {
        assert!(!truthy(None));
        assert!(!truthy(Some(&Value::Null)));
        assert!(!truthy(Some(&json!(false))));
        assert!(!truthy(Some(&json!(0))));
        assert!(!truthy(Some(&json!(""))));
        assert!(!truthy(Some(&json!([]))));
        assert!(!truthy(Some(&json!({}))));
        assert!(truthy(Some(&json!(true))));
        assert!(truthy(Some(&json!(3))));
        assert!(truthy(Some(&json!("x"))));
        assert!(truthy(Some(&json!([1]))));
        assert!(truthy(Some(&json!({"a": 1}))));
    }
}
