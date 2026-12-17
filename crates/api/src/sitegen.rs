//! Zero-JS static site generator for the e-ink book (port of
//! `backend/sitegen.py`, decision 31).
//!
//! Replaces the external ``mdbook build`` subprocess with a small in-process
//! renderer for the exact subset of mdBook the project uses:
//!
//! * ``src/SUMMARY.md`` is the table of contents; every
//!   ``- [Label](target.md)`` entry is rendered into ``book/<target>.html``;
//! * ``#`` headings in the SUMMARY become ``<h2>`` section headings on the
//!   native ``toc.html`` hub;
//! * every page is wrapped in a minimal template with a slim sticky bar and a
//!   static ``Hub`` link back to the hub — the output contains no JavaScript;
//! * ``manage.html`` is a zero-JS management page (PDF upload, URL ingestion,
//!   per-article rename and delete via plain HTML forms) written into the book
//!   root and linked from the hub's bar; it is not a SUMMARY entry, so it never
//!   appears in the TOC;
//! * ``50x.html`` is the themed page the reader's nginx serves for a
//!   502/503/504 on the ``/api/`` proxy; like ``manage.html`` it lives at the
//!   book root and is not a SUMMARY entry;
//! * Markdown is rendered with the CommonMark preset plus the GFM ``table``
//!   rule (comrak), so pipe tables (e.g. the paper/web metadata tables) render
//!   as real ``<table>`` elements;
//! * the theme is ``theme/style.css`` plus the vendored Courier Prime
//!   ``theme/fonts/`` directory, copied into ``book/theme/``.

use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use comrak::Options;
use regex::Regex;
use thiserror::Error;

use crate::ai::AiPanel;

pub const SUMMARY_FILENAME: &str = "SUMMARY.md";
pub const TOC_PAGE: &str = "toc.html";
/// The gateway-error page the reader serves for a 502/503/504.
pub const GATEWAY_ERROR_PAGE: &str = "50x.html";
pub const STYLE_NAME: &str = "style.css";
pub const FONT_DIR_NAME: &str = "fonts";

/// The API's path segment per manage-page article kind ("web" stays singular).
const API_PATHS: [(&str, &str); 3] = [
    ("paper", "papers"),
    ("document", "documents"),
    ("web", "web"),
];

#[derive(Debug, Error)]
pub enum GenerationError {
    #[error("missing {0}")]
    Missing(String),
    #[error("SUMMARY entry target missing: {0}")]
    MissingTarget(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// One ``- [Label](target.md)`` line in SUMMARY.md.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TocEntry {
    pub label: String,
    /// Relative path as written in the SUMMARY, e.g. ``papers/x.md``.
    pub target: String,
}

/// A section of SUMMARY.md: a ``#`` heading (or None for the preamble).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TocSection {
    pub title: Option<String>,
    pub entries: Vec<TocEntry>,
}

/// Renders the ``static/`` source tree into ``static/book`` in-process.
#[derive(Default)]
pub struct SiteGenerator {
    options: Options<'static>,
    /// The AI section for ``manage.html``. ``None`` (the default) renders no
    /// section, which is what an instance without a configured model gets.
    ai: Option<AiPanel>,
}

impl SiteGenerator {
    /// Attach the AI panel rendered into ``manage.html``.
    ///
    /// A builder rather than a ``build_book`` parameter so the many callers that
    /// only render content pages stay unchanged.
    pub fn with_ai(mut self, panel: AiPanel) -> Self {
        self.ai = Some(panel);
        self
    }
    /// The generator with the Markdown options the project relies on:
    /// CommonMark plus GFM tables (the metadata tables are pipe tables and
    /// must render as <table> elements, not raw text). Strikethrough and
    /// autolink stay off so the output matches the CommonMark preset the
    /// Python pipeline used (markdown-it "commonmark" + "table").
    pub fn new() -> Self {
        let mut options = Options::default();
        options.extension.table = true;
        options.extension.strikethrough = false;
        options.extension.autolink = false;
        // markdown-it lets raw HTML through; comrak replaces it with an
        // omission comment unless this is set (golden-verified).
        #[allow(deprecated)]
        {
            options.render.r#unsafe = true;
        }
        Self { options, ai: None }
    }

