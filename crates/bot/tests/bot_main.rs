//! Hermetic tests for the Telegram bot (port of `bot/tests/test_bot_main.py`).
//!
//! No network is involved: both the Telegram Bot API and the Paperflow
//! backend are faked behind the injected [`HttpTransport`] (the
//! `httpx.MockTransport` equivalent), and all async code runs through
//! `#[tokio::test]`.

mod common;

use std::collections::HashSet;
use std::sync::Arc;

use common::{
    callback, handle, poll, sent_text, sent_texts, update, CancellingSleep, FakeTransport, NoSleep,
    PdfArgs, RecordingSleep, Script,
};
use paperflow_bot::{
    paper_failure_reply, paper_success_reply, park, reader_link, success_reply, BotError,
    BotSettings, HttpMethod, RawResponse, TelegramApi, AI_COMMAND, AI_NOT_CONFIGURED, CANNOT_REACH,
    DENIED, HINT, LONG_REQUEST_TIMEOUT, NOT_SUPPORTED, PARK_INTERVAL, POLL_TIMEOUT,
    PROCESSING_DOCUMENT, PROCESSING_PDF, PROCESSING_URL, TELEGRAM_FILE_ERROR,
    TELEGRAM_MAX_DOWNLOAD_BYTES, TOO_LARGE, USAGE,
};
use serde_json::{json, Value};

fn settings() -> BotSettings {
    BotSettings {
        bot_token: "TOK".to_string(), // fake token for hermetic tests, never a real credential
        paperflow_api_url: "http://paperflow:8000".to_string(),
        reader_url: "http://reader:8080".to_string(),
        telegram_api_base: "https://api.telegram.org".to_string(),
        ..Default::default()
    }
}

fn body_201() -> Value {
    json!({
        "slug": "article-slug",
        "url": "https://example.com/article",
        "title": "Article Title",
        "markdown_path": "data/web/article-slug.md",
        "created_at": "2026-01-01T00:00:00Z",
        "reader_url": "/web/article-slug.html",
    })
}

fn body_409() -> Value {
    json!({
        "detail": "article from https://example.com/article is already stored",
        "existing": {
            "slug": "article-slug",
            "title": "Article Title",
            "reader_url": "/web/article-slug.html",
        },
    })
}

const PDF_BYTES: &[u8] = b"%PDF-1.4 fake pdf content\n%%EOF\n";

fn body_201_paper() -> Value {
    json!({
        "slug": "attention-is-all-you-need",
        "title": "Attention Is All You Need",
        "reader_url": "/papers/attention-is-all-you-need.html",
    })
}

fn body_409_paper() -> Value {
    json!({
        "detail": "paper from https://example.com/article is already stored",
        "existing": body_201_paper(),
    })
}

/// A Telegram fake scripted for a full PDF round trip (ack, file, bytes,
/// reply) — the Python `_pdf_fake`.
fn pdf_fake() -> Arc<FakeTransport> {
    FakeTransport::scripted(vec![
        Script::Result(json!({ "chat_id": 7 })), // PROCESSING_PDF ack
        Script::Result(json!({ "file_path": "files/x.pdf" })), // getFile
        Script::Raw(RawResponse {
            status: 200,
            body: PDF_BYTES.to_vec(),
        }), // file download
        Script::Result(json!({ "chat_id": 7 })), // result reply
    ])
}

const DOC_BYTES: &[u8] = b"PK\x03\x04 fake docx content";

fn body_201_document() -> Value {
    json!({
        "slug": "quarterly-deck",
        "title": "Quarterly Deck",
        "format": "pptx",
        "markdown_path": "documents/quarterly-deck.md",
        "created_at": "2026-01-01T00:00:00Z",
        "reader_url": "/documents/quarterly-deck.html",
    })
}

/// Like [`pdf_fake`] but for the document round trip (same four calls; the
/// downloaded bytes differ).
fn doc_fake(file_path: &str, bytes: &[u8]) -> Arc<FakeTransport> {
    FakeTransport::scripted(vec![
        Script::Result(json!({ "chat_id": 7 })), // PROCESSING_DOCUMENT ack
        Script::Result(json!({ "file_path": file_path })), // getFile
        Script::Raw(RawResponse {
            status: 200,
            body: bytes.to_vec(),
        }), // file download
        Script::Result(json!({ "chat_id": 7 })), // result reply
    ])
}

// --------------------------------------------------------------- extract_url

#[test]
fn extract_url_plain() {
    assert_eq!(
        paperflow_bot::extract_url("read https://example.com/a out"),
        Some("https://example.com/a".to_string())
    );
}

#[test]
fn extract_url_first_of_two() {
    assert_eq!(
        paperflow_bot::extract_url("https://one.example https://two.example"),
        Some("https://one.example".to_string())
    );
}

#[test]
fn extract_url_strips_trailing_punctuation() {
    let cases = [
        ("https://x.org/a.", "https://x.org/a"),
        ("see https://x.org/b,", "https://x.org/b"),
        ("see https://x.org/c;", "https://x.org/c"),
        ("see https://x.org/d!", "https://x.org/d"),
        ("see https://x.org/e?", "https://x.org/e"),
        ("(https://x.org/f)", "https://x.org/f"),
        ("https://x.org/g:'", "https://x.org/g"),
    ];
    for (text, expected) in cases {
        assert_eq!(
            paperflow_bot::extract_url(text),
            Some(expected.to_string()),
            "text={text:?}"
        );
    }
}

#[test]
fn extract_url_without_http_url_returns_none() {
    for text in ["no link here", "", "ftp://example.com/file"] {
        assert_eq!(paperflow_bot::extract_url(text), None, "text={text:?}");
    }
}

// -------------------------------------------------------------- reader_link

#[test]
fn reader_link_relative_path_is_prefixed() {
    let s = BotSettings {
        reader_url: "http://reader:8080".to_string(),
        ..Default::default()
    };
    assert_eq!(
        reader_link(&s, &json!({ "reader_url": "/web/slug.html" })),
        "http://reader:8080/web/slug.html"
    );
}

#[test]
fn reader_link_absolute_path_passes_through() {
    let s = BotSettings {
        reader_url: "http://reader:8080".to_string(),
        ..Default::default()
    };
    assert_eq!(
        reader_link(&s, &json!({ "reader_url": "https://other.example/x.html" })),
        "https://other.example/x.html"
    );
}

#[test]
fn reader_link_missing_falls_back_to_base() {
    let s = BotSettings {
        reader_url: "http://reader:8080".to_string(),
        ..Default::default()
    };
    assert_eq!(reader_link(&s, &json!({})), "http://reader:8080/");
}

