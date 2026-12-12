//! PDF text, metadata and Markdown extraction using Pdfium (`pdfium-render`).
//!
//! Port of `backend/pdf_extract.py`. All access happens on the in-memory PDF
//! byte stream, so the PDF is never written to disk.
//!
//! The metadata heuristics (title, authors, year, venue, DOI) are a
//! one-to-one port of the Python ones — they are pure text processing and
//! behave identically. The Markdown body is assembled from Pdfium's page
//! objects (text runs with font size and position) instead of pymupdf4llm:
//! headings are detected from the font-size distribution, bullets from
//! leading bullet glyphs, and blocks are separated by vertical gaps.
//! Inline styling and table layout analysis are **not** reproduced (the
//! pymupdf4llm goldens carry `_emphasis_` and pipe tables; this assembler
//! degrades those to plain text lines). Every failure mode degrades to the
//! plain text layer, never to an empty or broken book page.

use std::collections::HashMap;
use std::sync::OnceLock;

use paperflow_core::models::PaperMetadata;
use pdfium_render::prelude::*;
use regex::Regex;
use thiserror::Error;

use paperflow_core::text::head as head_chars;
pub use paperflow_core::text::slugify;

#[derive(Debug, Error)]
pub enum PdfError {
    #[error("could not set up Pdfium: {0}")]
    Setup(String),
    #[error("could not read PDF: {0}")]
    Pdf(#[from] PdfiumError),
}

/// Collapse all whitespace runs into single spaces (Python `_clean`).
pub fn clean(value: &str) -> String {
    ws_re().replace_all(value, " ").trim().to_string()
}

// --- low-level extraction ----------------------------------------------------

fn open(bytes: &[u8]) -> Result<PdfDocument<'_>, PdfError> {
    let pdfium = crate::pdfium::pdfium().map_err(|e| PdfError::Setup(e.to_string()))?;
    Ok(pdfium.load_pdf_from_byte_slice(bytes, None)?)
}

/// A loaded PDF: all extraction entry points run against one open document.
///
/// The Python implementation re-opened the PDF for every call; Pdfium
/// proved unstable when a *large* document is opened repeatedly inside one
/// process (heap-dependent crashes in the FFI layer), so the pipeline opens
/// once and derives text, Markdown and metadata from the same handle.
pub struct PdfDoc<'a> {
    doc: PdfDocument<'a>,
}

impl<'a> PdfDoc<'a> {
    /// Load a PDF from an in-memory byte stream (never touches disk).
    pub fn open(bytes: &'a [u8]) -> Result<Self, PdfError> {
        Ok(Self { doc: open(bytes)? })
    }

    /// Plain text of one page (`""` when nothing comes back as text).
    fn page_text(&self, page: &PdfPage<'_>) -> String {
        page_text_of(page)
    }

    /// Extract the full text of the PDF, joining pages with blank lines.
    pub fn extract_text(&self) -> String {
        let mut pages: Vec<String> = Vec::new();
        for index in 0..self.doc.pages().len() {
            // A single bad page must not kill the job.
            match self.doc.pages().get(index) {
                Ok(page) => pages.push(self.page_text(&page)),
                Err(_) => pages.push(String::new()),
            }
        }
        pages.join("\n\n")
    }

    /// Text of the first PDF page (`""` for empty or unreadable PDFs).
    pub fn first_page_text(&self) -> String {
        if self.doc.pages().is_empty() {
            return String::new();
        }
        match self.doc.pages().get(0) {
            Ok(page) => self.page_text(&page),
            Err(_) => String::new(),
        }
    }

    /// Markdown body of the PDF, assembled from Pdfium page objects.
    ///
    /// If the assembly fails, the plain text layer is returned instead, so a
    /// hard-to-parse document still produces a readable book page.
    pub fn extract_markdown(&self) -> Result<String, PdfError> {
        match assemble_markdown(&self.doc) {
            Ok(markdown) => Ok(markdown),
            Err(_) => Ok(self.extract_text()),
        }
    }

    /// Best-effort metadata extraction from the PDF itself.
    pub fn extract_metadata(&self) -> Result<PaperMetadata, PdfError> {
        let first_page = self.first_page_text();
        let all_text = self.extract_text();
        self.extract_metadata_from(&first_page, &all_text)
    }

    /// The PDF info-dictionary fields the metadata-repair prompt reads
    /// (cleaned, non-empty), keyed the way Python's `doc.metadata` names them.
    pub fn raw_info(&self) -> std::collections::BTreeMap<String, String> {
        raw_metadata(&self.doc).into_iter().collect()
    }