    /// Render every SUMMARY page plus ``toc.html`` and ``manage.html`` into
    /// ``static_dir/book``.
    ///
    /// ``site_title`` is the instance name (``Settings.site_title``, from
    /// ``SITE_TITLE`` in the environment/.env); it appears in every page's
    /// ``<title>`` and in the hub's menu bar.
    ///
    /// Returns the number of content pages written. Errors when the source
    /// tree is missing or corrupt.
    pub fn build_book(
        &self,
        static_dir: &Path,
        site_title: &str,
    ) -> Result<usize, GenerationError> {
        let src = static_dir.join("src");
        let book_dir = static_dir.join("book");
        let summary_path = src.join(SUMMARY_FILENAME);
        if !summary_path.is_file() {
            return Err(GenerationError::Missing(summary_path.display().to_string()));
        }
        let sections = self.parse_summary(&summary_path)?;

        // The book directory is a pure build artifact: rebuild from scratch so
        // pages dropped from the SUMMARY never survive in the served site.
        if book_dir.is_dir() {
            fs::remove_dir_all(&book_dir)?;
        }
        fs::create_dir_all(&book_dir)?;

        let mut pages = 0;
        for section in &sections {
            for entry in &section.entries {
                let source = src.join(&entry.target);
                if !source.is_file() {
                    return Err(GenerationError::MissingTarget(entry.target.clone()));
                }
                let markdown = fs::read_to_string(&source)?;
                let body = comrak::markdown_to_html(&markdown, &self.options);
                let page = self.render_page(
                    &entry.label,
                    &body,
                    site_title,
                    &rel_prefix(&entry.target),
                    false,
                );
                let out = book_dir.join(html_name(&entry.target));
                if let Some(parent) = out.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(out, page)?;
                pages += 1;
            }
        }

        fs::write(
            book_dir.join(TOC_PAGE),
            self.render_toc(&sections, site_title),
        )?;
        fs::write(
            book_dir.join("manage.html"),
            self.render_manage(&sections, site_title),
        )?;
        fs::write(
            book_dir.join(GATEWAY_ERROR_PAGE),
            self.render_gateway_error(site_title),
        )?;
        self.copy_theme(&static_dir.join("theme"), &book_dir)?;
        Ok(pages)
    }

    /// Parse SUMMARY.md into sections.
    ///
    /// The conventional leading ``# Summary`` line is ignored; every other
    /// heading opens a new section, and entries before the first heading form
    /// a preamble section (``title=None``). Entries whose target is not a
    /// local ``.md`` file (external links etc.) are skipped, and sections left
    /// without any entry are dropped.
    pub fn parse_summary(&self, summary_path: &Path) -> Result<Vec<TocSection>, GenerationError> {
        let text = fs::read_to_string(summary_path)?;
        let mut sections: Vec<TocSection> = Vec::new();
        let mut current: Vec<TocEntry> = Vec::new();
        let mut current_title: Option<String> = None;

        for (index, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if index == 0 && summary_heading_re().is_match(line) {
                continue;
            }
            if let Some(caps) = heading_re().captures(line) {
                if !current.is_empty() {
                    sections.push(TocSection {
                        title: current_title.clone(),
                        entries: std::mem::take(&mut current),
                    });
                }
                current_title = Some(caps[2].to_string());
                continue;
            }
            if let Some(caps) = entry_re().captures(line) {
                let target = &caps[2];
                let external = target.starts_with('/')
                    || target.starts_with("http://")
                    || target.starts_with("https://");
                if target.ends_with(".md") && !external {
                    current.push(TocEntry {
                        label: caps[1].to_string(),
                        target: target.to_string(),
                    });
                }
            }
        }
        if !current.is_empty() {
            sections.push(TocSection {
                title: current_title,
                entries: current,
            });
        }
        Ok(sections)
    }

    /// Wrap rendered markdown in the zero-JS page template.
    ///
    /// ``hub=true`` renders ``toc.html``: the bar shows the Hub label, the
    /// ``Manage`` link (to the zero-JS management page) and the instance name
    /// instead of a Hub link. ``rel_prefix`` is the relative path from the
    /// page back to the ``book/`` root (``"../"`` per directory level), used
    /// for the stylesheet and the Hub href.
    pub fn render_page(
        &self,
        title: &str,
        body: &str,
        site_title: &str,
        rel_prefix: &str,
        hub: bool,
    ) -> String {
        let chrome = if hub {
            let manage_link = "<a class=\"contents-link\" href=\"manage.html\">Manage</a>";
            let label = format!(
                "{} · {} · {}",
                html_escape(title),
                manage_link,
                html_escape(site_title)
            );
            format!("<header id=\"menu-bar\">\n  <span class=\"page-label\">{label}</span>\n</header>\n")
        } else {
            let link =
                format!("<a class=\"contents-link\" href=\"{rel_prefix}{TOC_PAGE}\">Hub</a>");
            let label = format!("{} · {}", link, html_escape(title));
            format!("<header id=\"menu-bar\">\n  <span class=\"page-label\">{label}</span>\n</header>\n")
        };
        format!(
            "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<meta name=\"robots\" content=\"noindex\">\n<title>{} — {}</title>\n<link rel=\"stylesheet\" href=\"{}theme/{STYLE_NAME}\">\n</head>\n<body>\n{chrome}<main id=\"content\">\n<article>\n{body}</article>\n</main>\n</body>\n</html>\n",
            html_escape(title),
            html_escape(site_title),
            rel_prefix,
        )
    }

