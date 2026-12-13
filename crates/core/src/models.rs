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

/// A processed paper published in the book.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PaperRecord {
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
    pub slug: String,
    pub title: String,
    /// Source file format without the dot, e.g. `docx`, `pdf`, `md`.
    pub format: String,
    /// Relative to static/src, e.g. `documents/foo-bar.md`.
    pub markdown_path: String,
    /// ISO-8601 UTC.
    pub created_at: String,
}