// ----------------------------------------------------------- reply builders

#[test]
fn success_reply_uses_title_and_reader_link() {
    let s = BotSettings {
        reader_url: "http://reader:8080".to_string(),
        ..Default::default()
    };
    assert_eq!(
        success_reply(&s, "https://example.com/article", &body_201()),
        "✅ Ingested “Article Title”.\nRead it: http://reader:8080/web/article-slug.html"
    );
}

#[test]
fn success_reply_falls_back_to_url_without_title() {
    let s = BotSettings {
        reader_url: "http://reader:8080".to_string(),
        ..Default::default()
    };
    assert_eq!(
        success_reply(
            &s,
            "https://example.com/article",
            &json!({ "reader_url": "/web/x.html" })
        ),
        "✅ Ingested “https://example.com/article”.\nRead it: http://reader:8080/web/x.html"
    );
}

#[test]
fn duplicate_reply_uses_existing_article() {
    let s = BotSettings {
        reader_url: "http://reader:8080".to_string(),
        ..Default::default()
    };
    assert_eq!(
        paperflow_bot::duplicate_reply(&s, &body_409()),
        "Already in Paperflow: “Article Title”.\nRead it: http://reader:8080/web/article-slug.html"
    );
}

#[test]
fn duplicate_reply_without_existing_mapping() {
    let s = BotSettings {
        reader_url: "http://reader:8080".to_string(),
        ..Default::default()
    };
    assert_eq!(
        paperflow_bot::duplicate_reply(&s, &json!({ "detail": "x" })),
        "Already in Paperflow: “that article”.\nRead it: http://reader:8080/"
    );
}

#[test]
fn failure_reply_400_phrasing() {
    assert_eq!(
        paperflow_bot::failure_reply(400, &json!({ "detail": "bad url" })),
        "Couldn't ingest that article: bad url"
    );
}

#[test]
fn failure_reply_500_phrasing() {
    assert_eq!(
        paperflow_bot::failure_reply(
            500,
            &json!({ "detail": "site build failed, article not published" })
        ),
        "Paperflow failed to publish the article: site build failed, article not published"
    );
}

#[test]
fn failure_reply_missing_detail_reports_status() {
    assert_eq!(
        paperflow_bot::failure_reply(500, &json!({})),
        "Paperflow failed to publish the article: HTTP 500"
    );
}

#[test]
fn paper_success_reply_matrix() {
    let s = BotSettings {
        reader_url: "http://reader:8080".to_string(),
        ..Default::default()
    };
    let cases: [(Value, &str, &str); 3] = [
        (body_201_paper(), "paper.pdf", "Attention Is All You Need"),
        (
            json!({ "reader_url": "/papers/x.html" }),
            "attention.pdf",
            "attention.pdf",
        ),
        (json!({ "reader_url": "/papers/x.html" }), "", "that paper"),
    ];
    for (body, filename, title) in cases {
        let reader = body["reader_url"].as_str().unwrap();
        assert_eq!(
            paper_success_reply(&s, &body, filename),
            format!("✅ Processed “{title}”.\nRead it: http://reader:8080{reader}")
        );
    }
}

#[test]
fn paper_failure_reply_matrix() {
    let cases: [(u16, Value, &str); 4] = [
        (
            400,
            json!({ "detail": "bad file" }),
            "Couldn't process that PDF: bad file",
        ),
        (
            413,
            json!({ "detail": "ignored" }),
            "That PDF exceeds the Paperflow upload limit.",
        ),
        (
            500,
            json!({ "detail": "boom" }),
            "Paperflow failed to publish the paper: boom",
        ),
        (
            500,
            json!({}),
            "Paperflow failed to publish the paper: HTTP 500",
        ),
    ];
    for (status, body, expected) in cases {
        assert_eq!(paper_failure_reply(status, &body), expected);
    }
}

// ------------------------------------------------------------ handle_update

#[tokio::test]
async fn handle_update_ingests_url_and_replies_with_reader_link() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &update(json!("read https://example.com/article now")).build(),
    )
    .await;

    let reqs = pf.all();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].url.ends_with("/api/web"));
    assert_eq!(
        reqs[0].json(),
        json!({ "url": "https://example.com/article" })
    );

    let acks = tg.sent("sendMessage");
    assert_eq!(acks[0].json()["chat_id"], json!(7));
    assert_eq!(
        sent_texts(&tg),
        vec![
            PROCESSING_URL.to_string(),
            "✅ Ingested “Article Title”.\nRead it: http://reader:8080/web/article-slug.html"
                .to_string(),
        ]
    );
}

#[tokio::test]
async fn handle_update_reply_on_409() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(409, body_409())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &update(json!("https://example.com/article")).build(),
    )
    .await;
    assert_eq!(
        sent_texts(&tg),
        vec![
            PROCESSING_URL.to_string(),
            "Already in Paperflow: “Article Title”.\nRead it: http://reader:8080/web/article-slug.html"
                .to_string(),
        ]
    );
    assert_eq!(pf.all().len(), 1);
}

#[tokio::test]
async fn handle_update_reply_on_400() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(400, json!({ "detail": "bad url" }))));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &update(json!("https://example.com/x")).build(),
    )
    .await;
    assert_eq!(
        sent_texts(&tg),
        vec![
            PROCESSING_URL.to_string(),
            "Couldn't ingest that article: bad url".to_string()
        ]
    );
}

#[tokio::test]
async fn handle_update_reply_on_500() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(
        500,
        json!({ "detail": "site build failed, article not published: boom" }),
    )));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &update(json!("https://example.com/x")).build(),
    )
    .await;
    assert_eq!(
        sent_texts(&tg),
        vec![
            PROCESSING_URL.to_string(),
            "Paperflow failed to publish the article: site build failed, article not published: boom"
                .to_string(),
        ]
    );
}

#[tokio::test]
async fn handle_update_transport_error_cannot_reach() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Err(BotError::Transport("boom".to_string())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &update(json!("https://example.com/x")).build(),
    )
    .await;
    assert_eq!(
        sent_texts(&tg),
        vec![PROCESSING_URL.to_string(), CANNOT_REACH.to_string()]
    );
    assert_eq!(pf.all().len(), 1);
}

