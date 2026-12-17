//! Shared test helpers: the hand-assembled minimal PDF factory (port of
//! `backend/tests/pdf_factory.py`) and the isolated workdir/settings fixtures
//! (port of `backend/tests/conftest.py`).

// Shared fixtures: not every test binary uses every helper.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use paperflow_api::site_coord::{
    DOCUMENTS_END, DOCUMENTS_START, PAPERS_END, PAPERS_START, WEB_END, WEB_START,
};
use paperflow_core::config::Settings;

/// Lines the SAMPLE fixture PDF carries (title/authors/year/DOI/venue).
pub const SAMPLE_LINES: [&str; 5] = [
    "Attention Is All You Need",
    "A. Singh, B. Lee",
    "2017",
    "DOI: 10.1234/abc.def.2017.001",
    "Proceedings of the 5th Cool Conference",
];

/// Assemble a one-page PDF with one Tj string per line.
///
/// A correct xref table is required for PDF readers to accept the document.
/// The optional `/Info` dictionary (Title/Author) is registered in the PDF
/// *trailer*, which is where PDF readers pick document metadata from.
///
/// The line gap is the default 24pt (one font size), which pdfmd reads as a
/// single flowing paragraph; use [`build_pdf_with_gap`] for front-matter
/// layouts where each line is its own paragraph.
pub fn build_pdf(lines: &[&str], title: Option<&str>, author: Option<&str>) -> Vec<u8> {
    build_pdf_with_gap(lines, title, author, 24)
}

/// Like [`build_pdf`], with control over the line spacing. pdfmd splits
/// paragraphs on vertical gaps (roughly twice the font size for the fixture's
/// 24pt type), so a larger gap gives every line its own paragraph — the
/// layout real front matter has, and what the first-line metadata fallbacks
/// rely on.
pub fn build_pdf_with_gap(
    lines: &[&str],
    title: Option<&str>,
    author: Option<&str>,
    gap: i32,
) -> Vec<u8> {
    let mut parts: Vec<u8> = b"BT /F1 24 Tf 72 720 Td ".to_vec();
    for (i, line) in lines.iter().enumerate() {
        let escaped = line.replace('(', r"\(").replace(')', r"\)");
        parts.push(b'(');
        parts.extend(latin1(&escaped));
        parts.extend_from_slice(b") Tj");
        if i + 1 < lines.len() {
            parts.extend(format!(" 0 -{gap} Td ").into_bytes());
        }
    }
    parts.extend_from_slice(b" ET");
    let content = parts;

    let mut info_obj: Vec<u8> = Vec::new();
    let mut info_ref = b"".to_vec();
    let mut obj_count = 5usize;
    if title.is_some() || author.is_some() {
        let t = latin1(title.unwrap_or("untitled"));
        let a = latin1(author.unwrap_or("unknown"));
        info_obj = "6 0 obj\n<< /Title (".to_string().into_bytes();
        info_obj.extend(t);
        info_obj.extend(") /Author (".to_string().into_bytes());
        info_obj.extend(a);
        info_obj.extend(b") >>\nendobj\n".to_vec());
        info_ref = b"/Info 6 0 R ".to_vec();
        obj_count = 6;
    }

    let mut objects: Vec<Vec<u8>> = vec![
        b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_vec(),
        b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_vec(),
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n"
            .to_vec(),
        {
            let mut obj = b"4 0 obj\n<< /Length ".to_vec();
            obj.extend(content.len().to_string().into_bytes());
            obj.extend(b" >>\nstream\n".to_vec());
            obj.extend(content.clone());
            obj.extend(b"\nendstream\nendobj\n".to_vec());
            obj
        },
        b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_vec(),
    ];
    if !info_obj.is_empty() {
        objects.push(info_obj);
    }

    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets: Vec<usize> = Vec::new();
    for obj in &objects {
        offsets.push(out.len());
        out.extend(obj);
    }
    let xref_pos = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", obj_count + 1).into_bytes());
    for off in offsets {
        out.extend(format!("{off:010} 00000 n \n").into_bytes());
    }
    out.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R {}",
            obj_count + 1,
            String::from_utf8_lossy(&info_ref)
        )
        .into_bytes(),
    );
    out.extend(b">>\nstartxref\n".to_vec());
    out.extend(xref_pos.to_string().into_bytes());
    out.extend(b"\n%%EOF\n".to_vec());
    out
}

/// Python's `str.encode("latin-1")` (raises on code points above U+00FF).
fn latin1(value: &str) -> Vec<u8> {
    value
        .chars()
        .map(|c| {
            u32::from(c)
                .try_into()
                .map_err(|_| format!("character U+{:04X} not in latin-1", c as u32))
                .unwrap()
        })
        .collect()
}

/// The conftest `workdir` fixture: isolated data + static tree for one test.
pub struct Workdir {
    pub data: PathBuf,
    pub static_dir: PathBuf,
}

pub fn make_workdir(root: &Path) -> Workdir {
    let data = root.join("data");
    fs::create_dir(&data).unwrap();
    let static_dir = root.join("static");
    let src = static_dir.join("src");
    fs::create_dir_all(src.join("papers")).unwrap();
    fs::create_dir_all(src.join("documents")).unwrap();
    fs::create_dir_all(src.join("web")).unwrap();
    fs::create_dir_all(static_dir.join("theme").join("fonts")).unwrap();
    fs::write(
        static_dir.join("theme").join("style.css"),
        "body { font-family: monospace; }\n",
    )
    .unwrap();
    fs::write(
        static_dir.join("theme").join("fonts").join("test.woff2"),
        b"\x00testfont",
    )
    .unwrap();
    fs::write(
        src.join("SUMMARY.md"),
        format!(
            "# Summary\n\n- [Intro](index.md)\n\n# Papers\n\n{PAPERS_START}\n{PAPERS_END}\n\n# Documents\n\n{DOCUMENTS_START}\n{DOCUMENTS_END}\n\n# Web\n\n{WEB_START}\n{WEB_END}\n"
        ),
    )
    .unwrap();
    fs::write(src.join("index.md"), "# Intro\n\nWelcome.\n").unwrap();
    Workdir { data, static_dir }
}

