//! Tests for the optional LLM metadata repairer (no network, injected fake
//! transport).
//!
//! Port of `backend/tests/test_meta_repair.py`. Two deliberate adaptations:
//! the Python repairer opened the PDF itself, so its tests fed it PDF bytes;
//! the Rust repairer receives the already-extracted first page and raw info
//! dictionary (the orchestrator extracts once), so the tests extract from the
//! fixture PDF exactly like the pipeline does. Python's corrupt-PDF case
//! therefore has no Rust equivalent here — a corrupt PDF fails upstream
//! (covered by the orchestrator suite) and surfaces as empty first-page text.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::{build_pdf, llm_settings, ok_reply, ok_reply_finish, FakeLlmTransport};
use paperflow_api::llm::{ChatTransport, LlmClient};
use paperflow_api::meta_repair::{weak_fields, MetadataRepairer, MAX_COMPLETION_TOKENS};
use paperflow_api::pdf_extract::PdfDoc;
use paperflow_core::models::PaperMetadata;
use serde_json::json;

/// A first page carrying a title, author line, venue and year — exactly what
/// a repair should be able to recover from the text (Python's `PDF` constant).
fn repair_pdf() -> (String, BTreeMap<String, String>) {
    let bytes = build_pdf(
        &[
            "Deep Learning Survey",
            "Alice Example and Bob Sample",
            "Journal of Testing, 2021",
        ],
        None,
        None,
    );
    let doc = PdfDoc::open(&bytes).expect("open fixture pdf");
    (doc.first_page_text(), doc.raw_info())
}

fn meta(title: &str, authors: &[&str], year: &str, venue: &str, doi: &str) -> PaperMetadata {
    PaperMetadata {
        title: title.to_string(),
        authors: authors.iter().map(|s| s.to_string()).collect(),
        year: year.to_string(),
        venue: venue.to_string(),
        doi: doi.to_string(),
    }
}

fn weak_meta() -> PaperMetadata {
    meta("Untitled paper", &[], "", "", "")
}

fn repairer(
    transport: &Arc<FakeLlmTransport>,
    settings: &paperflow_core::config::Settings,
) -> MetadataRepairer {
    let fake: Arc<FakeLlmTransport> = Arc::clone(transport);
    let transport: Arc<dyn ChatTransport> = fake;
    MetadataRepairer::with_client(LlmClient::with_transport(settings, transport))
}

// --- TestWeakFields --------------------------------------------------------------------------------

#[test]
fn complete_metadata_has_no_weak_fields() {
    let meta = meta("A Real Title", &["A. One"], "2020", "V", "10.1000/x.y");
    assert!(weak_fields(&meta).is_empty());
}

#[test]
fn placeholder_title_is_weak() {
    let meta = meta("Untitled paper", &["A. One"], "2020", "V", "10.1000/x.y");
    assert_eq!(weak_fields(&meta), vec!["title"]);
}

#[test]
fn each_missing_field_is_reported() {
    assert_eq!(
        weak_fields(&meta("", &[], "", "", "")),
        vec!["title", "authors", "year", "venue", "doi"]
    );
    assert_eq!(
        weak_fields(&meta("", &["A. One"], "2020", "V", "10.1000/x.y")),
        vec!["title"]
    );
    assert_eq!(
        weak_fields(&meta("A Real Title", &[], "2020", "V", "10.1000/x.y")),
        vec!["authors"]
    );
    assert_eq!(
        weak_fields(&meta("A Real Title", &["A. One"], "", "V", "10.1000/x.y")),
        vec!["year"]
    );
    assert_eq!(
        weak_fields(&meta(
            "A Real Title",
            &["A. One"],
            "2020",
            "",
            "10.1000/x.y"
        )),
        vec!["venue"]
    );
    assert_eq!(
        weak_fields(&meta("A Real Title", &["A. One"], "2020", "V", "")),
        vec!["doi"]
    );
}

// --- TestEndpointNormalization ------------------------------------------------------------------------

#[test]
fn bare_host_gets_v1_root() {
    // The Python suite asserted `repairer._endpoint()` directly; the fake
    // transport records the URL the repairer actually posts to, which is the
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
        let (first_page, raw) = repair_pdf();
        // The "{}" reply yields no usable values, so the repair is rejected.
        assert!(repairer(&transport, &settings)
            .repair(&first_page, &raw, &weak_meta())
            .is_none());
        assert_eq!(transport.calls()[0].url, expected, "base_url={base_url}");
    }
}

// --- TestRepair ------------------------------------------------------------------------------------------

#[test]
fn unconfigured_returns_none_without_calling() {
    let transport = FakeLlmTransport::new(vec![]);
    let settings = llm_settings("", "");
    let repairer = repairer(&transport, &settings);
    assert!(!repairer.is_configured());
    let (first_page, raw) = repair_pdf();
    assert!(repairer.repair(&first_page, &raw, &weak_meta()).is_none());
    assert!(transport.calls().is_empty());
}