#[tokio::test]
async fn handle_update_denies_non_allowlisted_sender() {
    let s = BotSettings {
        allowed_user_ids: HashSet::from([1]),
        ..settings()
    };
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    handle(
        &s,
        tg.clone(),
        pf.clone(),
        &update(json!("https://example.com/x"))
            .sender(Some(2))
            .build(),
    )
    .await;
    assert_eq!(sent_text(&tg), DENIED);
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_denies_missing_sender_when_allowlist_set() {
    let s = BotSettings {
        allowed_user_ids: HashSet::from([1]),
        ..settings()
    };
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    handle(
        &s,
        tg.clone(),
        pf.clone(),
        &update(json!("https://example.com/article"))
            .sender(None)
            .build(),
    )
    .await;
    assert_eq!(sent_text(&tg), DENIED);
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_allowlisted_sender_is_allowed() {
    let s = BotSettings {
        allowed_user_ids: HashSet::from([1]),
        ..settings()
    };
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    handle(
        &s,
        tg.clone(),
        pf.clone(),
        &update(json!("https://example.com/article")).build(),
    )
    .await;
    assert_eq!(pf.all().len(), 1);
}

#[tokio::test]
async fn handle_update_allows_sender_matched_by_username() {
    let s = BotSettings {
        allowed_usernames: HashSet::from(["jack23247".to_string()]),
        ..settings()
    };
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    handle(
        &s,
        tg.clone(),
        pf.clone(),
        &update(json!("https://example.com/article"))
            .sender(Some(999))
            .username("Jack23247")
            .build(),
    )
    .await;
    assert_eq!(pf.all().len(), 1);
    let texts = sent_texts(&tg);
    assert_eq!(texts[0], PROCESSING_URL);
    assert!(texts[1].contains('✅'));
}

#[tokio::test]
async fn handle_update_denies_sender_when_username_not_allowlisted() {
    let s = BotSettings {
        allowed_usernames: HashSet::from(["jack23247".to_string()]),
        ..settings()
    };
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    handle(
        &s,
        tg.clone(),
        pf.clone(),
        &update(json!("https://example.com/x"))
            .sender(Some(999))
            .username("someone_else")
            .build(),
    )
    .await;
    assert_eq!(sent_text(&tg), DENIED);
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_mixed_allowlist_matches_by_username_only() {
    let s = BotSettings {
        allowed_user_ids: HashSet::from([1]),
        allowed_usernames: HashSet::from(["matt_i_aa".to_string()]),
        ..settings()
    };
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    handle(
        &s,
        tg.clone(),
        pf.clone(),
        &update(json!("https://example.com/article"))
            .sender(Some(999))
            .username("Matt_I_AA")
            .build(),
    )
    .await;
    assert_eq!(pf.all().len(), 1);
    let texts = sent_texts(&tg);
    assert_eq!(texts[0], PROCESSING_URL);
    assert!(texts[1].contains('✅'));
}

#[tokio::test]
async fn handle_update_mixed_allowlist_denies_unmatched_sender() {
    let s = BotSettings {
        allowed_user_ids: HashSet::from([1]),
        allowed_usernames: HashSet::from(["matt_i_aa".to_string()]),
        ..settings()
    };
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    handle(
        &s,
        tg.clone(),
        pf.clone(),
        &update(json!("https://example.com/x"))
            .sender(Some(2))
            .username("jack23247")
            .build(),
    )
    .await;
    assert_eq!(sent_text(&tg), DENIED);
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_non_url_gets_hint() {
    for text in ["hello there", "check ftp://example.com"] {
        let tg = FakeTransport::scripted(vec![]);
        let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
        handle(
            &settings(),
            tg.clone(),
            pf.clone(),
            &update(json!(text)).build(),
        )
        .await;
        assert_eq!(sent_text(&tg), HINT.as_str(), "text={text:?}");
        assert!(pf.all().is_empty());
    }
}

#[tokio::test]
async fn handle_update_commands_get_usage() {
    for command in ["/start", "/help"] {
        let tg = FakeTransport::scripted(vec![]);
        let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
        handle(
            &settings(),
            tg.clone(),
            pf.clone(),
            &update(json!(command)).build(),
        )
        .await;
        assert_eq!(sent_text(&tg), USAGE, "command={command:?}");
        assert!(pf.all().is_empty());
    }
}

#[tokio::test]
async fn handle_update_ignores_updates_without_message() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &json!({ "update_id": 1 }),
    )
    .await;
    assert!(tg.sent("sendMessage").is_empty());
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_ignores_non_string_text() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &update(json!(42)).build(),
    )
    .await;
    assert!(tg.sent("sendMessage").is_empty());
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_ignores_blank_text() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &update(json!("   ")).build(),
    )
    .await;
    assert!(tg.sent("sendMessage").is_empty());
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_ignores_non_int_chat_id() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    let update = json!({
        "update_id": 1,
        "message": { "chat": { "id": "abc" }, "text": "https://example.com/x", "from": { "id": 1 } },
    });
    handle(&settings(), tg.clone(), pf.clone(), &update).await;
    assert!(tg.sent("sendMessage").is_empty());
    assert!(pf.all().is_empty());
}

// ------------------------------------------------------------------- AI panel

/// A panel body as `GET /api/system/ai` answers it: three passes, the first
/// chosen by the operator and on, the other two still following `.env` and off.
fn ai_body() -> Value {
    json!({
        "configured": true,
        "reachable": true,
        "model": "gpt-4o-mini",
        "passes": [
            {"key": "summarization", "label": "Summarize papers", "enabled": true, "chosen": true},
            {"key": "md_cleanup", "label": "Clean up extracted Markdown", "enabled": false, "chosen": false},
            {"key": "meta_repair", "label": "Repair weak metadata", "enabled": false, "chosen": false},
        ],
    })
}

/// Settings with an allowlist that excludes the test sender (id 1).
fn restricted_settings() -> BotSettings {
    BotSettings {
        allowed_user_ids: [999i64].into_iter().collect(),
        ..settings()
    }
}

/// The `inline_keyboard` rows of the single `sendMessage` payload.
fn sent_rows(tg: &FakeTransport) -> Value {
    let messages = tg.sent("sendMessage");
    assert_eq!(messages.len(), 1, "expected exactly one sendMessage");
    messages[0].json()["reply_markup"]["inline_keyboard"].clone()
}

