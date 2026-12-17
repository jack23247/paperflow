//! PDF text, metadata and Markdown extraction using pdfmd (pure Rust) and
//! lopdf (info dictionary).
//!
//! Port of `backend/pdf_extract.py`. All access happens on the in-memory PDF
//! byte stream, so the PDF is never written to disk. pdfmd converts the whole
//! document to Markdown in one pass (headings, GFM tables, lists and columns
//! included); lopdf reads the info dictionary in a metadata-only pass. The
//! plain text layer the metadata heuristics and the summarizer consume is the
//! Markdown with its syntax stripped (see [`strip_markdown`]).
//!
//! The metadata heuristics (title, authors, year, venue, DOI) are a
//! one-to-one port of the Python ones — they are pure text processing and
//! behave identically. Failure modes: encrypted or unparseable PDFs fail at
//! [`PdfDoc::open`] (the upload is rejected); scanned pages without a text
//! layer contribute no text and publish behind the placeholder in
//! [`build_paper_markdown`]. An info-dictionary read failure degrades to
//! text-only heuristics, never to a failed job.

use std::collections::HashMap;
use std::sync::OnceLock;

use paperflow_core::models::PaperMetadata;
use regex::Regex;
use thiserror::Error;

use paperflow_core::text::head as head_chars;
pub use paperflow_core::text::slugify;

#[derive(Debug, Error)]
pub enum PdfError {
    #[error("could not convert PDF: {0}")]
    Convert(#[from] pdfmd::Error),
}

/// Collapse all whitespace runs into single spaces (Python `_clean`).
pub fn clean(value: &str) -> String {
    ws_re().replace_all(value, " ").trim().to_string()
}

// --- low-level extraction ----------------------------------------------------

/// pdfmd's inter-page separator with `include_page_breaks` set (a `---`
/// horizontal rule surrounded by blank lines).
const PAGE_BREAK: &str = "\n\n---\n\n";

/// A loaded PDF: all extraction entry points run against one conversion.
///
/// pdfmd converts the whole document in a single pass and lopdf reads the
/// info dictionary in a metadata-only pass; both results are cached here, so
/// the pipeline converts once and derives text, Markdown and metadata from
/// the same values.
pub struct PdfDoc {
    markdown: String,
    text: String,
    first_page: String,
    info: std::collections::BTreeMap<String, String>,
}

impl PdfDoc {
    /// Load a PDF from an in-memory byte stream (never touches disk).
    ///
    /// The conversion is required: an encrypted or unparseable document
    /// fails here and the upload is rejected. The info-dictionary read is
    /// best-effort and never fails the job.
    pub fn open(bytes: &[u8]) -> Result<Self, PdfError> {
        let converted = pdfmd::convert_pdf_to_markdown(
            bytes,
            &pdfmd::ConvertOptions {
                // Page breaks let the first page be split off for the
                // metadata heuristics; the rules double as page separators
                // on the reader page.
                include_page_breaks: true,
                image_dir: None,
            },
        )?;
        let markdown = converted.markdown;
        let text = strip_markdown(&markdown);
        let first_page = first_page_text_of(&markdown);
        Ok(Self {
            markdown,
            text,
            first_page,
            info: load_info_dict(bytes),
        })
    }

    /// Extract the full text of the PDF (Markdown stripped), pages joined
    /// with blank lines.
    pub fn extract_text(&self) -> String {
        self.text.clone()
    }

    /// Text of the first page (`""` when the document has no text layer).
    pub fn first_page_text(&self) -> String {
        self.first_page.clone()
    }

    /// Markdown body of the PDF, as produced by pdfmd.
    pub fn extract_markdown(&self) -> Result<String, PdfError> {
        Ok(self.markdown.clone())
    }

    /// Best-effort metadata extraction from the PDF itself.
    pub fn extract_metadata(&self) -> Result<PaperMetadata, PdfError> {
        extract_metadata_impl(&self.info, &self.first_page, &self.text)
    }

