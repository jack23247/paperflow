//! Tests for PDF extraction and paper Markdown rendering.
//!
//! Port of `backend/tests/test_pdf_extract.py`. A minimal valid PDF is built
//! by hand (with a correct xref table) so the tests are hermetic — no fixture
//! files and no external lookups.
//!
//! One Python test has no Rust counterpart: `extract_markdown` degrading when
//! the converter raises. The Rust pipeline converts with pdfmd in-process; a
//! document pdfmd cannot convert fails at `PdfDoc::open` (the upload is
//! rejected), and a page without a text layer contributes no text.

mod common;

use common::{build_pdf, build_pdf_with_gap, SAMPLE_LINES};
use paperflow_api::pdf_extract::{
    build_paper_markdown, extract_markdown, extract_text, first_page_text, slugify, PdfDoc,
};
use paperflow_core::models::PaperMetadata;

fn sample_pdf() -> Vec<u8> {
    build_pdf(
        &SAMPLE_LINES,
        Some("Attention Is All You Need"),
        Some("A. Singh, B. Lee"),
    )
}

// --- TestExtract ------------------------------------------------------------------------------------

#[test]
fn extract_text_joins_lines() {
    let text = extract_text(&sample_pdf()).unwrap();
    assert!(text.contains("Attention Is All You Need"));
    assert!(text.contains("Proceedings of the 5th Cool Conference"));
}

#[test]
fn first_page_text_works() {
    let text = first_page_text(&sample_pdf()).unwrap();
    assert!(text.contains("Attention Is All You Need"));
}

#[test]
fn extract_markdown_produces_text() {
    let md = extract_markdown(&sample_pdf()).unwrap();
    assert!(md.contains("Attention Is All You Need"));
    assert!(md.contains("Proceedings of the 5th Cool Conference"));
}

#[test]
fn markdown_body_embedded_in_paper_markdown() {
    let pdf = sample_pdf();
    let doc = PdfDoc::open(&pdf).unwrap();
    let body = doc.extract_markdown().unwrap();
    let meta = doc.extract_metadata().unwrap();
    let paper_md = build_paper_markdown(&meta, &body, None, "2026-11-09T00:00:00Z", false, None);
    assert!(paper_md.contains("## Full Text"));
    assert!(paper_md
        .split("## Full Text")
        .nth(1)
        .unwrap()
        .contains("Attention Is All You Need"));
}

#[test]
fn metadata_from_pdf_dict() {
    let pdf = sample_pdf();
    let doc = PdfDoc::open(&pdf).unwrap();
    // The info dictionary is read via lopdf and surfaced to the repair prompt.
    let info = doc.raw_info();
    assert_eq!(
        info.get("title").map(String::as_str),
        Some("Attention Is All You Need")
    );
    assert_eq!(
        info.get("author").map(String::as_str),
        Some("A. Singh, B. Lee")
    );
    let meta = doc.extract_metadata().unwrap();
    assert_eq!(meta.title, "Attention Is All You Need");
    assert_eq!(
        meta.authors,
        vec!["A. Singh".to_string(), "B. Lee".to_string()]
    );
    assert_eq!(meta.year, "2017");
    assert_eq!(meta.doi, "10.1234/abc.def.2017.001");
    assert!(meta
        .venue
        .contains("Proceedings of the 5th Cool Conference"));
}

#[test]
fn title_falls_back_to_first_line() {
    // Realistic front matter: the title sits in its own paragraph (a gap of
    // twice the font size), so it is the first line of text when there is
    // no info dictionary to read the title from.
    let pdf = build_pdf_with_gap(
        &["My Fallback Title Here", "body text 2025"],
        None,
        None,
        48,
    );
    let doc = PdfDoc::open(&pdf).unwrap();
    let meta = doc.extract_metadata().unwrap();
    assert_eq!(meta.title, "My Fallback Title Here");
    assert_eq!(meta.doi, "");
}

// --- TestSlugify ------------------------------------------------------------------------------------------

#[test]
fn slugify_strips_and_collapses() {
    assert_eq!(slugify("Hello,  World! — Again"), "hello-world-again");
    assert_eq!(slugify("!!!"), "paper");
    assert!(slugify(&"x".repeat(120)).chars().count() <= 60);
}

// --- TestMarkdown ------------------------------------------------------------------------------------------

#[test]
fn build_paper_markdown_structure() {
    let meta = PaperMetadata {
        title: "Sample Paper".to_string(),
        authors: vec!["A. One".to_string(), "B. Two".to_string()],
        year: "2026".to_string(),
        venue: "Cool Conf".to_string(),
        doi: "10.9999/test".to_string(),
    };
    let md = build_paper_markdown(
        &meta,
        "Body text here.",
        Some("A brief summary."),
        "2026-11-09T00:00:00Z",
        false,
        None,
    );
    assert!(md.starts_with("# Sample Paper"));
    assert!(md.contains("| Authors | A. One, B. Two |"));
    assert!(md.contains("| Year | 2026 |"));
    assert!(md.contains("| Venue | Cool Conf |"));
    assert!(md.contains("[10.9999/test](https://doi.org/10.9999/test)"));
    assert!(md.contains("## Generated Summary"));
    assert!(md.contains("A brief summary."));
    assert!(md.contains("## Full Text"));
    assert!(md.contains("Body text here."));
}

#[test]
fn build_paper_markdown_escapes_html_in_metadata_fields() {
    // The site renders Markdown with comrak's unsafe-HTML option on, so raw
    // `<`/`>` inside interpolated metadata fields would reach the page as
    // live markup; the builder escapes them (sitegen's render-time title
    // escape cannot see inside the Markdown body).
    let meta = PaperMetadata {
        title: "<b>Evil</b> Paper".to_string(),
        authors: vec!["<script>x</script>".to_string()],
        year: "2026>2025".to_string(),
        venue: "<i>V</i>".to_string(),
        doi: "10.1000/<x>".to_string(),
    };
    let md = build_paper_markdown(&meta, "Body", None, "2026-11-09T00:00:00Z", false, None);
    assert!(md.starts_with("# &lt;b&gt;Evil&lt;/b&gt; Paper"));
    assert!(md.contains("| Authors | &lt;script&gt;x&lt;/script&gt; |"));
    assert!(md.contains("| Year | 2026&gt;2025 |"));
    assert!(md.contains("| Venue | &lt;i&gt;V&lt;/i&gt; |"));
    assert!(md.contains("10.1000/&lt;x&gt;"));
    assert!(!md.contains("<b>"));
    assert!(!md.contains("<script>"));
}

#[test]
fn no_summary_omits_section() {
    let meta = PaperMetadata {
        title: "Plain".to_string(),
        ..Default::default()
    };
    let md = build_paper_markdown(&meta, "text", None, "2026-11-09T00:00:00Z", false, None);
    assert!(!md.contains("## Generated Summary"));
    assert!(md.contains("| Authors | Unknown |"));
    assert!(md.contains("| Year | Unknown |"));
}
