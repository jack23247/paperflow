//! Shared test fakes for the bot suite (port of the `httpx.MockTransport`
//! scaffolding from `bot/tests/test_bot_main.py`): a scripted HTTP transport
//! standing in for the Telegram Bot API and the Paperflow backend, plus the
//! update/PDF builders and the recording sleep.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use paperflow_bot::{
    handle_update, poll_loop, BotError, BotSettings, HttpRequest, HttpTransport, PaperflowClient,
    RawResponse, Sleeper, TelegramApi,
};
use serde_json::{json, Value};

/// One scripted outcome for a fake request.
#[derive(Clone)]
pub enum Script {
    /// Wrap in a 200 `{"ok": true, "result": ...}` reply.
    Result(Value),
    /// Return as-is.
    Raw(RawResponse),
    /// Fail the request with this error (propagates unwrapped).
    Fail(BotError),
}

/// A recorded request (what the Python suite inspects on `httpx.Request`).
#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: paperflow_bot::HttpMethod,
    pub url: String,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
    pub timeout: Option<Duration>,
}

impl Recorded {
    /// The recorded body parsed as JSON (panics otherwise).
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("recorded body is valid JSON")
    }

    /// The recorded body as lossy text.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Scripted stand-in for the HTTP layer.
///
/// Script entries are consumed one per request: an exhausted script replays
/// an empty update list (an idle poll), mirroring the Python `FakeTelegram`.
/// With `fixed` set, that single outcome is reused for every request (the
/// Python `FakePaperflow` behavior). Every request is recorded.
pub struct FakeTransport {
    entries: Mutex<VecDeque<Script>>,
    fixed: Option<Result<RawResponse, BotError>>,
    requests: Mutex<Vec<Recorded>>,
}

impl FakeTransport {
    /// Telegram-style scripted transport.
    pub fn scripted(entries: Vec<Script>) -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(VecDeque::from(entries)),
            fixed: None,
            requests: Mutex::new(Vec::new()),
        })
    }

    /// Paperflow-style transport: one fixed outcome for every request.
    pub fn fixed(reply: Result<RawResponse, BotError>) -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(VecDeque::new()),
            fixed: Some(reply),
            requests: Mutex::new(Vec::new()),
        })
    }

    /// Every recorded request whose URL ends with `/{method}`.
    pub fn sent(&self, method: &str) -> Vec<Recorded> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.url.ends_with(&format!("/{method}")))
            .cloned()
            .collect()
    }

    /// Every recorded request, in order.
    pub fn all(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl HttpTransport for FakeTransport {
    async fn request(&self, req: HttpRequest) -> Result<RawResponse, BotError> {
        self.requests.lock().unwrap().push(Recorded {
            method: req.method,
            url: req.url,
            content_type: req.content_type,
            body: req.body,
            timeout: req.timeout,
        });
        let outcome = if let Some(fixed) = self.fixed.clone() {
            fixed
        } else {
            let entry = self
                .entries
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Script::Result(json!([])));
            match entry {
                Script::Fail(err) => Err(err),
                Script::Raw(resp) => Ok(resp),
                Script::Result(value) => Ok(RawResponse::json(
                    200,
                    json!({ "ok": true, "result": value }),
                )),
            }
        };
        outcome
    }
}

/// A fake sleep recording delays, failing with `Stop` after `stop_after`
/// sleeps (the Python `_recording_sleep` helper).
pub struct RecordingSleep {
    pub stop_after: usize,
    delays: Mutex<Vec<f64>>,
}

impl RecordingSleep {
    pub fn new(stop_after: usize) -> Self {
        Self {
            stop_after,
            delays: Mutex::new(Vec::new()),
        }
    }

    pub fn delays(&self) -> Vec<f64> {
        self.delays.lock().unwrap().clone()
    }
}

#[async_trait]
impl Sleeper for RecordingSleep {
    async fn sleep(&self, delay: f64) -> Result<(), BotError> {
        let mut delays = self.delays.lock().unwrap();
        delays.push(delay);
        if delays.len() >= self.stop_after {
            Err(BotError::Stop)
        } else {
            Ok(())
        }
    }
}

/// A sleeper that must never be called (tests asserting no backoff happens).
pub struct NoSleep;