    /// The PDF info-dictionary fields the metadata-repair prompt reads
    /// (cleaned, non-empty), keyed the way Python's `doc.metadata` names them.
    pub fn raw_info(&self) -> std::collections::BTreeMap<String, String> {
        self.info.clone()
    }
}

/// Extract the full text of a PDF (Markdown stripped), pages joined
/// with blank lines.
///
/// Convenience wrapper: converts the PDF, extracts, drops it. The pipeline
/// uses [`PdfDoc`] to convert large documents only once.
pub fn extract_text(bytes: &[u8]) -> Result<String, PdfError> {
    Ok(PdfDoc::open(bytes)?.extract_text())
}

/// Text of the first PDF page (`""` when the document has no text layer).
pub fn first_page_text(bytes: &[u8]) -> Result<String, PdfError> {
    Ok(PdfDoc::open(bytes)?.first_page_text())
}

/// Markdown body of the PDF, as produced by pdfmd.
pub fn extract_markdown(bytes: &[u8]) -> Result<String, PdfError> {
    PdfDoc::open(bytes)?.extract_markdown()
}

// --- text layer ---------------------------------------------------------------

/// The plain text layer: pdfmd Markdown reduced to text for the metadata
/// heuristics and the summarizer. Heading markers, list bullets, table
/// pipes and separator rows, emphasis asterisks, code-fence lines,
/// blockquote markers, horizontal rules (pdfmd's page breaks), image links
/// and link syntax lose their markup; the text content and the paragraph
/// structure stay. Code inside fences is kept verbatim.
fn strip_markdown(markdown: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            lines.push(line.to_string());
            continue;
        }
        if trimmed.is_empty() {
            lines.push(String::new());
            continue;
        }
        if is_rule_or_separator(trimmed) {
            continue;
        }
        let mut text = line.to_string();
        text = heading_marker_re().replace(&text, "").to_string();
        text = list_marker_re().replace(&text, "").to_string();
        text = blockquote_re().replace(&text, "").to_string();
        text = image_re().replace_all(&text, "").to_string();
        text = link_re().replace_all(&text, "$1").to_string();
        // pdfmd styles emphasis with asterisks; footnote asterisks in the
        // source text are noise for the heuristics too. Markers sit flush
        // against their word, so they drop without leaving a gap.
        text = text.replace('*', "");
        text = text.replace('|', " ");
        lines.push(clean(&text));
    }
    let joined = lines.join("\n");
    multi_nl_re()
        .replace_all(&joined, "\n\n")
        .trim()
        .to_string()
}

/// A horizontal rule (`---`, `***`, `___`, spaced variants) or a GFM table
/// separator row (`| --- | :---: |`): structure, not text.
fn is_rule_or_separator(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() >= 3 && compact.chars().all(|c| matches!(c, '-' | '*' | '_')) {
        return true;
    }
    trimmed.contains('|')
        && trimmed
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

/// The first page's text: pdfmd's page-break rules split the converted
/// Markdown; the first segment is the first page that carried text (pdfmd
/// skips empty pages from the join). A document without page breaks is one
/// page. A `---` rule inside a page would truncate it here — rare enough to
/// accept for a heuristic input.
fn first_page_text_of(markdown: &str) -> String {
    let first = markdown
        .split_once(PAGE_BREAK)
        .map_or(markdown, |(head, _)| head);
    strip_markdown(first)
}

/// The PDF info-dictionary fields the heuristics and the repair prompt read
/// (Python-style keys, cleaned, non-empty). Best-effort: a lopdf failure
/// (encrypted or malformed trailer) yields an empty map so a metadata
/// problem can never block ingestion.
fn load_info_dict(bytes: &[u8]) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    let Ok(meta) = lopdf::Document::load_metadata_mem(bytes) else {
        return map;
    };
    for (key, value) in [
        ("title", meta.title),
        ("author", meta.author),
        ("subject", meta.subject),
        ("creationDate", meta.creation_date),
    ] {
        let value = clean(value.as_deref().unwrap_or(""));
        if !value.is_empty() {
            map.insert(key.to_string(), value);
        }
    }
    map
}

fn heading_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s{0,3}#{1,6}\s*").unwrap())
}

fn list_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(?:[-*+]|\d{1,9}[.)])\s+").unwrap())
}

