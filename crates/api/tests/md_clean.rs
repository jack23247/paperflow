//! Tests for the optional LLM Markdown cleaner (no network, injected fake
//! transport).
//!
//! Port of `backend/tests/test_md_clean.py`. The Python `_FakeClient` is
//! replaced by the `ChatTransport` seam the Rust `LlmClient` exposes.

mod common;

use std::sync::Arc;

use common::{llm_settings, ok_reply, ok_reply_finish, FakeLlmTransport};
use paperflow_api::llm::{ChatTransport, LlmClient};
use paperflow_api::md_clean::{MarkdownCleaner, MAX_CLEANUP_CHARS, MAX_COMPLETION_TOKENS};

/// A small body with a standalone page-number line ("3") and three headings.
const BODY: &str = "# Title\n\nIntro paragraph.\n\n3\n\n## 1. First\n\nSome text here.\n\n## 2. Second\n\nMore text here.";
/// The body with the page-number line removed (ratio 84/88, all headings kept).
const CLEANED: &str = "# Title\n\nIntro paragraph.\n\n## 1. First\n\nSome text here.\n\n## 2. Second\n\nMore text here.";

fn cleaner(
    transport: &Arc<FakeLlmTransport>,
    settings: &paperflow_core::config::Settings,
) -> MarkdownCleaner {
    let fake: Arc<FakeLlmTransport> = Arc::clone(transport);
    let transport: Arc<dyn ChatTransport> = fake;
    MarkdownCleaner::with_client(LlmClient::with_transport(settings, transport))
}

// --- TestEndpointNormalization -----------------------------------------------------------

#[test]
fn bare_host_gets_v1_root() {
    // The Python suite asserted `cleaner._endpoint()` directly; the fake
    // transport records the URL the cleaner actually posts to, which is the
    // same value the endpoint feeds into.
    for (base_url, expected) in [
        ("http://llm.local", "http://llm.local/v1/chat/completions"),
        ("http://llm.local/", "http://llm.local/v1/chat/completions"),
        (
            "http://llm.local/v1",
            "http://llm.local/v1/chat/completions",
        ),
        (
            "http://llm.local/custom",
            "http://llm.local/custom/chat/completions",
        ),
    ] {
        let transport = FakeLlmTransport::new(vec![ok_reply("{}")]);
        let settings = llm_settings(base_url, "");
        // The "{}" reply carries no content, so the guardrails reject it.
        assert!(cleaner(&transport, &settings).clean(BODY).is_none());
        assert_eq!(transport.calls()[0].url, expected, "base_url={base_url}");
    }
}

// --- TestClean --------------------------------------------------------------------------------

#[test]
fn unconfigured_returns_none_without_calling() {
    let transport = FakeLlmTransport::new(vec![]);
    let settings = llm_settings("", "");
    let cleaner = cleaner(&transport, &settings);
    assert!(!cleaner.is_configured());
    assert!(cleaner.clean(BODY).is_none());
    assert!(transport.calls().is_empty());
}

#[test]
fn empty_body_returns_none_without_calling() {
    let transport = FakeLlmTransport::new(vec![]);
    let settings = llm_settings("http://llm.local/v1", "");
    assert!(cleaner(&transport, &settings).clean("   \n  ").is_none());
    assert!(transport.calls().is_empty());
}

#[test]
fn oversized_body_returns_none_without_calling() {
    let transport = FakeLlmTransport::new(vec![]);
    let settings = llm_settings("http://llm.local/v1", "");
    let oversized = "x".repeat(MAX_CLEANUP_CHARS + 1);
    assert!(cleaner(&transport, &settings).clean(&oversized).is_none());
    assert!(transport.calls().is_empty());
}

