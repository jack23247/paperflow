//! Optional LLM cleanup of the Markdown extracted from paper PDFs (port of
//! `backend/md_clean.py`).
//!
//! pdfmd extraction already produces good Markdown; what the PDF
//! layout leaves behind is page furniture: repeated running headers and
//! footers, standalone page-number lines, verbatim duplicated lines, and
//! occasional structural damage.
//!
//! When an OpenAI-compatible endpoint is configured (the same ``OPENAI_*``
//! settings as summarization), [`MarkdownCleaner`] sends the extracted body to
//! the model with a conservative "remove furniture only" prompt. The reply is
//! accepted only if it passes structural guardrails (the generation finished
//! cleanly, the length is close to the original, the heading lines survived).
//! Any failure or guard violation returns `None` so the raw Markdown publishes
//! unchanged — cleanup can never lose or alter content.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::OnceLock;
use std::time::Duration;

use paperflow_core::config::Settings;
use regex::Regex;
use similar::{ChangeTag, TextDiff};

use crate::llm::{reply_content, reply_finish_reason, LlmClient};

/// Bodies longer than this skip cleanup entirely: they would not fit the
/// model's context window together with its own echo of the document.
pub const MAX_CLEANUP_CHARS: usize = 100_000;

/// The model must echo the document, only smaller by the removed furniture.
const MIN_OUTPUT_RATIO: f64 = 0.80;
const MAX_OUTPUT_RATIO: f64 = 1.05;

/// Heading lines must survive cleanup almost intact.
const HEADING_MIN_FRACTION: f64 = 0.90;

/// Completion budget for the echoed document. With thinking disabled the
/// reply is essentially the input, so this is generous.
pub const MAX_COMPLETION_TOKENS: i64 = 32_000;

/// Timeout for the (much larger than a summary) cleanup call.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(900);

const SYSTEM_PROMPT: &str = concat!(
    "You are a post-processor for Markdown extracted from academic PDFs.\n",
    "The user message contains the complete Markdown body of one paper.\n",
    "Remove only the page furniture left over from the PDF layout:\n",
    "1. Repeated running headers and footers: standalone lines or short blocks\n",
    "   that contain only author names, journal or venue names, the paper title,\n",
    "   or a section name and that reappear on many pages.\n",
    "2. Standalone page-number lines: bare numbers, \"N / M\", \"Page N\", dotted\n",
    "   leaders.\n",
    "3. Lines or paragraphs that are duplicated verbatim more than once.\n",
    "4. Stray non-text extraction artifacts (form feeds, isolated symbols).\n",
    "You may also repair extraction damage that broke Markdown structure: close an\n",
    "unclosed code fence left open by a page break, or fix a malformed table row\n",
    "split across a page break.\n",
    "Never change, add, reorder, merge, summarize, rewrite, paraphrase, translate\n",
    "or invent any content. Preserve every word, number, symbol, citation, heading\n",
    "and reference exactly, and keep all Markdown structure you do not remove.\n",
    "Output only the cleaned Markdown, with no commentary.\n",
);

fn heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\s*#{1,6}\s").unwrap())
}

/// Client for the conservative cleanup pass over extracted Markdown.
pub struct MarkdownCleaner {
    client: LlmClient,
}

impl MarkdownCleaner {
    pub fn new(settings: &Settings) -> Self {
        Self {
            client: LlmClient::new(settings, DEFAULT_TIMEOUT),
        }
    }

    /// Test seam: build over an injected client (the Python constructor took
    /// the HTTP client as an argument, which the tests replaced).
    pub fn with_client(client: LlmClient) -> Self {
        Self { client }
    }

    pub fn is_configured(&self) -> bool {
        self.client.is_configured()
    }