fn blockquote_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(?:>\s?)+").unwrap())
}

fn image_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"!\[[^\]]*\]\([^)]*\)").unwrap())
}

fn link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[([^\]]*)\]\([^)]*\)").unwrap())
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
    raw_meta: &std::collections::BTreeMap<String, String>,
    first_page: &str,
    all_text: &str,
) -> Result<PaperMetadata, PdfError> {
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

/// Render the paper Markdown document (metadata table, optional summary and
/// full text, plus the notice shown when a cleanup pass adjusted the text).
///
/// `cleaned` says whether the cleanup pass adjusted the body, and drives the
/// disclosure under the full text. `cleanup_summary` is
/// [`crate::md_clean::cleanup_summary`], published at the very end of the page
/// and linked from the disclosure; pass `None` when the summary of changes is
/// switched off or there is nothing to report.
///
/// Port of `build_paper_markdown`.
pub fn build_paper_markdown(
    meta: &PaperMetadata,
    body_markdown: &str,
    summary: Option<&str>,
    uploaded_at: &str,
    cleaned: bool,
    cleanup_summary: Option<&str>,
) -> String {
    // A blank summary is treated as no summary at all, so its link does not
    // appear on a page with nothing to report.
    let cleanup_summary = cleanup_summary.filter(|summary| !summary.trim().is_empty());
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
    // The disclosure a reader meets first. A paper runs to thousands of lines,
    // so the measured summary sits at the very end and this points at it —
    // unless the summary is switched off, and then it simply discloses.
    if cleaned {
        lines.push(crate::md_clean::cleanup_disclaimer(
            cleanup_summary.is_some(),
        ));
        lines.push(String::new());
    }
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
    // The very end of the page, past the references: the summary is the tail a
    // reader reaches last, and the disclaimer above links here.
    if let Some(summary) = cleanup_summary {
        lines.push(summary.trim().to_string());
        lines.push(String::new());
    }
    paperflow_core::text::strip_unicode(&lines.join("\n"))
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
            false,
            None,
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
    fn build_paper_markdown_strips_unicode() {
        let meta = PaperMetadata {
            title: "A ﬁne Paper—2024".to_string(),
            ..Default::default()
        };
        let md = build_paper_markdown(
            &meta,
            "Extracted text with a\u{200b} zero\u{200b} width space",
            Some("A summary…"),
            "2024-05-05T00:00:00Z",
            false,
            None,
        );
        // The title, the body and the summary all go through the same filter.
        assert!(md.starts_with("# A fine Paper-2024\n"), "{md}");
        assert!(
            md.contains("Extracted text with a zero width space"),
            "{md}"
        );
        assert!(md.contains("A summary..."), "{md}");
        assert!(md.is_ascii(), "generated Markdown should be ASCII: {md}");
    }

    #[test]
    fn build_paper_markdown_splits_the_disclosure_around_the_full_text() {
        let meta = PaperMetadata {
            title: "T".to_string(),
            ..Default::default()
        };
        let summary =
            crate::md_clean::cleanup_summary("# Intro\n\nJournal of Testing\n\n7\n", "# Intro\n")
                .expect("the pass removed furniture");
        let md = build_paper_markdown(
            &meta,
            "# Intro\n",
            None,
            "2024-05-05T00:00:00Z",
            true,
            Some(&summary),
        );
        // The disclaimer sits under the heading and before the text; the
        // measured summary sits at the very end, past it.
        let heading_at = md.find("## Full Text").expect("full text heading");
        let disclaimer_at = md.find("adjusted by an AI model").expect("disclaimer");
        let text_at = md.find("# Intro").expect("body");
        let counts_at = md.find("- 2 lines removed").expect("counts");
        assert!(
            heading_at < disclaimer_at && disclaimer_at < text_at && text_at < counts_at,
            "{md}"
        );
        // The two halves are joined by the anchor.
        assert!(
            md.contains(&format!("](#{})", crate::md_clean::NOTICE_ID)),
            "{md}"
        );
        assert!(
            md.contains(&format!("id=\"{}\"", crate::md_clean::NOTICE_ID)),
            "{md}"
        );
    }

    #[test]
    fn build_paper_markdown_omits_the_disclosure_when_there_is_none() {
        let meta = PaperMetadata {
            title: "T".to_string(),
            ..Default::default()
        };
        let md = build_paper_markdown(&meta, "Body", None, "2024-05-05T00:00:00Z", false, None);
        assert!(!md.contains("adjusted by an AI model"), "{md}");
        assert!(!md.contains("Summary of changes"), "{md}");
    }

    #[test]
    fn build_paper_markdown_discloses_without_a_link_when_the_summary_is_off() {
        // The body was cleaned but the summary of changes is switched off:
        // the page still discloses the adjustment, and an empty or blank
        // summary is no summary at all, so the link to it does not appear.
        let meta = PaperMetadata {
            title: "T".to_string(),
            ..Default::default()
        };
        for blank in [None, Some(""), Some("   \n ")] {
            let md = build_paper_markdown(&meta, "Body", None, "2024-05-05T00:00:00Z", true, blank);
            assert!(md.contains("adjusted by an AI model"), "{md}");
            assert!(
                !md.contains(&format!("](#{})", crate::md_clean::NOTICE_ID)),
                "{md}"
            );
            assert!(!md.contains("Summary of changes"), "{md}");
        }
    }

    #[test]
    fn build_paper_markdown_empty_body_and_no_summary() {
        let meta = PaperMetadata {
            title: "T".to_string(),
            ..Default::default()
        };
        let md = build_paper_markdown(&meta, "", None, "2024-05-05T00:00:00Z", false, None);
        assert!(md.contains("_(No extractable text found in this PDF.)_"));
        assert!(!md.contains("Generated Summary"));
        assert!(md.contains("| Authors | Unknown |"));
    }

    #[test]
    fn strip_markdown_removes_markup_and_keeps_text() {
        let md = concat!(
            "# Attention Is All You Need\n",
            "\n",
            "**A. Singh**, B. Lee\n",
            "\n",
            "| Method | Score |\n",
            "| --- | --- |\n",
            "| Baseline | 12.5 |\n",
            "\n",
            "- item one\n",
            "2. item two\n",
            "\n",
            "> quoted line\n",
            "\n",
            "![a figure](figs/img-001.png)\n",
            "\n",
            "See [the repo](https://example.org/repo).\n",
            "\n",
            "---\n",
            "\n",
            "Second page body.\n",
        );
        let text = strip_markdown(md);
        assert!(text.contains("Attention Is All You Need"), "{text}");
        assert!(text.contains("A. Singh, B. Lee"), "{text}");
        // Table separator rows drop; cell text stays, pipes become spaces.
        assert!(!text.contains("| --- |"), "{text}");
        assert!(text.contains("Baseline 12.5"), "{text}");
        assert!(text.contains("item one"), "{text}");
        assert!(text.contains("item two"), "{text}");
        assert!(text.contains("quoted line"), "{text}");
        assert!(!text.contains("img-001"), "{text}");
        assert!(text.contains("See the repo."), "{text}");
        // The page-break rule drops; the next page's text stays.
        assert!(!text.lines().any(|l| l.trim() == "---"), "{text}");
        assert!(text.contains("Second page body."), "{text}");
        // Paragraph structure survives (blank line between blocks).
        assert!(text.contains("\n\n"), "{text}");
    }

    #[test]
    fn strip_markdown_keeps_fenced_code_verbatim() {
        let text = strip_markdown("```\nlet x = a * b;\n```\nafter\n");
        assert!(text.contains("let x = a * b;"), "{text}");
        assert!(!text.contains("```"), "{text}");
        assert!(text.contains("after"), "{text}");
    }

    #[test]
    fn first_page_text_splits_at_page_break() {
        let md = "First Page Title\n\nfirst body\n\n---\n\nSecond Page\n";
        assert_eq!(first_page_text_of(md), "First Page Title\n\nfirst body");
        // A single-page document (no break) yields its whole text.
        assert_eq!(first_page_text_of("Only Page\n"), "Only Page");
    }
}