    fn extract_metadata_from(
        &self,
        first_page: &str,
        all_text: &str,
    ) -> Result<PaperMetadata, PdfError> {
        extract_metadata_impl(&self.doc, first_page, all_text)
    }
}

/// Extract the full text of a PDF, joining pages with blank lines.
///
/// Convenience wrapper: opens the PDF, extracts, drops it. The pipeline
/// uses [`PdfDoc`] to avoid re-opening large documents repeatedly.
pub fn extract_text(bytes: &[u8]) -> Result<String, PdfError> {
    Ok(PdfDoc::open(bytes)?.extract_text())
}

/// Text of the first PDF page (`""` for empty or unreadable PDFs).
pub fn first_page_text(bytes: &[u8]) -> Result<String, PdfError> {
    Ok(PdfDoc::open(bytes)?.first_page_text())
}

/// Markdown body of the PDF, assembled from Pdfium page objects.
pub fn extract_markdown(bytes: &[u8]) -> Result<String, PdfError> {
    PdfDoc::open(bytes)?.extract_markdown()
}

// --- Markdown body -----------------------------------------------------------

/// Plain text of one page (`""` when nothing comes back as text).
fn page_text_of(page: &PdfPage<'_>) -> String {
    match page.text() {
        Ok(text) => text.all(),
        Err(_) => String::new(),
    }
}

/// One extracted text run with its page geometry (y grows upward, PDF space).
struct TextRun {
    text: String,
    size: f32,
    top: f32,
    bottom: f32,
    left: f32,
    right: f32,
}

/// A visual line: runs merged left-to-right.
struct Line {
    runs: Vec<TextRun>,
    text: String,
    size: f32,
    top: f32,
    bottom: f32,
}

/// Markdown body of the PDF, assembled from Pdfium page objects.
fn assemble_markdown(doc: &PdfDocument<'_>) -> Result<String, PdfError> {
    let page_count = doc.pages().len();

    // Pass 1: collect every visual line with its font size.
    let mut page_lines: Vec<Vec<Line>> = Vec::with_capacity(page_count as usize);
    let mut size_weights: HashMap<i32, usize> = HashMap::new();
    for index in 0..page_count {
        // NOTE: no `page.flatten()` here. Pdfium's built-in flatten
        // (FPDF_FlattenPage) segfaults on real-world documents (Springer
        // chapters, large books), and pdfium-render 0.9.7's safer custom
        // flatten does not compile (crate bug: `self.handle()`). Text inside
        // Form XObjects is still found by the plain-text layer; the object
        // assembler only sees top-level content, which is the common case.
        let page = doc.pages().get(index)?;
        let mut runs: Vec<TextRun> = Vec::new();
        for object in page.objects().iter() {
            let Some(text_object) = object.as_text_object() else {
                continue;
            };
            let text = text_object.text();
            if text.trim().is_empty() {
                continue;
            }
            let Ok(rect) = object.bounds().map(|quad| quad.to_rect()) else {
                continue;
            };
            runs.push(TextRun {
                text,
                size: text_object.scaled_font_size().value,
                top: rect.top().value,
                bottom: rect.bottom().value,
                left: rect.left().value,
                right: rect.right().value,
            });
        }
        let mut lines = group_lines(&mut runs);

        // Sanity-check the object-derived lines against the plain text
        // layer; real-world PDFs defeat the object assembler in two ways:
        // Type3/form fonts emit one text object per glyph (degenerate
        // one-character lines) and publishers nest the body in Form
        // XObjects (objects see only running heads while `page.text()`
        // still walks the XObjects). When the plain text layer carries
        // clearly more (or better-shaped) content, use it for the page.
        let plain = page_text_of(&page);
        let obj_chars: usize = lines.iter().map(|l| l.text.chars().count()).sum();
        let plain_chars = plain.chars().count();
        let avg_line = if lines.is_empty() {
            0.0
        } else {
            obj_chars as f32 / lines.len() as f32
        };
        let degenerate = lines.is_empty()
            || (plain_chars > 20
                && (avg_line < 5.0 || plain_chars as f32 > obj_chars as f32 * 1.5 + 100.0));
        if degenerate {
            // Keep the plain text layer's paragraph structure: a line
            // following a blank source line gets a huge vertical gap so the
            // renderer emits a blank line there, while wrapped lines within
            // a paragraph stay glued.
            lines.clear();
            let mut prev_blank = true;
            for l in plain.lines() {
                if l.trim().is_empty() {
                    prev_blank = true;
                    continue;
                }
                let top = if prev_blank { -10_000.0 } else { 0.0 };
                lines.push(Line {
                    runs: Vec::new(),
                    text: clean(l),
                    size: 0.0,
                    top,
                    bottom: top,
                });
                prev_blank = false;
            }
        }

        for line in &lines {
            if line.size > 0.0 {
                let bucket = (line.size * 2.0).round() as i32; // 0.5pt buckets
                *size_weights.entry(bucket).or_insert(0) += line.text.chars().count();
            }
        }
        page_lines.push(lines);
    }

    // The body font size is the most character-weighted bucket.
    let body_size = size_weights
        .into_iter()
        .max_by_key(|(_, weight)| *weight)
        .map(|(bucket, _)| bucket as f32 / 2.0)
        .filter(|size| *size > 0.0)
        .unwrap_or(10.0);

    // Pass 2: render lines to Markdown.
    let mut out = String::new();
    for (page_index, lines) in page_lines.into_iter().enumerate() {
        if page_index > 0 {
            out.push('\n');
        }
        let mut previous: Option<&Line> = None;
        for line in &lines {
            let trimmed = line.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(prev) = previous {
                // A vertical gap well beyond one body line separates blocks.
                let gap = prev.bottom - line.top;
                if gap > 0.9 * body_size {
                    out.push('\n');
                }
            }
            out.push_str(&render_line(trimmed, line.size, body_size));
            out.push('\n');
            previous = Some(line);
        }
    }
    // Collapse 3+ newlines like the Python document builders do.
    let collapsed = multi_nl_re().replace_all(&out, "\n\n");
    Ok(collapsed.trim().to_string() + "\n")
}