    /// Return the cleaned body, or `None` to publish the raw Markdown.
    ///
    /// `None` covers both "cleanup is unavailable" (not configured or the
    /// body is too large) and "the reply failed the guardrails" (truncated,
    /// length drift, lost headings, transport/HTTP/JSON errors).
    pub fn clean(&self, body_markdown: &str) -> Option<String> {
        if !self.client.is_configured() {
            return None;
        }
        let body_chars = body_markdown.chars().count();
        if body_chars > MAX_CLEANUP_CHARS {
            tracing::info!(
                "Markdown cleanup skipped: {body_chars} chars exceeds {MAX_CLEANUP_CHARS}"
            );
            return None;
        }
        if body_markdown.trim().is_empty() {
            return None;
        }

        let payload = serde_json::json!({
            "model": self.client.model(),
            "max_tokens": MAX_COMPLETION_TOKENS,
            "temperature": 0,
            // The endpoint serves a reasoning model. Without this the model
            // spends its whole budget on hidden reasoning and returns an empty
            // (truncated) reply; with it, it echoes the document directly.
            "chat_template_kwargs": {"enable_thinking": false},
            "messages": [
                {"role": "system", "content": SYSTEM_PROMPT},
                {"role": "user", "content": body_markdown},
            ],
        });
        let data = match self.client.chat(&payload) {
            Ok(data) => data,
            Err(exc) => {
                // Any LLM failure must not break ingestion.
                tracing::warn!("Markdown cleanup failed: {exc}");
                return None;
            }
        };

        let text = reply_content(&data);
        let text = text.trim().to_string();
        if text.is_empty() {
            tracing::warn!("Markdown cleanup returned an empty reply");
            return None;
        }
        let finish_reason = reply_finish_reason(&data);
        if finish_reason.as_deref() != Some("stop") {
            tracing::warn!("Markdown cleanup rejected: finish_reason={finish_reason:?}");
            return None;
        }

        let out_chars = text.chars().count();
        let ratio = out_chars as f64 / body_chars as f64;
        if !(MIN_OUTPUT_RATIO..=MAX_OUTPUT_RATIO).contains(&ratio) {
            tracing::warn!(
                "Markdown cleanup rejected: output length ratio {ratio:.3} outside [{MIN_OUTPUT_RATIO:.2}, {MAX_OUTPUT_RATIO:.2}]"
            );
            return None;
        }

        let in_headings = heading_re().find_iter(body_markdown).count();
        if in_headings > 0 {
            let out_headings = heading_re().find_iter(&text).count();
            if (out_headings as f64) < HEADING_MIN_FRACTION * in_headings as f64 {
                tracing::warn!(
                    "Markdown cleanup rejected: heading lines dropped from {in_headings} to {out_headings}"
                );
                return None;
            }
        }
        Some(text)
    }
}

/// The anchor [`cleanup_disclaimer`] points at, and the id the summary at the
/// end of the page carries.
pub const NOTICE_ID: &str = "model-changes";

/// Content lines of a body, each with the 1-based number it carries in the
/// document it came from: trailing whitespace normalized, blank lines dropped.
///
/// Numbered against the document rather than against this list, which drops
/// blank lines, because the notice reports the number a line really had: a
/// reader checking one against the page or the source needs that number, not an
/// index into a filtered copy.
///
/// Blank lines carry no text, so counting them would let whitespace churn read
/// as an adjustment; the cleanup pass also trims its reply, which would
/// otherwise register as a change on every ingestion.
fn numbered_content_lines(text: &str) -> Vec<(usize, &str)> {
    text.lines()
        .enumerate()
        .map(|(index, line)| (index + 1, line.trim_end()))
        .filter(|(_, line)| !line.trim().is_empty())
        .collect()
}

/// How close two changes must sit to fall into one hunk of the notice.
///
/// A change pulls its neighbours in, so edits that belong together read as one
/// group rather than as a run of one-line hunks. The unchanged lines it measures
/// across are never shown; they only decide where one hunk ends and the next
/// begins, so a change a page away from another never shares its hunk.
const DIFF_CONTEXT: usize = 2;

/// One line of the notice, numbered against the document it came from.
///
/// A row rather than a pair of columns because the notice is a diff: a line the
/// pass removed sits beside the line it put in its place, in the order the text
/// had them, so a repair reads as one change and not as a deletion together
/// with an invention.
enum Row<'a> {
    /// Text both bodies share. Never listed; it only marks unchanged ground so
    /// the span of a hunk is measured across the rows the notice does not show.
    Context,
    /// A line the pass removed, numbered as it stood in the extracted text.
    Removed {
        old: usize,
        text: &'a str,
        /// Every further number this same text went from.
        again: Vec<usize>,
    },
    /// A line the pass added, numbered as it stands in the cleaned text.
    Added {
        new: usize,
        text: &'a str,
        /// Every further number this same text arrived at.
        again: Vec<usize>,
    },
}