#[tokio::test]
async fn ai_command_sends_one_button_per_pass() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(200, ai_body())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &update(json!(AI_COMMAND)).build(),
    )
    .await;

    // The panel is read from the backend, not assumed.
    let reads = pf.all();
    assert_eq!(reads.len(), 1);
    assert_eq!(reads[0].method, HttpMethod::Get);
    assert!(reads[0].url.ends_with("/api/system/ai"));

    let rows = sent_rows(&tg);
    let texts: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row[0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        [
            "✅ Summarize papers",
            "⬜ Clean up extracted Markdown (env)",
            "⬜ Repair weak metadata (env)",
        ]
    );
    // A button carries the state it would set, so a press is an absolute write.
    let data: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row[0]["callback_data"].as_str().unwrap())
        .collect();
    assert_eq!(
        data,
        [
            "ai:summarization:off",
            "ai:md_cleanup:on",
            "ai:meta_repair:on",
        ]
    );
    let text = sent_text(&tg);
    assert!(
        text.contains("gpt-4o-mini"),
        "panel names the model: {text}"
    );
    assert!(
        text.contains(".env default"),
        "panel explains (env): {text}"
    );
}

#[tokio::test]
async fn ai_command_explains_instead_of_showing_switches_when_the_model_is_down() {
    let mut body = ai_body();
    body["reachable"] = json!(false);
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(200, body)));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &update(json!(AI_COMMAND)).build(),
    )
    .await;

    // No keyboard at all: a switch that cannot do anything is worse than none.
    let messages = tg.sent("sendMessage");
    assert_eq!(messages.len(), 1);
    assert!(messages[0].json().get("reply_markup").is_none());
    let payload = messages[0].json();
    let text = payload["text"].as_str().unwrap();
    assert!(text.contains("not reachable"), "{text}");
    assert!(text.contains("gpt-4o-mini"), "{text}");
}

#[tokio::test]
async fn ai_command_says_so_when_no_model_is_configured() {
    let mut body = ai_body();
    body["configured"] = json!(false);
    body["reachable"] = json!(false);
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(200, body)));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &update(json!(AI_COMMAND)).build(),
    )
    .await;

    let messages = tg.sent("sendMessage");
    assert_eq!(messages.len(), 1);
    assert!(messages[0].json().get("reply_markup").is_none());
    assert_eq!(
        messages[0].json()["text"].as_str().unwrap(),
        AI_NOT_CONFIGURED
    );
}

#[tokio::test]
async fn ai_command_reports_an_unreachable_backend() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Err(BotError::Transport("down".to_string())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &update(json!(AI_COMMAND)).build(),
    )
    .await;
    assert_eq!(sent_text(&tg), CANNOT_REACH);
}

#[tokio::test]
async fn ai_command_reports_a_backend_that_did_not_understand() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(
        500,
        json!({"detail": "database is locked"}),
    )));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &update(json!(AI_COMMAND)).build(),
    )
    .await;
    assert_eq!(
        sent_text(&tg),
        "Paperflow could not update the AI settings: database is locked"
    );
}

#[tokio::test]
async fn ai_callback_posts_the_pressed_state_and_redraws_the_panel() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(200, ai_body())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &callback("ai:md_cleanup:on").build(),
    )
    .await;

    // The spinner is stopped before the (slow) rebuild starts.
    let answers = tg.sent("answerCallbackQuery");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].json()["callback_query_id"], json!("cq1"));

    // Exactly one pass is posted, and the backend is told to rebuild.
    let writes = pf.sent("ai");
    assert_eq!(writes.len(), 1, "one backend write expected");
    assert_eq!(writes[0].method, HttpMethod::Post);
    assert_eq!(
        writes[0].content_type.as_deref(),
        Some("application/json"),
        "the backend only takes the JSON form for a single pass"
    );
    assert_eq!(writes[0].json(), json!({"md_cleanup": true}));

    // The panel message is redrawn in place rather than replaced.
    let edits = tg.sent("editMessageText");
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].json()["chat_id"], json!(7));
    assert_eq!(edits[0].json()["message_id"], json!(500));
    assert!(edits[0].json()["text"]
        .as_str()
        .unwrap()
        .contains("gpt-4o-mini"));
    assert!(
        edits[0].json()["reply_markup"]["inline_keyboard"]
            .as_array()
            .unwrap()
            .len()
            == 3
    );
}

#[tokio::test]
async fn ai_callback_turns_a_pass_off_with_the_same_round_trip() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(200, ai_body())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &callback("ai:summarization:off").build(),
    )
    .await;
    assert_eq!(pf.sent("ai")[0].json(), json!({"summarization": false}));
    assert_eq!(tg.sent("editMessageText").len(), 1);
}

#[tokio::test]
async fn ai_callback_from_a_non_allowlisted_user_is_denied() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(200, ai_body())));
    handle(
        &restricted_settings(),
        tg.clone(),
        pf.clone(),
        &callback("ai:md_cleanup:on").build(),
    )
    .await;

    // A forwarded panel is not a control surface for an outsider.
    assert!(pf.all().is_empty(), "no backend write for a denied press");
    let answers = tg.sent("answerCallbackQuery");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].json()["text"], json!(DENIED));
    assert!(tg.sent("editMessageText").is_empty());
}

#[tokio::test]
async fn ai_callback_with_foreign_data_is_ignored() {
    // A button from some other bot, or a stale keyboard: acknowledge it so the
    // spinner stops, but change nothing.
    let pf = FakeTransport::fixed(Ok(RawResponse::json(200, ai_body())));
    for data in ["something:else", "ai:md_cleanup:maybe", "ai::on"] {
        let tg = FakeTransport::scripted(vec![]);
        handle(&settings(), tg.clone(), pf.clone(), &callback(data).build()).await;
        assert_eq!(tg.sent("answerCallbackQuery").len(), 1, "data={data:?}");
        assert!(tg.sent("editMessageText").is_empty(), "data={data:?}");
        assert!(pf.all().is_empty(), "data={data:?}");
    }
}

#[tokio::test]
async fn ai_callback_matches_the_username_allowlist() {
    let s = BotSettings {
        allowed_user_ids: HashSet::from([1]),
        allowed_usernames: HashSet::from(["matt_i_aa".to_string()]),
        ..settings()
    };
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(200, ai_body())));
    handle(
        &s,
        tg.clone(),
        pf.clone(),
        &callback("ai:md_cleanup:on")
            .sender(Some(999))
            .username("Matt_I_AA")
            .build(),
    )
    .await;
    // The ID is not allowlisted, but the username is, so the press counts.
    assert_eq!(pf.sent("ai").len(), 1);
    assert_eq!(tg.sent("editMessageText").len(), 1);
}

#[tokio::test]
async fn ai_callback_edits_the_message_it_came_from() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(200, ai_body())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &callback("ai:meta_repair:on")
            .chat(42)
            .message(77)
            .query_id("cq9")
            .build(),
    )
    .await;

    let answers = tg.sent("answerCallbackQuery");
    assert_eq!(answers[0].json()["callback_query_id"], json!("cq9"));
    let edits = tg.sent("editMessageText");
    assert_eq!(edits[0].json()["chat_id"], json!(42));
    assert_eq!(edits[0].json()["message_id"], json!(77));
    assert_eq!(pf.sent("ai")[0].json(), json!({"meta_repair": true}));
}