    /// The native ``toc.html`` hub: plain sectioned links, no ``<h1>``.
    pub fn render_toc(&self, sections: &[TocSection], site_title: &str) -> String {
        let mut parts: Vec<String> = Vec::new();
        for section in sections {
            let links: Vec<String> = section
                .entries
                .iter()
                .map(|entry| {
                    format!(
                        "  <li><a href=\"{}\">{}</a></li>",
                        html_escape(&html_name(&entry.target)),
                        html_escape(&entry.label)
                    )
                })
                .collect();
            if links.is_empty() {
                continue;
            }
            let links = links.join("\n");
            match &section.title {
                None => parts.push(format!("<ul>\n{links}\n</ul>")),
                Some(title) => parts.push(format!(
                    "<section>\n  <h2>{}</h2>\n  <ul>\n{links}\n  </ul>\n</section>",
                    html_escape(title)
                )),
            }
        }
        self.render_page("Hub", &parts.join("\n"), site_title, "", true)
    }

    /// Render the zero-JS management page (``manage.html``).
    ///
    /// Plain HTML forms only (no JavaScript): PDF upload
    /// (multipart), document upload (multipart), URL ingestion, and a
    /// per-article rename + delete row for every ``papers/`` /
    /// ``documents/`` / ``web/`` SUMMARY entry. All forms POST same-origin
    /// to relative ``/api/...`` actions — the reader serves this page and
    /// proxies ``/api/`` to the backend on the internal network. Success
    /// answers with 303 back to the absolute ``{reader_url}/manage.html``.
    pub fn render_manage(&self, sections: &[TocSection], site_title: &str) -> String {
        let mut paper = vec![
            "\n<section class=\"manage-group\">".to_string(),
            "<h2>Upload a PDF paper</h2>".to_string(),
            "<form method=\"post\" enctype=\"multipart/form-data\" action=\"/api/papers/upload\">\n  <input type=\"file\" name=\"file\" accept=\".pdf,application/pdf\" required>\n  <input type=\"submit\" value=\"Upload\">\n</form>".to_string(),
        ];
        if let Some(warning) = self.render_upload_warning() {
            paper.push(warning);
        }
        if let Some(sub) = self.render_ai_section() {
            paper.push(sub);
        }
        paper.push("</section>".to_string());
        let mut parts: Vec<String> = vec![
            "<main id=\"content\">".to_string(),
            "<h1>Manage</h1>".to_string(),
            paper.join("\n"),
        ];
        parts.extend([
            "\n<section class=\"manage-group\">\n<h2>Upload a document</h2>\n<form method=\"post\" enctype=\"multipart/form-data\" action=\"/api/documents/upload\">\n  <input type=\"file\" name=\"file\" accept=\".docx,.pptx,.xlsx,.epub,.md,.txt\" required>\n  <input type=\"submit\" value=\"Upload\">\n</form>\n</section>".to_string(),
            "\n<section class=\"manage-group\">\n<h2>Ingest a web article</h2>\n<form method=\"post\" action=\"/api/web\">\n  <input type=\"url\" name=\"url\" placeholder=\"https://…\" required>\n  <input type=\"submit\" value=\"Ingest\">\n</form>\n</section>".to_string(),
        ]);
        for section in sections {
            let mut items: Vec<String> = section
                .entries
                .iter()
                .filter(|entry| entry.target.starts_with("papers/"))
                .map(|entry| manage_item(entry, "paper"))
                .collect();
            items.extend(
                section
                    .entries
                    .iter()
                    .filter(|entry| entry.target.starts_with("documents/"))
                    .map(|entry| manage_item(entry, "document")),
            );
            items.extend(
                section
                    .entries
                    .iter()
                    .filter(|entry| entry.target.starts_with("web/"))
                    .map(|entry| manage_item(entry, "web")),
            );
            if items.is_empty() {
                continue;
            }
            let heading = html_escape(section.title.as_deref().unwrap_or("Articles"));
            parts.push(format!(
                "<section class=\"manage-group\">\n<h2>{heading}</h2>\n{}\n</section>",
                items.concat()
            ));
        }
        parts.push("</main>".to_string());
        let body = parts.join("\n");
        // The page reuses the content-page template (Hub link in the bar,
        // rel_prefix empty since it lives at the book root); the <h1> in the
        // body is fine here because only the hub suppresses one.
        self.render_page("Manage", &body, site_title, "", false)
    }