/// Merge text runs into visual lines (same vertical band), each line sorted
/// left-to-right with gap-sensitive joining.
fn group_lines(runs: &mut Vec<TextRun>) -> Vec<Line> {
    // Visual reading order: top of the page first (PDF y grows upward).
    runs.sort_by(|a, b| {
        b.top
            .partial_cmp(&a.top)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                a.left
                    .partial_cmp(&b.left)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });

    let mut lines: Vec<Line> = Vec::new();
    for run in runs.drain(..) {
        let run_center = (run.top + run.bottom) / 2.0;
        let run_height = (run.top - run.bottom).max(1.0);
        // Attach to the last line when the vertical bands overlap enough.
        let host = lines.last_mut().filter(|line| {
            let line_center = (line.top + line.bottom) / 2.0;
            let tolerance = 0.6 * line.size.max(run_height);
            (run_center - line_center).abs() <= tolerance
        });
        match host {
            Some(line) => {
                line.top = line.top.max(run.top);
                line.bottom = line.bottom.min(run.bottom);
                line.size = line.size.max(run.size);
                line.runs.push(run);
            }
            None => lines.push(Line {
                runs: vec![run],
                text: String::new(),
                size: 0.0,
                top: 0.0,
                bottom: 0.0,
            }),
        }
    }

    // Finalize each line: order its runs left-to-right and join them,
    // inserting a space only when the horizontal gap asks for one.
    for line in &mut lines {
        let first = line.runs.first().expect("line has runs");
        line.size = line
            .runs
            .iter()
            .map(|run| run.size)
            .max_by(|a, b| a.total_cmp(b))
            .unwrap_or(first.size);
        line.top = line
            .runs
            .iter()
            .map(|run| run.top)
            .fold(f32::NEG_INFINITY, f32::max);
        line.bottom = line
            .runs
            .iter()
            .map(|run| run.bottom)
            .fold(f32::INFINITY, f32::min);
        line.runs.sort_by(|a, b| {
            a.left
                .partial_cmp(&b.left)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut text = String::new();
        let mut prev_right: Option<f32> = None;
        for run in &line.runs {
            if let Some(right) = prev_right {
                let gap = run.left - right;
                if gap > 0.25 * run.size && !text.ends_with(' ') && !run.text.starts_with(' ') {
                    text.push(' ');
                }
            }
            text.push_str(run.text.trim());
            prev_right = Some(run.right);
        }
        line.text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    lines
}

/// Render one visual line: heading marker, bullet marker, or plain text.
fn render_line(text: &str, size: f32, body_size: f32) -> String {
    let ratio = size / body_size;
    let trimmed = text.trim();

    // Bullet glyphs become Markdown list markers.
    const BULLETS: &[char] = &[
        '\u{2022}', '\u{2023}', '\u{25e6}', '\u{25aa}', '\u{2219}', '\u{00b7}', '\u{2043}',
    ];
    if BULLETS.contains(&trimmed.chars().next().unwrap_or('\0')) {
        let rest = trimmed
            .chars()
            .skip(1)
            .collect::<String>()
            .trim()
            .to_string();
        if !rest.is_empty() {
            return format!("- {rest}");
        }
    }

    if ratio >= 1.75 {
        format!("# {trimmed}")
    } else if ratio >= 1.4 {
        format!("## {trimmed}")
    } else if ratio >= 1.18 {
        format!("### {trimmed}")
    } else {
        trimmed.to_string()
    }
}

// --- metadata heuristics -----------------------------------------------------

fn doi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"10\.\d{4,9}/[^\s"'\)\]\}<,;]+"#).unwrap())
}

fn year_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(19\d{2}|20\d{2})\b").unwrap())
}

fn arxiv_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"arXiv:\s*(\d{4}\.\d{4,5})").unwrap())
}

