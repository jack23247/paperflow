//! Processing engine: coordinates papers, documents, web articles and site
//! builds (port of `backend/orchestrator.py`).
//!
//! All operations that mutate the book tree share one global processing lock,
//! so paper processing and web-article publishing never run concurrently and
//! the staged-tree protocol ([`crate::site_coord::BookCoordinator`]) can
//! assume exclusive access. PDF extraction, LLM summarization, article
//! fetching and document conversion happen outside the lock; only the
//! stage/build/commit section holds it, keeping paper and web jobs strictly
//! serialized.
//!
//! Failure policy: any per-paper or per-article failure is
//! isolated and recorded; the live book is never corrupted — a failed job
//! simply leaves the previous commit in place.
//!
//! A crash between the database mutations and the commit is not an
//! in-process failure, so no rollback runs: every mutating operation
//! journals a snapshot of the record tables first
//! ([`Database::begin_publication`]), the commit resolves the journal
//! inside its critical section, and [`reconcile_publication`] settles
//! whatever a crash left behind at startup, before any write is accepted.
//!
//! The pipeline is synchronous (mirroring the Python original): the axum
//! handlers wrap the calls in `spawn_blocking`, so the std [`Mutex`] processing
//! lock is never held across an await point.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use paperflow_core::config::Settings;
use paperflow_core::db::{Database, JOURNAL_PHASE_ROLLING_BACK};
use paperflow_core::models::{
    AiPass, BuildRecord, DigestKind, DocumentRecord, FetchedArticle, PaperMetadata, PaperRecord,
    WebRecord,
};
use paperflow_core::text::{head, slugify};
use paperflow_core::timeutil::utc_now_iso;
use sha2::{Digest, Sha256};

use crate::ai::AiState;
use crate::converter::{ConverterClient, ConverterError};
use crate::documents::{
    build_document_markdown, document_title, extension_of, is_document_extension, is_native,
    DOCUMENT_EXTENSIONS,
};
use crate::md_clean::{self, MarkdownCleaner};
use crate::meta_repair::{weak_fields, MetadataRepairer};
use crate::pdf_extract::{build_paper_markdown, PdfDoc};
use crate::site_coord::{update_summary_md, BookCoordinator, BuildError};
use crate::summarize::Summarizer;
use crate::web_fetch::{build_web_markdown, fetch_article};

/// Injects web-article fetching into the pipeline (tests swap this out).
pub trait WebFetcher: Send + Sync {
    /// `(Some(article), "")` on success, `(None, error)` on failure.
    fn fetch(&self, url: &str) -> (Option<FetchedArticle>, String);
}

/// Injects the optional Markdown cleanup pass into the pipeline (tests swap
/// this out; the Python original duck-types `MarkdownCleaner`).
pub trait Cleaner: Send + Sync {
    /// Return the cleaned body, or `None` to publish the raw Markdown.
    fn clean(&self, body_markdown: &str) -> Option<String>;
}

/// Injects the optional metadata repair pass into the pipeline (tests swap
/// this out; the Python original duck-types `MetadataRepairer`).
pub trait Repairer: Send + Sync {
    /// Return repaired metadata, or `None` to keep the heuristic values.
    fn repair(
        &self,
        first_page: &str,
        raw_meta: &std::collections::BTreeMap<String, String>,
        meta: &PaperMetadata,
    ) -> Option<PaperMetadata>;
}

impl Cleaner for MarkdownCleaner {
    fn clean(&self, body_markdown: &str) -> Option<String> {
        MarkdownCleaner::clean(self, body_markdown)
    }
}

impl Repairer for MetadataRepairer {
    fn repair(
        &self,
        first_page: &str,
        raw_meta: &std::collections::BTreeMap<String, String>,
        meta: &PaperMetadata,
    ) -> Option<PaperMetadata> {
        MetadataRepairer::repair(self, first_page, raw_meta, meta)
    }
}

/// The production fetcher: [`crate::web_fetch::fetch_article`].
#[derive(Debug, Default, Clone, Copy)]
pub struct RealFetcher;

impl WebFetcher for RealFetcher {
    fn fetch(&self, url: &str) -> (Option<FetchedArticle>, String) {
        fetch_article(url)
    }
}

/// The submitted PDF could not be processed (corrupt, no pages, ...).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct PaperError(pub String);

/// A web article could not be fetched or produced no readable body.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct WebError(pub String);

/// A document could not be ingested. The variants carry the HTTP semantics
/// the API layer maps onto responses (Pipeline C: conversion failures reject
/// with a suitable error and never store partial content):
/// [`DocumentError::BadUpload`] -> 400, [`DocumentError::Unsupported`] ->
/// 415, [`DocumentError::TooLarge`] -> 413, [`DocumentError::Conversion`] ->
/// 422, [`DocumentError::ConverterUnavailable`] -> 502.
#[derive(Debug, thiserror::Error)]
pub enum DocumentError {
    /// The upload itself is malformed (empty file, no extension, no
    /// derivable title).
    #[error("{0}")]
    BadUpload(String),
    /// The extension is not a document format (PDFs are papers; unknown
    /// types are refused before anything else runs).
    #[error("{0}")]
    Unsupported(String),
    /// The file (or an archive inside it) exceeded a size/resource limit.
    #[error("{0}")]
    TooLarge(String),
    /// The converter sidecar rejected the file or failed to convert it.
    #[error("{0}")]
    Conversion(String),
    /// The converter sidecar could not be reached or misbehaved.
    #[error("{0}")]
    ConverterUnavailable(String),
}

impl DocumentError {
    /// Map a converter-client failure onto the pipeline-level variants.
    fn from_converter(err: ConverterError) -> Self {
        match err {
            ConverterError::Rejected { detail } => DocumentError::Conversion(detail),
            ConverterError::TooLarge { detail } => DocumentError::TooLarge(detail),
            ConverterError::Unreachable(detail) => DocumentError::ConverterUnavailable(detail),
            ConverterError::Failed { status, detail } => DocumentError::ConverterUnavailable(
                format!("converter failed (HTTP {status}): {detail}"),
            ),
            ConverterError::BadReply(detail) => DocumentError::ConverterUnavailable(detail),
        }
    }
}