impl Row<'_> {
    /// Note one more place this line went, folding it into the row that first
    /// carried the text.
    fn note_repeat(&mut self, number: usize) {
        match self {
            Row::Removed { again, .. } | Row::Added { again, .. } => again.push(number),
            Row::Context => {}
        }
    }

    /// How many lines this row accounts for, as (removed, added). Unchanged
    /// text accounts for none, however much of it is shown.
    fn counts(&self) -> (usize, usize) {
        match self {
            Row::Context => (0, 0),
            Row::Removed { again, .. } => (1 + again.len(), 0),
            Row::Added { again, .. } => (0, 1 + again.len()),
        }
    }
}

/// Record a changed line, folding it into the row that first carried this text
/// when there already is one.
///
/// A line that recurred is reported once with every number it went from rather
/// than once per occurrence: a running header repeated down three hundred pages
/// is one line of furniture, and saying it three hundred times would bury the
/// changes that are not furniture. Nothing is dropped, only said once.
fn record<'a>(
    rows: &mut Vec<Row<'a>>,
    first_of: &mut HashMap<(&'a str, bool), usize>,
    text: &'a str,
    added: bool,
    number: usize,
    fresh: impl FnOnce() -> Row<'a>,
) {
    match first_of.get(&(text, added)).copied() {
        Some(index) => rows[index].note_repeat(number),
        None => {
            first_of.insert((text, added), rows.len());
            rows.push(fresh());
        }
    }
}

/// The diff of two bodies, as rows carrying the numbers their lines held.
///
/// A real diff rather than a comparison of the two bodies as collections,
/// because the notice has to say *where* a change happened. On its own a
/// removed running header is indistinguishable from a removed paragraph; the
/// lines around it are what tell a reader which it was.
fn diff_rows<'a>(original: &'a str, cleaned: &'a str) -> Vec<Row<'a>> {
    let before = numbered_content_lines(original);
    let after = numbered_content_lines(cleaned);
    let before_text: Vec<&str> = before.iter().map(|(_, line)| *line).collect();
    let after_text: Vec<&str> = after.iter().map(|(_, line)| *line).collect();
    // The indices `similar` reports are into these filtered lists, so each one
    // is mapped back to the number its line really carried. The text is read
    // back out of those same lists rather than out of the diff, whose items
    // borrow the slices it was handed and so cannot outlive this function.
    let diff = TextDiff::from_slices(&before_text, &after_text);
    let mut first_of: HashMap<(&str, bool), usize> = HashMap::new();
    let mut rows: Vec<Row<'a>> = Vec::new();
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Equal => rows.push(Row::Context),
            ChangeTag::Delete => {
                if let Some(old) = change.old_index() {
                    record(
                        &mut rows,
                        &mut first_of,
                        before[old].1,
                        false,
                        before[old].0,
                        || Row::Removed {
                            old: before[old].0,
                            text: before[old].1,
                            again: Vec::new(),
                        },
                    );
                }
            }
            ChangeTag::Insert => {
                if let Some(new) = change.new_index() {
                    record(
                        &mut rows,
                        &mut first_of,
                        after[new].1,
                        true,
                        after[new].0,
                        || Row::Added {
                            new: after[new].0,
                            text: after[new].1,
                            again: Vec::new(),
                        },
                    );
                }
            }
        }
    }
    rows
}

/// The spans each hunk covers: every change, extended [`DIFF_CONTEXT`] rows
/// either side so nearby changes share a span. The unchanged rows in between
/// are never shown; they only bound where one hunk ends.
fn diff_spans(rows: &[Row]) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if matches!(row, Row::Context) {
            continue;
        }
        let start = index.saturating_sub(DIFF_CONTEXT);
        let end = (index + DIFF_CONTEXT + 1).min(rows.len());
        match out.last_mut() {
            Some(span) if start <= span.end => span.end = span.end.max(end),
            _ => out.push(start..end),
        }
    }
    out
}

