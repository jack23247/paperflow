//! Update dispatch and the document flows (PDF papers, office documents).
//!
//! Port of `bot.main.handle_update` / `bot.main.process_document`, extended
//! with the Pipeline C document routing: `.pdf` goes to the paper endpoint,
//! `.docx/.pptx/.xlsx/.epub/.md/.txt` to the document endpoint (the same
//! allowlist the backend enforces), anything else is refused.

use serde_json::Value;

use crate::ai;
use crate::config::BotSettings;
use crate::error::BotError;
use crate::paperflow::PaperflowClient;
use crate::poll::TELEGRAM_MAX_DOWNLOAD_BYTES;
use crate::replies::{
    document_failure_reply, document_success_reply, duplicate_reply, extract_url, ingest_and_reply,
    paper_failure_reply, paper_success_reply, CANNOT_REACH, DENIED, HINT, NOT_SUPPORTED,
    PROCESSING_DOCUMENT, PROCESSING_PDF, PROCESSING_URL, TELEGRAM_FILE_ERROR, TOO_LARGE, USAGE,
};
use crate::telegram::TelegramApi;

/// Whether `sender` passes the allowlist. An empty allowlist (neither IDs nor
/// usernames configured) allows anyone; otherwise a sender must match on ID or
/// on @username.
fn allowed(settings: &BotSettings, sender: Option<&Value>) -> bool {
    if settings.allowed_user_ids.is_empty() && settings.allowed_usernames.is_empty() {
        return true;
    }
    let id_ok = sender
        .and_then(|s| s.get("id"))
        .and_then(Value::as_i64)
        .is_some_and(|id| settings.allowed_user_ids.contains(&id));
    let name_ok = sender
        .and_then(|s| s.get("username"))
        .and_then(Value::as_str)
        .is_some_and(|name| settings.allowed_usernames.contains(&name.to_lowercase()));
    id_ok || name_ok
}

/// The `from` object of a callback query, if present.
fn callback_sender(callback: &Value) -> Option<&Value> {
    callback.get("from").filter(|v| v.is_object())
}

/// Handle an inline-keyboard press on an AI panel.
///
/// The allowlist applies here too: a button is only as trustworthy as the
/// message carrying it, and a forwarded panel must not become a control surface
/// for someone who is not allowed to talk to the bot.
async fn handle_callback(
    settings: &BotSettings,
    api: &TelegramApi,
    paperflow: &PaperflowClient,
    callback: &Value,
) -> Result<(), BotError> {
    if !allowed(settings, callback_sender(callback)) {
        tracing::warn!(
            "callback from non-allowlisted user {:?} denied",
            callback_sender(callback).and_then(|s| s.get("id"))
        );
        // Acknowledge so the button spinner stops; the notice says why nothing
        // happened.
        if let Some(query_id) = callback.get("id").and_then(Value::as_str) {
            api.answer_callback_query(query_id, DENIED).await?;
        }
        return Ok(());
    }
    ai::apply_switch(settings, api, paperflow, callback).await
}

/// Document extensions routed to `POST /api/documents/upload` (the backend's
/// Pipeline C allowlist, minus PDFs which belong to the paper pipeline).
const DOCUMENT_EXTENSIONS: [&str; 6] = ["docx", "pptx", "xlsx", "epub", "md", "txt"];

/// The lowercased extension of `filename` without the dot, or `None`.
fn extension_of(filename: &str) -> Option<String> {
    let ext = filename.rsplit_once('.')?.1;
    if ext.is_empty() {
        None
    } else {
        Some(ext.to_ascii_lowercase())
    }
}

/// Which ingestion route a Telegram document message asks for.
enum Route {
    /// A PDF paper: `POST /api/papers/upload`.
    Paper,
    /// An allowlisted document: `POST /api/documents/upload`. Classification
    /// requires the filename extension, so the upload reuses the original
    /// name verbatim.
    Document,
    /// Anything else: refuse without downloading.
    Unsupported,
}