#[tokio::test]
async fn ai_callback_reports_a_rejected_write() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(
        400,
        json!({"detail": "each AI pass must be a boolean"}),
    )));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &callback("ai:md_cleanup:on").build(),
    )
    .await;

    // The acknowledgment is already spent, so the failure arrives as a message.
    assert_eq!(tg.sent("editMessageText").len(), 0);
    assert_eq!(
        sent_text(&tg),
        "Paperflow could not update the AI settings: each AI pass must be a boolean"
    );
}

// ---------------------------------------------------------- PDF documents

#[tokio::test]
async fn handle_update_pdf_happy_path_uploads_and_replies() {
    let tg = pdf_fake();
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_paper())));
    handle(&settings(), tg.clone(), pf.clone(), &common::pdf()).await;

    let uploads = pf.all();
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0].url.ends_with("/api/papers/upload"));
    assert!(uploads[0]
        .content_type
        .as_deref()
        .is_some_and(|ct| ct.starts_with("multipart/form-data; boundary=")));
    let body = uploads[0].text();
    assert!(body.contains("name=\"file\"; filename=\"paper.pdf\""));
    let pdf_text = String::from_utf8_lossy(PDF_BYTES);
    assert!(body.contains(pdf_text.as_ref()));

    let get_file = tg.sent("getFile");
    assert_eq!(get_file.len(), 1);
    assert_eq!(get_file[0].json(), json!({ "file_id": "f123" }));
    let downloads: Vec<_> = tg
        .all()
        .iter()
        .filter(|r| r.url == "https://api.telegram.org/file/botTOK/files/x.pdf")
        .cloned()
        .collect();
    assert_eq!(downloads.len(), 1);
    assert_eq!(downloads[0].method, HttpMethod::Get);
    assert_eq!(downloads[0].timeout, Some(LONG_REQUEST_TIMEOUT));

    assert_eq!(
        sent_texts(&tg),
        vec![
            PROCESSING_PDF.to_string(),
            "✅ Processed “Attention Is All You Need”.\nRead it: http://reader:8080/papers/attention-is-all-you-need.html"
                .to_string(),
        ]
    );
}

#[tokio::test]
async fn handle_update_pdf_beats_url_in_caption() {
    let tg = pdf_fake();
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_paper())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &PdfArgs::new()
            .caption("https://example.com/some-article")
            .build(),
    )
    .await;

    let uploads = pf.all();
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0].url.ends_with("/api/papers/upload")); // the caption URL is ignored
    let texts = sent_texts(&tg);
    assert_eq!(texts[0], PROCESSING_PDF);
    assert!(texts[1].contains('✅'));
}

#[tokio::test]
async fn handle_update_pdf_reply_on_409_uses_existing_paper() {
    let tg = pdf_fake();
    let pf = FakeTransport::fixed(Ok(RawResponse::json(409, body_409_paper())));
    handle(&settings(), tg.clone(), pf.clone(), &common::pdf()).await;
    assert_eq!(
        sent_texts(&tg),
        vec![
            PROCESSING_PDF.to_string(),
            "Already in Paperflow: “Attention Is All You Need”.\nRead it: http://reader:8080/papers/attention-is-all-you-need.html"
                .to_string(),
        ]
    );
    assert_eq!(pf.all().len(), 1);
}

#[tokio::test]
async fn handle_update_pdf_reply_on_400() {
    let tg = pdf_fake();
    let pf = FakeTransport::fixed(Ok(RawResponse::json(400, json!({ "detail": "bad file" }))));
    handle(&settings(), tg.clone(), pf.clone(), &common::pdf()).await;
    assert_eq!(
        sent_texts(&tg),
        vec![
            PROCESSING_PDF.to_string(),
            "Couldn't process that PDF: bad file".to_string()
        ]
    );
}

#[tokio::test]
async fn handle_update_pdf_reply_on_413() {
    let tg = pdf_fake();
    let pf = FakeTransport::fixed(Ok(RawResponse::json(413, json!({ "detail": "ignored" }))));
    handle(&settings(), tg.clone(), pf.clone(), &common::pdf()).await;
    assert_eq!(
        sent_texts(&tg),
        vec![
            PROCESSING_PDF.to_string(),
            "That PDF exceeds the Paperflow upload limit.".to_string()
        ]
    );
}

#[tokio::test]
async fn handle_update_pdf_reply_on_500() {
    let tg = pdf_fake();
    let pf = FakeTransport::fixed(Ok(RawResponse::json(
        500,
        json!({ "detail": "build exploded" }),
    )));
    handle(&settings(), tg.clone(), pf.clone(), &common::pdf()).await;
    assert_eq!(
        sent_texts(&tg),
        vec![
            PROCESSING_PDF.to_string(),
            "Paperflow failed to publish the paper: build exploded".to_string()
        ]
    );
}

#[tokio::test]
async fn handle_update_pdf_paperflow_unreachable() {
    let tg = pdf_fake();
    let pf = FakeTransport::fixed(Err(BotError::Transport("boom".to_string())));
    handle(&settings(), tg.clone(), pf.clone(), &common::pdf()).await;
    assert_eq!(
        sent_texts(&tg),
        vec![PROCESSING_PDF.to_string(), CANNOT_REACH.to_string()]
    );
    assert_eq!(pf.all().len(), 1);
}