    /// The themed page the reader serves for a 502/503/504 (``50x.html``).
    ///
    /// The reader proxies ``/api/`` to the backend, and an ingestion runs to
    /// completion inside the one request that started it: the backend replies
    /// only once the item is published. A gateway error therefore usually does
    /// *not* mean the upload was lost — it means the proxy stopped waiting,
    /// and the item may well have been published anyway. Saying so beats
    /// leaving the user to guess whether to upload again.
    ///
    /// It is generated into the book rather than shipped inside the reader
    /// image so that it carries the configured site title and the real
    /// stylesheet like every other page. Before the first build there is none
    /// and nginx falls back to its own error page.
    pub fn render_gateway_error(&self, site_title: &str) -> String {
        let body = "<h1>Request did not finish</h1>\n\
                    <p>The reader stopped waiting for an answer before the \
                    backend gave one.</p>\n\
                    <p>An upload or ingestion may still be running, or may have \
                    finished after the page gave up. Refresh the management page \
                    in a little while: if the item is listed, it was published.</p>\n\
                    <p><a href=\"manage.html\">Back to Manage</a></p>";
        self.render_page("Request did not finish", body, site_title, "", false)
    }

    /// The warning beside the upload form, or `None` when nothing makes the
    /// ingestion slow.
    ///
    /// It names the switched-on passes that call the model rather than
    /// gesturing at "the AI features": three LLM calls is what turns a few
    /// seconds into several minutes, and the operator deserves to know which
    /// of their own switches are responsible before pressing the button. A
    /// pass that makes no model call (the summary of changes merely compares
    /// two texts) is left out, so it is never blamed for a delay it cannot
    /// cause. Nothing is said when no such pass is on, because then the
    /// upload is no slower than it ever was, and a warning that is always
    /// there is a warning that is ignored.
    fn render_upload_warning(&self) -> Option<String> {
        let panel = self.ai.as_ref()?;
        if !panel.configured || !panel.reachable {
            return None;
        }
        let names: Vec<&str> = panel
            .passes
            .iter()
            .filter(|state| state.enabled && state.pass.calls_model())
            .map(|state| state.pass.label())
            .collect();
        if names.is_empty() {
            return None;
        }
        Some(format!(
            "<p><strong>Publishing this can take several minutes.</strong> \
             {} {} switched on. You will get a status page you can leave and \
             come back to while it runs.</p>",
            enumerated_list(&names),
            if names.len() == 1 { "is" } else { "are" },
        ))
    }

    /// The AI subheading inside the paper-upload group, or `None` when there is
    /// nothing to say.
    ///
    /// It is a subheading rather than a group of its own because every pass acts
    /// on the paper pipeline. Tickboxes are offered only while the configured
    /// model is answering. A switch that cannot do anything is worse than no
    /// switch, and an instance with no model configured has no AI features to
    /// show at all. When a model *is* configured but not answering the
    /// subheading explains instead: that failure is otherwise invisible, because
    /// every LLM error is fail-soft and the paper still publishes — just without
    /// a summary.
    fn render_ai_section(&self) -> Option<String> {
        let panel = self.ai.as_ref()?;
        if !panel.configured {
            return None;
        }
        let mut out = vec!["<h3>AI features</h3>".to_string()];
        if !panel.reachable {
            // One line, and no model name: what a reader needs is that the
            // model is not answering, not which endpoint that was. The page is
            // built rather than live, so this line can outlive the outage it
            // describes; the re-check form is what brings it back in line.
            out.push("<p><em>The configured model is not reachable.</em></p>".to_string());
            out.push(Self::recheck_form());
            return Some(out.join("\n"));
        }
        out.push("<form method=\"post\" action=\"/api/system/ai\">".to_string());
        for state in &panel.passes {
            let key = state.pass.as_str();
            let checked = if state.enabled { " checked" } else { "" };
            // The hidden field precedes the tickbox so that leaving a box
            // unticked still posts: browsers omit unchecked checkboxes, and the
            // handler reads the last value sent for a key.
            out.push(format!(
                "<p><input type=\"hidden\" name=\"{key}\" value=\"off\">\n\
                 <label><input type=\"checkbox\" name=\"{key}\" value=\"on\"{checked}> \
                 {}</label>{}<br><small>{}</small></p>",
                html_escape(state.pass.label()),
                if state.chosen {
                    String::new()
                } else {
                    " <small>(environment default)</small>".to_string()
                },
                html_escape(state.pass.help()),
            ));
        }
        out.push("<p><input type=\"submit\" value=\"Save AI settings\"></p>".to_string());
        out.push("</form>".to_string());
        Some(out.join("\n"))
    }