/// Everything a pipeline operation can fail with; the API layer maps each
/// variant onto its documented HTTP status.
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    /// Unreadable/empty PDF or unreadable upload -> 400.
    #[error("{0}")]
    Paper(#[from] PaperError),
    /// A paper with the same DOI is already in the book -> 409 (the API
    /// builds the detail from the existing record). Boxed to keep the enum
    /// small (clippy::result_large_err): the record is only carried on this
    /// rare path.
    #[error("paper with DOI already stored")]
    DuplicatePaper(Box<PaperRecord>),
    /// The exact same PDF bytes are already stored as a paper -> 409. This is
    /// the dedup for uploads whose metadata carries no DOI, where a DOI match
    /// cannot fire; the API builds the detail from the existing record.
    #[error("identical PDF already stored")]
    DuplicateDigestPaper(Box<PaperRecord>),
    /// The exact same document bytes are already stored -> 409. Boxed as
    /// above.
    #[error("identical document already stored")]
    DuplicateDigestDocument(Box<DocumentRecord>),
    /// Unfetchable URL or empty article body -> 400.
    #[error("{0}")]
    Web(#[from] WebError),
    /// A document could not be ingested; see [`DocumentError`] for the
    /// per-variant HTTP semantics (400/415/413/422/502).
    #[error(transparent)]
    Document(#[from] DocumentError),
    /// A web article from the same URL is already in the book -> 409 (the API
    /// builds the detail from the existing record). Boxed as above.
    #[error("article from URL already stored")]
    DuplicateWeb(Box<WebRecord>),
    /// The item a replacement confirmation would overwrite is no longer the
    /// one the user saw: its row is gone or its slug now belongs to another
    /// item -> 409. The stored item is untouched; the confirmation must be
    /// issued again against the current state.
    #[error("the item being replaced has changed; reload the page and try again")]
    StaleReplacement,
    /// Site build/commit failure -> 500 (the paper/article stays unpublished).
    #[error("{0}")]
    Build(#[from] BuildError),
    #[error(transparent)]
    Db(#[from] paperflow_core::db::DbError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The stored item a replacement overwrites, bound to its identity.
///
/// A slug alone is not an identity: it is reused as soon as its row is
/// gone, so a confirmation left open while the original is deleted and its
/// slug taken by another item would destroy the *newer* item. The row's
/// `AUTOINCREMENT` id is the immutable identity — never reused, so it names
/// exactly one row for as long as it exists, even when two records share a
/// slug *and* a whole-second `created_at` — and a replacement whose target
/// no longer matches is rejected with [`PipelineError::StaleReplacement`]
/// instead of mutating whatever took the slug.
#[derive(Debug, Clone)]
pub struct ReplaceTarget {
    pub slug: String,
    /// The target row's immutable id, exactly as stored.
    pub id: i64,
}

impl ReplaceTarget {
    /// The target slug, for the slug-only identity checks inside the
    /// pipelines (a duplicate of the item being replaced is no conflict).
    fn slug(&self) -> &str {
        &self.slug
    }
}

/// Successful paper publication.
#[derive(Debug, Clone)]
pub struct PaperOutcome {
    pub paper: PaperRecord,
    pub reader_url: String,
    pub has_summary: bool,
}

/// Successful web-article publication.
#[derive(Debug, Clone)]
pub struct WebOutcome {
    pub web: WebRecord,
    pub reader_url: String,
}

/// Successful document publication.
#[derive(Debug, Clone)]
pub struct DocumentOutcome {
    pub document: DocumentRecord,
    pub reader_url: String,
}

/// Snapshot of the pipeline health for `GET /api/system/status`.
#[derive(Debug, Clone)]
pub struct StatusReport {
    pub ok: bool,
    pub processing: bool,
    pub paper_count: usize,
    pub document_count: i64,
    pub web_count: i64,
    pub last_build: Option<BuildRecord>,
    pub data_dir_bytes: u64,
    pub static_dir_bytes: u64,
}

/// Owns the processing lock and every mutation of the book tree.
pub struct Pipeline {
    settings: Settings,
    db: Arc<Database>,
    coordinator: BookCoordinator,
    lock: Mutex<()>,
    web_fetcher: Arc<dyn WebFetcher>,
    converter: Arc<ConverterClient>,
    /// Runtime state of the optional LLM passes: which are switched on, and
    /// whether the configured endpoint is answering.
    ai: AiState,
    summarizer: Option<Summarizer>,
    cleaner: Option<Arc<dyn Cleaner>>,
    repairer: Option<Arc<dyn Repairer>>,
}

impl Pipeline {
    /// Production pipeline: real fetcher and LLM components from the
    /// settings. The converter client is injected by the caller (the app
    /// factory) so tests can run against a fake transport.
    pub fn new(
        settings: Settings,
        db: Arc<Database>,
        coordinator: BookCoordinator,
        converter: Arc<ConverterClient>,
    ) -> Result<Self, PipelineError> {
        // The components are built whenever an endpoint is configured, *not*
        // when a pass happens to be on: the management page can switch a pass on
        // at runtime, and a component that was never built could not run. Which
        // passes actually run is decided per ingestion by `ai.enabled`.
        let configured = !settings.openai_base_url.trim().is_empty();
        let summarizer = configured.then(|| Summarizer::new(&settings));
        let cleaner =
            configured.then(|| Arc::new(MarkdownCleaner::new(&settings)) as Arc<dyn Cleaner>);
        let repairer =
            configured.then(|| Arc::new(MetadataRepairer::new(&settings)) as Arc<dyn Repairer>);
        let ai = AiState::new(settings.clone(), Arc::clone(&db));
        Ok(Self {
            settings,
            db,
            coordinator,
            lock: Mutex::new(()),
            web_fetcher: Arc::new(RealFetcher),
            converter,
            ai,
            summarizer,
            cleaner,
            repairer,
        })
    }

    /// Pipeline with injectable components (tests pass a [`WebFetcher`] stub
    /// and a [`ConverterClient`] over a fake transport; `None` LLM components
    /// disable the corresponding pass).
    // The argument count is the point: this is the single dependency-injection
    // seam, one parameter per replaceable component.
    #[allow(clippy::too_many_arguments)]
    pub fn with_components(
        settings: Settings,
        db: Arc<Database>,
        coordinator: BookCoordinator,
        web_fetcher: Arc<dyn WebFetcher>,
        converter: Arc<ConverterClient>,
        summarizer: Option<Summarizer>,
        cleaner: Option<Arc<dyn Cleaner>>,
        repairer: Option<Arc<dyn Repairer>>,
    ) -> Self {
        // Injected components are taken at face value: the caller has decided
        // they exist and should run, so no pass is gated off here.
        let ai = AiState::for_injected_components(settings.clone(), Arc::clone(&db));
        Self {
            settings,
            db,
            coordinator,
            lock: Mutex::new(()),
            web_fetcher,
            converter,
            ai,
            summarizer,
            cleaner,
            repairer,
        }
    }

    // --- read-only state ----------------------------------------------------------

    /// The runtime state of the optional LLM passes, for the management page
    /// and `GET /api/system/ai`.
    pub fn ai(&self) -> &AiState {
        &self.ai
    }

    /// The coordinator behind the pipeline — exposed for tests that must
    /// reach the commit machinery (fault injection, restart simulation).
    pub fn coordinator(&self) -> &BookCoordinator {
        &self.coordinator
    }

    /// Whether `pass` runs on the next ingestion.
    fn pass_enabled(&self, pass: AiPass) -> bool {
        self.ai.enabled(pass)
    }

    /// True while any processing job holds the processing lock.
    pub fn processing(&self) -> bool {
        self.lock.try_lock().is_err()
    }

    pub fn last_build(&self) -> Result<Option<BuildRecord>, PipelineError> {
        Ok(self.db.last_build()?)
    }

    pub fn status(&self) -> Result<StatusReport, PipelineError> {
        let last = self.db.last_build()?;
        let ok = last.as_ref().map(|b| b.status != "error").unwrap_or(true);
        Ok(StatusReport {
            ok,
            processing: self.processing(),
            paper_count: self.db.list_papers()?.len(),
            document_count: self.db.count_documents()?,
            web_count: self.db.count_webs()?,
            last_build: last,
            data_dir_bytes: dir_size(&self.settings.data_dir),
            static_dir_bytes: dir_size(&self.settings.static_dir),
        })
    }

    // --- startup ------------------------------------------------------------------

    /// Build the book at startup if it is missing or its theme is stale.
    ///
    /// A fresh `/static` volume contains only the source tree, so the reader
    /// (which serves `static/book` read-only) would have nothing to serve
    /// until the first upload or sync. Building the default book at startup
    /// makes it immediately available.
    ///
    /// The entrypoint re-syncs `static/theme` and the image-owned
    /// `static/src/index.md` from the image on every boot, so after an image
    /// upgrade that ships a new theme or a new index page, the already-built
    /// `static/book` still carries the old one until this check rebuilds it.
    /// Without those comparisons the reader would serve the stale CSS or the
    /// stale index page until the next content build.
    ///
    /// Failures are logged and swallowed: the first user action builds the
    /// book anyway, and a failed build must never prevent the API from coming
    /// up.
    pub fn ensure_initial_book(&self) {
        if self.startup_build_note().is_none() {
            return;
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        // A concurrent job may have finished first.
        let Some(note) = self.startup_build_note() else {
            return;
        };
        let work = match self.coordinator.stage() {
            Ok(work) => work,
            Err(exc) => {
                tracing::error!(
                    "Startup site build failed; the book will be built by the \
                     first upload or web-article publish: {exc}"
                );
                return;
            }
        };
        match self.build_and_commit(&work, &note) {
            Ok(()) => tracing::info!("Startup site build complete ({note})"),
            Err(exc) => {
                // build_and_commit already discarded the work dir.
                tracing::error!(
                    "Startup site build failed; the book will be built by the \
                     first upload or web-article publish: {exc}"
                );
            }
        }
    }

    /// Build note if the startup book needs (re)building, else `None`.
    ///
    /// Two staleness checks, both cheap:
    /// - **Upgrade refresh**: the generated site (including `manage.html`) is
    ///   rendered by the backend binary, so a book built by an older binary is
    ///   stale even when its theme matches — e.g. after an image upgrade that
    ///   changes the generator. The fingerprint recorded at the last successful
    ///   build detects this; books predating the mechanism (no record) always
    ///   trigger a refresh, and an un-fingerprintable binary is treated as
    ///   stale rather than silently trusted.
    /// - **Theme refresh**: a successful build copies `static/theme` verbatim
    ///   into `book/theme` (see [`crate::sitegen`]), so comparing the two
    ///   content fingerprints is an exact test for "the image's theme is newer
    ///   than the last build". A missing `book/theme` (older build)
    ///   fingerprints as empty and therefore always triggers a rebuild.
    fn startup_build_note(&self) -> Option<String> {
        let static_dir = self.coordinator.static_dir();
        let book = static_dir.join("book");
        if !book.is_dir() {
            return Some("initial build".to_string());
        }
        let upgrade_refresh = match (
            read_build_fingerprint(&self.settings.data_dir),
            binary_fingerprint().ok(),
        ) {
            (recorded, Some(current)) => recorded.as_deref() != Some(current.as_str()),
            (_, None) => true,
        };
        let theme_refresh =
            theme_fingerprint(&static_dir.join("theme")) != theme_fingerprint(&book.join("theme"));
        let seed_refresh = match read_seed_fingerprint(&self.settings.data_dir) {
            Some(recorded) => recorded != seed_index_fingerprint(static_dir),
            None => true,
        };
        let mut reasons = Vec::new();
        if upgrade_refresh {
            reasons.push("upgrade");
        }
        if theme_refresh {
            reasons.push("theme");
        }
        if seed_refresh {
            reasons.push("seed page");
        }
        if reasons.is_empty() {
            return None;
        }
        Some(format!("initial build ({} refresh)", reasons.join(" + ")))
    }

    // --- paper pipeline ----------------------------------------------------------

    /// The paper already stored from these exact bytes, if any.
    ///
    /// A digest row whose paper is gone is not a duplicate: the delete path
    /// purges digests, so this only guards against a half-removed row and
    /// lets the upload proceed rather than 409 on a phantom record.
    fn find_duplicate_paper(&self, digest: &str) -> Result<Option<PaperRecord>, PipelineError> {
        let Some(slug) = self.db.find_digest(DigestKind::Paper, digest)? else {
            return Ok(None);
        };
        Ok(self.db.get_paper(&slug)?)
    }

    /// The document already stored from these exact bytes, if any.
    fn find_duplicate_document(
        &self,
        digest: &str,
    ) -> Result<Option<DocumentRecord>, PipelineError> {
        let Some(slug) = self.db.find_digest(DigestKind::Document, digest)? else {
            return Ok(None);
        };
        Ok(self.db.get_document(&slug)?)
    }

    /// Process an uploaded PDF and publish it into the book.
    pub fn process_paper(&self, pdf_bytes: &[u8]) -> Result<PaperOutcome, PipelineError> {
        self.process_paper_inner(pdf_bytes, None)
    }

    /// Overwrite a paper: ingest these bytes as a replacement of `target`,
    /// removing the stored item only when the replacement commits.
    ///
    /// This is the replacement the duplicate page offers. The new item goes
    /// through dedup, the LLM passes and the staged build like any upload;
    /// the identity checks treat the item being replaced as no conflict,
    /// because its DOI and byte digest are the very keys being replaced, and
    /// a slug its metadata yields is reused, so an updated edition of the
    /// same paper keeps its URL. A failed replacement changes nothing: the
    /// stored paper, its file and its digest all stay. A target whose row
    /// is gone degrades to a plain ingestion; a target whose slug now
    /// belongs to a *different* item is rejected with
    /// [`PipelineError::StaleReplacement`] (see [`ReplaceTarget`]).
    pub fn replace_paper(
        &self,
        pdf_bytes: &[u8],
        target: &ReplaceTarget,
    ) -> Result<PaperOutcome, PipelineError> {
        if self.db.get_paper(&target.slug)?.is_none() {
            return self.process_paper(pdf_bytes);
        }
        self.process_paper_inner(pdf_bytes, Some(target.clone()))
    }

    /// The shared ingestion; `replace` names the stored item this run
    /// overwrites, if any.
    fn process_paper_inner(
        &self,
        pdf_bytes: &[u8],
        replace: Option<ReplaceTarget>,
    ) -> Result<PaperOutcome, PipelineError> {
        // The replace target's slug for the slug-only identity checks below.
        let replace_slug = replace.as_ref().map(|t| t.slug());
        if pdf_bytes.is_empty() {
            return Err(PaperError("empty upload".into()).into());
        }
        // 0. Byte-identity dedup. The digest covers the *uploaded bytes*, so
        //    LLM summarization/cleanup nondeterminism cannot affect it, and it
        //    runs before extraction: a re-upload of a file that is already in
        //    the book is rejected without parsing it or running any LLM pass.
        //    This is the dedup for papers whose metadata carries no DOI, where
        //    the DOI check below cannot fire. A match on the item being
        //    replaced is no conflict — those bytes are what it is being
        //    replaced with.
        let digest = digest_hex(pdf_bytes);
        if let Some(existing) = self.find_duplicate_paper(&digest)? {
            if replace_slug != Some(existing.slug.as_str()) {
                return Err(PipelineError::DuplicateDigestPaper(Box::new(existing)));
            }
        }

        // 1. Extract (no tree access, outside the lock). Plain text feeds the
        //    metadata heuristics and the summarizer; structured Markdown is
        //    what the reader page shows. One open document serves all three
        //    derivations (the Python original re-opened per call).
        let doc =
            PdfDoc::open(pdf_bytes).map_err(|e| PaperError(format!("could not read PDF: {e}")))?;
        let all_text = doc.extract_text();
        let mut body_markdown = doc
            .extract_markdown()
            .map_err(|e| PaperError(format!("could not read PDF: {e}")))?;
        let mut meta = doc
            .extract_metadata()
            .map_err(|e| PaperError(format!("could not read PDF: {e}")))?;

        // 2. Optional LLM repair of weak metadata (may be slow; still outside
        //    the lock). Only fields the heuristics left missing or at a junk
        //    default are asked for, and each reply value is validated, so the
        //    heuristic values can only ever be improved, never degraded. The
        //    repaired metadata must feed every later step — in particular the
        //    DOI dedup, so a recovered DOI can still trigger a 409.
        if self.pass_enabled(AiPass::MetadataRepair) {
            if let Some(repairer) = &self.repairer {
                match repairer.repair(&doc.first_page_text(), &doc.raw_info(), &meta) {
                    Some(repaired) => meta = repaired,
                    // `repair` also returns None when there was nothing weak to
                    // fix, so only warn when fields are still missing.
                    None if !weak_fields(&meta).is_empty() => {
                        tracing::warn!("Paper {} published with unrepaired metadata", meta.title);
                    }
                    None => {}
                }
            }
        }

        // 3. Early DOI dedup (fast fail before slow LLM passes; re-checked
        //    under `self.lock` before commit so concurrent uploads race-safe).
        //    The item being replaced carries the DOI by definition.
        if let Some(existing) = self.db.find_paper_by_doi(&meta.doi)? {
            if replace_slug != Some(existing.slug.as_str()) {
                return Err(PipelineError::DuplicatePaper(Box::new(existing)));
            }
        }

        let base_slug = slugify(&meta.title);

        // 4. Optional LLM summary (may be slow; still outside the lock).
        let mut summary: Option<String> = None;
        if self.pass_enabled(AiPass::Summarization) {
            if let Some(summarizer) = &self.summarizer {
                summary = summarizer.summarize(&meta.title, &all_text);
                if summary.is_none() {
                    tracing::warn!("Paper {base_slug} published without summary");
                }
            }
        }

        // 5. Optional LLM cleanup of the extracted Markdown body (may be
        //    slow; still outside the lock). A failed or suspicious reply
        //    keeps the raw body, so cleanup can never lose or alter content.
        //    An adjusted body is disclosed on the page; the measured notice
        //    against the original is published only while its own switch is
        //    on, so hiding it never hides that the text was adjusted.
        let mut body_adjusted = false;
        let mut cleanup_notice = None;
        if self.pass_enabled(AiPass::MarkdownCleanup) {
            if let Some(cleaner) = &self.cleaner {
                if let Some(cleaned) = cleaner.clean(&body_markdown) {
                    let notice = md_clean::cleanup_summary(&body_markdown, &cleaned);
                    body_adjusted = notice.is_some();
                    if self.pass_enabled(AiPass::CleanupSummary) {
                        cleanup_notice = notice;
                    }
                    body_markdown = cleaned;
                } else {
                    tracing::warn!("Paper {base_slug} published with raw Markdown");
                }
            }
        }

        // 6. Stage -> swap the rows -> write markdown -> build -> commit. The
        //    DB row is inserted before the build (inside the lock) because the
        //    SUMMARY refresh derives its paper list from the database; without
        //    the row the new paper would be missing from SUMMARY.md and its
        //    page would only appear after the *next* build. On failure the row
        //    is rolled back and, for a replacement, the replaced item
        //    restored, so the book and the database stay consistent.
        let has_summary = summary.is_some();
        let (slug, paper) = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            // The item being replaced is no conflict: it is the one this run
            // overwrites (same reasoning as the pre-lock checks).
            if let Some(existing) = self.db.find_paper_by_doi(&meta.doi)? {
                if replace_slug != Some(existing.slug.as_str()) {
                    return Err(PipelineError::DuplicatePaper(Box::new(existing)));
                }
            }
            // Race-safe re-check of the byte-identity dedup: a concurrent
            // upload may have claimed the digest since step 0.
            if let Some(existing) = self.find_duplicate_paper(&digest)? {
                if replace_slug != Some(existing.slug.as_str()) {
                    return Err(PipelineError::DuplicateDigestPaper(Box::new(existing)));
                }
            }
            // The replaced slug is about to be freed by this very commit, so
            // it does not block reusing its name.
            let slug = unique_slug(&self.db, &base_slug, replace_slug)?;
            let mut paper = PaperRecord {
                // The id is stamped back from the insert below.
                id: 0,
                slug: slug.clone(),
                title: meta.title.clone(),
                authors: meta.authors.join(", "),
                year: meta.year.clone(),
                venue: meta.venue.clone(),
                doi: meta.doi.clone(),
                markdown_path: format!("papers/{slug}.md"),
                created_at: utc_now_iso(),
            };
            // The stale-target check belongs here: under this lock and before
            // any mutation, the row at the target slug must still be the item
            // this run collided with. A slug is reused once its row is gone,
            // so a confirmation left open across a delete-and-reuse would
            // otherwise destroy the *newer* item (see [`ReplaceTarget`]).
            if let Some(target) = replace.as_ref() {
                if let Some(row) = self.db.get_paper(&target.slug)? {
                    if row.id != target.id {
                        return Err(PipelineError::StaleReplacement);
                    }
                }
            }
            // The state needed to put a replaced item back if this run fails,
            // read under the lock so no concurrent delete can slip in.
            let previous = match replace.as_ref() {
                Some(target) => Some((
                    self.db.get_paper_with_summary(&target.slug)?,
                    self.db.digest_of(DigestKind::Paper, &target.slug)?,
                )),
                None => None,
            };
            // Stage first: staging is fallible I/O, and no row exists yet, so
            // a staging failure leaves no database footprint at all — the
            // upload can simply be retried. Everything from here on sits
            // inside one rollback scope: on failure the work dir is discarded,
            // the new row and its digest are removed, and the replaced item
            // (if this scope had taken it out) is restored.
            let work = self.coordinator.stage()?;
            let result = (|| -> Result<(), PipelineError> {
                // Journal first: from here the database can run ahead of the
                // files, and a crash is reconciled at startup from this
                // snapshot (see `reconcile_publication`).
                self.db.begin_publication(if replace.is_some() {
                    "replace_paper"
                } else {
                    "publish_paper"
                })?;
                // The replaced row goes first: its slug and identity keys must
                // be free before the replacement claims them.
                if let Some(old) = replace_slug {
                    self.db.delete_paper(old)?;
                    self.db.delete_digests_for(DigestKind::Paper, old)?;
                }
                let paper_id = self.db.insert_paper(&paper, has_summary)?;
                paper.id = paper_id;
                // The digest is recorded with the row: publishing without one
                // would silently disable dedup for this paper.
                self.db
                    .record_digest(DigestKind::Paper, &digest, &slug, &paper.created_at)?;
                let papers_dir = work.join("static").join("src").join("papers");
                fs::create_dir_all(&papers_dir)?;
                fs::write(
                    papers_dir.join(format!("{slug}.md")),
                    build_paper_markdown(
                        &meta,
                        &body_markdown,
                        summary.as_deref(),
                        &paper.created_at,
                        body_adjusted,
                        cleanup_notice.as_deref(),
                    ),
                )?;
                // The replaced file leaves with the commit; when the slug is
                // reused, the write above already overwrote it.
                if let Some(old) = replace_slug.filter(|old| *old != slug.as_str()) {
                    let _ = fs::remove_file(papers_dir.join(format!("{old}.md")));
                }
                self.build_and_commit(&work, &format!("paper {slug}"))
            })();
            if let Err(exc) = result {
                // Record the rollback intent before touching rows: a crash
                // here must not let startup recovery read a retained
                // publication marker as "the new generation is authoritative"
                // while the database goes back (audit F18). Best effort — a
                // database that cannot record the intent cannot roll itself
                // back either.
                if let Err(intent) = self.db.set_publication_rolling_back() {
                    tracing::error!("could not record the rollback intent: {intent}");
                }
                self.coordinator.discard(&work);
                let _ = self.db.delete_digests_for(DigestKind::Paper, &slug);
                let _ = self.db.delete_paper(&slug);
                // Put the replaced item back, but only if this scope actually
                // took it out (best effort — a failing database cannot roll
                // itself back).
                if let Some((Some((old_paper, had_summary)), old_digest)) = previous {
                    if self.db.get_paper(&old_paper.slug)?.is_none() {
                        if let Err(rollback) = self.db.insert_paper(&old_paper, had_summary) {
                            tracing::error!("replacement rollback failed: {rollback}");
                        }
                    }
                    if let Some(old_digest) = old_digest {
                        if self
                            .db
                            .find_digest(DigestKind::Paper, &old_digest)?
                            .is_none()
                        {
                            if let Err(rollback) = self.db.record_digest(
                                DigestKind::Paper,
                                &old_digest,
                                &old_paper.slug,
                                &old_paper.created_at,
                            ) {
                                tracing::error!("replacement digest rollback failed: {rollback}");
                            }
                        }
                    }
                }
                return Err(exc);
            }
            (slug, paper)
        };

        Ok(PaperOutcome {
            paper,
            reader_url: format!("/papers/{slug}.html"),
            has_summary,
        })
    }

    /// Remove a paper from the book and the database. `Ok(false)` when unknown.
    pub fn delete_paper(&self, slug: &str) -> Result<bool, PipelineError> {
        // The lock is taken before the rollback snapshot: a rename that lands
        // between an unlocked read and the mutation would otherwise be
        // clobbered by the rollback restoring the stale row.
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some((paper, had_summary)) = self.db.get_paper_with_summary(slug)? else {
            return Ok(false);
        };
        // Remember the digest so a failed delete can restore it: forgetting it
        // would make the paper re-uploadable while it is still in the book.
        let digest = self.db.digest_of(DigestKind::Paper, slug)?;
        let work = self.coordinator.stage()?;
        let result = (|| -> Result<(), PipelineError> {
            self.db.begin_publication("delete_paper")?;
            let _ = fs::remove_file(
                work.join("static")
                    .join("src")
                    .join("papers")
                    .join(format!("{slug}.md")),
            );
            self.db.delete_paper(slug)?; // summary entries are rebuilt from the DB
                                         // Deleting the item makes those exact bytes uploadable again.
            self.db.delete_digests_for(DigestKind::Paper, slug)?;
            self.build_and_commit(&work, &format!("delete paper {slug}"))
        })();
        if let Err(exc) = result {
            // Record the rollback intent before touching rows (see the
            // publishing paths for why).
            if let Err(intent) = self.db.set_publication_rolling_back() {
                tracing::error!("could not record the rollback intent: {intent}");
            }
            self.coordinator.discard(&work);
            // Roll back: re-insert the row and its digest (best effort — a
            // failing database cannot roll itself back).
            if let Err(rollback) = self.db.insert_paper(&paper, had_summary) {
                tracing::error!("paper delete rollback failed: {rollback}");
            }
            if let Some(digest) = digest.as_deref() {
                if let Err(rollback) =
                    self.db
                        .record_digest(DigestKind::Paper, digest, slug, &paper.created_at)
                {
                    tracing::error!("paper digest rollback failed: {rollback}");
                }
            }
            return Err(exc);
        }
        Ok(true)
    }

    /// Rename a paper (title only; the slug and file name stay fixed).
    ///
    /// The markdown heading in the staged tree is rewritten and the database
    /// row updated before the build, so the rebuilt SUMMARY sections already
    /// carry the new title. Returns `Ok(false)` when the slug is unknown, and
    /// `Ok(true)` immediately when the title is unchanged (no rebuild needed).
    /// On failure the old title is restored.
    pub fn rename_paper(&self, slug: &str, title: &str) -> Result<bool, PipelineError> {
        // Snapshot under the lock (see [`Pipeline::delete_paper`]).
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some((paper, _)) = self.db.get_paper_with_summary(slug)? else {
            return Ok(false);
        };
        if title == paper.title {
            return Ok(true);
        }
        let work = self.coordinator.stage()?;
        let result = (|| -> Result<(), PipelineError> {
            self.db.begin_publication("rename_paper")?;
            rewrite_md_heading(
                &work
                    .join("static")
                    .join("src")
                    .join("papers")
                    .join(format!("{slug}.md")),
                title,
            )?;
            self.db.rename_paper(slug, title)?; // summary entries are rebuilt from the DB
            self.build_and_commit(&work, &format!("rename paper {slug}"))
        })();
        if let Err(exc) = result {
            // Record the rollback intent before touching rows (see the
            // publishing paths for why).
            if let Err(intent) = self.db.set_publication_rolling_back() {
                tracing::error!("could not record the rollback intent: {intent}");
            }
            self.coordinator.discard(&work);
            if let Err(rollback) = self.db.rename_paper(slug, &paper.title) {
                tracing::error!("paper rename rollback failed: {rollback}");
            }
            return Err(exc);
        }
        Ok(true)
    }

    // --- web article pipeline ------------------------------------------------------

    /// Fetch a web article by URL and publish it into the book.
    ///
    /// The extracted article body is the content itself, so (unlike papers)
    /// no LLM summarization or Markdown cleanup is applied. Fetching happens
    /// outside the lock; only the stage/build/commit section is serialized,
    /// matching the paper flow.
    pub fn publish_web_article(&self, url: &str) -> Result<WebOutcome, PipelineError> {
        self.publish_web_article_inner(url, None)
    }

    /// Overwrite a web article: fetch the URL again and publish it as a
    /// replacement of `target`, removing the stored item only when the
    /// replacement commits.
    ///
    /// See [`Pipeline::replace_paper`] for the shared semantics: the item
    /// being replaced is no conflict, a failed replacement changes nothing
    /// (a fetch that fails leaves the archived copy standing), a target
    /// whose row is gone degrades to a plain publication, and a stale target
    /// is rejected with [`PipelineError::StaleReplacement`].
    pub fn replace_web_article(
        &self,
        url: &str,
        target: &ReplaceTarget,
    ) -> Result<WebOutcome, PipelineError> {
        if self.db.get_web(&target.slug)?.is_none() {
            return self.publish_web_article(url);
        }
        self.publish_web_article_inner(url, Some(target.clone()))
    }

    /// The shared publication; `replace` names the stored item this run
    /// overwrites, if any.
    fn publish_web_article_inner(
        &self,
        url: &str,
        replace: Option<ReplaceTarget>,
    ) -> Result<WebOutcome, PipelineError> {
        // The replace target's slug for the slug-only identity checks below.
        let replace_slug = replace.as_ref().map(|t| t.slug());
        if let Some(existing) = self.db.find_web_by_url(url)? {
            if replace_slug != Some(existing.slug.as_str()) {
                return Err(PipelineError::DuplicateWeb(Box::new(existing)));
            }
        }
        // 1. Fetch + convert (network I/O, may take ~30 s; outside the lock).
        let (article, error) = self.web_fetcher.fetch(url);
        let Some(article) = article else {
            let message = if error.is_empty() {
                "could not fetch article"
            } else {
                error.as_str()
            };
            return Err(WebError(message.to_string()).into());
        };
        if !error.is_empty() {
            tracing::warn!("Web article {url} fetched with warning: {error}");
        }

        let base_slug = slugify(&article.title);
        // 2. Stage -> swap the rows -> write markdown -> build -> commit, as
        //    for papers: the row is inserted before the build because the
        //    SUMMARY refresh derives its web list from the database. On
        //    failure the row is rolled back and, for a replacement, the
        //    replaced article restored.
        let (slug, web) = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            // Re-check under the lock: the check above runs before the lock,
            // so a concurrent publish could have committed the same URL in the
            // meantime (all writes serialize on this lock). The item being
            // replaced is no conflict.
            if let Some(conflict) = self.db.find_web_by_url(url)? {
                if replace_slug != Some(conflict.slug.as_str()) {
                    return Err(PipelineError::DuplicateWeb(Box::new(conflict)));
                }
            }
            let slug = unique_web_slug(&self.db, &base_slug, replace_slug)?;
            let mut web = WebRecord {
                // The id is stamped back from the insert below.
                id: 0,
                slug: slug.clone(),
                url: article.url.clone(),
                title: article.title.clone(),
                markdown_path: format!("web/{slug}.md"),
                created_at: utc_now_iso(),
            };
            // The stale-target check (see [`Pipeline::process_paper_inner`]):
            // under this lock and before any mutation, the row at the target
            // slug must still be the item this run collided with.
            if let Some(target) = replace.as_ref() {
                if let Some(row) = self.db.get_web(&target.slug)? {
                    if row.id != target.id {
                        return Err(PipelineError::StaleReplacement);
                    }
                }
            }
            // The state needed to put a replaced article back if this run
            // fails, read under the lock.
            let previous = match replace.as_ref() {
                Some(target) => self.db.get_web(&target.slug)?,
                None => None,
            };
            // Stage first so a staging failure leaves no database footprint
            // (see [`Pipeline::process_paper`]); everything after it sits
            // inside one rollback scope.
            let work = self.coordinator.stage()?;
            let result = (|| -> Result<(), PipelineError> {
                // Journal first (see [`Pipeline::process_paper_inner`]).
                self.db.begin_publication(if replace.is_some() {
                    "replace_web"
                } else {
                    "publish_web"
                })?;
                // The replaced row goes first so its slug and URL are free
                // before the replacement claims them.
                if let Some(old) = replace_slug {
                    self.db.delete_web(old)?;
                }
                let web_id = self.db.insert_web_article(&web)?;
                web.id = web_id;
                let web_dir = work.join("static").join("src").join("web");
                fs::create_dir_all(&web_dir)?;
                fs::write(
                    web_dir.join(format!("{slug}.md")),
                    build_web_markdown(&web, &article.body_markdown),
                )?;
                // The replaced file leaves with the commit; a reused slug was
                // already overwritten by the write above.
                if let Some(old) = replace_slug.filter(|old| *old != slug.as_str()) {
                    let _ = fs::remove_file(web_dir.join(format!("{old}.md")));
                }
                self.build_and_commit(&work, &format!("web {slug}"))
            })();
            if let Err(exc) = result {
                // Record the rollback intent before touching rows: a crash
                // here must not let startup recovery read a retained
                // publication marker as "the new generation is authoritative"
                // while the database goes back (audit F18). Best effort — a
                // database that cannot record the intent cannot roll itself
                // back either.
                if let Err(intent) = self.db.set_publication_rolling_back() {
                    tracing::error!("could not record the rollback intent: {intent}");
                }
                self.coordinator.discard(&work);
                let _ = self.db.delete_web(&slug);
                // Put the replaced article back, but only if this scope
                // actually took it out (best effort).
                if let Some(old_web) = previous {
                    if self.db.get_web(&old_web.slug)?.is_none() {
                        if let Err(rollback) = self.db.insert_web_article(&old_web) {
                            tracing::error!("replacement rollback failed: {rollback}");
                        }
                    }
                }
                return Err(exc);
            }
            (slug, web)
        };

        Ok(WebOutcome {
            web,
            reader_url: format!("/web/{slug}.html"),
        })
    }

    /// Remove a web article from the book and the database. `Ok(false)` when unknown.
    pub fn delete_web_article(&self, slug: &str) -> Result<bool, PipelineError> {
        // Snapshot under the lock (see [`Pipeline::delete_paper`]).
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(web) = self.db.get_web(slug)? else {
            return Ok(false);
        };
        let work = self.coordinator.stage()?;
        let result = (|| -> Result<(), PipelineError> {
            self.db.begin_publication("delete_web")?;
            let _ = fs::remove_file(
                work.join("static")
                    .join("src")
                    .join("web")
                    .join(format!("{slug}.md")),
            );
            self.db.delete_web(slug)?; // summary entries are rebuilt from the DB
            self.build_and_commit(&work, &format!("delete web {slug}"))
        })();
        if let Err(exc) = result {
            // Record the rollback intent before touching rows (see the
            // publishing paths for why).
            if let Err(intent) = self.db.set_publication_rolling_back() {
                tracing::error!("could not record the rollback intent: {intent}");
            }
            self.coordinator.discard(&work);
            if let Err(rollback) = self.db.insert_web_article(&web) {
                tracing::error!("web delete rollback failed: {rollback}");
            }
            return Err(exc);
        }
        Ok(true)
    }

    /// Rename a web article (title only; the slug and file name stay fixed).
    ///
    /// Same protocol as [`Pipeline::rename_paper`]: the markdown heading is
    /// rewritten and the database row updated before the build so the rebuilt
    /// SUMMARY sections carry the new title. Returns `Ok(false)` when the slug
    /// is unknown, `Ok(true)` immediately when the title is unchanged.
    pub fn rename_web_article(&self, slug: &str, title: &str) -> Result<bool, PipelineError> {
        // Snapshot under the lock (see [`Pipeline::delete_paper`]).
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(web) = self.db.get_web(slug)? else {
            return Ok(false);
        };
        if title == web.title {
            return Ok(true);
        }
        let work = self.coordinator.stage()?;
        let result = (|| -> Result<(), PipelineError> {
            self.db.begin_publication("rename_web")?;
            rewrite_md_heading(
                &work
                    .join("static")
                    .join("src")
                    .join("web")
                    .join(format!("{slug}.md")),
                title,
            )?;
            self.db.rename_web(slug, title)?; // summary entries are rebuilt from the DB
            self.build_and_commit(&work, &format!("rename web {slug}"))
        })();
        if let Err(exc) = result {
            // Record the rollback intent before touching rows (see the
            // publishing paths for why).
            if let Err(intent) = self.db.set_publication_rolling_back() {
                tracing::error!("could not record the rollback intent: {intent}");
            }
            self.coordinator.discard(&work);
            if let Err(rollback) = self.db.rename_web(slug, &web.title) {
                tracing::error!("web rename rollback failed: {rollback}");
            }
            return Err(exc);
        }
        Ok(true)
    }

    // --- document pipeline ---------------------------------------------------------

    /// Ingest an uploaded document and publish it into the book.
    ///
    /// `.md`/`.txt` are stored as-is; the office formats and EPUB are
    /// converted by the converter sidecar (outside the lock, like paper
    /// extraction and article fetching). PDFs are not documents — they are
    /// refused here and belong to [`Pipeline::process_paper`].
    ///
    /// Documents have no natural unique key (no DOI/URL), so a re-upload of
    /// *different* bytes gets the next free slug suffix. Byte-identical
    /// re-uploads are still rejected: the digest of the uploaded bytes is the
    /// document's dedup key, checked before the (potentially slow) conversion.
    pub fn process_document(
        &self,
        filename: &str,
        bytes: &[u8],
    ) -> Result<DocumentOutcome, PipelineError> {
        self.process_document_inner(filename, bytes, None)
    }

    /// Overwrite a document: ingest these bytes as a replacement of
    /// `existing_slug`, removing the stored item only when the replacement
    /// commits.
    ///
    /// See [`Pipeline::replace_paper`] for the shared semantics: a failed
    /// conversion leaves the stored document untouched, a target whose row
    /// is gone degrades to a plain ingestion, and a stale target is
    /// rejected with [`PipelineError::StaleReplacement`].
    pub fn replace_document(
        &self,
        filename: &str,
        bytes: &[u8],
        target: &ReplaceTarget,
    ) -> Result<DocumentOutcome, PipelineError> {
        if self.db.get_document(&target.slug)?.is_none() {
            return self.process_document(filename, bytes);
        }
        self.process_document_inner(filename, bytes, Some(target.clone()))
    }

    /// The shared ingestion; `replace` names the stored item this run
    /// overwrites, if any.
    fn process_document_inner(
        &self,
        filename: &str,
        bytes: &[u8],
        replace: Option<ReplaceTarget>,
    ) -> Result<DocumentOutcome, PipelineError> {
        // The replace target's slug for the slug-only identity checks below.
        let replace_slug = replace.as_ref().map(|t| t.slug());
        if bytes.is_empty() {
            return Err(DocumentError::BadUpload("empty upload".into()).into());
        }
        let Some(ext) = extension_of(filename) else {
            return Err(
                DocumentError::BadUpload(format!("file has no extension: {filename:?}")).into(),
            );
        };
        if !is_document_extension(&ext) {
            return Err(DocumentError::Unsupported(format!(
                "unsupported document format .{ext}; allowed: {}",
                DOCUMENT_EXTENSIONS.join(", ")
            ))
            .into());
        }

        // 0. Byte-identity dedup, ahead of the converter round trip: a
        //    re-upload of a file that is already in the book is rejected
        //    without converting it. A match on the item being replaced is no
        //    conflict — those bytes are what it is being replaced with.
        let digest = digest_hex(bytes);
        if let Some(existing) = self.find_duplicate_document(&digest)? {
            if replace_slug != Some(existing.slug.as_str()) {
                return Err(PipelineError::DuplicateDigestDocument(Box::new(existing)));
            }
        }

        // 1. Obtain the content (outside the lock). Native formats skip the
        //    converter entirely and are stored as-is; the rest go through
        //    the sidecar, which enforces its own extension allowlist and
        //    size cap as a second boundary.
        let (title, body_markdown) = if is_native(&ext) {
            // Lossy decode on purpose: the file is user text, and a stray
            // invalid byte becomes U+FFFD rather than rejecting the upload.
            (
                document_title("", filename),
                String::from_utf8_lossy(bytes).into_owned(),
            )
        } else {
            let conversion = self
                .converter
                .convert(filename, bytes)
                .map_err(DocumentError::from_converter)?;
            if conversion.markdown.trim().is_empty() {
                // Zero content is a failed conversion, not a document.
                return Err(DocumentError::Conversion(
                    "converter produced no text for this file".into(),
                )
                .into());
            }
            (
                document_title(&conversion.title, filename),
                conversion.markdown,
            )
        };
        let title = title.trim();
        if title.is_empty() {
            return Err(DocumentError::BadUpload(
                "could not derive a title from the upload".into(),
            )
            .into());
        }
        let base_slug = slugify(title);
        if base_slug.is_empty() {
            return Err(
                DocumentError::BadUpload(format!("title {title:?} yields no usable slug")).into(),
            );
        }

        // 2. Stage -> swap the rows -> write markdown -> build -> commit, as
        //    for papers: the row is inserted before the build because the
        //    SUMMARY refresh derives its document list from the database. On
        //    failure the row is rolled back and, for a replacement, the
        //    replaced document restored.
        let (slug, document) = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            // Race-safe re-check: a concurrent upload may have claimed the
            // digest since step 0. The item being replaced is no conflict.
            if let Some(existing) = self.find_duplicate_document(&digest)? {
                if replace_slug != Some(existing.slug.as_str()) {
                    return Err(PipelineError::DuplicateDigestDocument(Box::new(existing)));
                }
            }
            let slug = unique_document_slug(&self.db, &base_slug, replace_slug)?;
            let mut document = DocumentRecord {
                // The id is stamped back from the insert below.
                id: 0,
                slug: slug.clone(),
                title: title.to_string(),
                format: ext,
                markdown_path: format!("documents/{slug}.md"),
                created_at: utc_now_iso(),
            };
            // The stale-target check (see [`Pipeline::process_paper_inner`]):
            // under this lock and before any mutation, the row at the target
            // slug must still be the item this run collided with.
            if let Some(target) = replace.as_ref() {
                if let Some(row) = self.db.get_document(&target.slug)? {
                    if row.id != target.id {
                        return Err(PipelineError::StaleReplacement);
                    }
                }
            }
            // The state needed to put a replaced document back if this run
            // fails, read under the lock.
            let previous = match replace.as_ref() {
                Some(target) => Some((
                    self.db.get_document(&target.slug)?,
                    self.db.digest_of(DigestKind::Document, &target.slug)?,
                )),
                None => None,
            };
            // Stage first so a staging failure leaves no database footprint
            // (see [`Pipeline::process_paper`]); everything after it sits
            // inside one rollback scope.
            let work = self.coordinator.stage()?;
            let result = (|| -> Result<(), PipelineError> {
                // Journal first (see [`Pipeline::process_paper_inner`]).
                self.db.begin_publication(if replace.is_some() {
                    "replace_document"
                } else {
                    "publish_document"
                })?;
                // The replaced row goes first so its slug and digest are free
                // before the replacement claims them.
                if let Some(old) = replace_slug {
                    self.db.delete_document(old)?;
                    self.db.delete_digests_for(DigestKind::Document, old)?;
                }
                let document_id = self.db.insert_document(&document)?;
                document.id = document_id;
                // Recorded with the row: publishing without a dedup key would
                // silently disable dedup for this document.
                self.db.record_digest(
                    DigestKind::Document,
                    &digest,
                    &slug,
                    &document.created_at,
                )?;
                let documents_dir = work.join("static").join("src").join("documents");
                fs::create_dir_all(&documents_dir)?;
                fs::write(
                    documents_dir.join(format!("{slug}.md")),
                    build_document_markdown(&document, &body_markdown),
                )?;
                // The replaced file leaves with the commit; a reused slug was
                // already overwritten by the write above.
                if let Some(old) = replace_slug.filter(|old| *old != slug.as_str()) {
                    let _ = fs::remove_file(documents_dir.join(format!("{old}.md")));
                }
                self.build_and_commit(&work, &format!("document {slug}"))
            })();
            if let Err(exc) = result {
                // Record the rollback intent before touching rows: a crash
                // here must not let startup recovery read a retained
                // publication marker as "the new generation is authoritative"
                // while the database goes back (audit F18). Best effort — a
                // database that cannot record the intent cannot roll itself
                // back either.
                if let Err(intent) = self.db.set_publication_rolling_back() {
                    tracing::error!("could not record the rollback intent: {intent}");
                }
                self.coordinator.discard(&work);
                let _ = self.db.delete_digests_for(DigestKind::Document, &slug);
                let _ = self.db.delete_document(&slug);
                // Put the replaced document back, but only if this scope
                // actually took it out (best effort).
                if let Some((Some(old_document), old_digest)) = previous {
                    if self.db.get_document(&old_document.slug)?.is_none() {
                        if let Err(rollback) = self.db.insert_document(&old_document) {
                            tracing::error!("replacement rollback failed: {rollback}");
                        }
                    }
                    if let Some(old_digest) = old_digest {
                        if self
                            .db
                            .find_digest(DigestKind::Document, &old_digest)?
                            .is_none()
                        {
                            if let Err(rollback) = self.db.record_digest(
                                DigestKind::Document,
                                &old_digest,
                                &old_document.slug,
                                &old_document.created_at,
                            ) {
                                tracing::error!("replacement digest rollback failed: {rollback}");
                            }
                        }
                    }
                }
                return Err(exc);
            }
            (slug, document)
        };

        Ok(DocumentOutcome {
            document,
            reader_url: format!("/documents/{slug}.html"),
        })
    }

    /// Remove a document from the book and the database. `Ok(false)` when
    /// unknown.
    pub fn delete_document(&self, slug: &str) -> Result<bool, PipelineError> {
        // The lock is taken before the rollback snapshot: a rename that lands
        // between an unlocked read and the mutation would otherwise be
        // clobbered by the rollback restoring the stale row.
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(document) = self.db.get_document(slug)? else {
            return Ok(false);
        };
        // Remember the digest so a failed delete can restore it: forgetting it
        // would make the document re-uploadable while it is still in the book.
        let digest = self.db.digest_of(DigestKind::Document, slug)?;
        let work = self.coordinator.stage()?;
        let result = (|| -> Result<(), PipelineError> {
            self.db.begin_publication("delete_document")?;
            let _ = fs::remove_file(
                work.join("static")
                    .join("src")
                    .join("documents")
                    .join(format!("{slug}.md")),
            );
            self.db.delete_document(slug)?; // summary entries are rebuilt from the DB
                                            // Deleting the item makes those exact bytes uploadable again.
            self.db.delete_digests_for(DigestKind::Document, slug)?;
            self.build_and_commit(&work, &format!("delete document {slug}"))
        })();
        if let Err(exc) = result {
            // Record the rollback intent before touching rows (see the
            // publishing paths for why).
            if let Err(intent) = self.db.set_publication_rolling_back() {
                tracing::error!("could not record the rollback intent: {intent}");
            }
            self.coordinator.discard(&work);
            // Roll back: re-insert the row and its digest (best effort — a
            // failing database cannot roll itself back).
            if let Err(rollback) = self.db.insert_document(&document) {
                tracing::error!("document delete rollback failed: {rollback}");
            }
            if let Some(digest) = digest.as_deref() {
                if let Err(rollback) =
                    self.db
                        .record_digest(DigestKind::Document, digest, slug, &document.created_at)
                {
                    tracing::error!("document digest rollback failed: {rollback}");
                }
            }
            return Err(exc);
        }
        Ok(true)
    }

    /// Rename a document (title only; the slug and file name stay fixed).
    ///
    /// Same protocol as [`Pipeline::rename_paper`]: the markdown heading is
    /// rewritten and the database row updated before the build so the rebuilt
    /// SUMMARY sections carry the new title. Returns `Ok(false)` when the
    /// slug is unknown, `Ok(true)` immediately when the title is unchanged.
    pub fn rename_document(&self, slug: &str, title: &str) -> Result<bool, PipelineError> {
        // Snapshot under the lock (see [`Pipeline::delete_paper`]).
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(document) = self.db.get_document(slug)? else {
            return Ok(false);
        };
        if title == document.title {
            return Ok(true);
        }
        let work = self.coordinator.stage()?;
        let result = (|| -> Result<(), PipelineError> {
            self.db.begin_publication("rename_document")?;
            rewrite_md_heading(
                &work
                    .join("static")
                    .join("src")
                    .join("documents")
                    .join(format!("{slug}.md")),
                title,
            )?;
            self.db.rename_document(slug, title)?; // summary entries are rebuilt from the DB
            self.build_and_commit(&work, &format!("rename document {slug}"))
        })();
        if let Err(exc) = result {
            // Record the rollback intent before touching rows (see the
            // publishing paths for why).
            if let Err(intent) = self.db.set_publication_rolling_back() {
                tracing::error!("could not record the rollback intent: {intent}");
            }
            self.coordinator.discard(&work);
            if let Err(rollback) = self.db.rename_document(slug, &document.title) {
                tracing::error!("document rename rollback failed: {rollback}");
            }
            return Err(exc);
        }
        Ok(true)
    }

    // --- internals -----------------------------------------------------------------

    /// Rebuild the book after a settings change.
    ///
    /// `manage.html` is a build artifact, so the AI tickboxes only show their
    /// new state once the book has been regenerated.
    pub fn rebuild_for_settings(&self, note: &str) -> Result<(), PipelineError> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let work = self.coordinator.stage()?;
        self.build_and_commit(&work, note)
    }

    /// Refresh SUMMARY managed sections, run the site generator, swap the book in.
    ///
    /// The build is recorded in the database in both the success and error
    /// cases so the admin UI always knows the last attempt.
    ///
    /// The SUMMARY entries are derived from the database, but the Markdown
    /// content lives in the static tree. When the two are out of sync — e.g.
    /// the static volume was recreated while the data volume and its rows
    /// survived — the rows whose files are absent would point SUMMARY at
    /// missing targets and fail the whole build, leaving the reader with no
    /// book at all. Such rows are skipped (with a warning) so every build
    /// reflects only the content that actually exists; the rows themselves
    /// are kept, so the admin UI can still list and clean them up.
    fn build_and_commit(&self, work: &Path, note: &str) -> Result<(), PipelineError> {
        let staged_src = work.join("static").join("src");
        let mut paper_entries: Vec<(String, String)> = Vec::new();
        for p in self.db.list_papers()? {
            if staged_src
                .join("papers")
                .join(format!("{}.md", p.slug))
                .is_file()
            {
                paper_entries.push((p.title, format!("papers/{}.md", p.slug)));
            } else {
                tracing::warn!(
                    "skipping paper {} in SUMMARY: markdown missing from the static tree",
                    p.slug
                );
            }
        }
        let mut document_entries: Vec<(String, String)> = Vec::new();
        for d in self.db.list_documents()? {
            if staged_src
                .join("documents")
                .join(format!("{}.md", d.slug))
                .is_file()
            {
                document_entries.push((d.title, format!("documents/{}.md", d.slug)));
            } else {
                tracing::warn!(
                    "skipping document {} in SUMMARY: markdown missing from the static tree",
                    d.slug
                );
            }
        }
        let mut web_entries: Vec<(String, String)> = Vec::new();
        for w in self.db.list_webs()? {
            if staged_src
                .join("web")
                .join(format!("{}.md", w.slug))
                .is_file()
            {
                web_entries.push((w.title, format!("web/{}.md", w.slug)));
            } else {
                tracing::warn!(
                    "skipping web article {} in SUMMARY: markdown missing from the static tree",
                    w.slug
                );
            }
        }
        update_summary_md(
            &staged_src.join("SUMMARY.md"),
            &paper_entries,
            &document_entries,
            &web_entries,
        )?;
        let started = utc_now_iso();
        let outcome = (|| -> Result<(), BuildError> {
            // The AI panel is snapshotted here so manage.html reflects the
            // switches as they are now; the probe behind it is cached.
            self.coordinator.build(work, Some(&self.ai.panel()))?;
            // The journal is resolved inside the commit's critical section,
            // before the publication marker goes — see
            // [`BookCoordinator::commit_resolving`] and
            // [`reconcile_publication`].
            self.coordinator.commit_resolving(work, || {
                self.db.resolve_publication().map_err(|exc| {
                    BuildError::msg(format!("could not resolve the publication journal: {exc}"))
                })
            })
        })();
        match outcome {
            Ok(()) => {
                self.coordinator.discard(work);
                self.db
                    .insert_build("success", &started, &utc_now_iso(), note)?;
                record_build_fingerprint(&self.settings.data_dir);
                record_seed_fingerprint(&self.settings.data_dir, self.coordinator.static_dir());
                Ok(())
            }
            Err(exc) => {
                self.coordinator.discard(work);
                let message = head(&format!("BuildError: {exc}"), 2000).to_string();
                self.db
                    .insert_build("error", &started, &utc_now_iso(), &message)?;
                tracing::error!("site build/commit failed ({note}): {message}");
                Err(PipelineError::Build(exc))
            }
        }
    }
}

/// Reconcile a publication the previous process left between the database
/// and the files, before any write is accepted.
///
/// A pipeline operation journals a snapshot of the record tables before its
/// first mutation ([`Database::begin_publication`]); a crash mid-operation
/// leaves that journal behind, and the journal's phase plus the filesystem
/// evidence decide what it means:
///
/// * phase `rolling_back`
///   ([`JOURNAL_PHASE_ROLLING_BACK`]): the failed operation was putting its
///   database changes back — the previous generation is authoritative, so
///   the snapshot is restored regardless of the marker. Startup recovery
///   has already retracted the files to that generation (see
///   [`BookCoordinator::new_with_journal`]);
/// * otherwise, a pending publication marker survived startup recovery
///   ([`BookCoordinator::recovery_saw_marker`]): the interrupted swap was
///   completed, so the live tree holds the new generation and the database
///   describes it — the journal is resolved;
/// * otherwise, no marker: no rename began, so the live tree is still the
///   previous generation while the database is ahead of it — the snapshot
///   is restored, putting the database back where the files are.
///
/// A blocked recovery (a failed compensation, see the coordinator) leaves
/// the journal untouched: commits are refused anyway, and the filesystem
/// truth is unknown. A failing resolve or revert blocks publication too —
/// the database cannot be trusted to build on until the state clears.
pub fn reconcile_publication(db: &Database, coordinator: &BookCoordinator) {
    let pending = match db.pending_publication() {
        Ok(pending) => pending,
        Err(exc) => {
            tracing::error!("could not read the publication journal: {exc}");
            return;
        }
    };
    let Some(op) = pending else {
        return;
    };
    if coordinator.publication_blocked() {
        tracing::warn!(
            "publication is blocked and the journal still holds the pending \
             '{op}' publication; leaving it for the operator to inspect"
        );
        return;
    }
    let phase = match db.publication_phase() {
        Ok(phase) => phase,
        Err(exc) => {
            tracing::error!("could not read the publication journal's phase: {exc}");
            return;
        }
    };
    let outcome = if phase.as_deref() == Some(JOURNAL_PHASE_ROLLING_BACK) {
        tracing::info!(
            "reverting the '{op}' publication interrupted by the last run: \
             its rollback was underway, so the previous generation is authoritative"
        );
        db.revert_publication()
    } else if coordinator.recovery_saw_marker() {
        tracing::info!(
            "resolving the '{op}' publication interrupted by the last run: \
             the swap completed, so database and files agree"
        );
        db.resolve_publication()
    } else {
        tracing::info!(
            "reverting the '{op}' publication interrupted by the last run: \
             the live tree is still the previous generation"
        );
        db.revert_publication()
    };
    if let Err(exc) = outcome {
        coordinator.block_publication(&format!("publication journal reconciliation failed: {exc}"));
    }
}

/// SHA-256 hex digest of an uploaded byte stream, the `content_digests` key.
///
/// Also the key the API stashes a rejected upload under, so that a duplicate
/// page can offer to replace the stored item without the browser having to
/// send the bytes a second time.
pub(crate) fn digest_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A free slug derived from `base`. `ignore` names an existing row whose
/// slug does not count as taken: a replacement's own target, which this
/// very commit is about to free.
fn unique_slug(db: &Database, base: &str, ignore: Option<&str>) -> Result<String, PipelineError> {
    let taken = |candidate: &str| -> Result<bool, PipelineError> {
        Ok(db
            .get_paper(candidate)?
            .is_some_and(|row| Some(row.slug.as_str()) != ignore))
    };
    if !taken(base)? {
        return Ok(base.to_string());
    }
    let mut counter = 2;
    while taken(&format!("{base}-{counter}"))? {
        counter += 1;
    }
    Ok(format!("{base}-{counter}"))
}

fn unique_web_slug(
    db: &Database,
    base: &str,
    ignore: Option<&str>,
) -> Result<String, PipelineError> {
    let taken = |candidate: &str| -> Result<bool, PipelineError> {
        Ok(db
            .get_web(candidate)?
            .is_some_and(|row| Some(row.slug.as_str()) != ignore))
    };
    if !taken(base)? {
        return Ok(base.to_string());
    }
    let mut counter = 2;
    while taken(&format!("{base}-{counter}"))? {
        counter += 1;
    }
    Ok(format!("{base}-{counter}"))
}

fn unique_document_slug(
    db: &Database,
    base: &str,
    ignore: Option<&str>,
) -> Result<String, PipelineError> {
    let taken = |candidate: &str| -> Result<bool, PipelineError> {
        Ok(db
            .get_document(candidate)?
            .is_some_and(|row| Some(row.slug.as_str()) != ignore))
    };
    if !taken(base)? {
        return Ok(base.to_string());
    }
    let mut counter = 2;
    while taken(&format!("{base}-{counter}"))? {
        counter += 1;
    }
    Ok(format!("{base}-{counter}"))
}

/// Rewrite the first `# ` heading of a generated Markdown document.
///
/// Both document builders emit the title as the first line (`# {title}`).
/// When the file is absent (see [`Pipeline::build_and_commit`] for the
/// out-of-sync case) or no longer starts with a level-1 heading, nothing is
/// written: the build then proceeds with the database title alone.
fn rewrite_md_heading(md_path: &Path, title: &str) -> std::io::Result<()> {
    if !md_path.is_file() {
        return Ok(());
    }
    let text = fs::read_to_string(md_path)?;
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_string).collect();
    if lines.is_empty() || !lines[0].starts_with("# ") {
        return Ok(());
    }
    let safe_title = title.replace('<', "&lt;").replace('>', "&gt;");
    lines[0] = format!("# {safe_title}\n");
    fs::write(md_path, lines.concat())
}

/// Recursive size of a directory tree in bytes (missing tree -> 0).
fn dir_size(path: &Path) -> u64 {
    if !path.exists() {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(children) = fs::read_dir(&dir) else {
            continue;
        };
        for child in children.filter_map(|entry| entry.ok()) {
            let path = child.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(meta) = child.metadata() {
                total += meta.len();
            }
        }
    }
    total
}

/// Content fingerprint of a theme tree: relative path -> sha256 hex.
///
/// Missing directory -> empty fingerprint (an older build without `book/theme`
/// therefore always triggers the startup refresh). Unreadable files are
/// skipped.
fn theme_fingerprint(theme_dir: &Path) -> std::collections::BTreeMap<String, String> {
    let mut fingerprint = std::collections::BTreeMap::new();
    if !theme_dir.is_dir() {
        return fingerprint;
    }
    let mut stack = vec![theme_dir.to_path_buf()];
    let mut files: Vec<PathBuf> = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(children) = fs::read_dir(&dir) else {
            continue;
        };
        for child in children.filter_map(|entry| entry.ok()) {
            let path = child.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    for path in files {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let digest = Sha256::digest(&bytes);
        let relative = path
            .strip_prefix(theme_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        fingerprint.insert(
            relative,
            digest.iter().map(|b| format!("{b:02x}")).collect(),
        );
    }
    fingerprint
}

/// Content fingerprint of the running backend binary: sha256 hex of its bytes.
///
/// The backend renders the whole generated site (including `manage.html`), so
/// an image upgrade that changes the generator invalidates every book built by
/// the previous binary. [`read_build_fingerprint`] compares the record of the
/// last successful build against this at startup.
fn binary_fingerprint() -> std::io::Result<String> {
    let bytes = fs::read(std::env::current_exe()?)?;
    let digest = Sha256::digest(&bytes);
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Path of the recorded build fingerprint: `<data_dir>/build-fingerprint`.
fn build_fingerprint_path(data_dir: &Path) -> PathBuf {
    data_dir.join("build-fingerprint")
}

/// The image-owned page under `static/src`, relative to that directory.
///
/// It is documentation rather than user content: nothing edits it through the
/// API, so the entrypoint re-syncs it from the image on every boot the way it
/// re-syncs the theme. Unlike the theme the book does not carry a copy of the
/// source, only the page rendered from it, which is why its digest is recorded
/// separately instead of compared against the book.
const SEED_INDEX: &str = "src/index.md";

/// Content fingerprint of the image-owned seed pages, sha256 hex.
///
/// A page that is missing or unreadable fingerprints as the digest of nothing,
/// so a seed that appears later counts as a change rather than as a match.
fn seed_index_fingerprint(static_dir: &Path) -> String {
    let bytes = fs::read(static_dir.join(SEED_INDEX)).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Path of the recorded seed fingerprint: `<data_dir>/seed-index-fingerprint`.
fn seed_fingerprint_path(data_dir: &Path) -> PathBuf {
    data_dir.join("seed-index-fingerprint")
}

/// The seed fingerprint recorded at the last successful build, if any.
fn read_seed_fingerprint(data_dir: &Path) -> Option<String> {
    fs::read_to_string(seed_fingerprint_path(data_dir))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Record the seed fingerprint after a successful build.
///
/// Like [`record_build_fingerprint`], only a successful build records: a
/// failure would otherwise leave the book believed current.
fn record_seed_fingerprint(data_dir: &Path, static_dir: &Path) {
    let fingerprint = seed_index_fingerprint(static_dir);
    if let Err(exc) = fs::write(seed_fingerprint_path(data_dir), &fingerprint) {
        tracing::warn!("could not record the seed-page fingerprint: {exc}");
    }
}

/// The fingerprint recorded at the last successful build, if any.
fn read_build_fingerprint(data_dir: &Path) -> Option<String> {
    fs::read_to_string(build_fingerprint_path(data_dir))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Record the current binary's fingerprint after a successful build.
///
/// Only successful builds record: a failed build would otherwise make the
/// startup check believe the stale book is current and never refresh it.
/// Recording failures are logged, never fatal — the next startup would simply
/// rebuild once more.
fn record_build_fingerprint(data_dir: &Path) {
    match binary_fingerprint() {
        Ok(fingerprint) => {
            if let Err(exc) = fs::write(build_fingerprint_path(data_dir), &fingerprint) {
                tracing::warn!("could not record the build fingerprint: {exc}");
            }
        }
        Err(exc) => {
            tracing::warn!("could not fingerprint the backend binary: {exc}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_size_sums_files_recursively() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), b"12345").unwrap();
        fs::create_dir_all(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/b.txt"), b"678").unwrap();
        assert_eq!(dir_size(dir.path()), 8);
        assert_eq!(dir_size(&dir.path().join("missing")), 0);
    }

    #[test]
    fn rewrite_heading_only_touches_level_one_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");

        // Missing file: nothing happens, no error.
        rewrite_md_heading(&path, "New").unwrap();
        assert!(!path.exists());

        // Level-1 first line: rewritten, rest preserved.
        fs::write(&path, "# Old\n\nbody line\n").unwrap();
        rewrite_md_heading(&path, "New").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "# New\n\nbody line\n");

        // Non-heading first line: untouched.
        fs::write(&path, "plain first line\n# Old\n").unwrap();
        rewrite_md_heading(&path, "New").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "plain first line\n# Old\n"
        );
    }

    #[test]
    fn theme_fingerprint_detects_changes() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("fonts")).unwrap();
        fs::write(dir.path().join("style.css"), b"body{}").unwrap();
        fs::write(dir.path().join("fonts/a.woff2"), b"aaaa").unwrap();

        let before = theme_fingerprint(dir.path());
        assert_eq!(before.len(), 2);
        assert!(before.contains_key("style.css"));
        assert!(before.contains_key("fonts/a.woff2"));

        // Identical tree fingerprints equal.
        let other = tempfile::tempdir().unwrap();
        fs::create_dir_all(other.path().join("fonts")).unwrap();
        fs::write(other.path().join("style.css"), b"body{}").unwrap();
        fs::write(other.path().join("fonts/a.woff2"), b"aaaa").unwrap();
        assert_eq!(before, theme_fingerprint(other.path()));

        // A changed file changes the fingerprint.
        fs::write(dir.path().join("style.css"), b"body{color:red}").unwrap();
        assert_ne!(before, theme_fingerprint(dir.path()));

        // Missing directory fingerprints empty.
        assert!(theme_fingerprint(&dir.path().join("nope")).is_empty());
    }

    #[test]
    fn binary_fingerprint_is_a_stable_hex_digest() {
        let first = binary_fingerprint().unwrap();
        let second = binary_fingerprint().unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn build_fingerprint_round_trips_through_its_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_build_fingerprint(dir.path()), None);
        record_build_fingerprint(dir.path());
        assert_eq!(
            read_build_fingerprint(dir.path()).as_deref(),
            Some(binary_fingerprint().unwrap().as_str())
        );
    }

    #[test]
    fn seed_fingerprint_detects_changes_to_the_index_page() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let index = src.join("index.md");

        // A missing page fingerprints as the digest of nothing.
        let absent = seed_index_fingerprint(dir.path());
        fs::write(&index, b"# Paperflow\n").unwrap();
        assert_ne!(absent, seed_index_fingerprint(dir.path()));

        // Identical content fingerprints equal, so a no-op boot stays a no-op.
        let recorded = seed_index_fingerprint(dir.path());
        assert_eq!(recorded, seed_index_fingerprint(dir.path()));
        assert_eq!(recorded.len(), 64);

        // A re-synced page changes the fingerprint.
        fs::write(&index, b"# Paperflow\n\nRewritten.\n").unwrap();
        assert_ne!(recorded, seed_index_fingerprint(dir.path()));

        // A page removed again is a change, not a match with "never had one".
        fs::remove_file(&index).unwrap();
        assert_ne!(recorded, seed_index_fingerprint(dir.path()));
    }

    #[test]
    fn seed_fingerprint_round_trips_through_its_file() {
        let data = tempfile::tempdir().unwrap();
        let static_dir = tempfile::tempdir().unwrap();
        let src = static_dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("index.md"), b"# Paperflow\n").unwrap();

        assert_eq!(read_seed_fingerprint(data.path()), None);
        record_seed_fingerprint(data.path(), static_dir.path());
        assert_eq!(
            read_seed_fingerprint(data.path()).as_deref(),
            Some(seed_index_fingerprint(static_dir.path()).as_str())
        );

        // A seed re-synced after the build no longer matches the record.
        fs::write(src.join("index.md"), b"# Paperflow\n\nRewritten.\n").unwrap();
        assert_ne!(
            read_seed_fingerprint(data.path()).as_deref(),
            Some(seed_index_fingerprint(static_dir.path()).as_str())
        );
    }
}