#[async_trait]
impl Sleeper for NoSleep {
    async fn sleep(&self, delay: f64) -> Result<(), BotError> {
        panic!("unexpected sleep of {delay}s");
    }
}

/// A sleeper that always cancels (the `asyncio.CancelledError` test).
pub struct CancellingSleep;

#[async_trait]
impl Sleeper for CancellingSleep {
    async fn sleep(&self, _delay: f64) -> Result<(), BotError> {
        Err(BotError::Cancelled)
    }
}

// --- Update builders -----------------------------------------------------------

/// Builder for the plain private-chat message updates (`_update` in Python).
pub struct UpdateBuilder {
    text: Value,
    chat_id: i64,
    sender: Option<i64>,
    username: Option<String>,
}

/// Start building a message update; defaults: chat 7, sender id 1, no
/// username. `text` may be any JSON value (the Python `_update` accepts
/// `object` so non-string texts can be tested).
pub fn update(text: Value) -> UpdateBuilder {
    UpdateBuilder {
        text,
        chat_id: 7,
        sender: Some(1),
        username: None,
    }
}

impl UpdateBuilder {
    /// `None` removes the sender id (and the whole `from` when no username).
    pub fn sender(mut self, sender: Option<i64>) -> Self {
        self.sender = sender;
        self
    }

    pub fn username(mut self, username: &str) -> Self {
        self.username = Some(username.to_string());
        self
    }

    pub fn build(self) -> Value {
        let mut msg = json!({ "chat": { "id": self.chat_id }, "text": self.text });
        let mut frm = json!({});
        let mut identified = false;
        if let Some(sender) = self.sender {
            frm["id"] = json!(sender);
            identified = true;
        }
        if let Some(username) = &self.username {
            frm["username"] = json!(username);
            identified = true;
        }
        if identified {
            msg["from"] = frm;
        }
        json!({ "update_id": 1, "message": msg })
    }
}

/// Fluent builder for document-message updates (`_pdf_update` in Python);
/// the defaults are a minimal valid PDF document message.
#[derive(Default)]
pub struct PdfArgs {
    file_id: Option<String>,
    file_name: Option<String>,
    file_size: Option<i64>,
    mime_type: Option<String>,
    text: Option<String>,
    sender: i64,
}

impl PdfArgs {
    /// The default PDF document update (`file_id="f123"`,
    /// `file_name="paper.pdf"`, `file_size=1024`, mime
    /// `application/pdf`, sender id 1).
    pub fn new() -> Self {
        Self {
            file_id: Some("f123".to_string()),
            file_name: Some("paper.pdf".to_string()),
            file_size: Some(1024),
            mime_type: Some("application/pdf".to_string()),
            ..Default::default()
        }
    }

    /// `None` omits the field from the document (as in the Python helper).
    pub fn file_id(mut self, file_id: Option<&str>) -> Self {
        self.file_id = file_id.map(str::to_string);
        self
    }

    pub fn file_name(mut self, file_name: Option<&str>) -> Self {
        self.file_name = file_name.map(str::to_string);
        self
    }

    pub fn file_size(mut self, file_size: Option<i64>) -> Self {
        self.file_size = file_size;
        self
    }

    pub fn mime_type(mut self, mime_type: Option<&str>) -> Self {
        self.mime_type = mime_type.map(str::to_string);
        self
    }

    /// A text caption on the document message.
    pub fn caption(mut self, text: &str) -> Self {
        self.text = Some(text.to_string());
        self
    }

    pub fn sender(mut self, sender: i64) -> Self {
        self.sender = sender;
        self
    }

    pub fn build(self) -> Value {
        let mut document = json!({});
        if let Some(file_id) = &self.file_id {
            document["file_id"] = json!(file_id);
        }
        if let Some(file_name) = &self.file_name {
            document["file_name"] = json!(file_name);
        }
        if let Some(file_size) = self.file_size {
            document["file_size"] = json!(file_size);
        }
        if let Some(mime_type) = &self.mime_type {
            document["mime_type"] = json!(mime_type);
        }
        let mut message = json!({
            "chat": { "id": 7 },
            "from": { "id": self.sender },
            "document": document,
        });
        if let Some(text) = &self.text {
            message["text"] = json!(text);
        }
        json!({ "update_id": 1, "message": message })
    }
}

/// The default PDF document update.
pub fn pdf() -> Value {
    PdfArgs::new().build()
}