#[tokio::test]
async fn handle_update_pdf_getfile_error_replies_file_error() {
    let tg = FakeTransport::scripted(vec![
        Script::Result(json!({ "chat_id": 7 })),
        Script::Raw(RawResponse::json(
            200,
            json!({ "ok": false, "description": "bad file id" }),
        )),
    ]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_paper())));
    handle(&settings(), tg.clone(), pf.clone(), &common::pdf()).await;
    assert_eq!(
        sent_texts(&tg),
        vec![PROCESSING_PDF.to_string(), TELEGRAM_FILE_ERROR.to_string()]
    );
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_pdf_getfile_missing_file_path_replies_file_error() {
    let tg = FakeTransport::scripted(vec![
        Script::Result(json!({ "chat_id": 7 })),
        Script::Result(json!({ "weird": "no path" })),
    ]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_paper())));
    handle(&settings(), tg.clone(), pf.clone(), &common::pdf()).await;
    assert_eq!(
        sent_texts(&tg),
        vec![PROCESSING_PDF.to_string(), TELEGRAM_FILE_ERROR.to_string()]
    );
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_pdf_download_http_error_replies_file_error() {
    let tg = FakeTransport::scripted(vec![
        Script::Result(json!({ "chat_id": 7 })),
        Script::Result(json!({ "file_path": "files/x.pdf" })),
        Script::Raw(RawResponse {
            status: 500,
            body: b"boom".to_vec(),
        }),
    ]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_paper())));
    handle(&settings(), tg.clone(), pf.clone(), &common::pdf()).await;
    assert_eq!(
        sent_texts(&tg),
        vec![PROCESSING_PDF.to_string(), TELEGRAM_FILE_ERROR.to_string()]
    );
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_pdf_missing_filename_gets_generated_name() {
    let tg = pdf_fake();
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_paper())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &PdfArgs::new().file_name(None).build(),
    )
    .await;

    let uploads = pf.all();
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0]
        .text()
        .contains("name=\"file\"; filename=\"telegram-f123.pdf\""));
    assert_eq!(sent_texts(&tg)[0], PROCESSING_PDF);
}

#[tokio::test]
async fn handle_update_legacy_doc_gets_not_supported() {
    // Legacy .doc is out of scope (like .xls): refused before any download.
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_paper())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &PdfArgs::new()
            .mime_type(Some("application/msword"))
            .file_name(Some("notes.doc"))
            .build(),
    )
    .await;
    assert_eq!(sent_text(&tg), NOT_SUPPORTED); // single reply: no ack, no getFile
    assert!(tg.sent("getFile").is_empty());
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_pdf_by_extension_when_mime_is_generic() {
    let tg = pdf_fake();
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_paper())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &PdfArgs::new()
            .mime_type(Some("application/octet-stream"))
            .file_name(Some("thesis.pdf"))
            .build(),
    )
    .await;
    let uploads = pf.all();
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0].url.ends_with("/api/papers/upload"));
    assert_eq!(sent_texts(&tg)[0], PROCESSING_PDF);
}

#[tokio::test]
async fn handle_update_office_document_happy_path_uploads_to_documents() {
    // A .pptx with no PDF markers routes by extension to the document
    // endpoint (the backend allowlist), not to the paper endpoint.
    let tg = doc_fake("files/x.docx", DOC_BYTES);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_document())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &PdfArgs::new()
            .file_name(Some("deck.pptx"))
            .mime_type(None)
            .build(),
    )
    .await;

    let uploads = pf.all();
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0].url.ends_with("/api/documents/upload"));
    assert!(uploads[0]
        .content_type
        .as_deref()
        .is_some_and(|ct| ct.starts_with("multipart/form-data; boundary=")));
    let body = uploads[0].text();
    assert!(body.contains("name=\"file\"; filename=\"deck.pptx\""));
    assert_eq!(uploads[0].timeout, Some(LONG_REQUEST_TIMEOUT));

    assert_eq!(
        sent_texts(&tg),
        vec![
            PROCESSING_DOCUMENT.to_string(),
            "✅ Processed “Quarterly Deck”.\nRead it: http://reader:8080/documents/quarterly-deck.html"
                .to_string(),
        ]
    );
}

#[tokio::test]
async fn handle_update_md_document_routes_by_extension() {
    // Markdown/text documents are native on the backend but still route
    // through the same document endpoint.
    let tg = doc_fake("files/x.md", b"# plain markdown\n");
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_document())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &PdfArgs::new()
            .file_name(Some("notes.MD")) // case-insensitive extension
            .mime_type(Some("text/markdown"))
            .build(),
    )
    .await;
    let uploads = pf.all();
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0].url.ends_with("/api/documents/upload"));
    assert!(uploads[0].text().contains("filename=\"notes.MD\""));
    assert_eq!(sent_texts(&tg)[0], PROCESSING_DOCUMENT);
}

#[tokio::test]
async fn handle_update_document_without_filename_gets_not_supported() {
    // Without a filename there is no extension to route on, and no PDF MIME
    // marker either: refuse before downloading.
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_document())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &PdfArgs::new().file_name(None).mime_type(None).build(),
    )
    .await;
    assert_eq!(sent_text(&tg), NOT_SUPPORTED);
    assert!(tg.sent("getFile").is_empty());
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_document_duplicate_uses_the_duplicate_reply() {
    // The backend keys documents on the digest of the uploaded bytes, so a
    // byte-identical re-upload answers 409 and gets the duplicate wording
    // (with a link to the item that is already stored).
    let tg = doc_fake("files/x.docx", DOC_BYTES);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(
        409,
        json!({
            "detail": "an identical document is already stored as quarterly-deck",
            "existing": body_201_document(),
        }),
    )));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &PdfArgs::new().file_name(Some("deck.pptx")).build(),
    )
    .await;
    assert_eq!(
        sent_texts(&tg),
        vec![
            PROCESSING_DOCUMENT.to_string(),
            "Already in Paperflow: “Quarterly Deck”.\nRead it: http://reader:8080/documents/quarterly-deck.html"
                .to_string(),
        ]
    );
}

#[tokio::test]
async fn handle_update_document_failure_reply() {
    // A non-201/409 from the document endpoint surfaces the detail.
    let tg = doc_fake("files/x.docx", DOC_BYTES);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(
        422,
        json!({ "detail": "File conversion failed" }),
    )));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &PdfArgs::new().file_name(Some("corrupt.docx")).build(),
    )
    .await;
    assert_eq!(
        sent_texts(&tg),
        vec![
            PROCESSING_DOCUMENT.to_string(),
            "Paperflow failed to publish the document: File conversion failed".to_string(),
        ]
    );
}

#[tokio::test]
async fn handle_update_document_paperflow_unreachable() {
    let tg = doc_fake("files/x.docx", DOC_BYTES);
    let pf = FakeTransport::fixed(Err(BotError::Transport("connection refused".into())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &PdfArgs::new().file_name(Some("deck.docx")).build(),
    )
    .await;
    assert_eq!(
        sent_texts(&tg),
        vec![PROCESSING_DOCUMENT.to_string(), CANNOT_REACH.to_string()]
    );
}

#[tokio::test]
async fn handle_update_pdf_too_large_gets_too_large() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_paper())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &PdfArgs::new()
            .file_size(Some(TELEGRAM_MAX_DOWNLOAD_BYTES + 1))
            .build(),
    )
    .await;
    assert_eq!(sent_text(&tg), TOO_LARGE); // single reply, before the ack
    assert!(tg.sent("getFile").is_empty());
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_document_without_file_id_is_ignored() {
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_paper())));
    handle(
        &settings(),
        tg.clone(),
        pf.clone(),
        &PdfArgs::new().file_id(None).build(),
    )
    .await;
    assert!(tg.sent("sendMessage").is_empty());
    assert!(pf.all().is_empty());
}

