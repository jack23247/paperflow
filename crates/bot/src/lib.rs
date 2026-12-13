//! Paperflow Telegram bot — long-polls the Bot API and ingests content.
//!
//! Port of `bot/main.py` + `bot/config.py`. Flow:
//!
//! * Long-polls `getUpdates` (no public inbound URL is required).
//! * Article URLs are POSTed to the Paperflow backend's `POST /api/web`
//!   endpoint.
//! * PDF documents (20 MB or smaller — the Telegram Bot API download limit)
//!   are fetched via `getFile` and uploaded to `POST /api/papers/upload`.
//! * Office/markdown/text documents (`.docx`, `.pptx`, `.xlsx`, `.epub`,
//!   `.md`, `.txt`) are uploaded to `POST /api/documents/upload` (Pipeline
//!   C); the same size limit applies. Anything else is refused.
//! * Each ingestion is acknowledged first, then the bot replies with the
//!   outcome, including the reader link.
//! * `/ai` opens the AI panel: a message with one inline-keyboard button per
//!   LLM pass, posted to `POST /api/system/ai` and redrawn in place. Buttons
//!   appear only while the configured model is answering.
//! * Honors an optional allowlist of user IDs and/or @usernames; an empty
//!   allowlist allows anyone.
//!
//! The bot is an independent deployable: it shares no volume, database, or
//! code with the backend — HTTP only.

mod ai;
mod config;
mod error;
mod handler;
mod paperflow;
mod poll;
mod replies;
mod telegram;
mod transport;

pub use ai::{AiPanel, AiPassState, AI_COMMAND, AI_NOT_CONFIGURED, AI_UNREADABLE};
pub use config::{
    load_bot_settings, parse_allowed_user_ids, parse_allowed_usernames, BotSettings,
    DEFAULT_PAPERFLOW_API_URL, DEFAULT_READER_URL, DEFAULT_TELEGRAM_API_BASE,
};
pub use error::BotError;
pub use handler::{handle_update, process_document};
pub use paperflow::PaperflowClient;
pub use poll::{
    park, poll_loop, Sleeper, TokioSleeper, LONG_REQUEST_TIMEOUT, MAX_BACKOFF, MAX_RETRY_AFTER,
    PARK_INTERVAL, POLL_TIMEOUT, TELEGRAM_MAX_DOWNLOAD_BYTES,
};
pub use replies::{
    document_failure_reply, document_success_reply, duplicate_reply, extract_url, failure_reply,
    ingest_and_reply, paper_failure_reply, paper_success_reply, reader_link, success_reply,
    CANNOT_REACH, DENIED, HINT, NOT_SUPPORTED, PROCESSING_DOCUMENT, PROCESSING_PDF, PROCESSING_URL,
    TELEGRAM_FILE_ERROR, TOO_LARGE, USAGE,
};
pub use telegram::TelegramApi;
pub use transport::{
    json_body, upload_multipart, HttpMethod, HttpRequest, HttpTransport, RawResponse,
    ReqwestTransport,
};