fn venue_patterns() -> &'static [Regex] {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    RES.get_or_init(|| {
        [
            r"Proceedings of (?:the )?[A-Z0-9][^,\n]{5,80}",
            r"In Proceedings[^,\n]{5,80}",
            r"Journal of [A-Z][^,\n]{5,80}",
        ]
        .iter()
        .map(|p| Regex::new(p).unwrap())
        .collect()
    })
}

/// "Journal Name 133 (2021) 106512" lines (Elsevier/Springer galley headers).
fn journal_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^([A-Z][A-Za-z0-9&',\u{2019} \-]{3,70}?)[,\s]+(\d{1,4})\s*\(((?:19|20)\d{2})\)\s*\S+",
        )
        .unwrap()
    })
}

/// Conference-acronym footers such as "ICSE '18".
fn conf_acr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b([A-Z]{2,12})\s+['\u{2018}\u{2019}]\s?\d{2}\b").unwrap())
}

/// One comma-separated name on a first-page author line (accented Latin).
fn name_part_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Z\u{00C0}-\u{00DE}][A-Za-z\u{00C0}-\u{00FF}\-'. ]{2,40}$").unwrap()
    })
}

fn ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn multi_nl_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n{3,}").unwrap())
}

fn footnote_markers_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\u{2217}\u{2020}\u{2021}\u{00A7}\u{00B6}#*]+").unwrap())
}

fn orcid_badge_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\([A-Za-z]\)").unwrap())
}

fn leading_superscripts_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9,.\s]+").unwrap())
}

fn glued_superscript_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"([A-Za-z\u{00C0}-\u{00FF}])\d{1,2}\b").unwrap())
}

fn and_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^and\s+").unwrap())
}

fn and_split_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\s+and\s+").unwrap())
}

fn and_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\band\b").unwrap())
}

fn parenthetical_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\([^()]*\)").unwrap())
}

fn author_split_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[;,]").unwrap())
}

fn bare_year_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(19\d{2}|20\d{2})").unwrap())
}

/// Words that occur in affiliation lines; a candidate name carrying one of
/// these is an affiliation fragment, not a person.
fn affil_stop() -> &'static HashMap<&'static str, ()> {
    static MAP: OnceLock<HashMap<&'static str, ()>> = OnceLock::new();
    MAP.get_or_init(|| {
        [
            "university",
            "universidad",
            "universite",
            "institute",
            "instituto",
            "institutt",
            "technology",
            "technologies",
            "technion",
            "school",
            "college",
            "faculty",
            "faculdade",
            "department",
            "dept",
            "and",
            "of",
            "in",
            "centre",
            "center",
            "corresponding",
            "correspondence",
            "laboratory",
            "lab",
            "politecnico",
            "united",
            "states",
            "kingdom",
            "national",
            "technical",
            "institutes",
            "italy",
            "israel",
            "portugal",
            "brazil",
            "china",
            "india",
            "japan",
            "spain",
            "france",
            "germany",
            "netherlands",
            "sweden",
            "norway",
            "denmark",
            "switzerland",
            "australia",
            "canada",
            "singapore",
            "milan",
            "milano",
            "haifa",
            "lisbon",
            "lisboa",
            "beijing",
            "shanghai",
            "tokyo",
            "seoul",
            "sydney",
            "melbourne",
            "toronto",
            "vancouver",
            "berlin",
            "paris",
            "madrid",
            "amsterdam",
            "stockholm",
            "oslo",
            "copenhagen",
            "zurich",
            "aachen",
            "bengaluru",
            "tel",
            "aviv",
        ]
        .into_iter()
        .map(|word| (word, ()))
        .collect()
    })
}