#[tokio::test]
async fn handle_update_pdf_denied_for_non_allowlisted_sender() {
    let s = BotSettings {
        allowed_user_ids: HashSet::from([1]),
        ..settings()
    };
    let tg = FakeTransport::scripted(vec![]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201_paper())));
    handle(
        &s,
        tg.clone(),
        pf.clone(),
        &PdfArgs::new().sender(2).build(),
    )
    .await;
    assert_eq!(sent_text(&tg), DENIED);
    assert!(tg.sent("getFile").is_empty());
    assert!(pf.all().is_empty());
}

// -------------------------------------------------------------- TelegramApi

#[tokio::test]
async fn call_posts_to_bot_api_url_and_returns_result() {
    let tg = FakeTransport::scripted(vec![Script::Result(json!({ "ok": "yes" }))]);
    let api = TelegramApi::new("TOK", "https://api.telegram.org/", tg.clone());
    let result = api.call("getWebhookInfo", json!({})).await.unwrap();
    assert_eq!(result, json!({ "ok": "yes" }));
    let reqs = tg.all();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].url,
        "https://api.telegram.org/botTOK/getWebhookInfo"
    );
    assert_eq!(reqs[0].method, HttpMethod::Post);
    assert!(reqs[0].body.is_empty());
}

#[tokio::test]
async fn call_429_raises_rate_limited_with_retry_after() {
    let tg = FakeTransport::scripted(vec![Script::Raw(RawResponse::json(
        429,
        json!({ "ok": false, "parameters": { "retry_after": 12 } }),
    ))]);
    let api = TelegramApi::new("TOK", "https://api.telegram.org", tg.clone());
    let err = api
        .call("getUpdates", json!({ "timeout": POLL_TIMEOUT }))
        .await
        .unwrap_err();
    match err {
        BotError::RateLimited { retry_after } => assert_eq!(retry_after, 12),
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert!(err.to_string().contains("retry after 12s"));
}

#[tokio::test]
async fn call_429_with_malformed_body_defaults_to_five_seconds() {
    let tg = FakeTransport::scripted(vec![Script::Raw(RawResponse {
        status: 429,
        body: b"slow down".to_vec(),
    })]);
    let api = TelegramApi::new("TOK", "https://api.telegram.org", tg.clone());
    let err = api
        .call("getUpdates", json!({ "timeout": POLL_TIMEOUT }))
        .await
        .unwrap_err();
    match err {
        BotError::RateLimited { retry_after } => assert_eq!(retry_after, 5),
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

#[tokio::test]
async fn call_ok_false_raises_api_error_with_description() {
    let tg = FakeTransport::scripted(vec![Script::Raw(RawResponse::json(
        200,
        json!({ "ok": false, "description": "Unauthorized" }),
    ))]);
    let api = TelegramApi::new("TOK", "https://api.telegram.org", tg.clone());
    let err = api
        .call("getUpdates", json!({ "timeout": POLL_TIMEOUT }))
        .await
        .unwrap_err();
    match err {
        BotError::Api(message) => assert!(message.contains("Unauthorized"), "{message}"),
        other => panic!("expected Api error, got {other:?}"),
    }
}

#[tokio::test]
async fn call_non_json_raises_api_error() {
    let tg = FakeTransport::scripted(vec![Script::Raw(RawResponse {
        status: 500,
        body: b"oops".to_vec(),
    })]);
    let api = TelegramApi::new("TOK", "https://api.telegram.org", tg.clone());
    let err = api
        .call("getUpdates", json!({ "timeout": POLL_TIMEOUT }))
        .await
        .unwrap_err();
    match err {
        BotError::Api(message) => assert!(message.contains("non-JSON"), "{message}"),
        other => panic!("expected Api error, got {other:?}"),
    }
}

#[test]
fn rate_limited_clamps_retry_after_to_at_least_one() {
    for (raw, expected) in [(0, 1), (-3, 1), (9999, 9999)] {
        match BotError::rate_limited(raw) {
            BotError::RateLimited { retry_after } => assert_eq!(retry_after, expected),
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn get_updates_filters_non_dict_entries_and_sends_offset() {
    let tg = FakeTransport::scripted(vec![Script::Result(json!([
        { "update_id": 3 },
        "junk",
        7,
    ]))]);
    let api = TelegramApi::new("TOK", "https://api.telegram.org", tg.clone());
    let updates = api.get_updates(Some(1)).await.unwrap();
    assert_eq!(updates, vec![json!({ "update_id": 3 })]);
    let reqs = tg.sent("getUpdates");
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].json(),
        json!({ "timeout": POLL_TIMEOUT, "offset": 1 })
    );
}

#[tokio::test]
async fn get_updates_without_offset_and_non_list_result_is_empty() {
    let tg = FakeTransport::scripted(vec![Script::Result(json!({ "weird": true }))]);
    let api = TelegramApi::new("TOK", "https://api.telegram.org", tg.clone());
    let updates = api.get_updates(None).await.unwrap();
    assert!(updates.is_empty());
    let reqs = tg.sent("getUpdates");
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].json(), json!({ "timeout": POLL_TIMEOUT }));
    assert!(reqs[0].json().get("offset").is_none());
}

#[tokio::test]
async fn send_message_never_raises_on_api_errors() {
    let tg = FakeTransport::scripted(vec![
        Script::Raw(RawResponse::json(
            429,
            json!({ "ok": false, "parameters": { "retry_after": 1 } }),
        )),
        Script::Raw(RawResponse::json(
            200,
            json!({ "ok": false, "description": "chat not found" }),
        )),
        Script::Raw(RawResponse {
            status: 500,
            body: b"boom".to_vec(),
        }),
    ]);
    let api = TelegramApi::new("TOK", "https://api.telegram.org", tg.clone());
    api.send_message(7, "hi").await.unwrap();
    api.send_message(7, "hi").await.unwrap();
    api.send_message(7, "hi").await.unwrap();
    assert_eq!(tg.sent("sendMessage").len(), 3);
}

#[tokio::test]
async fn get_file_returns_file_path() {
    let tg = FakeTransport::scripted(vec![Script::Result(
        json!({ "file_path": "files/abc.pdf" }),
    )]);
    let api = TelegramApi::new("TOK", "https://api.telegram.org", tg.clone());
    let path = api.get_file("f123").await.unwrap();
    assert_eq!(path, "files/abc.pdf");
    let reqs = tg.sent("getFile");
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].json(), json!({ "file_id": "f123" }));
}