    /// The form behind the re-check button.
    ///
    /// It posts no settings: the endpoint it targets only measures the
    /// configured endpoint again and rebuilds, which is what a reader wants
    /// when the line above has gone stale. A form rather than a link because
    /// measuring and rebuilding the book is not something to hang on a GET.
    fn recheck_form() -> String {
        "<form method=\"post\" action=\"/api/system/ai/recheck\">\n\
         <input type=\"submit\" value=\"Re-check\">\n\
         </form>"
            .to_string()
    }

    fn copy_theme(&self, theme_dir: &Path, book_dir: &Path) -> Result<(), GenerationError> {
        let style = theme_dir.join(STYLE_NAME);
        if !style.is_file() {
            return Err(GenerationError::Missing(style.display().to_string()));
        }
        let out_theme = book_dir.join("theme");
        fs::create_dir_all(&out_theme)?;
        fs::copy(&style, out_theme.join(STYLE_NAME))?;
        let fonts = theme_dir.join(FONT_DIR_NAME);
        if fonts.is_dir() {
            let out_fonts = out_theme.join(FONT_DIR_NAME);
            fs::create_dir_all(&out_fonts)?;
            let mut names: Vec<String> = fs::read_dir(&fonts)?
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().is_file())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            for name in names {
                fs::copy(fonts.join(&name), out_fonts.join(&name))?;
            }
        }
        Ok(())
    }
}

/// One rename + delete form pair for a ``papers/`` / ``documents/`` /
/// ``web/`` entry.
///
/// The slug is the file stem (``papers/x.md`` -> ``x``); the endpoints keep
/// the slug in the path, which a static form action can express without
/// JavaScript. ``kind`` maps to the API's path segment (``paper`` ->
/// ``/api/papers``, ``document`` -> ``/api/documents``, ``web`` ->
/// ``/api/web``).
fn manage_item(entry: &TocEntry, kind: &str) -> String {
    let slug = file_stem(&entry.target);
    let segment = API_PATHS
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, v)| *v)
        .unwrap_or("papers");
    let base = format!("/api/{segment}/{}", html_escape(&slug));
    let label = html_escape(&entry.label);
    format!(
        "\n<div class=\"manage-item\">\n<p>{label}</p>\n<form method=\"post\" action=\"{base}/rename\">\n  <input type=\"text\" name=\"title\" value=\"{label}\" required>\n  <input type=\"submit\" value=\"Rename\">\n</form>\n<form method=\"post\" action=\"{base}/delete\">\n  <input type=\"checkbox\" name=\"confirm\" required title=\"Check to confirm deletion\">\n  <input type=\"submit\" value=\"Delete\">\n</form>\n</div>"
    )
}

/// ``papers/x.md`` -> ``papers/x.html``.
fn html_name(target: &str) -> String {
    format!("{}.html", &target[..target.len() - ".md".len()])
}

/// Relative path from a page at ``target`` back to the book root.
fn rel_prefix(target: &str) -> String {
    "../".repeat(target.matches('/').count())
}

/// ``papers/x.md`` -> ``x`` (the file stem, Python ``Path.stem``).
fn file_stem(target: &str) -> String {
    let name = target.rsplit('/').next().unwrap_or(target);
    match name.rfind('.') {
        Some(idx) if idx > 0 => name[..idx].to_string(),
        _ => name.to_string(),
    }
}

/// Join names for prose: `A`, `A and B`, `A, B and C`.
///
/// The upload warning names the passes that are switched on, and "Summarize
/// papers, Clean up extracted Markdown and Repair weak metadata" reads better
/// than a bare comma-separated run once there are three of them.
fn enumerated_list(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [only] => (*only).to_string(),
        [head, tail @ .., last] => {
            if tail.is_empty() {
                format!("{head} and {last}")
            } else {
                format!("{}, {} and {}", head, tail.join(", "), last)
            }
        }
    }
}

/// Python's ``html.escape(value)`` (quote=True default): escape the five
/// markup-significant characters.
///
/// Crate-visible because the API's error pages ([`crate::api`]) render user
/// and database derived text through the same escaping.
pub(crate) fn html_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

fn heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(#{1,6})\s+(.+?)\s*$").unwrap())
}

fn summary_heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^#\s+Summary\s*$").unwrap())
}