#[test]
fn no_weak_fields_returns_none_without_calling() {
    let transport = FakeLlmTransport::new(vec![]);
    let settings = llm_settings("http://llm.local/v1", "");
    let complete = meta("A Real Title", &["A. One"], "2020", "V", "10.1000/x.y");
    let (first_page, raw) = repair_pdf();
    assert!(repairer(&transport, &settings)
        .repair(&first_page, &raw, &complete)
        .is_none());
    assert!(transport.calls().is_empty());
}

#[test]
fn empty_first_page_returns_none_without_calling() {
    // Python fed a content-less PDF here (and a corrupt PDF, which the Rust
    // repairer never sees: extraction fails upstream in the pipeline).
    let transport = FakeLlmTransport::new(vec![]);
    let settings = llm_settings("http://llm.local/v1", "");
    assert!(repairer(&transport, &settings)
        .repair("", &BTreeMap::new(), &weak_meta())
        .is_none());
    assert!(transport.calls().is_empty());
}

#[test]
fn accepted_reply_merges_all_validated_fields() {
    let reply = json!({
        "title": "Deep Learning Survey",
        "authors": ["Alice Example", "Bob Sample"],
        "year": "2021",
        "venue": "Journal of Testing",
        "doi": "10.5555/jt.2021.001",
    });
    let transport = FakeLlmTransport::new(vec![ok_reply(&reply.to_string())]);
    let settings = llm_settings("http://llm.local/v1", "");
    let (first_page, raw) = repair_pdf();
    let result = repairer(&transport, &settings)
        .repair(&first_page, &raw, &weak_meta())
        .expect("repair applies every validated field");

    assert_eq!(
        result,
        meta(
            "Deep Learning Survey",
            &["Alice Example", "Bob Sample"],
            "2021",
            "Journal of Testing",
            "10.5555/jt.2021.001",
        )
    );

    let call = &transport.calls()[0];
    assert_eq!(call.url, "http://llm.local/v1/chat/completions");
    // Empty key -> no Authorization header (the gateway rejects "Bearer ").
    assert!(!call.headers.contains_key("Authorization"));
    assert_eq!(call.payload["model"], json!("test-model"));
    assert_eq!(call.payload["max_tokens"], json!(MAX_COMPLETION_TOKENS));
    assert_eq!(call.payload["temperature"], json!(0));
    // Thinking is disabled explicitly (vLLM extension): otherwise the
    // reasoning model burns its budget on hidden tokens and returns
    // an empty, truncated reply.
    assert_eq!(
        call.payload["chat_template_kwargs"],
        json!({"enable_thinking": false})
    );
    let messages = call.payload["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], json!("system"));
    assert!(messages[0]["content"]
        .as_str()
        .unwrap()
        .contains("JSON object"));
    assert_eq!(messages[1]["role"], json!("user"));
    // The first-page text is sent together with the missing-field list.
    let user = messages[1]["content"].as_str().unwrap();
    assert!(user.contains("Deep Learning Survey"), "{user}");
    assert!(user.contains("Alice Example and Bob Sample"), "{user}");
    assert!(user.contains("title, authors, year, venue, doi"), "{user}");
}

#[test]
fn api_key_sends_bearer_header() {
    let transport = FakeLlmTransport::new(vec![ok_reply(
        &json!({"doi": "10.5555/jt.2021.001"}).to_string(),
    )]);
    let settings = llm_settings("http://llm.local/v1", "sekret");
    let (first_page, raw) = repair_pdf();
    repairer(&transport, &settings).repair(&first_page, &raw, &weak_meta());
    assert_eq!(
        transport.calls()[0]
            .headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer sekret")
    );
}

#[test]
fn code_fenced_reply_is_stripped_before_parsing() {
    let fenced = "```json\n{\"year\": \"2021\"}\n```";
    let transport = FakeLlmTransport::new(vec![ok_reply(fenced)]);
    let settings = llm_settings("http://llm.local/v1", "");
    let weak_year = meta("A Real Title", &["A. One"], "", "V", "10.1000/x.y");
    let (first_page, raw) = repair_pdf();
    let result = repairer(&transport, &settings)
        .repair(&first_page, &raw, &weak_year)
        .expect("fenced JSON reply parses");
    assert_eq!(result.year, "2021");
}

#[test]
fn invalid_values_are_dropped_and_valid_ones_merged() {
    let reply = json!({
        "title": "Untitled paper",  // junk value -> dropped
        "year": "2031",  // outside 1900-2030 -> dropped
        "doi": "10.5555/jt.2021.001.",  // trailing period is tolerated
    });
    let transport = FakeLlmTransport::new(vec![ok_reply(&reply.to_string())]);
    let settings = llm_settings("http://llm.local/v1", "");
    let weak = meta("Untitled paper", &["A. One"], "", "V", "");
    let (first_page, raw) = repair_pdf();
    let result = repairer(&transport, &settings)
        .repair(&first_page, &raw, &weak)
        .expect("the DOI value is usable");
    assert_eq!(
        result,
        meta(
            "Untitled paper",
            &["A. One"],
            "",
            "V",
            "10.5555/jt.2021.001"
        )
    );
}

#[test]
fn authors_must_be_a_list() {
    let transport = FakeLlmTransport::new(vec![ok_reply(
        &json!({"authors": "Alice Example and Bob Sample"}).to_string(),
    )]);
    let settings = llm_settings("http://llm.local/v1", "");
    let weak_authors = meta("A Real Title", &[], "2020", "V", "10.1000/x.y");
    let (first_page, raw) = repair_pdf();
    // A string is not a list; with nothing usable the reply is rejected.
    assert!(repairer(&transport, &settings)
        .repair(&first_page, &raw, &weak_authors)
        .is_none());
}

#[test]
fn junk_author_names_are_filtered_out() {
    let transport = FakeLlmTransport::new(vec![ok_reply(
        &json!({"authors": ["Unknown", "A. One", "n/a"]}).to_string(),
    )]);
    let settings = llm_settings("http://llm.local/v1", "");
    let weak_authors = meta("A Real Title", &[], "2020", "V", "10.1000/x.y");
    let (first_page, raw) = repair_pdf();
    let result = repairer(&transport, &settings)
        .repair(&first_page, &raw, &weak_authors)
        .expect("one usable author survives");
    assert_eq!(result.authors, vec!["A. One".to_string()]);
}

#[test]
fn all_junk_authors_are_dropped() {
    let transport = FakeLlmTransport::new(vec![ok_reply(
        &json!({"authors": ["Unknown", "None"]}).to_string(),
    )]);
    let settings = llm_settings("http://llm.local/v1", "");
    let weak_authors = meta("A Real Title", &[], "2020", "V", "10.1000/x.y");
    let (first_page, raw) = repair_pdf();
    assert!(repairer(&transport, &settings)
        .repair(&first_page, &raw, &weak_authors)
        .is_none());
}

#[test]
fn keys_for_strong_fields_are_never_applied() {
    let transport = FakeLlmTransport::new(vec![ok_reply(
        &json!({"doi": "10.1000/z.9", "title": "Invented Title"}).to_string(),
    )]);
    let settings = llm_settings("http://llm.local/v1", "");
    let weak_doi = meta("A Real Title", &["A. One"], "2020", "V", "");
    let (first_page, raw) = repair_pdf();
    let result = repairer(&transport, &settings)
        .repair(&first_page, &raw, &weak_doi)
        .expect("the DOI value is usable");
    assert_eq!(result.doi, "10.1000/z.9");
    // Confident heuristic values are never overwritten.
    assert_eq!(result.title, "A Real Title");
}

#[test]
fn no_usable_values_returns_none() {
    let transport = FakeLlmTransport::new(vec![ok_reply(
        &json!({"title": "Untitled", "year": "1899"}).to_string(),
    )]);
    let settings = llm_settings("http://llm.local/v1", "");
    let (first_page, raw) = repair_pdf();
    assert!(repairer(&transport, &settings)
        .repair(&first_page, &raw, &weak_meta())
        .is_none());
}

#[test]
fn http_error_returns_none() {
    let transport = FakeLlmTransport::new(vec![Err("HTTP 500".to_string())]);
    let settings = llm_settings("http://llm.local/v1", "");
    let (first_page, raw) = repair_pdf();
    assert!(repairer(&transport, &settings)
        .repair(&first_page, &raw, &weak_meta())
        .is_none());
}

#[test]
fn malformed_json_returns_none() {
    let transport = FakeLlmTransport::new(vec![Err("bad json".to_string())]);
    let settings = llm_settings("http://llm.local/v1", "");
    let (first_page, raw) = repair_pdf();
    assert!(repairer(&transport, &settings)
        .repair(&first_page, &raw, &weak_meta())
        .is_none());
}

#[test]
fn non_object_json_returns_none() {
    let transport = FakeLlmTransport::new(vec![ok_reply("[1, 2]")]);
    let settings = llm_settings("http://llm.local/v1", "");
    let (first_page, raw) = repair_pdf();
    assert!(repairer(&transport, &settings)
        .repair(&first_page, &raw, &weak_meta())
        .is_none());
}

#[test]
fn empty_reply_returns_none() {
    let transport = FakeLlmTransport::new(vec![ok_reply("   ")]);
    let settings = llm_settings("http://llm.local/v1", "");
    let (first_page, raw) = repair_pdf();
    assert!(repairer(&transport, &settings)
        .repair(&first_page, &raw, &weak_meta())
        .is_none());
}

#[test]
fn truncated_reply_returns_none() {
    let transport = FakeLlmTransport::new(vec![ok_reply_finish(
        &json!({"year": "2021"}).to_string(),
        "length",
    )]);
    let settings = llm_settings("http://llm.local/v1", "");
    let (first_page, raw) = repair_pdf();
    assert!(repairer(&transport, &settings)
        .repair(&first_page, &raw, &weak_meta())
        .is_none());
}

// --- TestMakeRepairer ------------------------------------------------------------------------------------

#[test]
fn builds_a_configured_repairer() {
    // Python's `make_repairer(settings)` factory; the Rust constructor plays
    // that role. (Python's `test_close_does_not_close_injected_client` has no
    // Rust counterpart: the blocking client holds no closable resource.)
    let settings = llm_settings("http://llm.local/v1", "");
    assert!(MetadataRepairer::new(&settings).is_configured());
}