#[tokio::test]
async fn get_file_missing_file_path_raises() {
    for result in [json!({}), json!({ "file_path": "" }), json!("nope")] {
        let tg = FakeTransport::scripted(vec![Script::Result(result.clone())]);
        let api = TelegramApi::new("TOK", "https://api.telegram.org", tg.clone());
        let err = api.get_file("f123").await.unwrap_err();
        match err {
            BotError::Api(message) => assert!(message.contains("missing file_path"), "{message}"),
            other => panic!("expected Api error, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn download_file_gets_file_url_with_long_timeout() {
    let tg = FakeTransport::scripted(vec![Script::Raw(RawResponse {
        status: 200,
        body: PDF_BYTES.to_vec(),
    })]);
    let api = TelegramApi::new("TOK", "https://api.telegram.org", tg.clone());
    let bytes = api.download_file("files/abc.pdf").await.unwrap();
    assert_eq!(bytes, PDF_BYTES);
    let reqs = tg.all();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, HttpMethod::Get);
    assert_eq!(
        reqs[0].url,
        "https://api.telegram.org/file/botTOK/files/abc.pdf"
    );
    assert_eq!(reqs[0].timeout, Some(LONG_REQUEST_TIMEOUT));
}

#[tokio::test]
async fn download_file_http_error_raises() {
    for status in [404u16, 500] {
        let tg = FakeTransport::scripted(vec![Script::Raw(RawResponse {
            status,
            body: b"boom".to_vec(),
        })]);
        let api = TelegramApi::new("TOK", "https://api.telegram.org", tg.clone());
        let err = api.download_file("files/abc.pdf").await.unwrap_err();
        match err {
            BotError::Api(message) => {
                assert!(message.contains(&format!("HTTP {status}")), "{message}")
            }
            other => panic!("expected Api error, got {other:?}"),
        }
    }
}

// ----------------------------------------------------------------- poll_loop

#[tokio::test]
async fn poll_loop_advances_offset() {
    let tg = FakeTransport::scripted(vec![
        Script::Result(json!([
            { "update_id": 4 },
            { "update_id": 5 },
        ])),
        Script::Fail(BotError::Stop),
    ]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    let err = poll(&settings(), tg.clone(), pf, &NoSleep)
        .await
        .unwrap_err();
    assert!(matches!(err, BotError::Stop));

    let polls = tg.sent("getUpdates");
    assert_eq!(polls.len(), 2);
    assert_eq!(polls[0].json(), json!({ "timeout": POLL_TIMEOUT }));
    assert_eq!(polls[1].json()["offset"], json!(6));
}

#[tokio::test]
async fn poll_loop_caps_retry_after_at_300() {
    let tg = FakeTransport::scripted(vec![Script::Raw(RawResponse::json(
        429,
        json!({ "ok": false, "parameters": { "retry_after": 9999 } }),
    ))]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    let sleep = RecordingSleep::new(1);
    let err = poll(&settings(), tg.clone(), pf, &sleep).await.unwrap_err();
    assert!(matches!(err, BotError::Stop));
    assert_eq!(sleep.delays(), vec![300.0]);
}

#[tokio::test]
async fn poll_loop_backoff_doubles_and_caps_at_60() {
    let tg = FakeTransport::scripted(vec![
        Script::Raw(RawResponse {
            status: 500,
            body: b"bad".to_vec(),
        });
        8
    ]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    let sleep = RecordingSleep::new(8);
    let err = poll(&settings(), tg.clone(), pf, &sleep).await.unwrap_err();
    assert!(matches!(err, BotError::Stop));
    assert_eq!(
        sleep.delays(),
        vec![1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 60.0, 60.0]
    );
}

#[tokio::test]
async fn poll_loop_resets_backoff_after_success() {
    let bad = || {
        Script::Raw(RawResponse {
            status: 500,
            body: b"bad".to_vec(),
        })
    };
    let tg = FakeTransport::scripted(vec![
        bad(),
        bad(),
        Script::Result(json!([
            { "update_id": 9 },
        ])),
        bad(),
    ]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    let sleep = RecordingSleep::new(3);
    let err = poll(&settings(), tg.clone(), pf, &sleep).await.unwrap_err();
    assert!(matches!(err, BotError::Stop));
    assert_eq!(sleep.delays(), vec![1.0, 2.0, 1.0]);
}

#[tokio::test]
async fn poll_loop_survives_raising_update() {
    // The first update makes handle_update fail (its HINT reply hits a
    // transport error); the poll loop logs it and keeps going, while the
    // final scripted Stop terminates the loop.
    let tg = FakeTransport::scripted(vec![
        Script::Result(json!([
            {
                "update_id": 1,
                "message": { "chat": { "id": 1 }, "text": "boom" }
            },
        ])),
        Script::Fail(BotError::Stop), // sendMessage for the HINT
        Script::Result(json!([
            { "update_id": 2 },
        ])),
        Script::Fail(BotError::Stop), // propagates out of poll_loop
    ]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    let err = poll(&settings(), tg.clone(), pf, &NoSleep)
        .await
        .unwrap_err();
    assert!(matches!(err, BotError::Stop));

    let polls = tg.sent("getUpdates");
    assert_eq!(polls.len(), 3);
    assert_eq!(polls[1].json()["offset"], json!(2));
    assert_eq!(polls[2].json()["offset"], json!(3));
}

#[tokio::test]
async fn poll_loop_propagates_cancellation() {
    let bad = || {
        Script::Raw(RawResponse {
            status: 500,
            body: b"bad".to_vec(),
        })
    };
    let tg = FakeTransport::scripted(vec![bad(), bad()]);
    let pf = FakeTransport::fixed(Ok(RawResponse::json(201, body_201())));
    let err = poll(&settings(), tg.clone(), pf, &CancellingSleep)
        .await
        .unwrap_err();
    assert!(matches!(err, BotError::Cancelled));
}

// ----------------------------------------------------------------------- park

#[tokio::test]
async fn park_sleeps_in_intervals_until_signalled() {
    let sleep = RecordingSleep::new(2);
    let err = park(&sleep).await.unwrap_err();
    assert!(matches!(err, BotError::Stop));
    assert_eq!(sleep.delays(), vec![PARK_INTERVAL, PARK_INTERVAL]);
    assert_eq!(PARK_INTERVAL, 3600.0);
}