fn route_for(mime_type: Option<&str>, file_name: Option<&str>) -> Route {
    // The extension drives routing (the backend routes on it too, and
    // Telegram MIME types for office formats are inconsistent). PDFs keep
    // the Python-era MIME fallback for filename-less messages.
    if let Some(ext) = file_name.and_then(extension_of) {
        if ext == "pdf" {
            return Route::Paper;
        }
        if DOCUMENT_EXTENSIONS.contains(&ext.as_str()) {
            return Route::Document;
        }
    }
    if mime_type == Some("application/pdf") {
        return Route::Paper;
    }
    Route::Unsupported
}

/// Run the document flow: size/format guard, ack, fetch, upload, reply.
/// PDFs go to the paper endpoint, allowlisted documents to the document
/// endpoint.
pub async fn process_document(
    settings: &BotSettings,
    api: &TelegramApi,
    paperflow: &PaperflowClient,
    chat_id: i64,
    document: &Value,
) -> Result<(), BotError> {
    let Some(file_id) = document
        .get("file_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        tracing::warn!("document message without a usable file_id; ignoring");
        return Ok(());
    };
    if let Some(size) = document.get("file_size").and_then(Value::as_i64) {
        if size > TELEGRAM_MAX_DOWNLOAD_BYTES {
            api.send_message(chat_id, TOO_LARGE).await?;
            return Ok(());
        }
    }
    let mime_type = document.get("mime_type").and_then(Value::as_str);
    let file_name = document.get("file_name").and_then(Value::as_str);
    match route_for(mime_type, file_name) {
        Route::Paper => process_paper(settings, api, paperflow, chat_id, file_id, file_name).await,
        Route::Document => {
            process_office_document(settings, api, paperflow, chat_id, file_id, file_name).await
        }
        Route::Unsupported => {
            api.send_message(chat_id, NOT_SUPPORTED).await?;
            Ok(())
        }
    }
}

/// The PDF paper flow (unchanged behaviour): ack, fetch, upload, reply.
async fn process_paper(
    settings: &BotSettings,
    api: &TelegramApi,
    paperflow: &PaperflowClient,
    chat_id: i64,
    file_id: &str,
    file_name: Option<&str>,
) -> Result<(), BotError> {
    api.send_message(chat_id, PROCESSING_PDF).await?;

    let data = async {
        let file_path = api.get_file(file_id).await?;
        api.download_file(&file_path).await
    }
    .await;
    let data = match data {
        Ok(bytes) => bytes,
        Err(BotError::Api(_) | BotError::Transport(_)) => {
            tracing::error!("could not fetch document {file_id} from Telegram");
            api.send_message(chat_id, TELEGRAM_FILE_ERROR).await?;
            return Ok(());
        }
        Err(other) => return Err(other),
    };

    let filename = file_name
        .filter(|name| name.to_lowercase().ends_with(".pdf"))
        .map(|name| name.to_string())
        .unwrap_or_else(|| format!("telegram-{file_id}.pdf"));
    let (status, body) = match paperflow.upload_paper(&filename, &data).await {
        Ok(pair) => pair,
        Err(BotError::Transport(_)) => {
            tracing::error!(
                "could not reach Paperflow at {}",
                settings.paperflow_api_url
            );
            api.send_message(chat_id, CANNOT_REACH).await?;
            return Ok(());
        }
        Err(other) => return Err(other),
    };
    let reply = if status == 201 {
        paper_success_reply(settings, &body, &filename)
    } else if status == 409 {
        duplicate_reply(settings, &body)
    } else {
        paper_failure_reply(status, &body)
    };
    api.send_message(chat_id, &reply).await?;
    Ok(())
}