/// Name particles that justify a three-word personal name on a lone line.
fn name_particles() -> &'static HashMap<&'static str, ()> {
    static MAP: OnceLock<HashMap<&'static str, ()>> = OnceLock::new();
    MAP.get_or_init(|| {
        [
            "de", "del", "della", "dei", "da", "di", "van", "von", "der", "den", "des", "bin",
            "ibn",
        ]
        .into_iter()
        .map(|word| (word, ()))
        .collect()
    })
}

/// Python's `str.isupper()`: at least one cased char, none lowercase.
fn is_upper(word: &str) -> bool {
    let mut cased = false;
    for ch in word.chars() {
        if ch.is_lowercase() {
            return false;
        }
        if ch.is_uppercase() {
            cased = true;
        }
    }
    cased
}

fn first_line_title(first_page: &str) -> String {
    for line in first_page.lines() {
        let line = clean(line);
        if line.chars().count() >= 8 {
            let truncated = head_chars(&line, 200);
            // Python's `rstrip(".,;:")`: any of those chars, not the substring.
            return truncated.trim_end_matches(['.', ',', ';', ':']).to_string();
        }
    }
    String::new()
}

/// Candidate author names found on a single first-page line.
///
/// Port of `_name_parts_from_line`: handles comma-separated names, "A and B"
/// pairs, glued affiliation superscripts, all-caps IEEE-Access names and
/// Springer's single-letter ORCID badge. An empty list means the line does
/// not read as author names.
fn name_parts_from_line(raw_line: &str) -> Vec<String> {
    let mut line = clean(raw_line);
    line = footnote_markers_re().replace_all(&line, " ").to_string();
    line = orcid_badge_re().replace_all(&line, " ").to_string();
    line = leading_superscripts_re().replace_all(&line, "").to_string();
    line = glued_superscript_re().replace_all(&line, "$1").to_string();
    line = and_prefix_re().replace_all(&line, "").to_string();
    let line = clean(&line);
    let char_count = line.chars().count();
    if !(6..=160).contains(&char_count) {
        return Vec::new();
    }

    let part_ok = |part: &str, strict: bool| -> bool {
        let words: Vec<&str> = part.split_whitespace().collect();
        if strict {
            // A lone line must be exactly two words, three all-caps words
            // ("QUSAY IDREES SARHAN"), or three words carrying a name
            // particle ("Lorenzo De Donato").
            if !matches!(words.len(), 2 | 3) {
                return false;
            }
            if words.len() == 3 {
                let all_caps = words.iter().all(|w| is_upper(w) && w.chars().count() >= 2);
                let has_particle = words.iter().any(|w| {
                    let normalized = w.to_lowercase();
                    let normalized = normalized.trim_matches(|c| matches!(c, '-' | '\'' | '.'));
                    name_particles().contains_key(normalized)
                });
                if !all_caps && !has_particle {
                    return false;
                }
            }
        } else if !(2..=4).contains(&words.len()) {
            return false;
        }
        if words.iter().any(|w| {
            let normalized = w.to_lowercase();
            let normalized = normalized.trim_matches(|c| matches!(c, '-' | '\'' | '.'));
            affil_stop().contains_key(normalized)
        }) {
            return false;
        }
        name_part_re().is_match(part)
    };

    if line.contains(',') {
        // Partial keeps are allowed: "Wong, ..., and Wotawa, Member, IEEE"
        // must drop the tails but keep every real name. Strip each part
        // before the "and" removal.
        let parts: Vec<String> = line
            .split(',')
            .map(|p| and_prefix_re().replace(p.trim(), "").trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        let good: Vec<String> = parts
            .iter()
            .filter(|p| part_ok(p, false))
            .cloned()
            .collect();
        if good.is_empty() {
            return Vec::new();
        }
        if good.len() == 1 {
            // A lone keep on a long comma line or an "and" line is an
            // address, title or affiliation fragment.
            let word_count = line.split_whitespace().count();
            if word_count > 6 || and_word_re().is_match(&line) {
                return Vec::new();
            }
        }
        return good;
    }

    let mut parts: Vec<String> = and_split_re()
        .split(&line)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    let strict = parts.len() == 1;
    if parts.len() == 1 {
        parts = vec![line.clone()];
    }
    let good: Vec<String> = parts
        .iter()
        .filter(|p| part_ok(p, strict))
        .cloned()
        .collect();
    // "and" fragments must all be names, or the line is a title fragment.
    if good.len() == parts.len() {
        good
    } else {
        Vec::new()
    }
}

/// Author line from the first page when the PDF author field is short.
fn fallback_authors(first_page: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut seen: HashMap<String, ()> = HashMap::new();
    for raw in first_page.lines().take(12) {
        let line = clean(raw);
        if line.contains('@') || line.to_lowercase().contains("abstract") {
            break;
        }
        for part in name_parts_from_line(&line) {
            let key = part.to_lowercase();
            if seen.insert(key, ()).is_none() {
                found.push(part);
            }
            if found.len() >= 10 {
                break;
            }
        }
        if found.len() >= 10 {
            break;
        }
    }
    found.truncate(10);
    found
}

/// The PDF info-dictionary fields the heuristics read (Python-style keys).
fn raw_metadata(doc: &PdfDocument<'_>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let metadata = doc.metadata();
    for (tag_type, key) in [
        (PdfDocumentMetadataTagType::Title, "title"),
        (PdfDocumentMetadataTagType::Author, "author"),
        (PdfDocumentMetadataTagType::Subject, "subject"),
        (PdfDocumentMetadataTagType::CreationDate, "creationDate"),
    ] {
        if let Some(tag) = metadata.get(tag_type) {
            let value = clean(tag.value());
            if !value.is_empty() {
                map.insert(key.to_string(), value);
            }
        }
    }
    map
}

/// The most frequent item, ties broken by first appearance (Python's
/// `Counter.most_common(1)`).
fn most_common_first(items: impl Iterator<Item = String>) -> Option<String> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for item in items {
        match counts.iter_mut().find(|(seen, _)| *seen == item) {
            Some(entry) => entry.1 += 1,
            None => counts.push((item, 1)),
        }
    }
    let mut best: Option<(String, usize)> = None;
    for entry in counts {
        match &best {
            Some((_, best_count)) if entry.1 <= *best_count => {}
            _ => best = Some(entry),
        }
    }
    best.map(|(item, _)| item)
}

