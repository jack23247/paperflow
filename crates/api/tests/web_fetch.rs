//! Tests for web-article fetching and HTML-to-Markdown conversion (no
//! network).
//!
//! Port of `backend/tests/test_web_fetch.py`. HTTP is faked with a stub
//! transport; conversion is driven by inline HTML.

use std::sync::{Arc, Mutex};

use paperflow_api::web_fetch::{
    build_web_markdown, fetch_article_with, html_to_markdown, PageTransport,
};
use paperflow_core::models::WebRecord;

const ARTICLE_HTML: &str = r#"<html>
<head><title>My &amp; Article — Test</title><style>body{color:red}</style></head>
<body>
<nav><a href="/">Home</a></nav>
<article>
<h1>Heading One</h1>
<p>First <strong>bold</strong> paragraph with a <a href="https://example.com/x">link</a> here.</p>
<ul><li>item one</li><li>item two</li></ul>
<pre><code>def f():
    return 42</code></pre>
<h2>Sub <em>heading</em></h2>
<p>Second paragraph.</p>
</article>
<footer>footer stuff</footer>
<script>var x=1;</script>
<div>outside article but in body</div>
</body>
</html>
"#;

// --- TestHtmlToMarkdown --------------------------------------------------------------------------

#[test]
fn article_region_selected_and_noise_dropped() {
    let (title, body) = html_to_markdown(ARTICLE_HTML);
    assert_eq!(title, "My & Article — Test");
    assert!(body.contains("# Heading One"));
    assert!(body.contains("## Sub heading"));
    assert!(body.contains("[link](https://example.com/x)"));
    assert!(body.contains("- item one"));
    assert!(body.contains("- item two"));
    assert!(body.contains("```") && body.contains("return 42"));
    // Non-content regions must not leak into the result.
    assert!(!body.contains("Home"));
    assert!(!body.contains("footer stuff"));
    assert!(!body.contains("var x=1"));
    assert!(!body.contains("color:red"));
    assert!(!body.contains("outside article"));
}

#[test]
fn main_fallback_when_no_article() {
    let html = "<html><head><title>T2</title></head><body><main><p>main para</p></main><div>noise</div></body></html>";
    let (title, body) = html_to_markdown(html);
    assert_eq!(title, "T2");
    assert_eq!(body, "main para");
}

#[test]
fn whole_document_when_no_article_or_main() {
    let html = "<html><body><p>only para</p><h3>head</h3></body></html>";
    let (_title, body) = html_to_markdown(html);
    assert_eq!(body, "only para\n\n### head");
}

#[test]
fn no_readable_text_yields_empty_body() {
    let html = "<html><body><script>var x=1;</script><nav>n</nav></body></html>";
    let (_title, body) = html_to_markdown(html);
    assert_eq!(body, "");
}

// --- TestFetchArticle (stub transport replaces Python's injected client) --------------------------

/// The Python `_FakeClient`: records the requested URLs and replays one
/// canned `(body, final_url)` response.
struct StubTransport {
    body: String,
    final_url: String,
    calls: Mutex<Vec<String>>,
}

