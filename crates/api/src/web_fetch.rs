//! Web article fetching and HTML-to-Markdown conversion (port of
//! `backend/web_fetch.py`).
//!
//! HTTP goes through a blocking [`reqwest::Client`] with an explicit timeout
//! (the pipeline runs the fetch on a blocking task, mirroring the Python
//! `httpx.Client` usage). The HTML-to-Markdown step tokenizes with
//! `html5ever` (the same lenient, non-tree-building token stream the Python
//! `html.parser` produced): the extracted article body is the page content
//! itself, so unlike papers no LLM summarization is applied to web articles.
//! Region selection prefers `<article>`, then `<main>`, then the whole
//! document, and content inside `<script>`, `<nav>` and other non-content
//! tags is dropped. All timestamps are normalized to ISO-8601 UTC.

use std::cell::RefCell;
use std::time::Duration;

use form_urlencoded::parse as parse_form_pairs;
use html5ever::tokenizer::{
    BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};
use paperflow_core::models::{FetchedArticle, WebRecord};
use paperflow_core::timeutil::utc_now_iso;
use percent_encoding::percent_decode_str;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Tags whose entire subtree carries no article content.
const SKIP_TAGS: [&str; 10] = [
    "aside", "footer", "header", "iframe", "nav", "noscript", "script", "style", "svg", "template",
];
/// Structural tags that open a new Markdown block.
const BLOCK_TAGS: [&str; 17] = [
    "article", "div", "figure", "h1", "h2", "h3", "h4", "h5", "h6", "li", "main", "ol", "p", "pre",
    "section", "table", "ul",
];
const HEADING_KINDS: [&str; 6] = ["h1", "h2", "h3", "h4", "h5", "h6"];

// --- one-pass HTML to Markdown conversion -------------------------------------

/// One-pass HTML to Markdown conversion with article-region selection.
///
/// Every block of text is recorded with the region it belongs to (the
/// enclosing `<article>`, else `<main>`, else the body). Non-content subtrees
/// (scripts, navigation, ...) are dropped entirely, links become
/// `[text](href)`, and the page title is taken from `<title>`.
#[derive(Default)]
struct BuilderState {
    /// (region, kind, text) of every finished block, in document order.
    blocks: Vec<(Option<String>, String, String)>,
    /// Open region tags.
    path: Vec<String>,
    skip_depth: usize,
    in_title: bool,
    title_parts: Vec<String>,
    /// Open (region, kind) block.
    block: Option<(Option<String>, String)>,
    /// (text, link href) segments of the open block.
    segments: Vec<(String, Option<String>)>,
    open_href: Option<String>,
}

impl BuilderState {
    fn current_region(&self) -> Option<String> {
        if self.path.iter().any(|tag| tag == "article") {
            return Some("article".to_string());
        }
        if self.path.iter().any(|tag| tag == "main") {
            return Some("main".to_string());
        }
        None
    }

    fn open_block(&mut self, kind: &str) {
        self.block = Some((self.current_region(), kind.to_string()));
        self.segments = Vec::new();
    }

    fn end_block(&mut self) {
        let Some((region, kind)) = self.block.take() else {
            self.segments = Vec::new();
            return;
        };
        let text = if kind == "pre" {
            self.segments
                .iter()
                .map(|(part, _)| part.as_str())
                .collect::<String>()
                .trim()
                .to_string()
        } else {
            let mut parts: Vec<String> = Vec::new();
            for (chunk, href) in &self.segments {
                let cleaned = chunk.split_whitespace().collect::<Vec<_>>().join(" ");
                let cleaned = cleaned.trim();
                if cleaned.is_empty() {
                    continue;
                }
                parts.push(match href {
                    Some(href) => format!("[{cleaned}]({href})"),
                    None => cleaned.to_string(),
                });
            }
            parts.join(" ")
        };
        self.segments = Vec::new();
        if !text.is_empty() {
            self.blocks.push((region, kind, text));
        }
    }

    fn handle_starttag(&mut self, tag: &str, attrs: &[Attribute]) {
        if SKIP_TAGS.contains(&tag) {
            self.skip_depth += 1;
            return;
        }
        if self.skip_depth > 0 {
            return; // drop the whole subtree of a non-content tag
        }
        if tag == "title" && !self.in_title {
            self.in_title = true;
            return;
        }
        if tag == "article" || tag == "main" {
            self.path.push(tag.to_string());
            self.end_block();
            self.open_block("para");
            return;
        }
        if tag == "a" {
            if self.open_href.is_none() {
                for attribute in attrs {
                    if attribute.0 == "href" && is_safe_href(&attribute.1) {
                        self.open_href = Some(attribute.1.clone());
                        break;
                    }
                }
            }
            return;
        }
        if BLOCK_TAGS.contains(&tag) {
            let kind = if HEADING_KINDS.contains(&tag) {
                format!("h{}", &tag[1..])
            } else if tag == "li" {
                "li".to_string()
            } else if tag == "pre" {
                "pre".to_string()
            } else {
                "para".to_string()
            };
            self.end_block();
            self.open_block(&kind);
        }
    }

