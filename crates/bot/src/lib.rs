//! Paperflow Telegram bot — long-polls the Bot API and ingests content.
//! Forwards article URLs and document uploads to the Paperflow backend over
//! HTTP and replies with the outcome. An independent deployable: shares no
//! volume, database or code with the backend — HTTP only.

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