impl StubTransport {
    fn new(body: &str, final_url: &str) -> Arc<Self> {
        Arc::new(Self {
            body: body.to_string(),
            final_url: final_url.to_string(),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl PageTransport for StubTransport {
    fn get(&self, url: &str) -> Result<(String, String), String> {
        self.calls.lock().unwrap().push(url.to_string());
        Ok((self.body.clone(), self.final_url.clone()))
    }
}

/// The Python `_BoomClient`: every GET raises.
struct BoomTransport;

impl PageTransport for BoomTransport {
    fn get(&self, _url: &str) -> Result<(String, String), String> {
        Err("502 Bad Gateway".to_string())
    }
}

fn iso_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$").unwrap())
}

#[test]
fn success_returns_fetched_article() {
    let stub = StubTransport::new(ARTICLE_HTML, "https://example.com/my-post");
    let (article, error) = fetch_article_with("https://example.com/my-post", &*stub);
    assert_eq!(error, "");
    let article = article.expect("article fetched");
    assert_eq!(article.title, "My & Article — Test");
    assert_eq!(article.url, "https://example.com/my-post");
    assert!(article.body_markdown.contains("# Heading One"));
    assert!(
        iso_re().is_match(&article.fetched_at),
        "{}",
        article.fetched_at
    );
    assert_eq!(
        stub.calls(),
        vec!["https://example.com/my-post".to_string()]
    );
}

#[test]
fn missing_title_falls_back_to_url_segment() {
    let html = "<html><body><article><p>body text</p></article></body></html>";
    let stub = StubTransport::new(html, "https://example.com/2026/some-article");
    let (article, error) = fetch_article_with("https://example.com/2026/some-article", &*stub);
    assert_eq!(error, "");
    let article = article.expect("article fetched");
    assert_eq!(article.title, "some-article");
}

#[test]
fn index_page_title_falls_back_to_host() {
    let html = "<html><body><article><p>body text</p></article></body></html>";
    let stub = StubTransport::new(html, "https://example.com/");
    let (article, error) = fetch_article_with("https://example.com/", &*stub);
    assert_eq!(error, "");
    let article = article.expect("article fetched");
    assert_eq!(article.title, "example.com");
}

#[test]
fn empty_body_is_an_error() {
    let html = "<html><body><script>var x=1;</script></body></html>";
    let stub = StubTransport::new(html, "https://example.com/empty");
    let (article, error) = fetch_article_with("https://example.com/empty", &*stub);
    assert!(article.is_none());
    assert!(error.contains("no readable article body"), "{error}");
}

#[test]
fn http_error_is_isolated() {
    let (article, error) = fetch_article_with("https://example.com/bad", &BoomTransport);
    assert!(article.is_none());
    assert!(error.contains("502 Bad Gateway"), "{error}");
}

// --- TestBuildWebMarkdown ---------------------------------------------------------------------------

#[test]
fn renders_heading_source_table_and_body() {
    let web = WebRecord {
        id: 0,
        slug: "my-post".to_string(),
        url: "https://example.com/my-post".to_string(),
        title: "My Post".to_string(),
        markdown_path: "web/my-post.md".to_string(),
        created_at: "2026-07-01T12:00:00Z".to_string(),
    };
    let md = build_web_markdown(&web, "# Sub\n\nSome body text.");
    assert_eq!(md.lines().next(), Some("# My Post"));
    assert!(md.contains("| Source | [https://example.com/my-post](https://example.com/my-post) |"));
    assert!(md.contains("| Ingested | 2026-07-01 |"));
    assert!(md.contains("Some body text."));
}

#[test]
fn build_web_markdown_escapes_html_in_title_and_url() {
    // Same unsafe-HTML reasoning as the paper builder: the title and source
    // URL are interpolated into the Markdown source, so angle brackets are
    // escaped before they can become live markup on the page.
    let web = WebRecord {
        id: 0,
        slug: "s".to_string(),
        url: "https://example.com/<x>".to_string(),
        title: "<b>T</b>".to_string(),
        markdown_path: "web/s.md".to_string(),
        created_at: "2026-07-01T12:00:00Z".to_string(),
    };
    let md = build_web_markdown(&web, "Body");
    assert_eq!(md.lines().next(), Some("# &lt;b&gt;T&lt;/b&gt;"));
    assert!(md.contains("&lt;x&gt;"));
    assert!(!md.contains("<b>"));
}

#[test]
fn empty_body_placeholder() {
    let web = WebRecord {
        id: 0,
        slug: "s".to_string(),
        url: "https://example.com/x".to_string(),
        title: "T".to_string(),
        markdown_path: "web/s.md".to_string(),
        created_at: "2026-07-01T12:00:00Z".to_string(),
    };
    let md = build_web_markdown(&web, "");
    assert!(md.contains("_(No readable body found in this article.)_"));
}
