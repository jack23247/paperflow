//! Tests for the optional LLM summarizer (no network, injected fake
//! transport).
//!
//! Port of `backend/tests/test_summarize.py`. The Python `_FakeClient` is
//! replaced by the `ChatTransport` seam the Rust `LlmClient` exposes. The
//! close-ownership tests have no Rust counterpart: the blocking client holds
//! no closable resource.

mod common;

use std::sync::Arc;

use common::{llm_settings, ok_reply, FakeLlmTransport, RecordedCall};
use paperflow_api::llm::{ChatTransport, LlmClient};
use paperflow_api::summarize::{Summarizer, MAX_INPUT_CHARS};
use paperflow_core::config::Settings;

fn summarizer(transport: &Arc<FakeLlmTransport>, settings: &Settings) -> Summarizer {
    let fake: Arc<FakeLlmTransport> = Arc::clone(transport);
    let transport: Arc<dyn ChatTransport> = fake;
    Summarizer::with_client(LlmClient::with_transport(settings, transport))
}

/// The user-role message content of a recorded call (Python's
/// `_user_message`).
fn user_message(call: &RecordedCall) -> String {
    let messages = call.payload["messages"].as_array().unwrap();
    messages
        .iter()
        .find(|message| message["role"] == serde_json::json!("user"))
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string()
}

// --- TestEndpointNormalization -----------------------------------------------------------

#[test]
fn bare_host_gets_v1_root() {
    // The Python suite asserted `summarizer._endpoint()` directly; the fake
    // transport records the URL the summarizer actually posts to, which is
    // the same value the endpoint feeds into.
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
        let transport = FakeLlmTransport::new(vec![ok_reply("x")]);
        let settings = llm_settings(base_url, "sekret");
        assert_eq!(
            summarizer(&transport, &settings)
                .summarize("t", "body")
                .as_deref(),
            Some("x")
        );
        assert_eq!(transport.calls()[0].url, expected, "base_url={base_url}");
    }
}

// --- TestSummarize --------------------------------------------------------------------------------

#[test]
fn unconfigured_returns_none_without_calling() {
    let transport = FakeLlmTransport::new(vec![ok_reply("x")]);
    let settings = llm_settings("", "");
    let summarizer = summarizer(&transport, &settings);
    assert!(!summarizer.is_configured());
    assert!(summarizer.summarize("t", "body").is_none());
    assert!(transport.calls().is_empty());
}

#[test]
fn success_returns_markdown_text() {
    let transport = FakeLlmTransport::new(vec![ok_reply("## Key Takeaways\n- one point")]);
    let settings = llm_settings("http://llm.local/v1", "sekret");
    let text = summarizer(&transport, &settings).summarize("My Paper", "some body");
    assert_eq!(text.as_deref(), Some("## Key Takeaways\n- one point"));
    let call = &transport.calls()[0];
    assert_eq!(call.url, "http://llm.local/v1/chat/completions");
    assert_eq!(call.payload["model"], serde_json::json!("test-model"));
    assert_eq!(
        call.payload["chat_template_kwargs"],
        serde_json::json!({"enable_thinking": false})
    );
    assert_eq!(
        call.headers.get("Authorization").map(String::as_str),
        Some("Bearer sekret")
    );
    assert!(user_message(call).contains("My Paper"));
}

#[test]
fn input_text_is_truncated() {
    let transport = FakeLlmTransport::new(vec![ok_reply("ok")]);
    let settings = llm_settings("http://llm.local/v1", "sekret");
    let long_body = "x".repeat(MAX_INPUT_CHARS + 5000);
    summarizer(&transport, &settings).summarize("Title", &long_body);
    let message = user_message(&transport.calls()[0]);
    assert!(
        message.chars().count() <= "Paper title: Title\n\n".chars().count() + MAX_INPUT_CHARS,
        "user message too long: {}",
        message.chars().count()
    );
}

#[test]
fn no_api_key_omits_authorization_header() {
    let transport = FakeLlmTransport::new(vec![ok_reply("ok")]);
    let settings = llm_settings("http://llm.local/v1", "");
    summarizer(&transport, &settings).summarize("t", "b");
    assert!(!transport.calls()[0].headers.contains_key("Authorization"));
}

// --- TestFailures -----------------------------------------------------------------------------------

#[test]
fn transport_exception_returns_none() {
    let transport = FakeLlmTransport::new(vec![Err("connection refused".to_string())]);
    let settings = llm_settings("http://llm.local/v1", "sekret");
    assert!(summarizer(&transport, &settings)
        .summarize("t", "b")
        .is_none());
}

#[test]
fn http_error_returns_none() {
    let transport = FakeLlmTransport::new(vec![Err("HTTP 500".to_string())]);
    let settings = llm_settings("http://llm.local/v1", "sekret");
    assert!(summarizer(&transport, &settings)
        .summarize("t", "b")
        .is_none());
}

#[test]
fn malformed_json_returns_none() {
    let transport = FakeLlmTransport::new(vec![Err("not json".to_string())]);
    let settings = llm_settings("http://llm.local/v1", "sekret");
    assert!(summarizer(&transport, &settings)
        .summarize("t", "b")
        .is_none());
}

#[test]
fn missing_choices_returns_none() {
    let transport = FakeLlmTransport::new(vec![Ok(serde_json::json!({"unexpected": true}))]);
    let settings = llm_settings("http://llm.local/v1", "sekret");
    assert!(summarizer(&transport, &settings)
        .summarize("t", "b")
        .is_none());
}

#[test]
fn empty_reply_returns_none() {
    for content in ["", "   "] {
        let transport = FakeLlmTransport::new(vec![ok_reply(content)]);
        let settings = llm_settings("http://llm.local/v1", "sekret");
        assert!(
            summarizer(&transport, &settings)
                .summarize("t", "b")
                .is_none(),
            "content={content:?}"
        );
    }
}

// --- TestCloseOwnership / factory ---------------------------------------------------------------

#[test]
fn make_summarizer_uses_settings() {
    // Python's `make_summarizer(settings)` factory; the Rust constructor plays
    // that role. (The close-ownership tests assert the injected client is not
    // closed and the owned httpx client is — the blocking Rust client has no
    // close step, so there is nothing to assert.)
    let settings = llm_settings("http://llm.local/v1", "sekret");
    assert!(Summarizer::new(&settings).is_configured());
}