/// Builder for inline-keyboard callback updates.
///
/// Defaults mirror [`update`]: chat 7, sender id 1, no username. The message
/// being edited is chat 7 / message 500 unless overridden.
pub struct CallbackBuilder {
    data: String,
    chat_id: i64,
    message_id: i64,
    sender: Option<i64>,
    username: Option<String>,
    query_id: String,
}

/// Start building a callback-query update carrying `data`.
pub fn callback(data: &str) -> CallbackBuilder {
    CallbackBuilder {
        data: data.to_string(),
        chat_id: 7,
        message_id: 500,
        sender: Some(1),
        username: None,
        query_id: "cq1".to_string(),
    }
}

impl CallbackBuilder {
    /// `None` removes the sender id (and the whole `from` when no username).
    pub fn sender(mut self, sender: Option<i64>) -> Self {
        self.sender = sender;
        self
    }

    pub fn username(mut self, username: &str) -> Self {
        self.username = Some(username.to_string());
        self
    }

    /// The chat the pressed button lives in.
    pub fn chat(mut self, chat_id: i64) -> Self {
        self.chat_id = chat_id;
        self
    }

    /// The message carrying the keyboard.
    pub fn message(mut self, message_id: i64) -> Self {
        self.message_id = message_id;
        self
    }

    /// Telegram's id for this press, echoed back by `answerCallbackQuery`.
    pub fn query_id(mut self, query_id: &str) -> Self {
        self.query_id = query_id.to_string();
        self
    }

    pub fn build(self) -> Value {
        let msg = json!({
            "chat": { "id": self.chat_id },
            "message_id": self.message_id,
        });
        let mut frm = json!({});
        let mut identified = false;
        if let Some(sender) = self.sender {
            frm["id"] = json!(sender);
            identified = true;
        }
        if let Some(username) = &self.username {
            frm["username"] = json!(username);
            identified = true;
        }
        let mut callback_query = json!({
            "id": self.query_id,
            "data": self.data,
            "message": msg,
        });
        if identified {
            callback_query["from"] = frm;
        }
        json!({ "update_id": 1, "callback_query": callback_query })
    }
}

// --- Harness helpers -------------------------------------------------------------

/// Run `handle_update` with fake Telegram + Paperflow transports (the Python
/// `_handle` helper).
pub async fn handle(
    settings: &BotSettings,
    tg: Arc<FakeTransport>,
    pf: Arc<FakeTransport>,
    update: &Value,
) {
    // Python: `TelegramApi(settings.bot_token or "TOK", ...)` — an empty
    // token still builds a (fake) URL.
    let token = if settings.bot_token.is_empty() {
        "TOK"
    } else {
        settings.bot_token.as_str()
    };
    let api = TelegramApi::new(token, &settings.telegram_api_base, tg);
    let paperflow = PaperflowClient::new(&settings.paperflow_api_url, pf);
    handle_update(settings, &api, &paperflow, update)
        .await
        .expect("handle_update propagates no error");
}

/// Run `poll_loop` with fake transports (the Python `_poll` helper) and
/// return its outcome for assertions.
pub async fn poll(
    settings: &BotSettings,
    tg: Arc<FakeTransport>,
    pf: Arc<FakeTransport>,
    sleep: &dyn Sleeper,
) -> Result<(), BotError> {
    let api = TelegramApi::new("TOK", &settings.telegram_api_base, tg);
    let paperflow = PaperflowClient::new(&settings.paperflow_api_url, pf);
    poll_loop(settings, &api, &paperflow, sleep).await
}

/// Every `sendMessage` payload text in order (the Python `_sent_texts`).
pub fn sent_texts(tg: &FakeTransport) -> Vec<String> {
    tg.sent("sendMessage")
        .iter()
        .map(|req| {
            req.json()["text"]
                .as_str()
                .expect("sendMessage payload has text")
                .to_string()
        })
        .collect()
}

/// The single `sendMessage` payload text (the Python `_sent_text`).
pub fn sent_text(tg: &FakeTransport) -> String {
    let messages = tg.sent("sendMessage");
    assert_eq!(messages.len(), 1, "expected exactly one sendMessage");
    messages[0].json()["text"]
        .as_str()
        .expect("sendMessage payload has text")
        .to_string()
}