#[test]
fn accepted_reply_is_returned_and_payload_is_correct() {
    let transport = FakeLlmTransport::new(vec![ok_reply(CLEANED)]);
    let settings = llm_settings("http://llm.local/v1", "");
    assert_eq!(
        cleaner(&transport, &settings).clean(BODY).as_deref(),
        Some(CLEANED)
    );

    let call = &transport.calls()[0];
    assert_eq!(call.url, "http://llm.local/v1/chat/completions");
    // Empty key -> no Authorization header (the gateway rejects "Bearer ").
    assert!(!call.headers.contains_key("Authorization"));
    assert_eq!(call.payload["model"], serde_json::json!("test-model"));
    assert_eq!(
        call.payload["max_tokens"],
        serde_json::json!(MAX_COMPLETION_TOKENS)
    );
    assert_eq!(call.payload["temperature"], serde_json::json!(0));
    // Thinking is disabled explicitly (vLLM extension): otherwise the
    // reasoning model burns its budget on hidden tokens and returns
    // an empty, truncated reply.
    assert_eq!(
        call.payload["chat_template_kwargs"],
        serde_json::json!({"enable_thinking": false})
    );
    let messages = call.payload["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], serde_json::json!("system"));
    assert!(messages[0]["content"]
        .as_str()
        .unwrap()
        .contains("page furniture"));
    assert!(!messages[0]["content"]
        .as_str()
        .unwrap()
        .contains("/no_think"));
    assert_eq!(messages[1]["role"], serde_json::json!("user"));
    // The exact extracted body is what gets sent to the model.
    assert_eq!(messages[1]["content"], serde_json::json!(BODY));
}

#[test]
fn api_key_sends_bearer_header() {
    let transport = FakeLlmTransport::new(vec![ok_reply(CLEANED)]);
    let settings = llm_settings("http://llm.local/v1", "sekret");
    cleaner(&transport, &settings).clean(BODY);
    assert_eq!(
        transport.calls()[0]
            .headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer sekret")
    );
}

#[test]
fn truncated_reply_returns_none() {
    let transport = FakeLlmTransport::new(vec![ok_reply_finish(CLEANED, "length")]);
    let settings = llm_settings("http://llm.local/v1", "");
    assert!(cleaner(&transport, &settings).clean(BODY).is_none());
}

#[test]
fn too_short_output_returns_none() {
    let short = &BODY[..BODY.len() * 7 / 10];
    let transport = FakeLlmTransport::new(vec![ok_reply(short)]);
    let settings = llm_settings("http://llm.local/v1", "");
    assert!(cleaner(&transport, &settings).clean(BODY).is_none());
}

#[test]
fn inflated_output_returns_none() {
    let inflated = format!("{BODY}\n\nSome extra padding line.");
    let transport = FakeLlmTransport::new(vec![ok_reply(&inflated)]);
    let settings = llm_settings("http://llm.local/v1", "");
    assert!(cleaner(&transport, &settings).clean(BODY).is_none());
}

#[test]
fn lost_headings_return_none() {
    let damaged = BODY.replace("## 2. Second", "2. Second");
    let transport = FakeLlmTransport::new(vec![ok_reply(&damaged)]);
    let settings = llm_settings("http://llm.local/v1", "");
    assert!(cleaner(&transport, &settings).clean(BODY).is_none());
}

#[test]
fn heading_guard_skipped_when_input_has_no_headings() {
    let body = "Plain paragraph one.\n\nPlain paragraph two.\n\n3\n";
    // Replies are stripped on the way out, so the trailing newline does
    // not survive.
    let cleaned = "Plain paragraph one.\n\nPlain paragraph two.";
    let transport = FakeLlmTransport::new(vec![ok_reply(&format!("{cleaned}\n"))]);
    let settings = llm_settings("http://llm.local/v1", "");
    assert_eq!(
        cleaner(&transport, &settings).clean(body).as_deref(),
        Some(cleaned)
    );
}

#[test]
fn http_error_returns_none() {
    let transport = FakeLlmTransport::new(vec![Err("HTTP 500".to_string())]);
    let settings = llm_settings("http://llm.local/v1", "");
    assert!(cleaner(&transport, &settings).clean(BODY).is_none());
}

#[test]
fn malformed_json_returns_none() {
    let transport = FakeLlmTransport::new(vec![Err("bad json".to_string())]);
    let settings = llm_settings("http://llm.local/v1", "");
    assert!(cleaner(&transport, &settings).clean(BODY).is_none());
}

#[test]
fn empty_reply_returns_none() {
    let transport = FakeLlmTransport::new(vec![ok_reply("   ")]);
    let settings = llm_settings("http://llm.local/v1", "");
    assert!(cleaner(&transport, &settings).clean(BODY).is_none());
}

// --- TestMakeCleaner ----------------------------------------------------------------------------

#[test]
fn builds_a_configured_cleaner() {
    // Python's `make_cleaner(settings)` factory; the Rust constructor plays
    // that role.
    let settings = llm_settings("http://llm.local/v1", "");
    assert!(MarkdownCleaner::new(&settings).is_configured());
}
