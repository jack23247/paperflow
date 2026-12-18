//! Typed domain records shared across the modules (port of `backend/models.py`).

use serde::Serialize;

/// Which library an ingested byte stream belongs to, as recorded in the
/// `content_digests` table. The kind is part of the digest's primary key, so
/// the same bytes may be stored once per library without the two colliding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestKind {
    /// Pipeline A: a PDF paper.
    Paper,
    /// Pipeline C: an office document / e-book / Markdown-or-text file.
    Document,
}

impl DigestKind {
    /// The value stored in `content_digests.kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Paper => "paper",
            Self::Document => "document",
        }
    }
}

/// An optional LLM pass over ingested content, switchable at runtime from the
/// management page. The key is what the `ai_settings` table stores and what the
/// management form posts, so the two agree by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiPass {
    /// Pipeline A: prepend a generated summary to a paper's page.
    Summarization,
    /// Pipeline A: ask the model to strip PDF page furniture from the body.
    MarkdownCleanup,
    /// Pipeline A: publish the measured diff of what the cleanup pass changed.
    /// Not a model call: it compares the two texts itself.
    CleanupSummary,
    /// Pipeline A: fill metadata the extraction heuristics left weak.
    MetadataRepair,
}

impl AiPass {
    /// Every pass, in the order the management page lists them.
    pub const ALL: [Self; 4] = [
        Self::Summarization,
        Self::MarkdownCleanup,
        Self::CleanupSummary,
        Self::MetadataRepair,
    ];

    /// The value stored in `ai_settings.pass` and posted by the form field.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Summarization => "summarization",
            Self::MarkdownCleanup => "md_cleanup",
            Self::CleanupSummary => "cleanup_summary",
            Self::MetadataRepair => "meta_repair",
        }
    }

    /// The label the management page shows next to the tickbox.
    pub fn label(self) -> &'static str {
        match self {
            Self::Summarization => "Summarize papers",
            Self::MarkdownCleanup => "Clean up extracted Markdown",
            Self::CleanupSummary => "Show summary of changes",
            Self::MetadataRepair => "Repair weak metadata",
        }
    }

    /// What the pass does, shown as help text under the tickbox.
    pub fn help(self) -> &'static str {
        match self {
            Self::Summarization => {
                "Prepend a generated summary of key takeaways and conclusions to a paper's page."
            }
            Self::MarkdownCleanup => {
                "Ask the model to remove page headers, footers and page numbers from the \
                 extracted text."
            }
            Self::CleanupSummary => {
                "Publish a diff of what the cleanup pass changed, measured by comparing the \
                 texts. Costs no model call."
            }
            Self::MetadataRepair => {
                "Ask the model to fill in a title, authors, year, venue or DOI the PDF itself \
                 did not yield."
            }
        }
    }

    /// Whether the pass calls the model. Only these make publishing slow; the
    /// management page's warning names them alone, so a switch that merely
    /// changes what is published is not blamed for a delay it cannot cause.
    pub fn calls_model(self) -> bool {
        !matches!(self, Self::CleanupSummary)
    }

    /// The pass named by `key`, for form and JSON input.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|pass| pass.as_str() == key)
    }
}

/// A processed paper published in the book.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PaperRecord {
    /// The row's immutable identity: an `AUTOINCREMENT` id that is never
    /// reused, so `(id)` names exactly one paper for as long as it exists —
    /// a slug is reused as soon as its row is gone, and `created_at` only
    /// distinguishes rows to the second. Records built before insertion
    /// carry 0 until the id is stamped back from the insert.
    pub id: i64,
    pub slug: String,
    pub title: String,
    pub authors: String,
    pub year: String,
    pub venue: String,
    pub doi: String,
    /// Relative to static/src, e.g. `papers/foo-bar.md`.
    pub markdown_path: String,
    /// ISO-8601 UTC.
    pub created_at: String,
}

/// A completed site-build attempt (latest first).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BuildRecord {
    pub id: i64,
    /// `success` | `error`.
    pub status: String,
    pub started_at: String,
    pub finished_at: String,
    pub message: String,
}

/// An ingestion handed to the background worker instead of running inside the
/// request that started it.
///
/// A paper with the AI passes on takes minutes, which is far too long for a
/// browser to wait on one response. The form answers immediately and the
/// browser watches the outcome from a page it may leave and come back to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IngestJob {
    pub id: i64,
    /// `paper` | `document` | `web`.
    pub kind: String,
    /// `queued` | `running` | `done` | `failed` | `abandoned`.
    pub status: String,
    pub created_at: String,
    pub started_at: String,
    pub finished_at: String,
    /// The slug the ingestion published, once the job is `done`.
    pub result_slug: String,
    /// Why it failed or was abandoned; empty while it is still open.
    pub message: String,
}

/// Metadata extracted from a PDF, without external lookups.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PaperMetadata {
    pub title: String,
    pub authors: Vec<String>,
    pub year: String,
    pub venue: String,
    pub doi: String,
}

/// Raw extracted content of a PDF.
#[derive(Debug, Clone)]
pub struct PaperText {
    pub title: String,
    pub full_text: String,
    pub metadata: PaperMetadata,
}

/// A fetched web article before persistence (extracted body is the content).
#[derive(Debug, Clone)]
pub struct FetchedArticle {
    pub url: String,
    pub title: String,
    pub body_markdown: String,
    /// ISO-8601 UTC.
    pub fetched_at: String,
}

/// A web article published in the book.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WebRecord {
    /// The row's immutable identity (see [`PaperRecord::id`]).
    pub id: i64,
    pub slug: String,
    pub url: String,
    pub title: String,
    /// Relative to static/src, e.g. `web/foo-bar.md`.
    pub markdown_path: String,
    /// ISO-8601 UTC.
    pub created_at: String,
}

/// An office document / e-book / Markdown-or-text file published in the
/// book (Pipeline C). Unlike papers and web articles it has no natural
/// unique key: a re-upload of *different* bytes gets a `-2`, `-3`, … slug
/// suffix, while byte-identical re-uploads are rejected through the
/// `content_digests` table (see [`DigestKind::Document`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DocumentRecord {
    /// The row's immutable identity (see [`PaperRecord::id`]).
    pub id: i64,
    pub slug: String,
    pub title: String,
    /// Source file format without the dot, e.g. `docx`, `pdf`, `md`.
    pub format: String,
    /// Relative to static/src, e.g. `documents/foo-bar.md`.
    pub markdown_path: String,
    /// ISO-8601 UTC.
    pub created_at: String,
}