/// Best-effort metadata extraction from the PDF itself.
fn extract_metadata_impl(
    doc: &PdfDocument<'_>,
    first_page: &str,
    all_text: &str,
) -> Result<PaperMetadata, PdfError> {
    let raw_meta = raw_metadata(doc);

    let mut title = clean(raw_meta.get("title").map(String::as_str).unwrap_or(""));
    if title.to_lowercase().starts_with("microsoft word") {
        // Word-generated junk
        title = String::new();
    }
    if title.is_empty() || matches!(title.to_lowercase().as_str(), "untitled" | "unknown") {
        title = first_line_title(first_page);
    }
    if title.is_empty() {
        title = "Untitled paper".to_string();
    }

    let mut authors_raw = clean(raw_meta.get("author").map(String::as_str).unwrap_or(""));
    // Drop parenthetical affiliations (ACM lists "Name (University), ...").
    authors_raw = parenthetical_re()
        .replace_all(&authors_raw, " ")
        .to_string();
    let mut deduped: Vec<String> = Vec::new();
    let mut seen: HashMap<String, ()> = HashMap::new();
    for author in author_split_re().split(&authors_raw) {
        // "Chan, and Zhang" -> the leading "and" goes; so does " and Zhang".
        let author = clean(&and_prefix_re().replace(author.trim(), ""));
        if author.is_empty() {
            continue;
        }
        // Some PDFs list each author twice.
        if seen.contains_key(&author.to_lowercase()) {
            continue;
        }
        seen.insert(author.to_lowercase(), ());
        deduped.push(author);
    }
    deduped.truncate(10);
    if deduped.len() < 2 {
        let fallback = fallback_authors(first_page);
        if !fallback.is_empty() {
            deduped = fallback;
        }
    }

    // Year: prefer years that appear in the first page (title/abstract block).
    let candidates = year_re()
        .captures_iter(head_chars(all_text, 4000))
        .filter_map(|caps| caps.get(1).map(|m| m.as_str().to_string()));
    let mut year = most_common_first(candidates).unwrap_or_default();
    if year.is_empty() {
        let creation = clean(
            raw_meta
                .get("creationDate")
                .map(String::as_str)
                .unwrap_or(""),
        );
        if let Some(caps) = bare_year_re().find(&creation) {
            year = caps.as_str().to_string();
        }
    }

    let doi = doi_re()
        .find(head_chars(all_text, 20000))
        // Python's `rstrip(".,;:")`: any of those chars, not the substring.
        .map(|m| {
            m.as_str()
                .trim_end_matches(['.', ',', ';', ':'])
                .to_string()
        })
        .unwrap_or_default();

    let mut venue = String::new();
    if let Some(caps) = arxiv_re().captures(head_chars(all_text, 4000)) {
        if let Some(id) = caps.get(1) {
            venue = format!("arXiv ({})", id.as_str());
        }
    }
    if venue.is_empty() {
        // Journal-style lines and conference-acronym footers take precedence
        // over the generic "Proceedings of ..." patterns.
        let subject = clean(raw_meta.get("subject").map(String::as_str).unwrap_or(""));
        let mut lines: Vec<String> = first_page.lines().take(8).map(clean).collect();
        if !subject.is_empty() {
            lines.push(subject.clone());
        }
        for line in &lines {
            if let Some(caps) = journal_line_re().captures(line) {
                if let Some(name) = caps.get(1) {
                    venue = clean(name.as_str());
                    break;
                }
            }
        }
        if venue.is_empty() {
            for source in [first_page, subject.as_str()] {
                if let Some(m) = conf_acr_re().find(source) {
                    venue = clean(m.as_str());
                    break;
                }
            }
        }
        if venue.is_empty() {
            'patterns: for pattern in venue_patterns() {
                if let Some(m) = pattern.find(head_chars(all_text, 8000)) {
                    venue = head_chars(&clean(m.as_str()), 120).to_string();
                    break 'patterns;
                }
            }
        }
    }

    Ok(PaperMetadata {
        title: head_chars(&title, 200).to_string(),
        authors: deduped,
        year,
        venue,
        doi,
    })
}