/// The conftest `settings` fixture: operator-style settings pointed at the
/// workdir, with the LLM services explicitly disabled so the tests never
/// reach a model (the Python conftest relies on the ambient environment).
pub fn test_settings(workdir: &Workdir) -> Settings {
    let mut settings = Settings::from_env().expect("settings from env");
    settings.data_dir = workdir.data.clone();
    settings.static_dir = workdir.static_dir.clone();
    settings.openai_base_url = String::new();
    settings.openai_api_key = String::new();
    settings.openai_model = String::new();
    settings.enable_summarization = Some(false);
    settings.enable_md_cleanup = Some(false);
    settings.enable_cleanup_summary = Some(false);
    settings.enable_meta_repair = Some(false);
    settings
}

// --- LLM test doubles (the Python suites' injected `_FakeClient`) ----------------

/// One recorded LLM call (the `_FakeClient.calls` entry: url, json, headers).
#[derive(Clone)]
pub struct RecordedCall {
    pub url: String,
    pub payload: serde_json::Value,
    pub headers: std::collections::BTreeMap<String, String>,
}

/// Fake chat-completions transport: records every call and returns canned
/// results in order. An `Err` entry models a transport/HTTP-status/JSON
/// failure (Python's `_FakeResponse` raising on `raise_for_status`/`json`).
pub struct FakeLlmTransport {
    responses: std::sync::Mutex<Vec<Result<serde_json::Value, String>>>,
    calls: std::sync::Mutex<Vec<RecordedCall>>,
}

impl FakeLlmTransport {
    pub fn new(responses: Vec<Result<serde_json::Value, String>>) -> Arc<Self> {
        Arc::new(Self {
            responses: std::sync::Mutex::new(responses),
            calls: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl paperflow_api::llm::ChatTransport for FakeLlmTransport {
    fn post(
        &self,
        url: &str,
        payload: &serde_json::Value,
        headers: &std::collections::BTreeMap<String, String>,
    ) -> Result<serde_json::Value, String> {
        self.calls.lock().unwrap().push(RecordedCall {
            url: url.to_string(),
            payload: payload.clone(),
            headers: headers.clone(),
        });
        let mut responses = self.responses.lock().unwrap();
        if responses.is_empty() {
            panic!("unexpected LLM call");
        }
        responses.remove(0)
    }
}

/// A successful chat-completions reply (Python's `_ok_response`).
pub fn ok_reply(content: &str) -> Result<serde_json::Value, String> {
    ok_reply_finish(content, "stop")
}

/// A successful reply carrying an explicit `finish_reason`.
pub fn ok_reply_finish(content: &str, finish_reason: &str) -> Result<serde_json::Value, String> {
    Ok(serde_json::json!({
        "choices": [{"message": {"content": content}, "finish_reason": finish_reason}]
    }))
}

/// The Python `_llm_settings` helper: settings pointed at a fake endpoint
/// with a known model name.
pub fn llm_settings(base_url: &str, api_key: &str) -> Settings {
    let mut settings = Settings::from_env().expect("settings from env");
    settings.openai_base_url = base_url.to_string();
    settings.openai_api_key = api_key.to_string();
    settings.openai_model = "test-model".to_string();
    settings
}

// --- Converter test double ----------------------------------------------------------

/// One recorded converter call.
#[derive(Clone)]
pub struct RecordedConvertCall {
    pub url: String,
    pub filename: String,
    pub bytes: Vec<u8>,
}

/// Fake converter transport: records every call and replies from a scripted
/// list of `(status, body)` results (the sidecar's wire format). An `Err`
/// entry models a transport failure (connection refused, timeout). Like
/// [`FakeLlmTransport`], an empty script panics on the next call — tests use
/// that to assert the converter is never touched (native `.md`/`.txt`
/// formats must skip it).
pub struct FakeConverterTransport {
    responses: std::sync::Mutex<Vec<Result<(u16, String), String>>>,
    calls: std::sync::Mutex<Vec<RecordedConvertCall>>,
}

impl FakeConverterTransport {
    pub fn new(responses: Vec<Result<(u16, String), String>>) -> Arc<Self> {
        Arc::new(Self {
            responses: std::sync::Mutex::new(responses),
            calls: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub fn calls(&self) -> Vec<RecordedConvertCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl paperflow_api::converter::ConverterTransport for FakeConverterTransport {
    fn post(&self, url: &str, filename: &str, body: &[u8]) -> Result<(u16, String), String> {
        self.calls.lock().unwrap().push(RecordedConvertCall {
            url: url.to_string(),
            filename: filename.to_string(),
            bytes: body.to_vec(),
        });
        let mut responses = self.responses.lock().unwrap();
        if responses.is_empty() {
            panic!("unexpected converter call");
        }
        responses.remove(0)
    }
}

/// A successful sidecar reply (200 + the documented JSON shape).
pub fn ok_conversion(markdown: &str, title: &str, format: &str) -> Result<(u16, String), String> {
    Ok((
        200,
        serde_json::json!({"markdown": markdown, "title": title, "format": format}).to_string(),
    ))
}