/// The office-document flow (Pipeline C): ack, fetch, upload to the document
/// endpoint, reply. A byte-identical re-upload is rejected with 409 (the
/// backend keys documents on the digest of the uploaded bytes); a re-upload of
/// *different* bytes still succeeds with a suffixed slug, so only 201 and 409
/// have dedicated replies.
async fn process_office_document(
    settings: &BotSettings,
    api: &TelegramApi,
    paperflow: &PaperflowClient,
    chat_id: i64,
    file_id: &str,
    file_name: Option<&str>,
) -> Result<(), BotError> {
    // route_for only picks this branch with a recognized extension, so the
    // original name is always present and usable.
    let filename = file_name.unwrap_or_default().to_string();
    api.send_message(chat_id, PROCESSING_DOCUMENT).await?;

    let data = async {
        let file_path = api.get_file(file_id).await?;
        api.download_file(&file_path).await
    }
    .await;
    let data = match data {
        Ok(bytes) => bytes,
        Err(BotError::Api(_) | BotError::Transport(_)) => {
            tracing::error!("could not fetch document {file_id} from Telegram");
            api.send_message(chat_id, TELEGRAM_FILE_ERROR).await?;
            return Ok(());
        }
        Err(other) => return Err(other),
    };

    let (status, body) = match paperflow.upload_document(&filename, &data).await {
        Ok(pair) => pair,
        Err(BotError::Transport(_)) => {
            tracing::error!(
                "could not reach Paperflow at {}",
                settings.paperflow_api_url
            );
            api.send_message(chat_id, CANNOT_REACH).await?;
            return Ok(());
        }
        Err(other) => return Err(other),
    };
    let reply = if status == 201 {
        document_success_reply(settings, &body, &filename)
    } else if status == 409 {
        duplicate_reply(settings, &body)
    } else {
        document_failure_reply(status, &body)
    };
    api.send_message(chat_id, &reply).await?;
    Ok(())
}

/// Process one Telegram update (user messages with text and/or a document, or
/// an inline-keyboard press).
pub async fn handle_update(
    settings: &BotSettings,
    api: &TelegramApi,
    paperflow: &PaperflowClient,
    update: &Value,
) -> Result<(), BotError> {
    if let Some(callback) = update.get("callback_query").filter(|v| v.is_object()) {
        return handle_callback(settings, api, paperflow, callback).await;
    }
    let Some(msg) = update.get("message").filter(|v| v.is_object()) else {
        return Ok(()); // edited messages, channel posts, ...
    };
    let Some(chat) = msg.get("chat").filter(|v| v.is_object()) else {
        return Ok(());
    };
    let Some(chat_id) = chat.get("id").and_then(Value::as_i64) else {
        return Ok(());
    };
    let sender = msg.get("from").filter(|v| v.is_object());
    let sender_id = sender.and_then(|s| s.get("id")).and_then(Value::as_i64);
    let sender_username = sender
        .and_then(|s| s.get("username"))
        .and_then(Value::as_str);
    if !allowed(settings, sender) {
        tracing::warn!(
            "message from non-allowlisted user id={sender_id:?} username={sender_username:?} denied"
        );
        api.send_message(chat_id, DENIED).await?;
        return Ok(());
    }
    let text = msg.get("text").and_then(Value::as_str);
    if let Some(text) = text {
        let stripped = text.trim();
        let lowered = stripped.to_lowercase();
        if lowered == "/start" || lowered == "/help" {
            api.send_message(chat_id, USAGE).await?;
            return Ok(());
        }
        if lowered == ai::AI_COMMAND {
            return ai::send_panel(settings, api, paperflow, chat_id).await;
        }
    }
    if let Some(document) = msg.get("document").filter(|v| v.is_object()) {
        // A PDF wins over any URL in its caption (the caption is ignored).
        return process_document(settings, api, paperflow, chat_id, document).await;
    }
    let Some(text) = text else {
        return Ok(());
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let Some(url) = extract_url(trimmed) else {
        api.send_message(chat_id, &HINT).await?;
        return Ok(());
    };
    api.send_message(chat_id, PROCESSING_URL).await?;
    let reply = ingest_and_reply(settings, paperflow, &url).await?;
    api.send_message(chat_id, &reply).await?;
    Ok(())
}