fn escape_angle_brackets(value: &str) -> String {
    value.replace('<', "&lt;").replace('>', "&gt;")
}

/// Render the paper Markdown document (metadata table + optional summary).
///
/// Port of `build_paper_markdown`.
pub fn build_paper_markdown(
    meta: &PaperMetadata,
    body_markdown: &str,
    summary: Option<&str>,
    uploaded_at: &str,
) -> String {
    let mut lines = vec![
        format!("# {}", escape_angle_brackets(&meta.title)),
        String::new(),
    ];
    lines.push("| Field | Value |".to_string());
    lines.push("| --- | --- |".to_string());
    let authors = if meta.authors.is_empty() {
        "Unknown".to_string()
    } else {
        escape_angle_brackets(&meta.authors.join(", "))
    };
    lines.push(format!("| Authors | {authors} |"));
    lines.push(format!(
        "| Year | {} |",
        if meta.year.is_empty() {
            "Unknown".to_string()
        } else {
            escape_angle_brackets(&meta.year)
        }
    ));
    lines.push(format!(
        "| Venue | {} |",
        if meta.venue.is_empty() {
            "Unknown".to_string()
        } else {
            escape_angle_brackets(&meta.venue)
        }
    ));
    if !meta.doi.is_empty() {
        let safe_doi = escape_angle_brackets(&meta.doi);
        let doi_url = format!("https://doi.org/{safe_doi}");
        lines.push(format!("| DOI | [{safe_doi}]({doi_url}) |"));
    }
    lines.push(format!("| Uploaded | {} |", head_chars(uploaded_at, 10)));
    lines.push(String::new());

    if let Some(summary) = summary.filter(|s| !s.trim().is_empty()) {
        lines.push("## Generated Summary".to_string());
        lines.push(String::new());
        lines.push(summary.trim().to_string());
        lines.push(String::new());
    }

    lines.push("## Full Text".to_string());
    lines.push(String::new());
    let body = multi_nl_re()
        .replace_all(body_markdown, "\n\n")
        .trim()
        .to_string();
    lines.push(if body.is_empty() {
        "_(No extractable text found in this PDF.)_".to_string()
    } else {
        body
    });
    lines.push(String::new());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_collapses_whitespace() {
        assert_eq!(clean("  a\t b\n\nc  "), "a b c");
    }

    #[test]
    fn head_chars_slices_by_characters_not_bytes() {
        assert_eq!(head_chars("árvíztűrő", 3), "árv");
        assert_eq!(head_chars("abc", 10), "abc");
    }

    #[test]
    fn most_common_first_breaks_ties_by_appearance() {
        let items = [
            "b".to_string(),
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
        ];
        assert_eq!(most_common_first(items.into_iter()), Some("b".to_string()));
        let single = ["only".to_string()];
        assert_eq!(
            most_common_first(single.into_iter()),
            Some("only".to_string())
        );
        let none: Vec<String> = vec![];
        assert_eq!(most_common_first(none.into_iter()), None);
    }

    #[test]
    fn first_line_title_skips_short_lines() {
        let page = "12\nA Proper Paper Title Here\nmore";
        assert_eq!(first_line_title(page), "A Proper Paper Title Here");
        // Mirrors Python: any line of >= 8 chars qualifies, even "also tiny".
        assert_eq!(first_line_title("tiny\nalso tiny"), "also tiny");
        assert_eq!(first_line_title("12\nab\ncd"), "");
    }

    #[test]
    fn author_names_from_comma_line() {
        // Single-word names are rejected by the 2..=4 word rule (Python
        // ground truth: "Wong, Gao, and Li" -> []); multi-word names pass.
        assert_eq!(
            name_parts_from_line("Karina Zhao, Maria Wong"),
            vec!["Karina Zhao", "Maria Wong"]
        );
        assert!(name_parts_from_line("Wong, Gao, and Li").is_empty());
    }

    #[test]
    fn author_names_drop_affiliation_tails() {
        // "Member"/"IEEE" tails are dropped; the real name is kept (the lone
        // keep survives because the line is short and has no "and").
        let parts = name_parts_from_line("Franz Wotawa, Member, IEEE");
        assert_eq!(parts, vec!["Franz Wotawa"]);
    }

    #[test]
    fn affiliation_lines_are_rejected() {
        assert!(name_parts_from_line("Technion - Israel Institute of Technology").is_empty());
        // Three non-caps words without a name particle are an affiliation.
        assert!(name_parts_from_line("Rete Ferroviaria Italiana").is_empty());
        // An address line with a lone keep is rejected.
        assert!(name_parts_from_line("Viale Sarca 336, Edificio U, 20126 Milan, Italy").is_empty());
    }

    #[test]
    fn name_fragments_follow_python_rules() {
        // Python ground truth: both "and" fragments pass the filters, so the
        // line yields two names (the docstring's rejection only applies when
        // a fragment fails the filters).
        assert_eq!(
            name_parts_from_line("Combining Dynamic Slicing and Spectrum-Based Testing"),
            vec!["Combining Dynamic Slicing", "Spectrum-Based Testing"]
        );
        // Footnote markers are stripped.
        assert_eq!(
            name_parts_from_line("Nikolai Rozanov,*"),
            vec!["Nikolai Rozanov"]
        );
    }

    #[test]
    fn all_caps_and_particle_names_accepted() {
        assert_eq!(
            name_parts_from_line("QUSAY IDREES SARHAN"),
            vec!["QUSAY IDREES SARHAN"]
        );
        assert_eq!(
            name_parts_from_line("Lorenzo De Donato"),
            vec!["Lorenzo De Donato"]
        );
    }

    #[test]
    fn build_paper_markdown_shape() {
        let meta = PaperMetadata {
            title: "A Paper".to_string(),
            authors: vec!["A Author".to_string(), "B Author".to_string()],
            year: "2024".to_string(),
            venue: String::new(),
            doi: "10.1000/abc".to_string(),
        };
        let md = build_paper_markdown(
            &meta,
            "Body text",
            Some("**Summary**"),
            "2024-05-05T00:00:00Z",
        );
        assert!(md.starts_with("# A Paper\n\n| Field | Value |\n"));
        assert!(md.contains("| Authors | A Author, B Author |"));
        assert!(md.contains("| Year | 2024 |"));
        assert!(md.contains("| Venue | Unknown |"));
        assert!(md.contains("| DOI | [10.1000/abc](https://doi.org/10.1000/abc) |"));
        assert!(md.contains("| Uploaded | 2024-05-05 |"));
        assert!(md.contains("## Generated Summary\n\n**Summary**\n"));
        assert!(md.contains("## Full Text\n\nBody text\n"));
    }

    #[test]
    fn build_paper_markdown_empty_body_and_no_summary() {
        let meta = PaperMetadata {
            title: "T".to_string(),
            ..Default::default()
        };
        let md = build_paper_markdown(&meta, "", None, "2024-05-05T00:00:00Z");
        assert!(md.contains("_(No extractable text found in this PDF.)_"));
        assert!(!md.contains("Generated Summary"));
        assert!(md.contains("| Authors | Unknown |"));
    }

    #[test]
    fn render_line_marks_headings_and_bullets() {
        assert_eq!(render_line("Introduction", 18.0, 10.0), "# Introduction");
        assert_eq!(render_line("Background", 15.0, 10.0), "## Background");
        assert_eq!(render_line("2.1 Method", 12.0, 10.0), "### 2.1 Method");
        assert_eq!(render_line("body text", 10.0, 10.0), "body text");
        assert_eq!(render_line("\u{2022} item", 10.0, 10.0), "- item");
    }
}