fn entry_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*[-*]\s+\[([^\]]+)\]\(([^)\s]+)\)").unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::ai::{AiPanel, AiPassState};
    use paperflow_core::models::AiPass;

    /// A panel with every pass on, for the rendering tests.
    fn ai_panel(configured: bool, reachable: bool) -> AiPanel {
        AiPanel {
            configured,
            reachable,
            model: "test-model".to_string(),
            passes: AiPass::ALL
                .into_iter()
                .map(|pass| AiPassState {
                    pass,
                    enabled: true,
                    chosen: false,
                })
                .collect(),
        }
    }

    #[test]
    fn manage_offers_a_switch_per_pass_while_the_model_answers() {
        let html = SiteGenerator::new()
            .with_ai(ai_panel(true, true))
            .render_manage(&[], "Test");
        assert!(html.contains("<h3>AI features</h3>"));
        assert!(html.contains("action=\"/api/system/ai\""));
        for pass in AiPass::ALL {
            let key = pass.as_str();
            // The hidden field must precede the tickbox: a browser omits an
            // unchecked checkbox, so the hidden "off" is what makes unticking
            // post at all.
            let hidden = format!("<input type=\"hidden\" name=\"{key}\" value=\"off\">");
            let box_ = format!(
                "<input type=\"checkbox\" name=\"{key}\" value=\"on\" checked> {}",
                pass.label()
            );
            assert!(html.contains(&hidden), "missing hidden field for {key}");
            assert!(html.contains(&box_), "missing tickbox for {key}");
            assert!(
                html.find(&hidden).unwrap() < html.find(&box_).unwrap(),
                "the hidden field must come first for {key}"
            );
            assert!(
                html.contains(&html_escape(pass.help())),
                "missing help for {key}"
            );
        }
        // Nothing chosen yet, so every switch reports the environment default.
        assert_eq!(html.matches("(environment default)").count(), 4);
    }

    #[test]
    fn manage_explains_rather_than_offering_switches_that_do_nothing() {
        let html = SiteGenerator::new()
            .with_ai(ai_panel(true, false))
            .render_manage(&[], "Test");
        assert!(html.contains("<h3>AI features</h3>"));
        // One line, italic, and nothing else: a reader needs to know the model
        // is not answering, not which endpoint that was or what happens next.
        assert!(
            html.contains("<p><em>The configured model is not reachable.</em></p>"),
            "{html}"
        );
        assert!(
            !html.contains("test-model"),
            "the model name is not needed: {html}"
        );
        // No switches: there is nothing to switch.
        assert!(!html.contains("Save AI settings"));
        assert!(!html.contains("type=\"checkbox\""));
        // But there is a way to measure again, because this page is built
        // rather than live and the line above can outlive the outage.
        assert!(html.contains("/api/system/ai/recheck"), "{html}");
    }

    #[test]
    fn manage_has_no_ai_section_without_a_configured_model() {
        assert!(!SiteGenerator::new()
            .render_manage(&[], "Test")
            .contains("AI features"));
        assert!(!SiteGenerator::new()
            .with_ai(ai_panel(false, false))
            .render_manage(&[], "Test")
            .contains("AI features"));
    }

    #[test]
    fn manage_marks_a_pass_the_operator_chosen() {
        let mut panel = ai_panel(true, true);
        panel.passes[0].chosen = true;
        let html = SiteGenerator::new()
            .with_ai(panel)
            .render_manage(&[], "Test");
        // One chosen, three still on their environment default.
        assert_eq!(html.matches("(environment default)").count(), 3);
    }

    #[test]
    fn manage_never_renders_the_model_name() {
        // The name is not needed on the page, so there is nothing to escape:
        // neither the reachable nor the unreachable state renders it, whatever
        // it contains. `GET /api/system/ai` still reports it, as JSON.
        for reachable in [false, true] {
            let mut panel = ai_panel(true, reachable);
            panel.model = "<script>alert(1)</script>".to_string();
            let html = SiteGenerator::new()
                .with_ai(panel)
                .render_manage(&[], "Test");
            assert!(!html.contains("<script>"), "{html}");
            assert!(!html.contains("alert(1)"), "{html}");
        }
    }

    #[test]
    fn the_upload_warning_names_the_passes_that_are_on() {
        let html = SiteGenerator::new()
            .with_ai(ai_panel(true, true))
            .render_manage(&[], "Test");
        // The test panel switches all four on, but the warning names only the
        // three that call the model: the summary of changes costs no call.
        let at = html
            .find("Publishing this can take several minutes.")
            .expect("the warning");
        let warning = &html[at..html[at..].find("</p>").unwrap() + at];
        for label in [
            "Summarize papers",
            "Clean up extracted Markdown",
            "Repair weak metadata",
        ] {
            assert!(warning.contains(label), "missing {label} in {warning}");
        }
        assert!(
            !warning.contains("Show summary of changes"),
            "a pass that calls no model must not be blamed for the delay: {warning}"
        );
    }

    #[test]
    fn the_upload_warning_is_silent_when_no_pass_can_run() {
        // Every pass on, but the endpoint is not answering: nothing is slow.
        let unreachable = SiteGenerator::new()
            .with_ai(ai_panel(true, false))
            .render_manage(&[], "Test");
        assert!(!unreachable.contains("several minutes"), "{unreachable}");

        // Configured and answering, but every pass switched off.
        let mut panel = ai_panel(true, true);
        for state in &mut panel.passes {
            state.enabled = false;
        }
        let none_on = SiteGenerator::new()
            .with_ai(panel)
            .render_manage(&[], "Test");
        assert!(!none_on.contains("several minutes"), "{none_on}");

        // Only the summary switch on: it compares two texts and calls no
        // model, so publishing is no slower than it ever was.
        let mut only_summary = ai_panel(true, true);
        for state in &mut only_summary.passes {
            state.enabled = false;
        }
        only_summary
            .passes
            .iter_mut()
            .find(|state| state.pass == AiPass::CleanupSummary)
            .expect("the summary pass")
            .enabled = true;
        let only_summary = SiteGenerator::new()
            .with_ai(only_summary)
            .render_manage(&[], "Test");
        assert!(!only_summary.contains("several minutes"), "{only_summary}");

        // No AI at all.
        let plain = SiteGenerator::new().render_manage(&[], "Test");
        assert!(!plain.contains("several minutes"), "{plain}");
    }

    #[test]
    fn the_upload_warning_sits_with_the_form_it_warns_about() {
        let html = SiteGenerator::new()
            .with_ai(ai_panel(true, true))
            .render_manage(&[], "Test");
        let at = |needle: &str| {
            html.find(needle)
                .unwrap_or_else(|| panic!("missing {needle}"))
        };
        let form = at("action=\"/api/papers/upload\"");
        let warning = at("Publishing this can take several minutes.");
        let switches = at("<h3>AI features</h3>");
        assert!(form < warning, "the warning follows the form");
        assert!(warning < switches, "and precedes the switches it explains");
    }

    #[test]
    fn enumerated_list_reads_as_prose() {
        assert_eq!(enumerated_list(&[]), "");
        assert_eq!(enumerated_list(&["A"]), "A");
        assert_eq!(enumerated_list(&["A", "B"]), "A and B");
        assert_eq!(enumerated_list(&["A", "B", "C"]), "A, B and C");
    }

    #[test]
    fn manage_nests_the_ai_switches_inside_the_paper_upload_group() {
        let html = SiteGenerator::new()
            .with_ai(ai_panel(true, true))
            .render_manage(&[], "Test");
        let at = |needle: &str| {
            html.find(needle)
                .unwrap_or_else(|| panic!("missing {needle}"))
        };
        let paper = at("<h2>Upload a PDF paper</h2>");
        let ai = at("<h3>AI features</h3>");
        // A subheading, so the group must close after the switches and before
        // the next one opens.
        let paper_close = paper
            + html[paper..]
                .find("</section>")
                .unwrap_or_else(|| panic!("the paper group never closes"));
        assert!(paper < ai, "the switches follow the paper upload");
        assert!(ai < paper_close, "the switches sit inside the paper group");
        assert!(paper_close < at("<h2>Upload a document</h2>"));
    }

    #[test]
    fn gateway_error_page_explains_that_the_item_may_have_been_published() {
        let html = SiteGenerator::new().render_gateway_error("Test");
        // The page is served by nginx for a 502/503/504, so it must stand on
        // its own: themed, linked back to the management page, and honest that
        // a timed-out upload is not necessarily a lost one.
        assert!(html.contains("<h1>Request did not finish</h1>"));
        assert!(html.contains("may still be running"));
        assert!(html.contains("<a href=\"manage.html\">Back to Manage</a>"));
        assert!(html.contains("theme/style.css"));
        assert!(html.contains("Test"), "the site title is carried through");
        assert!(!html.contains("<script"));
    }

    #[test]
    fn html_escape_matches_python() {
        assert_eq!(
            html_escape("<a href=\"x\">A & B's</a>"),
            "&lt;a href=&quot;x&quot;&gt;A &amp; B&#x27;s&lt;/a&gt;"
        );
    }

    #[test]
    fn html_name_and_rel_prefix() {
        assert_eq!(html_name("papers/x.md"), "papers/x.html");
        assert_eq!(html_name("index.md"), "index.html");
        assert_eq!(rel_prefix("papers/x.md"), "../");
        assert_eq!(rel_prefix("index.md"), "");
        assert_eq!(rel_prefix("a/b/c.md"), "../../");
    }

    #[test]
    fn file_stem_matches_path_stem() {
        assert_eq!(file_stem("papers/x.md"), "x");
        assert_eq!(file_stem("web/a-b.md"), "a-b");
        assert_eq!(file_stem("noext"), "noext");
    }

    #[test]
    fn parse_summary_sections_and_preamble() {
        let dir = tempfile::tempdir().unwrap();
        let summary = dir.path().join("SUMMARY.md");
        fs::write(
            &summary,
            "# Summary\n\n- [Introduction](index.md)\n\n# Papers\n\n- [Paper One](papers/one.md)\n- [Ext](https://x.example/y)\n",
        )
        .unwrap();
        let sections = SiteGenerator::new().parse_summary(&summary).unwrap();
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].title, None);
        assert_eq!(
            sections[0].entries,
            vec![TocEntry {
                label: "Introduction".into(),
                target: "index.md".into(),
            }]
        );
        assert_eq!(sections[1].title.as_deref(), Some("Papers"));
        assert_eq!(sections[1].entries.len(), 1); // external link skipped
        assert_eq!(sections[1].entries[0].label, "Paper One");
    }

    #[test]
    fn render_page_template_bytes() {
        let html =
            SiteGenerator::new().render_page("Intro", "<p>Hi</p>\n", "Paperflow", "../", false);
        assert!(html.starts_with("<!doctype html>\n<html lang=\"en\">\n"));
        assert!(html.contains("<title>Intro — Paperflow</title>"));
        assert!(html.contains("<link rel=\"stylesheet\" href=\"../theme/style.css\">"));
        assert!(html.contains("<a class=\"contents-link\" href=\"../toc.html\">Hub</a> · Intro"));
        assert!(html.contains("<article>\n<p>Hi</p>\n</article>"));
        assert!(html.ends_with("</body>\n</html>\n"));
    }

    #[test]
    fn markdown_renders_tables() {
        let gen = SiteGenerator::new();
        let html = comrak::markdown_to_html("| A | B |\n| --- | --- |\n| 1 | 2 |\n", &gen.options);
        assert!(html.contains("<table>"), "got: {html}");
        assert!(html.contains("<td>1</td>"));
    }

    #[test]
    fn the_cleanup_disclosure_link_resolves_in_the_rendered_page() {
        // The disclaimer links to the summary at the end of the page, and the
        // summary's heading is raw HTML: comrak derives no ids from headings,
        // so this is what proves the anchor reaches the page and the link
        // resolves against it rather than rotting into a dead "#".
        let gen = SiteGenerator::new();
        let summary = crate::md_clean::cleanup_summary("a\nfurniture\n", "a\n")
            .expect("the pass removed furniture");
        let markdown = format!(
            "## Full Text\n\n{}\n\nBody text.\n\n{}\n",
            crate::md_clean::cleanup_disclaimer(true),
            summary
        );
        let html = comrak::markdown_to_html(&markdown, &gen.options);
        assert!(
            html.contains(&format!("href=\"#{}\"", crate::md_clean::NOTICE_ID)),
            "no link in: {html}"
        );
        assert!(
            html.contains(&format!("id=\"{}\"", crate::md_clean::NOTICE_ID)),
            "no anchor target in: {html}"
        );
        // The heading text is the link's destination, not an omission comment.
        assert!(html.contains(">Summary of changes</h3>"), "got: {html}");
    }

    #[test]
    fn the_summary_renders_as_a_diff() {
        // The notice is a diff whose lines are verbatim extracted text, so a
        // removed line carrying a tag or a pipe of its own has to arrive as
        // text rather than as markup the renderer would act on.
        let gen = SiteGenerator::new();
        let original = "# Running header\n7\na <b> c | d\nBody kept\n";
        let summary = crate::md_clean::cleanup_summary(original, "Body kept\n")
            .expect("the pass removed furniture");
        let html = comrak::markdown_to_html(&summary, &gen.options);
        assert!(
            html.contains("class=\"diff\""),
            "the notice must be a diff: {html}"
        );
        // Every removed line reached the page, pipe and all.
        assert!(html.contains("# Running header"), "got: {html}");
        assert!(html.contains("a &lt;b&gt; c | d"), "got: {html}");
        // The angle bracket was escaped rather than read as a tag.
        assert!(!html.contains("<b>"), "got: {html}");
        // The marker is plain text, so the shape survives an engine that never
        // applies the stylesheet.
        assert!(html.contains("- # Running header"), "got: {html}");
        // The hunk heading and the direction headings are raw HTML inside the
        // diff block, and must reach the page as-is like its divs and spans.
        assert!(html.contains("<h4>Hunk 1</h4>"), "got: {html}");
        assert!(html.contains("<h5>Removed</h5>"), "got: {html}");
    }
}