fn lines_word(count: usize) -> &'static str {
    if count == 1 {
        "line"
    } else {
        "lines"
    }
}

/// The disclosure published under "Full Text": what the model was instructed
/// to do, and (when `with_link`) a link to the measured summary at the very
/// end of the page.
///
/// A paper runs to thousands of lines, so this is the half a reader meets
/// first; the counts and the listed lines sit at the finish, and [`NOTICE_ID`]
/// is where they join. The link is left out when the summary is switched off,
/// so the disclosure never points at something that is not there.
pub fn cleanup_disclaimer(with_link: bool) -> String {
    let link = if with_link {
        format!(" [See the summary of changes at the end.](#{NOTICE_ID})")
    } else {
        String::new()
    };
    format!(
        "This text was adjusted by an AI model after extraction. It is instructed to remove only \
         page furniture left over from the PDF layout, such as running headers, footers, page \
         numbers and duplicated lines, and never to rewrite, reorder, summarize or invent \
         content.{link}"
    )
}

/// Escape text so it survives inside the notice's markup.
///
/// Every line here is verbatim extracted text, and the site generator renders
/// with raw HTML enabled: an unescaped angle bracket would be read as a tag and
/// the line would vanish from the page.
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The note a repeated line carries: every further number it went from.
fn repeat_note(again: &[usize]) -> String {
    if again.is_empty() {
        return String::new();
    }
    let numbers = again
        .iter()
        .map(|number| number.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(" <span class=\"diff-repeat\">also lines {numbers}</span>")
}

/// One changed line of the diff.
///
/// The `-` and `+` markers are text, so an engine that never applies the
/// stylesheet still shows which way round a line went. The line itself carries
/// no ground, stroke or weight: direction is said by the marker and by the
/// Removed and Added headings around it, and nothing else.
fn render_row(row: &Row) -> String {
    match row {
        // Unchanged lines are filtered out before rendering, so this arm is
        // never reached; it is here only to keep the match exhaustive.
        Row::Context => String::new(),
        Row::Removed { old, text, again } => format!(
            "<div class=\"diff-line\"><span class=\"diff-no\">{old}</span> - {}{}</div>",
            escape_html(text),
            repeat_note(again)
        ),
        Row::Added { new, text, again } => format!(
            "<div class=\"diff-line\"><span class=\"diff-no\">{new}</span> + {}{}</div>",
            escape_html(text),
            repeat_note(again)
        ),
    }
}

/// The notice: the counts, then the diff itself.
///
/// HTML rather than Markdown, because a fenced block would need a fence longer
/// than any line it lists and a table would split the two sides into columns.
/// Each hunk is headed by number, then split by direction: the removed lines
/// under a "Removed" heading, the added under "Added", each group kept in the
/// order the text had it. Unchanged lines are not shown; they only decided
/// where one hunk ends. The block carries no blank lines of its own, which is
/// what lets the renderer pass it through as one piece of HTML.
fn render_diff(spans: &[Range<usize>], rows: &[Row]) -> String {
    let mut out: Vec<String> = vec!["<div class=\"diff\">".to_string()];
    for (number, span) in spans.iter().enumerate() {
        out.push("<div class=\"diff-hunk\">".to_string());
        out.push(format!("<h4>Hunk {}</h4>", number + 1));
        let mut removed: Vec<String> = Vec::new();
        let mut added: Vec<String> = Vec::new();
        for row in rows[span.clone()].iter() {
            match row {
                Row::Removed { .. } => removed.push(render_row(row)),
                Row::Added { .. } => added.push(render_row(row)),
                Row::Context => {}
            }
        }
        if !removed.is_empty() {
            out.push("<h5>Removed</h5>".to_string());
            out.extend(removed);
        }
        if !added.is_empty() {
            out.push("<h6>Added</h6>".to_string());
            out.extend(added);
        }
        out.push("</div>".to_string());
    }
    out.push("</div>".to_string());
    out.join("\n")
}

/// The measured summary published at the very end of the page, or `None` when
/// the cleanup pass adjusted nothing.
///
/// The counts and the diff are both measured by comparing the two bodies rather
/// than asked of the model. The cleanup prompt requires the reply to be *only*
/// the cleaned Markdown, so the model cannot also report what it did, and a
/// comparison cannot be talked into understating.
///
/// The heading is raw HTML because the anchor has to reach the page: comrak
/// does not derive ids from headings, and the site generator renders with raw
/// HTML enabled. The notice's own wording is ASCII on purpose, since generated
/// Markdown goes through [`paperflow_core::text::strip_unicode`], which folds
/// typographic punctuation. The diff carries the paper's own text and is folded
/// by that same pass, exactly as the body above it is.
pub fn cleanup_summary(original: &str, cleaned: &str) -> Option<String> {
    let rows = diff_rows(original, cleaned);
    let (removed, added) = rows.iter().fold((0, 0), |total, row| {
        let (gone, arrived) = row.counts();
        (total.0 + gone, total.1 + arrived)
    });
    if removed == 0 && added == 0 {
        return None;
    }
    let mut out = vec![
        format!("<h3 id=\"{NOTICE_ID}\">Summary of changes</h3>"),
        String::new(),
    ];
    if removed > 0 {
        out.push(format!("- {removed} {} removed", lines_word(removed)));
    }
    if added > 0 {
        out.push(format!("- {added} {} added", lines_word(added)));
    }
    out.push(String::new());
    out.push(render_diff(&diff_spans(&rows), &rows));
    Some(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unchanged_body_gets_no_summary() {
        let body = "# Intro\n\nSome text.\n";
        assert_eq!(cleanup_summary(body, body), None);
    }

    #[test]
    fn a_trim_or_blank_line_change_is_not_an_adjustment() {
        // The pass trims its reply, and blank lines carry no text.
        let original = "\n\n# Intro\n\nSome text.\n   \n\n";
        let cleaned = "# Intro\n\nSome text.\n";
        assert_eq!(cleanup_summary(original, cleaned), None);
    }

    #[test]
    fn removed_furniture_is_counted() {
        let original = "Journal of Testing\n\n# Intro\n\nSome text.\n\n7\n\nPage 8\n";
        let cleaned = "# Intro\n\nSome text.\n";
        let summary = cleanup_summary(original, cleaned).expect("a summary");
        assert!(summary.contains("- 3 lines removed"), "{summary}");
        assert!(!summary.contains("lines added"), "{summary}");
    }

    #[test]
    fn a_single_line_uses_the_singular() {
        let summary = cleanup_summary("a\nb\nc", "a\nb").expect("a summary");
        assert!(summary.contains("- 1 line removed"), "{summary}");
    }

    #[test]
    fn added_lines_are_reported_rather_than_hidden() {
        // Repairing an unclosed code fence adds a line; the summary says so.
        let summary = cleanup_summary("a\nb", "a\nb\n```").expect("a summary");
        assert!(summary.contains("- 1 line added"), "{summary}");
    }

    #[test]
    fn a_repeated_line_removed_once_is_counted_once() {
        let original = "dup\ndup\nkept\n";
        let cleaned = "dup\nkept\n";
        let summary = cleanup_summary(original, cleaned).expect("a summary");
        assert!(summary.contains("- 1 line removed"), "{summary}");
    }

    #[test]
    fn the_summary_carries_the_anchor_and_stays_ascii() {
        let summary = cleanup_summary("a\nfurniture\n", "a\n").expect("a summary");
        // Raw HTML because comrak derives no ids from headings, and the
        // disclaimer's link has to resolve.
        assert!(
            summary.starts_with("<h3 id=\"model-changes\">Summary of changes</h3>\n"),
            "{summary}"
        );
        assert!(summary.contains("- 1 line removed"), "{summary}");
        assert!(summary.is_ascii(), "the summary must be ASCII: {summary}");
    }

    #[test]
    fn the_disclaimer_links_to_the_summary() {
        let disclaimer = cleanup_disclaimer(true);
        assert!(
            disclaimer.contains(&format!("](#{NOTICE_ID})")),
            "{disclaimer}"
        );
        assert!(
            disclaimer.contains("adjusted by an AI model"),
            "{disclaimer}"
        );
        assert!(
            disclaimer.contains("never to rewrite, reorder, summarize or invent content"),
            "{disclaimer}"
        );
        assert!(
            disclaimer.is_ascii(),
            "the disclaimer must be ASCII: {disclaimer}"
        );
    }

    #[test]
    fn the_disclaimer_without_a_summary_still_discloses() {
        // The summary switch hides the diff, not the fact that the model
        // touched the text: the disclosure stays, minus the link to a block
        // that is no longer there.
        let disclaimer = cleanup_disclaimer(false);
        assert!(
            disclaimer.contains("adjusted by an AI model"),
            "{disclaimer}"
        );
        assert!(
            disclaimer.contains("never to rewrite, reorder, summarize or invent content"),
            "{disclaimer}"
        );
        assert!(
            !disclaimer.contains(&format!("(#{NOTICE_ID})")),
            "{disclaimer}"
        );
        assert!(
            disclaimer.is_ascii(),
            "the disclaimer must be ASCII: {disclaimer}"
        );
    }

    #[test]
    fn the_two_halves_agree_on_the_anchor() {
        // The link and the target are built from one constant; this fails if
        // either half ever drifts.
        let disclaimer = cleanup_disclaimer(true);
        let summary = cleanup_summary("a\nfurniture\n", "a\n").expect("a summary");
        assert!(
            disclaimer.contains(&format!("(#{NOTICE_ID})")),
            "{disclaimer}"
        );
        assert!(
            summary.contains(&format!("id=\"{NOTICE_ID}\"")),
            "{summary}"
        );
    }

    #[test]
    fn the_diff_lists_the_lines_that_went() {
        let original = "Journal of Testing\n\n# Intro\n\nSome text.\n\n7\n\nPage 8\n";
        let cleaned = "# Intro\n\nSome text.\n";
        let summary = cleanup_summary(original, cleaned).expect("a summary");
        assert!(summary.contains("<div class=\"diff\">"), "{summary}");
        for line in ["Journal of Testing", "7", "Page 8"] {
            assert!(summary.contains(line), "missing {line}: {summary}");
        }
        // Nothing arrived, so the notice shows no Added group at all.
        assert!(!summary.contains("<h6>Added</h6>"), "{summary}");
    }

    #[test]
    fn the_added_direction_lists_what_arrived() {
        let summary = cleanup_summary("a\nb", "a\nb\nrepaired fence\n```").expect("a summary");
        assert!(summary.contains("<h6>Added</h6>"), "{summary}");
        assert!(summary.contains("repaired fence"), "{summary}");
    }

    #[test]
    fn the_hunk_carries_no_range_heading() {
        // The old heading ("extracted 7-45 -> cleaned 7-31") was dropped:
        // readers could not tell what it meant, and every line carries its
        // own number anyway.
        let summary = cleanup_summary("a\nb\nfurniture\n", "a\nb\n").expect("a summary");
        assert!(!summary.contains("diff-hunk-head"), "{summary}");
        assert!(!summary.contains("extracted"), "{summary}");
        assert!(summary.contains("diff-hunk"), "{summary}");
    }

    #[test]
    fn the_notice_leaves_out_the_unchanged_lines() {
        // The notice shows only what moved; the text around a change is what the
        // page itself is for. Only the removed line is listed here, and none of
        // the unchanged lines either side of it leak in.
        let summary = cleanup_summary(
            "alpha\nbeta\nGONE\ngamma\ndelta\nepsilon\n",
            "alpha\nbeta\ngamma\ndelta\nepsilon\n",
        )
        .expect("a summary");
        assert!(summary.contains("GONE"), "the change itself: {summary}");
        for unchanged in ["alpha", "beta", "gamma", "delta", "epsilon"] {
            assert!(!summary.contains(unchanged), "context leaked in: {summary}");
        }
        assert!(!summary.contains("diff-ctx"), "{summary}");
    }

    #[test]
    fn the_marker_is_text() {
        // The `-` and `+` are plain text in the markup, not only a stylesheet
        // class, so an engine that never applies the CSS still shows which way
        // round a line went.
        let summary = cleanup_summary("kept\ngone\n", "kept\n").expect("a summary");
        assert!(summary.contains("</span> - gone</div>"), "{summary}");
    }

    #[test]
    fn the_listing_keeps_the_order_the_text_had() {
        let original = "alpha\nbeta\ngamma\ndelta\n";
        let cleaned = "beta\ndelta\n";
        let summary = cleanup_summary(original, cleaned).expect("a summary");
        let alpha = summary.find("alpha").expect("alpha listed");
        let gamma = summary.find("gamma").expect("gamma listed");
        assert!(alpha < gamma, "the listing follows the document: {summary}");
    }

    #[test]
    fn a_removed_line_beginning_with_a_heading_stays_text() {
        // A removed line may itself begin with "#". Rendered as Markdown it
        // would become a heading inside the notice about it.
        let summary = cleanup_summary("# Intro\nplain text\n", "plain text\n").expect("a summary");
        assert!(summary.contains("# Intro"), "{summary}");
        assert!(!summary.contains("<h1"), "{summary}");
    }

    #[test]
    fn angle_brackets_in_a_listed_line_are_escaped() {
        // The renderer runs with raw HTML enabled, so an unescaped bracket would
        // be read as a tag and the text would disappear from the page.
        let summary = cleanup_summary("a <b> c\nkept\n", "kept\n").expect("a summary");
        assert!(summary.contains("a &lt;b&gt; c"), "{summary}");
        assert!(!summary.contains("<b>"), "{summary}");
    }

    #[test]
    fn a_line_that_recurred_is_reported_once_with_every_number() {
        let original = "Journal of Testing\nkept\nJournal of Testing\nJournal of Testing\n";
        let cleaned = "kept\n";
        let summary = cleanup_summary(original, cleaned).expect("a summary");
        // The count still says all three went.
        assert!(summary.contains("- 3 lines removed"), "{summary}");
        // But the line is said once, and the other two numbers are listed on
        // it, so nothing is lost by not repeating it.
        assert_eq!(
            summary.matches("Journal of Testing").count(),
            1,
            "{summary}"
        );
        assert!(summary.contains("also lines 3, 4"), "{summary}");
    }

    #[test]
    fn every_changed_line_is_listed() {
        let original = (0..40)
            .map(|i| format!("furniture {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let summary = cleanup_summary(&original, "").expect("a summary");
        assert!(summary.contains("- 40 lines removed"), "{summary}");
        // The last line is the one an earlier cap would have cut off, and the
        // notice no longer owes the reader a count of what it left out.
        assert!(summary.contains("furniture 39"), "{summary}");
        assert!(!summary.contains("are not listed"), "{summary}");
    }

    #[test]
    fn listed_paper_text_keeps_its_own_characters() {
        // The notice's own wording is ASCII, but the lines it lists are the
        // paper's: folding them here would rewrite the very text a reader is
        // being shown. The page-wide strip_unicode folds them as it folds the
        // body above, so nothing is lost or special-cased here.
        let summary = cleanup_summary("kept\nDéjà vu\n", "kept\n").expect("a summary");
        assert!(summary.contains("Déjà vu"), "{summary}");
    }

    #[test]
    fn a_hunk_is_headed_and_split_by_direction() {
        // Each hunk carries a numbered heading, then a Removed group and an
        // Added group, so a reader sees at a glance what went and what came in.
        let summary = cleanup_summary("a\nold line\nb\n", "a\nnew line\nb\n").expect("a summary");
        assert!(summary.contains("<h4>Hunk 1</h4>"), "{summary}");
        assert!(summary.contains("<h5>Removed</h5>"), "{summary}");
        assert!(summary.contains("<h6>Added</h6>"), "{summary}");
        // The removed line sits under Removed, the added under Added.
        let removed = summary.find("<h5>Removed</h5>").expect("Removed heading");
        let added = summary.find("<h6>Added</h6>").expect("Added heading");
        let gone = summary.find("old line").expect("removed line");
        let arrived = summary.find("new line").expect("added line");
        assert!(removed < gone && gone < added, "{summary}");
        assert!(added < arrived, "{summary}");
    }
}