    fn handle_endtag(&mut self, tag: &str) {
        if tag == "title" {
            self.in_title = false;
            return;
        }
        if SKIP_TAGS.contains(&tag) {
            if self.skip_depth > 0 {
                self.skip_depth -= 1;
            }
            return;
        }
        if tag == "article" || tag == "main" {
            // Tolerate mis-nested markup: pop from the last occurrence on.
            if let Some(index) = self.path.iter().rposition(|open| open == tag) {
                self.path.truncate(index);
            }
            self.end_block();
            return;
        }
        if BLOCK_TAGS.contains(&tag) {
            self.end_block();
        }
        if tag == "a" {
            self.open_href = None;
        }
    }

    fn handle_data(&mut self, data: &str) {
        if self.in_title {
            self.title_parts.push(data.to_string());
            return;
        }
        if self.skip_depth > 0 {
            return;
        }
        if self.block.is_none() {
            self.open_block("para");
        }
        self.segments
            .push((data.to_string(), self.open_href.clone()));
    }

    fn title(&self) -> String {
        self.title_parts
            .join("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_string()
    }
}

/// (attribute name, value) pairs as the tokenizer reported them.
type Attribute = (String, String);

/// html5ever [`TokenSink`] adapter feeding the state machine above.
struct BuilderSink {
    state: RefCell<BuilderState>,
}

impl TokenSink for BuilderSink {
    type Handle = ();

    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<()> {
        let mut state = self.state.borrow_mut();
        match token {
            Token::TagToken(tag) => {
                let name = tag.name.to_string();
                let attrs: Vec<Attribute> = tag
                    .attrs
                    .iter()
                    .map(|attr| (attr.name.local.to_string(), attr.value.to_string()))
                    .collect();
                match tag.kind {
                    TagKind::StartTag => state.handle_starttag(&name, &attrs),
                    TagKind::EndTag => state.handle_endtag(&name),
                }
            }
            Token::CharacterTokens(text) => state.handle_data(&text),
            // Doctype, comments, parse errors and null characters carry no
            // article content (Python's html.parser ignored them too).
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

/// Pick the first `<article>` run, else the first `<main>` run, else all.
fn select_blocks(blocks: &[(Option<String>, String, String)]) -> Vec<(String, String)> {
    for region in ["article", "main"] {
        for (index, (block_region, _kind, _text)) in blocks.iter().enumerate() {
            if block_region.as_deref() == Some(region) {
                let mut selected = Vec::new();
                for (r, kind, text) in &blocks[index..] {
                    if r.as_deref() != Some(region) {
                        break;
                    }
                    selected.push((kind.clone(), text.clone()));
                }
                return selected;
            }
        }
    }
    blocks
        .iter()
        .map(|(_region, kind, text)| (kind.clone(), text.clone()))
        .collect()
}

fn render_block(kind: &str, text: &str) -> String {
    if let Some(level) = kind.strip_prefix('h') {
        if level.len() == 1 && level.chars().all(|c| c.is_ascii_digit()) {
            let level: usize = level.parse().unwrap_or(1);
            return format!("{} {text}", "#".repeat(level));
        }
    }
    if kind == "li" {
        format!("- {text}")
    } else if kind == "pre" {
        format!("```\n{text}\n```")
    } else {
        text.to_string()
    }
}

/// Convert a raw HTML document into `(title, markdown_body)`.
///
/// `markdown_body` is empty when the document carries no usable text.
pub fn html_to_markdown(html: &str) -> (String, String) {
    let sink = BuilderSink {
        state: RefCell::new(BuilderState::default()),
    };
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let queue = BufferQueue::default();
    queue.push_back(html.into());
    loop {
        match tokenizer.feed(&queue) {
            html5ever::TokenizerResult::Done => break,
            // A `<script>` the sink wanted executed: nothing to execute here,
            // treat the rest as consumed (skip subtrees are dropped anyway).
            html5ever::TokenizerResult::Script(_) => break,
            // An encoding indicator: the text is already decoded by the HTTP
            // layer; keep tokenizing the remainder.
            html5ever::TokenizerResult::EncodingIndicator(_) => continue,
        }
    }
    tokenizer.end();

    let state = tokenizer.sink.state.into_inner();
    let title = state.title();

    let mut rendered: Vec<String> = Vec::new();
    for (kind, text) in select_blocks(&state.blocks) {
        let line = render_block(&kind, &text);
        if !line.trim().is_empty() {
            rendered.push(line);
        }
    }
    (title, rendered.join("\n\n").trim().to_string())
}

/// Best-effort title from the URL's last path segment (host for index pages).
fn fallback_title(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return url.to_string();
    };
    let path = parsed.path().trim_end_matches('/');
    let segment = percent_decode_str(path.rsplit('/').next().unwrap_or(""))
        .decode_utf8_lossy()
        .into_owned();
    let lowered = segment.to_lowercase();
    if segment.is_empty()
        || lowered == "index"
        || lowered == "index.html"
        || lowered == "index.htm"
        || lowered.ends_with(".html")
    {
        // Python falls back to `parsed.netloc` (userinfo@host:port), or the
        // raw URL when there is no authority.
        let authority = parsed.authority();
        if authority.is_empty() {
            url.to_string()
        } else {
            authority.to_string()
        }
    } else {
        segment
    }
}

/// The GET seam of [`fetch_article_with`] (the Python `fetch_article` took
/// the HTTP client as an argument, which the tests replaced with a stub).
pub trait PageTransport: Send + Sync {
    /// GET one URL. `Err` is the transport failure message (Python's client
    /// raising); the `Ok` payload is `(body, final_url)` — the final URL
    /// after redirects, which Python reads from `response.url`.
    fn get(&self, url: &str) -> Result<(String, String), String>;
}

/// Production transport: blocking reqwest with the fetch timeout and a
/// bounded redirect policy.
struct ReqwestPageTransport;

impl PageTransport for ReqwestPageTransport {
    fn get(&self, url: &str) -> Result<(String, String), String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .map_err(|e| e.to_string())?;
        let response = client.get(url).send().map_err(|e| e.to_string())?;
        let final_url = response.url().to_string();
        if let Err(exc) = response.error_for_status_ref() {
            return Err(exc.to_string());
        }
        let text = response.text().map_err(|e| e.to_string())?;
        Ok((text, final_url))
    }
}

/// Download one web page through the given transport and normalize it. On
/// failure returns `(None, error)`.
pub fn fetch_article_with(
    url: &str,
    transport: &dyn PageTransport,
) -> (Option<FetchedArticle>, String) {
    let (text, final_url) = match transport.get(url) {
        Ok(pair) => pair,
        Err(exc) => return (None, exc),
    };
    let (title, body) = html_to_markdown(&text);
    if body.is_empty() {
        return (
            None,
            "no readable article body found in the response".to_string(),
        );
    }
    let title = if title.is_empty() {
        fallback_title(&final_url)
    } else {
        title
    };
    (
        Some(FetchedArticle {
            url: final_url,
            title,
            body_markdown: body,
            fetched_at: utc_now_iso(),
        }),
        String::new(),
    )
}

/// Download one web page and normalize it. On failure returns `(None, error)`.
pub fn fetch_article(url: &str) -> (Option<FetchedArticle>, String) {
    fetch_article_with(url, &ReqwestPageTransport)
}

/// Reject `javascript:`, `vbscript:`, and `data:` link targets (ignoring
/// control chars and whitespace, which browsers strip before scheme dispatch).
fn is_safe_href(href: &str) -> bool {
    let trimmed = href.trim();
    if trimmed.is_empty() {
        return false;
    }
    let normalized: String = trimmed
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    !(normalized.starts_with("javascript:")
        || normalized.starts_with("vbscript:")
        || normalized.starts_with("data:"))
}

fn escape_angle_brackets(value: &str) -> String {
    value.replace('<', "&lt;").replace('>', "&gt;")
}

/// Render the web-article Markdown document (heading, source table, body).
pub fn build_web_markdown(web: &WebRecord, body_markdown: &str) -> String {
    let safe_title = escape_angle_brackets(&web.title);
    let safe_url = escape_angle_brackets(&web.url);
    let mut lines = vec![format!("# {safe_title}"), String::new()];
    lines.push("| Field | Value |".to_string());
    lines.push("| --- | --- |".to_string());
    lines.push(format!("| Source | [{safe_url}]({safe_url}) |"));
    let created = paperflow_core::text::head(&web.created_at, 10);
    lines.push(format!("| Ingested | {created} |"));
    lines.push(String::new());
    let body = collapse_newlines(body_markdown);
    lines.push(if body.is_empty() {
        "_(No readable body found in this article.)_".to_string()
    } else {
        body
    });
    lines.push(String::new());
    paperflow_core::text::strip_unicode(&lines.join("\n"))
}

/// Collapse 3+ newlines into exactly two (Python `re.sub(r"\n{3,}", "\n\n", ...)`).
fn collapse_newlines(value: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\n{3,}").unwrap());
    re.replace_all(value, "\n\n").trim().to_string()
}

/// Parse an `application/x-www-form-urlencoded` body into field pairs.
pub fn parse_urlencoded_form(body: &[u8]) -> Vec<(String, String)> {
    parse_form_pairs(body)
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_article_region_with_links_and_headings() {
        let html = "<html><head><title>My Post</title></head><body>\
            <nav><a href=\"/x\">nav link</a></nav>\
            <article><h2>Title</h2><p>Some <strong>bold</strong> text \
            with a <a href=\"https://e.example/link\">link</a>.</p></article>\
            <footer>foot</footer></body></html>";
        let (title, body) = html_to_markdown(html);
        assert_eq!(title, "My Post");
        // Python ground truth: no inline emphasis conversion (strong stays a
        // bare word), and every cleaned segment joins with a single space, so
        // a trailing "." segment keeps a space before it.
        assert_eq!(
            body,
            "## Title\n\nSome bold text with a [link](https://e.example/link) ."
        );
        assert!(!body.contains("nav link"));
        assert!(!body.contains("foot"));
    }

    #[test]
    fn prefers_main_when_no_article() {
        let html =
            "<html><body><p>outside</p><main><p>inside main</p></main><p>more</p></body></html>";
        let (_title, body) = html_to_markdown(html);
        assert_eq!(body, "inside main");
    }

    #[test]
    fn falls_back_to_whole_document() {
        let html = "<html><body><h1>Head</h1><p>Body text</p></body></html>";
        let (_title, body) = html_to_markdown(html);
        assert_eq!(body, "# Head\n\nBody text");
    }

    #[test]
    fn empty_body_when_no_text() {
        let (_title, body) =
            html_to_markdown("<html><body><script>var x=1;</script></body></html>");
        assert_eq!(body, "");
    }

    #[test]
    fn fallback_title_from_path_segment() {
        assert_eq!(fallback_title("https://example.com/a-post"), "a-post");
        assert_eq!(
            fallback_title("https://example.com/index.html"),
            "example.com"
        );
        assert_eq!(fallback_title("https://example.com/"), "example.com");
        assert_eq!(fallback_title("https://example.com/a%20b"), "a b");
    }

    #[test]
    fn web_markdown_strips_unicode() {
        let web = WebRecord {
            id: 0,
            slug: "my-post".to_string(),
            url: "https://example.com/my-post".to_string(),
            title: "A “curly” title—2026".to_string(),
            markdown_path: "web/my-post.md".to_string(),
            created_at: "2026-01-02T03:04:05Z".to_string(),
        };
        let md = build_web_markdown(&web, "Body with a\u{200b} zero\u{200b} width space");
        assert!(md.starts_with("# A \"curly\" title-2026\n"), "{md}");
        assert!(md.contains("Body with a zero width space"), "{md}");
        assert!(md.is_ascii(), "generated Markdown should be ASCII: {md}");
    }

    #[test]
    fn web_markdown_shape() {
        let web = WebRecord {
            id: 0,
            slug: "my-post".to_string(),
            url: "https://example.com/my-post".to_string(),
            title: "My Post".to_string(),
            markdown_path: "web/my-post.md".to_string(),
            created_at: "2026-01-02T03:04:05Z".to_string(),
        };
        let md = build_web_markdown(&web, "Body\n\n\n\nMore");
        assert!(md.starts_with("# My Post\n\n| Field | Value |\n"));
        assert!(
            md.contains("| Source | [https://example.com/my-post](https://example.com/my-post) |")
        );
        assert!(md.contains("| Ingested | 2026-01-02 |"));
        assert!(md.contains("Body\n\nMore"));
    }

    #[test]
    fn unsafe_link_schemes_are_dropped_to_plain_text() {
        let html = r#"<article><p>Click <a href="javascript:alert(1)">here</a> or <a href="  JaVaScRiPt:evil()">there</a> or <a href="https://example.com/ok">ok</a>.</p></article>"#;
        let (_title, body) = html_to_markdown(html);
        assert!(!body.contains("javascript:"));
        assert!(body.contains("here"));
        assert!(body.contains("there"));
        assert!(body.contains("[ok](https://example.com/ok)"));
    }
}
