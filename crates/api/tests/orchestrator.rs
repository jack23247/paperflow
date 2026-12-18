//! Tests for the Pipeline: papers, web articles and builds.
//!
//! Port of `backend/tests/test_orchestrator.py`. All tests are hermetic:
//! builds run the in-process site generator against the staged tree (see
//! `common`), and web-article fetching is injected via the `web_fetcher`
//! hook. The cleaner/repairer fakes go through the same trait seams the
//! production components use.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Mutex};

use common::{
    build_pdf, build_pdf_with_gap, make_workdir, ok_conversion, test_settings,
    FakeConverterTransport, SAMPLE_LINES,
};
use paperflow_api::converter::ConverterClient;
use paperflow_api::orchestrator::{
    reconcile_publication, Cleaner, DocumentError, Pipeline, PipelineError, Repairer,
    ReplaceTarget, WebFetcher,
};
use paperflow_api::site_coord::{BookCoordinator, Faults};
use paperflow_core::db::{Database, JOURNAL_PHASE_ROLLING_BACK};
use paperflow_core::models::{DigestKind, FetchedArticle, PaperMetadata, PaperRecord, WebRecord};
use tempfile::TempDir;

// --- Fakes ------------------------------------------------------------------------

/// The success fetcher the Python tests inject via `lambda u: (_article(u), "")`.
struct ArticleFetcher {
    title: &'static str,
}

impl WebFetcher for ArticleFetcher {
    fn fetch(&self, url: &str) -> (Option<FetchedArticle>, String) {
        (
            Some(FetchedArticle {
                url: url.to_string(),
                title: self.title.to_string(),
                body_markdown: "## Heading\n\nSome extracted body text.".to_string(),
                fetched_at: "2026-01-01T00:00:00Z".to_string(),
            }),
            String::new(),
        )
    }
}

/// The failing fetcher: `(None, "boom")`.
struct FailingFetcher;

impl WebFetcher for FailingFetcher {
    fn fetch(&self, _url: &str) -> (Option<FetchedArticle>, String) {
        (None, "boom".to_string())
    }
}

/// Duck-typed `MarkdownCleaner` that rewrites (or drops) a sentinel line.
struct FakeCleaner {
    mode: &'static str,
    received: Mutex<Vec<String>>,
}

impl FakeCleaner {
    fn new(mode: &'static str) -> Arc<Self> {
        Arc::new(Self {
            mode,
            received: Mutex::new(Vec::new()),
        })
    }

    fn received(&self) -> Vec<String> {
        self.received.lock().unwrap().clone()
    }
}

impl Cleaner for FakeCleaner {
    fn clean(&self, body_markdown: &str) -> Option<String> {
        self.received
            .lock()
            .unwrap()
            .push(body_markdown.to_string());
        if self.mode == "none" {
            return None;
        }
        assert!(
            body_markdown.contains("Zeta raw sentinel line."),
            "cleaner must see the raw extracted body"
        );
        Some(body_markdown.replace("Zeta raw sentinel line.", "Zeta cleaned sentinel line."))
    }
}

/// The field replacements a [`FakeRepairer`] applies (the Python
/// `dataclasses.replace(meta, **replacements)` calls).
enum Replacement {
    /// A failed repair: keep the heuristic values.
    None,
    /// The four weak fields filled in (title stays).
    Full {
        authors: Vec<String>,
        year: String,
        venue: String,
        doi: String,
    },
    /// Only the DOI recovered (the duplicate-rejection scenario).
    Doi(String),
}

/// Duck-typed `MetadataRepairer` that applies fixed field replacements.
struct FakeRepairer {
    replacement: Replacement,
    received: Mutex<Vec<PaperMetadata>>,
}

impl FakeRepairer {
    fn new(replacement: Replacement) -> Arc<Self> {
        Arc::new(Self {
            replacement,
            received: Mutex::new(Vec::new()),
        })
    }

    fn received(&self) -> Vec<PaperMetadata> {
        self.received.lock().unwrap().clone()
    }
}

impl Repairer for FakeRepairer {
    fn repair(
        &self,
        _first_page: &str,
        _raw_meta: &BTreeMap<String, String>,
        meta: &PaperMetadata,
    ) -> Option<PaperMetadata> {
        self.received.lock().unwrap().push(meta.clone());
        match &self.replacement {
            Replacement::None => None,
            Replacement::Full {
                authors,
                year,
                venue,
                doi,
            } => Some(PaperMetadata {
                title: meta.title.clone(),
                authors: authors.clone(),
                year: year.clone(),
                venue: venue.clone(),
                doi: doi.clone(),
            }),
            Replacement::Doi(doi) => Some(PaperMetadata {
                doi: doi.clone(),
                ..meta.clone()
            }),
        }
    }
}

// --- Harness ------------------------------------------------------------------------

/// The conftest trio (settings + db + coordinator) plus a wired pipeline.
struct Harness {
    _temp: TempDir,
    settings: paperflow_core::config::Settings,
    db: Arc<Database>,
    pipeline: Pipeline,
}

fn harness(
    fetcher: Arc<dyn WebFetcher>,
    cleaner: Option<Arc<dyn Cleaner>>,
    repairer: Option<Arc<dyn Repairer>>,
) -> Harness {
    // The converter is not involved in paper/web tests: a transport with an
    // empty script panics on any call, so an unexpected conversion fails the
    // test loudly.
    harness_with_converter(fetcher, cleaner, repairer, converter_client(vec![]))
}

/// Harness with an injected converter transport (document tests). The
/// transport handle is returned so tests can assert the recorded calls.
fn doc_harness(
    responses: Vec<Result<(u16, String), String>>,
) -> (Harness, Arc<FakeConverterTransport>) {
    let transport = FakeConverterTransport::new(responses);
    // Two-step binding: pin the concrete Arc first, then coerce at the
    // binding — the trait-object type must not leak into Arc::clone's
    // generic inference.
    let concrete: Arc<FakeConverterTransport> = Arc::clone(&transport);
    let dyn_transport: Arc<dyn paperflow_api::converter::ConverterTransport> = concrete;
    let client = Arc::new(ConverterClient::with_transport(
        "http://converter.test",
        dyn_transport,
    ));
    let h = harness_with_converter(Arc::new(NoopFetcher), None, None, client);
    (h, transport)
}

fn converter_client(responses: Vec<Result<(u16, String), String>>) -> Arc<ConverterClient> {
    Arc::new(ConverterClient::with_transport(
        "http://converter.test",
        FakeConverterTransport::new(responses),
    ))
}

fn harness_with_converter(
    fetcher: Arc<dyn WebFetcher>,
    cleaner: Option<Arc<dyn Cleaner>>,
    repairer: Option<Arc<dyn Repairer>>,
    converter: Arc<ConverterClient>,
) -> Harness {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let settings = test_settings(&workdir);
    let db = Arc::new(Database::open(&settings.data_dir.join("paperflow.db")).unwrap());
    let coordinator = BookCoordinator::new(&settings).unwrap();
    let pipeline = Pipeline::with_components(
        settings.clone(),
        Arc::clone(&db),
        coordinator,
        fetcher,
        converter,
        None,
        cleaner,
        repairer,
    );
    Harness {
        _temp: temp,
        settings,
        db,
        pipeline,
    }
}

fn default_harness() -> Harness {
    harness(
        Arc::new(ArticleFetcher {
            title: "My Article",
        }),
        None,
        None,
    )
}

fn paper_harness() -> Harness {
    harness(Arc::new(NoopFetcher), None, None)
}

struct NoopFetcher;

impl WebFetcher for NoopFetcher {
    fn fetch(&self, _url: &str) -> (Option<FetchedArticle>, String) {
        (None, "no fetcher".to_string())
    }
}

fn read(path: &std::path::Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The work dir after a commit must hold no scratch state (Python asserts
/// `list(settings.work_dir.iterdir()) == []` / no `*/static` staged dirs).
fn assert_work_clean(harness: &Harness) {
    let work = harness.settings.work_dir();
    if !work.exists() {
        return;
    }
    for entry in fs::read_dir(&work).unwrap() {
        let path = entry.unwrap().path();
        assert!(
            !path.join("static").exists(),
            "stale staged work dir left behind: {}",
            path.display()
        );
    }
}

// --- TestProcessPaper ----------------------------------------------------------------

#[test]
fn happy_path_publishes_paper() {
    let h = paper_harness();
    let pdf = build_pdf(
        &SAMPLE_LINES,
        Some("Attention Is All You Need"),
        Some("A. Singh, B. Lee"),
    );
    let outcome = h.pipeline.process_paper(&pdf).unwrap();

    assert_eq!(outcome.paper.title, "Attention Is All You Need");
    assert_eq!(outcome.paper.authors, "A. Singh, B. Lee");
    assert_eq!(outcome.paper.year, "2017");
    assert_eq!(outcome.paper.doi, "10.1234/abc.def.2017.001");
    assert!(!outcome.has_summary);
    assert_eq!(
        outcome.reader_url,
        format!("/papers/{}.html", outcome.paper.slug)
    );

    // Markdown landed in the live tree and the built site was swapped in.
    let md = h
        .settings
        .static_dir
        .join("src")
        .join("papers")
        .join(format!("{}.md", outcome.paper.slug));
    assert!(md.is_file());
    let built_page = h
        .settings
        .static_dir
        .join("book")
        .join("papers")
        .join(format!("{}.html", outcome.paper.slug));
    assert!(built_page.is_file());
    // The new paper is listed in the live SUMMARY.md *immediately*: its page
    // must be servable right after upload, not only after the next build
    // (regression: the DB row must exist before the build so the SUMMARY
    // refresh can include the paper).
    let summary = read(&h.settings.static_dir.join("src").join("SUMMARY.md"));
    assert!(summary.contains(&format!(
        "- [{}](papers/{}.md)",
        outcome.paper.title, outcome.paper.slug
    )));
    // The paper is registered in the database and stays registered after a
    // successful build.
    assert!(h.db.get_paper(&outcome.paper.slug).unwrap().is_some());
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "success");
    // No scratch work directory is left behind after a commit.
    assert_work_clean(&h);
}

#[test]
fn empty_upload_rejected() {
    let h = paper_harness();
    let err = h.pipeline.process_paper(b"").unwrap_err();
    match err {
        PipelineError::Paper(e) => assert!(e.0.contains("empty"), "{e}"),
        other => panic!("expected PaperError, got {other:?}"),
    }
    assert!(h.db.last_build().unwrap().is_none());
}

#[test]
fn corrupt_pdf_rejected() {
    let h = paper_harness();
    let err = h.pipeline.process_paper(b"this is not a pdf").unwrap_err();
    match err {
        PipelineError::Paper(e) => assert!(e.0.contains("could not read PDF"), "{e}"),
        other => panic!("expected PaperError, got {other:?}"),
    }
    assert!(h.db.last_build().unwrap().is_none());
}

#[test]
fn duplicate_doi_rejected() {
    let h = paper_harness();
    let pdf = build_pdf(
        &SAMPLE_LINES,
        Some("Attention Is All You Need"),
        Some("A. Singh, B. Lee"),
    );
    let first = h.pipeline.process_paper(&pdf).unwrap();
    // A different PDF carrying the same DOI: the byte-identity dedup must not
    // fire, so the DOI check is what rejects it. Re-uploading the very same
    // bytes is covered by duplicate_bytes_rejected.
    let other = build_pdf(
        &[
            "Attention Is All You Need",
            "A. Singh, B. Lee",
            "2017",
            "DOI: 10.1234/abc.def.2017.001",
            "Proceedings of the 5th Cool Conference",
            "An extra body line.",
        ],
        Some("Attention Is All You Need"),
        Some("A. Singh, B. Lee"),
    );
    assert_ne!(other, pdf, "the fixture must differ in bytes");
    let err = h.pipeline.process_paper(&other).unwrap_err();
    match err {
        PipelineError::DuplicatePaper(existing) => {
            assert_eq!(existing.slug, first.paper.slug)
        }
        other => panic!("expected DuplicatePaperError, got {other:?}"),
    }
}

#[test]
fn duplicate_bytes_rejected_without_a_doi() {
    // The regression this fixes: a paper with no DOI in its metadata used to be
    // ingested twice (the slug just gained a `-2` suffix), so re-uploading an
    // already-uploaded paper looked like a success.
    let h = paper_harness();
    let pdf = build_pdf(
        &["No DOI In Here", "A. Singh", "2017", "Some body text."],
        Some("Undelegated Paper"),
        Some("A. Singh"),
    );
    let first = h.pipeline.process_paper(&pdf).unwrap();
    assert!(first.paper.doi.is_empty(), "the fixture must carry no DOI");

    let err = h.pipeline.process_paper(&pdf).unwrap_err();
    match err {
        PipelineError::DuplicateDigestPaper(existing) => {
            assert_eq!(existing.slug, first.paper.slug)
        }
        other => panic!("expected DuplicateDigestPaper, got {other:?}"),
    }
    // Still exactly one paper, and no digest left behind for a second one.
    assert_eq!(h.db.list_papers().unwrap().len(), 1);
}

#[test]
fn different_bytes_with_the_same_title_still_get_distinct_slugs() {
    // Byte-identity dedup must not swallow genuinely different documents that
    // happen to share a title.
    let h = paper_harness();
    let pdf_a = build_pdf_with_gap(&["Same Title", "body a"], None, None, 48);
    let pdf_b = build_pdf_with_gap(&["Same Title", "body b"], None, None, 48);
    let first = h.pipeline.process_paper(&pdf_a).unwrap();
    let second = h.pipeline.process_paper(&pdf_b).unwrap();
    assert_eq!(second.paper.slug, format!("{}-2", first.paper.slug));
}

#[test]
fn deleting_a_paper_makes_its_bytes_uploadable_again() {
    let h = paper_harness();
    let pdf = build_pdf(&["Reuploadable Paper", "body"], None, None);
    let outcome = h.pipeline.process_paper(&pdf).unwrap();
    let slug = outcome.paper.slug.clone();
    assert!(h.pipeline.delete_paper(&slug).unwrap());

    // The digest went with the row, so the same bytes publish cleanly.
    let again = h.pipeline.process_paper(&pdf).unwrap();
    assert_eq!(again.paper.slug, slug);
}

#[test]
fn a_failed_build_leaves_no_digest_behind() {
    // Otherwise a build failure would permanently block a retry of those bytes.
    let h = paper_harness();
    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();

    let pdf = build_pdf(&["Will Fail To Build", "body"], None, None);
    assert!(matches!(
        h.pipeline.process_paper(&pdf).unwrap_err(),
        PipelineError::Build(_)
    ));
    assert_eq!(h.db.list_papers().unwrap().len(), 0);
    // The theme is back, so the same upload now succeeds.
    fs::write(
        h.settings.static_dir.join("theme").join("style.css"),
        "body { margin: 0 }",
    )
    .unwrap();
    assert!(h.pipeline.process_paper(&pdf).is_ok());
}

#[test]
fn slug_collision_gets_suffix() {
    let h = paper_harness();
    // The title sits in its own paragraph (no info dictionary to read it
    // from), so both uploads carry the same heuristic title and collide.
    let pdf_a = build_pdf_with_gap(&["Same Title", "body a"], None, None, 48);
    let pdf_b = build_pdf_with_gap(&["Same Title", "body b"], None, None, 48);
    let first = h.pipeline.process_paper(&pdf_a).unwrap();
    let second = h.pipeline.process_paper(&pdf_b).unwrap();
    assert_eq!(second.paper.slug, format!("{}-2", first.paper.slug));
    assert!(h.db.get_paper(&second.paper.slug).unwrap().is_some());
}

#[test]
fn failed_build_does_not_publish_and_never_corrupts_book() {
    // Delete the live theme CSS: stage() copies the whole live tree into the
    // work dir, and the generator refuses to build without it. (Unlike
    // SUMMARY.md, the pipeline never regenerates the theme.)
    let h = paper_harness();
    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();

    let pdf = build_pdf(&["Will Fail To Build", "body"], None, None);
    let err = h.pipeline.process_paper(&pdf).unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");

    // No paper published, no live-tree mutation, no leftover DB row, and the
    // failed build attempt is recorded.
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "error");
    let papers_dir = h.settings.static_dir.join("src").join("papers");
    assert!(fs::read_dir(papers_dir).unwrap().next().is_none());
    assert!(h.db.list_papers().unwrap().is_empty());
    assert_work_clean(&h);
}

// --- Staging-failure rollback -----------------------------------------------------------

/// Sabotage staging by replacing the work dir with a plain file: every
/// `stage()` call then fails deterministically at `create_dir_all` (which
/// hits a non-directory) without depending on process permissions.
fn break_staging(h: &Harness) {
    let work = h.settings.work_dir();
    fs::remove_dir_all(&work).unwrap();
    fs::write(&work, b"not a directory").unwrap();
}

fn fix_staging(h: &Harness) {
    let work = h.settings.work_dir();
    fs::remove_file(&work).unwrap();
    fs::create_dir_all(&work).unwrap();
}

#[test]
fn a_staging_failure_leaves_no_paper_row_or_digest_behind() {
    let h = paper_harness();
    break_staging(&h);

    let pdf = build_pdf(&["Staging Will Fail", "body"], None, None);
    let err = h.pipeline.process_paper(&pdf).unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");

    // Neither the row nor its dedup digest survives: the same bytes can be
    // uploaded again as soon as staging works. (Regression: staging used to
    // sit outside the rollback, and a ghost row plus digest blocked the
    // retry as a duplicate of a file that was never written.)
    assert!(h.db.list_papers().unwrap().is_empty());
    fix_staging(&h);
    assert!(h.pipeline.process_paper(&pdf).is_ok());
}

#[test]
fn a_staging_failure_leaves_no_web_row_behind() {
    let h = default_harness();
    break_staging(&h);

    let err = h
        .pipeline
        .publish_web_article("https://example.com/staging")
        .unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");
    assert!(h
        .db
        .find_web_by_url("https://example.com/staging")
        .unwrap()
        .is_none());
    fix_staging(&h);
    assert!(h
        .pipeline
        .publish_web_article("https://example.com/staging")
        .is_ok());
}

#[test]
fn a_staging_failure_leaves_no_document_row_or_digest_behind() {
    let (h, _converter) = doc_harness(vec![]);
    break_staging(&h);

    // A native format skips the converter, so staging is the failure point.
    let err = h
        .pipeline
        .process_document("note.md", b"# Note\n\nbody\n")
        .unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");
    assert!(h.db.list_documents().unwrap().is_empty());
    fix_staging(&h);
    assert!(h
        .pipeline
        .process_document("note.md", b"# Note\n\nbody\n")
        .is_ok());
}

// --- Replacement safety -------------------------------------------------------------------

/// A fetcher that answers the first URL it sees and fails every later fetch,
/// so a published article can be replaced by a fetch that goes down.
struct OnceFetcher {
    title: &'static str,
    calls: Mutex<usize>,
}

impl WebFetcher for OnceFetcher {
    fn fetch(&self, url: &str) -> (Option<FetchedArticle>, String) {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        if *calls == 1 {
            (
                Some(FetchedArticle {
                    url: url.to_string(),
                    title: self.title.to_string(),
                    body_markdown: "## Heading\n\nSome extracted body text.".to_string(),
                    fetched_at: "2026-01-01T00:00:00Z".to_string(),
                }),
                String::new(),
            )
        } else {
            (None, "the site is down".to_string())
        }
    }
}

#[test]
fn a_replacement_that_cannot_be_extracted_keeps_the_original() {
    let h = paper_harness();
    let pdf = build_pdf(&["Original Paper", "body"], None, None);
    let first = h.pipeline.process_paper(&pdf).unwrap();

    // Garbage bytes: the replacement fails at extraction, before anything is
    // deleted.
    let target = ReplaceTarget {
        slug: first.paper.slug.clone(),
        id: first.paper.id,
    };
    let err = h
        .pipeline
        .replace_paper(b"not a pdf at all", &target)
        .unwrap_err();
    assert!(matches!(err, PipelineError::Paper(_)), "{err:?}");

    // The stored paper is untouched: the row and its file survive, and the
    // original bytes are still recognised as stored (the digest survived).
    assert!(h.db.get_paper(&first.paper.slug).unwrap().is_some());
    let md = h
        .settings
        .static_dir
        .join("src")
        .join("papers")
        .join(format!("{}.md", first.paper.slug));
    assert!(
        md.is_file(),
        "the stored markdown must survive a failed replacement"
    );
    let dup = h.pipeline.process_paper(&pdf).unwrap_err();
    assert!(
        matches!(dup, PipelineError::DuplicateDigestPaper(_)),
        "{dup:?}"
    );
    assert_work_clean(&h);
}

#[test]
fn a_web_replacement_whose_fetch_fails_keeps_the_archived_copy() {
    let h = harness(
        Arc::new(OnceFetcher {
            title: "Archived Article",
            calls: Mutex::new(0),
        }),
        None,
        None,
    );
    let url = "https://example.com/archive";
    let first = h.pipeline.publish_web_article(url).unwrap();

    // The site is down for the replacement fetch.
    let target = ReplaceTarget {
        slug: first.web.slug.clone(),
        id: first.web.id,
    };
    let err = h.pipeline.replace_web_article(url, &target).unwrap_err();
    assert!(matches!(err, PipelineError::Web(_)), "{err:?}");

    // The archived copy survives, file and row alike.
    assert!(h.db.get_web(&first.web.slug).unwrap().is_some());
    let md = h
        .settings
        .static_dir
        .join("src")
        .join("web")
        .join(format!("{}.md", first.web.slug));
    assert!(
        md.is_file(),
        "the archived markdown must survive a failed replacement"
    );
    assert_work_clean(&h);
}

#[test]
fn a_document_replacement_whose_conversion_fails_keeps_the_original() {
    // The converter script fails every call, so a converted replacement
    // cannot succeed; the first document is native and skips the converter.
    let (h, _converter) = doc_harness(vec![Err("the sidecar is down".to_string())]);
    let first = h
        .pipeline
        .process_document("note.md", b"# Note\n\nbody\n")
        .unwrap();

    let target = ReplaceTarget {
        slug: first.document.slug.clone(),
        id: first.document.id,
    };
    let err = h
        .pipeline
        .replace_document("deck.docx", b"bytes", &target)
        .unwrap_err();
    assert!(matches!(err, PipelineError::Document(_)), "{err:?}");

    assert!(h.db.get_document(&first.document.slug).unwrap().is_some());
    let md = h
        .settings
        .static_dir
        .join("src")
        .join("documents")
        .join(format!("{}.md", first.document.slug));
    assert!(
        md.is_file(),
        "the stored markdown must survive a failed replacement"
    );
    assert_work_clean(&h);
}

#[test]
fn a_replacement_of_the_same_title_keeps_the_slug_and_swaps_the_content() {
    let h = paper_harness();
    // Both PDFs carry the same title (its own paragraph, so the metadata
    // heuristics read it as the title), so the replacement reuses the slug.
    let first_pdf = build_pdf_with_gap(&["Edition One", "first body text"], None, None, 48);
    let second_pdf = build_pdf_with_gap(&["Edition One", "second body text"], None, None, 48);
    let first = h.pipeline.process_paper(&first_pdf).unwrap();

    let target = ReplaceTarget {
        slug: first.paper.slug.clone(),
        id: first.paper.id,
    };
    let second = h.pipeline.replace_paper(&second_pdf, &target).unwrap();

    // Same slug, one row, and the published content is the new one.
    assert_eq!(second.paper.slug, first.paper.slug);
    assert_eq!(h.db.list_papers().unwrap().len(), 1);
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("papers")
            .join(format!("{}.md", second.paper.slug)),
    );
    assert!(md.contains("second body text"), "{md}");
    assert!(!md.contains("first body text"), "{md}");
    // The old bytes are no longer stored, so they can be re-uploaded — the
    // replacement took their place, exactly as a delete would have.
    assert!(h.pipeline.process_paper(&first_pdf).is_ok());
}

// --- Stale replacement targets -------------------------------------------------------------

#[test]
fn a_stale_replacement_never_touches_the_item_that_reused_the_slug() {
    // The audit's scenario: a confirmation left open while the original is
    // deleted and its slug taken by a *different* item. The target is bound
    // to the stored row's immutable id — never the slug alone, and no longer
    // `created_at`, which only distinguishes rows to the second — so the
    // stale confirmation is rejected, the newer item survives, and a fresh
    // confirmation for the newer row still works. Whether the two records
    // share a whole second is irrelevant; see the db-level fixture in
    // `test_db.rs` for the forced same-timestamp collision.
    let h = paper_harness();
    let first_pdf = build_pdf(
        &["Edition One", "first body text"],
        Some("Edition One"),
        None,
    );
    let first = h.pipeline.process_paper(&first_pdf).unwrap();
    let slug = first.paper.slug.clone();
    let stale_target = ReplaceTarget {
        slug: slug.clone(),
        id: first.paper.id,
    };

    // The original goes away and a different paper takes its slug.
    assert!(h.pipeline.delete_paper(&slug).unwrap());
    let second_pdf = build_pdf(
        &["Edition One", "second body text"],
        Some("Edition One"),
        None,
    );
    let second = h.pipeline.process_paper(&second_pdf).unwrap();
    assert_eq!(second.paper.slug, slug, "the fixture must reuse the slug");
    assert_ne!(first.paper.id, second.paper.id);

    // The stale confirmation is rejected …
    let err = h
        .pipeline
        .replace_paper(&first_pdf, &stale_target)
        .unwrap_err();
    assert!(matches!(err, PipelineError::StaleReplacement), "{err:?}");

    // … and the newer item survives row, digest and file alike.
    let row = h.db.get_paper(&slug).unwrap().unwrap();
    assert_eq!(row.id, second.paper.id);
    let dup = h.pipeline.process_paper(&second_pdf).unwrap_err();
    assert!(
        matches!(dup, PipelineError::DuplicateDigestPaper(_)),
        "{dup:?}"
    );
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("papers")
            .join(format!("{slug}.md")),
    );
    assert!(md.contains("second body text"), "{md}");

    // A confirmation bound to the *newer* row's id succeeds: the identity
    // check separates the two records, it does not refuse the slug.
    let fresh_target = ReplaceTarget {
        slug: slug.clone(),
        id: second.paper.id,
    };
    let third_pdf = build_pdf(
        &["Edition One", "third body text"],
        Some("Edition One"),
        None,
    );
    let third = h.pipeline.replace_paper(&third_pdf, &fresh_target).unwrap();
    assert_eq!(third.paper.slug, slug);
    assert_eq!(h.db.list_papers().unwrap().len(), 1);
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("papers")
            .join(format!("{slug}.md")),
    );
    assert!(md.contains("third body text"), "{md}");
    assert_work_clean(&h);
}

#[test]
fn a_stale_web_replacement_never_touches_the_article_that_reused_the_slug() {
    let h = harness(
        Arc::new(ArticleFetcher {
            title: "Raced Article",
        }),
        None,
        None,
    );
    let first = h
        .pipeline
        .publish_web_article("https://example.com/first")
        .unwrap();
    let slug = first.web.slug.clone();
    let stale_target = ReplaceTarget {
        slug: slug.clone(),
        id: first.web.id,
    };

    // The original goes away and a different article takes its slug.
    assert!(h.pipeline.delete_web_article(&slug).unwrap());
    let second = h
        .pipeline
        .publish_web_article("https://example.com/second")
        .unwrap();
    assert_eq!(second.web.slug, slug, "the fixture must reuse the slug");
    assert_ne!(first.web.id, second.web.id);

    // The stale confirmation is rejected …
    let err = h
        .pipeline
        .replace_web_article("https://example.com/first", &stale_target)
        .unwrap_err();
    assert!(matches!(err, PipelineError::StaleReplacement), "{err:?}");

    // … and the newer article survives, URL and file alike.
    let row = h.db.get_web(&slug).unwrap().unwrap();
    assert_eq!(row.url, "https://example.com/second");
    assert_eq!(row.id, second.web.id);
    assert!(h
        .settings
        .static_dir
        .join("src")
        .join("web")
        .join(format!("{slug}.md"))
        .is_file());

    // A confirmation bound to the newer row's id succeeds (see the paper
    // fixture for why the identity is the row id, not the timestamp).
    let fresh_target = ReplaceTarget {
        slug: slug.clone(),
        id: second.web.id,
    };
    let refreshed = h
        .pipeline
        .replace_web_article("https://example.com/second", &fresh_target)
        .unwrap();
    assert_eq!(refreshed.web.slug, slug);
    assert!(h
        .settings
        .static_dir
        .join("src")
        .join("web")
        .join(format!("{slug}.md"))
        .is_file());
    assert_work_clean(&h);
}

#[test]
fn a_stale_document_replacement_never_touches_the_item_that_reused_the_slug() {
    let (h, _converter) = doc_harness(vec![]);
    let first = h
        .pipeline
        .process_document("note.md", b"# Note\n\nfirst body\n")
        .unwrap();
    let slug = first.document.slug.clone();
    let stale_target = ReplaceTarget {
        slug: slug.clone(),
        id: first.document.id,
    };

    // The original goes away and a different document takes its slug.
    assert!(h.pipeline.delete_document(&slug).unwrap());
    let second = h
        .pipeline
        .process_document("note.txt", b"second body text\n")
        .unwrap();
    assert_eq!(
        second.document.slug, slug,
        "the fixture must reuse the slug"
    );
    assert_ne!(first.document.id, second.document.id);

    // The stale confirmation is rejected …
    let err = h
        .pipeline
        .replace_document("replacement.md", b"# New\n\nnew body\n", &stale_target)
        .unwrap_err();
    assert!(matches!(err, PipelineError::StaleReplacement), "{err:?}");

    // … and the newer item survives, digest included: its exact bytes are
    // still recognised as stored.
    let row = h.db.get_document(&slug).unwrap().unwrap();
    assert_eq!(row.id, second.document.id);
    let dup = h
        .pipeline
        .process_document("whatever.txt", b"second body text\n")
        .unwrap_err();
    assert!(
        matches!(dup, PipelineError::DuplicateDigestDocument(_)),
        "{dup:?}"
    );
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("documents")
            .join(format!("{slug}.md")),
    );
    assert!(md.contains("second body text"), "{md}");

    // A confirmation bound to the newer row's id succeeds (see the paper
    // fixture for why the identity is the row id, not the timestamp).
    let fresh_target = ReplaceTarget {
        slug: slug.clone(),
        id: second.document.id,
    };
    let replaced = h
        .pipeline
        .replace_document("replacement.md", b"# New\n\nnew body\n", &fresh_target)
        .unwrap();
    // The replacement's own filename gives its slug, and the targeted row
    // goes with it: one document remains, carrying the new content.
    assert_eq!(replaced.document.slug, "replacement");
    assert!(h.db.get_document(&slug).unwrap().is_none());
    assert_eq!(h.db.list_documents().unwrap().len(), 1);
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("documents")
            .join(format!("{}.md", replaced.document.slug)),
    );
    assert!(md.contains("new body"), "{md}");
    assert_work_clean(&h);
}

#[test]
fn cleaner_replaces_body_markdown() {
    let cleaner = FakeCleaner::new("rewrite");
    let h = harness(Arc::new(NoopFetcher), Some(cleaner.clone()), None);
    let pdf = build_pdf(&["Cleanable Paper", "Zeta raw sentinel line."], None, None);
    let outcome = h.pipeline.process_paper(&pdf).unwrap();

    // The cleaner saw the raw extracted body...
    let received = cleaner.received();
    assert!(!received.is_empty());
    assert!(received[0].contains("Zeta raw sentinel line."));
    // ...and the staged page carries the cleaned body, not the raw one.
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("papers")
            .join(format!("{}.md", outcome.paper.slug)),
    );
    assert!(md.contains("Zeta cleaned sentinel line."));
    // The adjustment is disclosed under the full text, with measured counts and
    // the lines themselves.
    assert!(md.contains("adjusted by an AI model"), "{md}");
    assert!(md.contains("](#model-changes)"), "{md}");
    let notice = md.find("id=\"model-changes\"").expect("the notice heading");
    // The raw line is gone from the body, and survives only as a listed
    // removal inside the notice at the very end of the page: the body carries
    // the cleaned text, the notice records what the pass took out of it.
    assert!(
        !md[..notice].contains("Zeta raw sentinel line."),
        "the raw line must not survive into the body: {md}"
    );
    assert!(
        md[notice..].contains("Zeta raw sentinel line."),
        "the notice should list what it removed: {md}"
    );
    assert!(md.contains("- 1 line removed"), "{md}");
    assert!(md.contains("- 1 line added"), "{md}");
}

#[test]
fn cleaner_failure_keeps_raw_body_markdown() {
    let cleaner = FakeCleaner::new("none");
    let h = harness(Arc::new(NoopFetcher), Some(cleaner.clone()), None);
    let pdf = build_pdf(
        &["Failing Cleaner Paper", "Zeta raw sentinel line."],
        None,
        None,
    );
    let outcome = h.pipeline.process_paper(&pdf).unwrap();

    // A failed cleanup publishes the raw Markdown unchanged.
    assert!(!cleaner.received().is_empty());
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("papers")
            .join(format!("{}.md", outcome.paper.slug)),
    );
    assert!(md.contains("Zeta raw sentinel line."));
    assert!(!md.contains("Zeta cleaned sentinel line."));
    // Nothing was adjusted, so there is nothing to disclose.
    assert!(!md.contains("adjusted by an AI model"), "{md}");
    assert!(!md.contains("Summary of changes"), "{md}");
}

#[test]
fn repairer_fills_weak_metadata() {
    let repairer = FakeRepairer::new(Replacement::Full {
        authors: vec!["C. Chen".to_string()],
        year: "2021".to_string(),
        venue: "J. of Testing".to_string(),
        doi: "10.5555/dl.2021.001".to_string(),
    });
    let h = harness(Arc::new(NoopFetcher), None, Some(repairer.clone()));
    let pdf = build_pdf_with_gap(&["Deep Learning at Scale", "body line"], None, None, 48);
    let outcome = h.pipeline.process_paper(&pdf).unwrap();

    // The repairer was consulted...
    assert!(!repairer.received().is_empty());
    // ...and its values flow into the paper row and the database row.
    assert_eq!(outcome.paper.title, "Deep Learning at Scale");
    assert_eq!(outcome.paper.authors, "C. Chen");
    assert_eq!(outcome.paper.year, "2021");
    assert_eq!(outcome.paper.venue, "J. of Testing");
    assert_eq!(outcome.paper.doi, "10.5555/dl.2021.001");
    let row = h.db.get_paper(&outcome.paper.slug).unwrap().unwrap();
    assert_eq!(row.doi, "10.5555/dl.2021.001");
}

#[test]
fn repairer_failure_keeps_heuristic_metadata() {
    let repairer = FakeRepairer::new(Replacement::None);
    let h = harness(Arc::new(NoopFetcher), None, Some(repairer.clone()));
    let pdf = build_pdf_with_gap(&["Deep Learning at Scale", "body line"], None, None, 48);
    let outcome = h.pipeline.process_paper(&pdf).unwrap();

    // A failed repair publishes the heuristic metadata unchanged.
    assert!(!repairer.received().is_empty());
    assert_eq!(outcome.paper.title, "Deep Learning at Scale");
    assert_eq!(outcome.paper.authors, "");
    assert_eq!(outcome.paper.doi, "");
}

#[test]
fn repaired_doi_triggers_duplicate_rejection() {
    let h = paper_harness();
    let first_pdf = build_pdf(
        &SAMPLE_LINES,
        Some("Attention Is All You Need"),
        Some("A. Singh, B. Lee"),
    );
    let first = h.pipeline.process_paper(&first_pdf).unwrap();

    // The second upload has different heuristic metadata (empty DOI), but its
    // repaired DOI collides with the first paper's — a recovered DOI must
    // still trigger the duplicate rejection. The second pipeline runs against
    // the same database (Python: a fresh `make_pipeline` on the same db).
    let repairer = FakeRepairer::new(Replacement::Doi(first.paper.doi.clone()));
    let coordinator = BookCoordinator::new(&h.settings).unwrap();
    let pipeline = Pipeline::with_components(
        h.settings.clone(),
        Arc::clone(&h.db),
        coordinator,
        Arc::new(NoopFetcher),
        converter_client(vec![]),
        None,
        None,
        Some(repairer),
    );
    let second_pdf = build_pdf(&["A Different Paper", "body"], None, None);
    let err = pipeline.process_paper(&second_pdf).unwrap_err();
    match err {
        PipelineError::DuplicatePaper(existing) => {
            assert_eq!(existing.slug, first.paper.slug)
        }
        other => panic!("expected DuplicatePaperError, got {other:?}"),
    }
}

// --- TestDeletePaper -------------------------------------------------------------------

#[test]
fn delete_removes_file_and_row() {
    let h = paper_harness();
    let pdf = build_pdf(&["Deletable Paper", "body"], None, None);
    let outcome = h.pipeline.process_paper(&pdf).unwrap();
    let slug = outcome.paper.slug;

    assert!(h.pipeline.delete_paper(&slug).unwrap());
    assert!(h.db.get_paper(&slug).unwrap().is_none());
    assert!(!h
        .settings
        .static_dir
        .join("src")
        .join("papers")
        .join(format!("{slug}.md"))
        .exists());
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "success");
    assert!(!h.pipeline.delete_paper(&slug).unwrap());
}

#[test]
fn delete_build_failure_rolls_back_db_row() {
    let h = paper_harness();
    let pdf = build_pdf(&["Sticky Paper", "body"], None, None);
    let outcome = h.pipeline.process_paper(&pdf).unwrap();
    let slug = outcome.paper.slug;

    // Delete the live theme CSS so the staged build fails.
    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();

    let err = h.pipeline.delete_paper(&slug).unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");

    // The live book still has the paper and the database row was restored.
    assert!(h.db.get_paper(&slug).unwrap().is_some());
    assert!(h
        .settings
        .static_dir
        .join("src")
        .join("papers")
        .join(format!("{slug}.md"))
        .is_file());
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "error");
}

// --- TestRenamePaper --------------------------------------------------------------------

#[test]
fn rename_updates_heading_db_summary_and_book() {
    let h = paper_harness();
    let outcome = h
        .pipeline
        .process_paper(&build_pdf(&["Old Title", "body"], None, None))
        .unwrap();
    let slug = outcome.paper.slug;

    assert!(h.pipeline.rename_paper(&slug, "New Title").unwrap());

    // Database row, markdown heading, SUMMARY entry and built page renamed.
    let row = h.db.get_paper(&slug).unwrap().unwrap();
    assert_eq!(row.title, "New Title");
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("papers")
            .join(format!("{slug}.md")),
    );
    assert!(md.starts_with("# New Title\n"), "{md}");
    let summary = read(&h.settings.static_dir.join("src").join("SUMMARY.md"));
    assert!(summary.contains(&format!("- [New Title](papers/{slug}.md)")));
    let built = read(
        &h.settings
            .static_dir
            .join("book")
            .join("papers")
            .join(format!("{slug}.html")),
    );
    assert!(built.contains("New Title"));
    // The slug and file name are unchanged (v1 rename scope).
    assert!(h
        .settings
        .static_dir
        .join("src")
        .join("papers")
        .join(format!("{slug}.md"))
        .is_file());
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "success");

    assert!(!h.pipeline.rename_paper("nope", "x").unwrap());
    // Renaming to the current title is a no-op that does not rebuild.
    let builds_before = h.db.recent_builds(100).unwrap().len();
    assert!(h.pipeline.rename_paper(&slug, "New Title").unwrap());
    assert_eq!(h.db.recent_builds(100).unwrap().len(), builds_before);
}

#[test]
fn rename_build_failure_rolls_back_title() {
    let h = paper_harness();
    let outcome = h
        .pipeline
        .process_paper(&build_pdf_with_gap(
            &["Sticky Title", "body"],
            None,
            None,
            48,
        ))
        .unwrap();
    let slug = outcome.paper.slug;

    // Delete the live theme CSS so the staged build fails.
    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();

    let err = h
        .pipeline
        .rename_paper(&slug, "Should Not Stick")
        .unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");

    // The old title is restored in the database; the live markdown is
    // untouched because the staged work dir was discarded.
    let row = h.db.get_paper(&slug).unwrap().unwrap();
    assert_eq!(row.title, "Sticky Title");
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("papers")
            .join(format!("{slug}.md")),
    );
    assert!(md.starts_with("# Sticky Title\n"), "{md}");
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "error");
}

// --- TestPublishWebArticle ----------------------------------------------------------------

#[test]
fn web_happy_path_publishes_article() {
    let h = default_harness();
    let url = "https://example.com/an-article";
    let outcome = h.pipeline.publish_web_article(url).unwrap();

    assert_eq!(outcome.web.url, url);
    assert_eq!(outcome.web.title, "My Article");
    assert_eq!(outcome.web.slug, "my-article");
    assert_eq!(outcome.reader_url, "/web/my-article.html");

    // The markdown landed in the live tree and the built site was swapped in.
    let md = h
        .settings
        .static_dir
        .join("src")
        .join("web")
        .join(format!("{}.md", outcome.web.slug));
    assert!(md.is_file());
    assert!(read(&md).contains("Some extracted body text."));
    let built_page = h
        .settings
        .static_dir
        .join("book")
        .join("web")
        .join(format!("{}.html", outcome.web.slug));
    assert!(built_page.is_file());
    // The article is listed in the live SUMMARY.md immediately after publish.
    let summary = read(&h.settings.static_dir.join("src").join("SUMMARY.md"));
    assert!(summary.contains(&format!("- [My Article](web/{}.md)", outcome.web.slug)));
    // The article is registered in the database.
    assert!(h.db.get_web(&outcome.web.slug).unwrap().is_some());
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "success");
    // No scratch work directory is left behind after a commit.
    assert_work_clean(&h);
}

#[test]
fn web_fetch_failure_rejected_and_nothing_recorded() {
    let h = harness(Arc::new(FailingFetcher), None, None);
    let err = h
        .pipeline
        .publish_web_article("https://example.com/down")
        .unwrap_err();
    match err {
        PipelineError::Web(e) => assert!(e.0.contains("boom"), "{e}"),
        other => panic!("expected WebError, got {other:?}"),
    }
    assert_eq!(h.db.count_webs().unwrap(), 0);
    assert!(h.db.last_build().unwrap().is_none());
}

#[test]
fn web_duplicate_url_rejected() {
    let h = default_harness();
    let url = "https://example.com/dup";
    let first = h.pipeline.publish_web_article(url).unwrap();
    let err = h.pipeline.publish_web_article(url).unwrap_err();
    match err {
        PipelineError::DuplicateWeb(existing) => {
            assert_eq!(existing.slug, first.web.slug)
        }
        other => panic!("expected DuplicateWebError, got {other:?}"),
    }
    assert_eq!(h.db.count_webs().unwrap(), 1);
}

#[test]
fn web_slug_collision_gets_suffix() {
    let h = harness(
        Arc::new(ArticleFetcher {
            title: "Same Title",
        }),
        None,
        None,
    );
    let first = h
        .pipeline
        .publish_web_article("https://example.com/one")
        .unwrap();
    let second = h
        .pipeline
        .publish_web_article("https://example.com/two")
        .unwrap();
    assert_eq!(second.web.slug, format!("{}-2", first.web.slug));
    assert!(h.db.get_web(&second.web.slug).unwrap().is_some());
}

#[test]
fn web_failed_build_rolls_back_row_and_discards_work() {
    // Delete the live theme CSS: stage() copies the live tree into the work
    // dir, and the generator refuses to build without it.
    let h = default_harness();
    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();

    let err = h
        .pipeline
        .publish_web_article("https://example.com/fail")
        .unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");

    // No article published, no live-tree mutation, no leftover DB row, and
    // the failed build attempt is recorded.
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "error");
    let web_dir = h.settings.static_dir.join("src").join("web");
    assert!(fs::read_dir(web_dir).unwrap().next().is_none());
    assert_eq!(h.db.count_webs().unwrap(), 0);
    assert_work_clean(&h);
}

// --- TestDeleteWebArticle ------------------------------------------------------------------

#[test]
fn web_delete_removes_file_and_row() {
    let h = default_harness();
    let outcome = h
        .pipeline
        .publish_web_article("https://example.com/deletable")
        .unwrap();
    let slug = outcome.web.slug;

    assert!(h.pipeline.delete_web_article(&slug).unwrap());
    assert!(h.db.get_web(&slug).unwrap().is_none());
    assert!(!h
        .settings
        .static_dir
        .join("src")
        .join("web")
        .join(format!("{slug}.md"))
        .exists());
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "success");
    assert!(!h.pipeline.delete_web_article(&slug).unwrap());
}

#[test]
fn web_delete_build_failure_rolls_back_db_row() {
    let h = default_harness();
    let outcome = h
        .pipeline
        .publish_web_article("https://example.com/sticky")
        .unwrap();
    let slug = outcome.web.slug;

    // Delete the live theme CSS so the staged build fails.
    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();

    let err = h.pipeline.delete_web_article(&slug).unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");

    // The live book still has the article and the database row was restored.
    assert!(h.db.get_web(&slug).unwrap().is_some());
    assert!(h
        .settings
        .static_dir
        .join("src")
        .join("web")
        .join(format!("{slug}.md"))
        .is_file());
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "error");
}

// --- TestRenameWebArticle -------------------------------------------------------------------

#[test]
fn web_rename_updates_heading_db_summary_and_book() {
    let h = harness(
        Arc::new(ArticleFetcher {
            title: "Old Web Title",
        }),
        None,
        None,
    );
    let outcome = h
        .pipeline
        .publish_web_article("https://example.com/renameable")
        .unwrap();
    let slug = outcome.web.slug;

    assert!(h
        .pipeline
        .rename_web_article(&slug, "New Web Title")
        .unwrap());

    let row = h.db.get_web(&slug).unwrap().unwrap();
    assert_eq!(row.title, "New Web Title");
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("web")
            .join(format!("{slug}.md")),
    );
    assert!(md.starts_with("# New Web Title\n"), "{md}");
    let summary = read(&h.settings.static_dir.join("src").join("SUMMARY.md"));
    assert!(summary.contains(&format!("- [New Web Title](web/{slug}.md)")));
    let built = read(
        &h.settings
            .static_dir
            .join("book")
            .join("web")
            .join(format!("{slug}.html")),
    );
    assert!(built.contains("New Web Title"));
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "success");

    assert!(!h.pipeline.rename_web_article("nope", "x").unwrap());
    // Same-title rename is a no-op that does not rebuild.
    let builds_before = h.db.recent_builds(100).unwrap().len();
    assert!(h
        .pipeline
        .rename_web_article(&slug, "New Web Title")
        .unwrap());
    assert_eq!(h.db.recent_builds(100).unwrap().len(), builds_before);
}

#[test]
fn web_rename_build_failure_rolls_back_title() {
    let h = harness(
        Arc::new(ArticleFetcher {
            title: "Sticky Web",
        }),
        None,
        None,
    );
    let outcome = h
        .pipeline
        .publish_web_article("https://example.com/sticky-web")
        .unwrap();
    let slug = outcome.web.slug;

    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();

    let err = h
        .pipeline
        .rename_web_article(&slug, "Should Not Stick")
        .unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");

    let row = h.db.get_web(&slug).unwrap().unwrap();
    assert_eq!(row.title, "Sticky Web");
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("web")
            .join(format!("{slug}.md")),
    );
    assert!(md.starts_with("# Sticky Web\n"), "{md}");
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "error");
}

// --- Locked rollback snapshots ---------------------------------------------------------------

#[test]
fn web_delete_failure_restores_the_title_as_of_the_lock() {
    // Rename first, then sabotage the build so the delete fails. The
    // delete's rollback snapshot is taken under the processing lock — the
    // same lock its mutation holds — so the row comes back with the title
    // the rename left behind, never a stale snapshot from before the lock.
    let h = harness(
        Arc::new(ArticleFetcher {
            title: "Sticky Web",
        }),
        None,
        None,
    );
    let outcome = h
        .pipeline
        .publish_web_article("https://example.com/locked-snapshot")
        .unwrap();
    let slug = outcome.web.slug;
    assert!(h
        .pipeline
        .rename_web_article(&slug, "Renamed Before the Delete")
        .unwrap());

    // Delete the live theme CSS so the delete's staged build fails.
    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();

    let err = h.pipeline.delete_web_article(&slug).unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");

    // The row and the markdown both carry the *current* title.
    let row = h.db.get_web(&slug).unwrap().unwrap();
    assert_eq!(row.title, "Renamed Before the Delete");
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("web")
            .join(format!("{slug}.md")),
    );
    assert!(md.starts_with("# Renamed Before the Delete\n"), "{md}");
}

#[test]
fn concurrent_rename_and_delete_never_interleave_a_stale_rollback() {
    // Hammer a rename and a delete at the same slug from several threads.
    // Snapshot and mutation happen under one processing lock, so no rename
    // can slip between a delete's read and its write: every rollback
    // restores the state the winner left, no thread deadlocks, and the
    // final state is always one the operations could produce.
    let h = harness(Arc::new(ArticleFetcher { title: "Raced Web" }), None, None);
    let outcome = h
        .pipeline
        .publish_web_article("https://example.com/raced")
        .unwrap();
    let slug = outcome.web.slug;

    std::thread::scope(|scope| {
        for i in 0..4 {
            scope.spawn({
                let p = &h.pipeline;
                let s = slug.clone();
                move || {
                    let _ = p.delete_web_article(&s);
                }
            });
            scope.spawn({
                let p = &h.pipeline;
                let s = slug.clone();
                move || {
                    let _ = p.rename_web_article(&s, &format!("Race {i}"));
                }
            });
        }
    });

    // The row is either gone (a delete won last) or whole: its title is one
    // of the raced values and the stored markdown heading agrees with it.
    if let Some(row) = h.db.get_web(&slug).unwrap() {
        assert!(
            row.title == "Raced Web" || row.title.starts_with("Race "),
            "unexpected title {:?}",
            row.title
        );
        let md = read(
            &h.settings
                .static_dir
                .join("src")
                .join("web")
                .join(format!("{slug}.md")),
        );
        assert!(md.starts_with(&format!("# {}\n", row.title)), "{md}");
    }
}

// --- TestStatus ------------------------------------------------------------------------------

#[test]
fn status_counts_and_ok() {
    let h = paper_harness();
    let pdf = build_pdf(
        &SAMPLE_LINES,
        Some("Attention Is All You Need"),
        Some("A. Singh, B. Lee"),
    );
    h.pipeline.process_paper(&pdf).unwrap();
    h.db.insert_web_article(&WebRecord {
        id: 0,
        slug: "s".to_string(),
        url: "https://example.com/s".to_string(),
        title: "S".to_string(),
        markdown_path: "web/s.md".to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
    })
    .unwrap();

    let status = h.pipeline.status().unwrap();
    assert!(status.ok);
    assert!(!status.processing);
    assert_eq!(status.paper_count, 1);
    assert_eq!(status.document_count, 0);
    assert_eq!(status.web_count, 1);
    assert!(status.data_dir_bytes > 0);
    assert!(status.static_dir_bytes > 0);
    let last = status.last_build.unwrap();
    assert_eq!(last.status, "success");
}

// --- TestEnsureInitialBook --------------------------------------------------------------------

#[test]
fn initial_book_builds_on_fresh_volume() {
    let h = paper_harness();
    let book = h.settings.static_dir.join("book");
    assert!(!book.exists());

    h.pipeline.ensure_initial_book();

    assert!(book.is_dir());
    // The in-process generator renders src/index.md to book/index.html.
    assert!(book.join("index.html").is_file());
    let build = h.db.last_build().unwrap().unwrap();
    assert_eq!(build.status, "success");
    assert_eq!(build.message, "initial build");
    // No stale staged work dirs are left behind.
    assert_work_clean(&h);
}

#[test]
fn initial_book_builds_even_when_db_rows_have_no_markdown() {
    // Regression: static volume recreated while the data volume survived.
    //
    // The startup build derives SUMMARY entries from the database, but the
    // Markdown content lives in the static tree. Rows whose files are gone
    // must be skipped (with a warning) instead of failing the whole build and
    // leaving the reader with nothing to serve.
    let h = paper_harness();
    h.db.insert_web_article(&WebRecord {
        id: 0,
        slug: "ghost-article".to_string(),
        url: "https://example.com/ghost".to_string(),
        title: "Ghost Article".to_string(),
        markdown_path: "web/ghost-article.md".to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
    })
    .unwrap();

    h.pipeline.ensure_initial_book(); // must not raise

    let book = h.settings.static_dir.join("book");
    assert!(book.join("index.html").is_file());
    let build = h.db.last_build().unwrap().unwrap();
    assert_eq!(build.status, "success");
    // The dangling row is dropped from the SUMMARY but kept in the DB, so the
    // admin UI can still list and clean it up.
    let summary = read(&h.settings.static_dir.join("src").join("SUMMARY.md"));
    assert!(!summary.contains("web/ghost-article.md"));
    assert!(!summary.contains("Ghost Article"));
    assert_eq!(h.db.count_webs().unwrap(), 1);
}

#[test]
fn initial_book_is_noop_when_book_already_exists() {
    let h = paper_harness();
    h.pipeline.ensure_initial_book();
    let builds_after_first = h.db.recent_builds(100).unwrap().len();
    assert_eq!(builds_after_first, 1);

    h.pipeline.ensure_initial_book(); // second call: book exists -> no-op
    let builds_after_second = h.db.recent_builds(100).unwrap().len();
    assert_eq!(builds_after_second, builds_after_first);
    let second = h.db.last_build().unwrap().unwrap();
    assert_eq!(second.message, "initial build");
}

#[test]
fn initial_book_build_failure_is_swallowed_and_nothing_servable() {
    // Delete the live theme CSS so the startup build fails.
    let h = paper_harness();
    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();

    h.pipeline.ensure_initial_book(); // must not raise

    assert!(!h.settings.static_dir.join("book").exists());
    let build = h.db.last_build().unwrap().unwrap();
    assert_eq!(build.status, "error");
}

#[test]
fn initial_book_rebuilds_when_live_theme_is_newer() {
    // Image upgrade: entrypoint re-syncs static/theme, built book is stale.
    //
    // Regression for the CSS-kept-returning bug: after `up --build` the fresh
    // volume's `static/theme` holds the image's new CSS, but the `book/theme`
    // baked into the last build is the old one. The startup build must refresh
    // it instead of no-op'ing on `book/` existing.
    let h = paper_harness();
    h.pipeline.ensure_initial_book();
    let live_css = h.settings.static_dir.join("theme").join("style.css");
    let baked_css = h
        .settings
        .static_dir
        .join("book")
        .join("theme")
        .join("style.css");
    assert_eq!(read(&baked_css), read(&live_css));

    // Simulate the entrypoint's per-boot re-sync from a newer image.
    fs::write(&live_css, "body { font-style: italic; }\n").unwrap();

    h.pipeline.ensure_initial_book();

    assert_eq!(read(&baked_css), "body { font-style: italic; }\n");
    let build = h.db.last_build().unwrap().unwrap();
    assert_eq!(build.status, "success");
    assert_eq!(build.message, "initial build (theme refresh)");
}

#[test]
fn initial_book_rebuilds_when_book_theme_is_missing() {
    let h = paper_harness();
    h.pipeline.ensure_initial_book();
    let builds_after_first = h.db.recent_builds(100).unwrap().len();
    assert_eq!(builds_after_first, 1);

    // An older build may not have copied the theme into book/ at all; an
    // empty baked fingerprint must still differ from the live theme.
    fs::remove_dir_all(h.settings.static_dir.join("book").join("theme")).unwrap();

    h.pipeline.ensure_initial_book();

    assert!(h
        .settings
        .static_dir
        .join("book")
        .join("theme")
        .join("style.css")
        .is_file());
    assert_eq!(
        h.db.recent_builds(100).unwrap().len(),
        builds_after_first + 1
    );
}

// --- TestEnsureInitialBookUpgradeRefresh ------------------------------------------------------

#[test]
fn initial_book_rebuilds_when_the_recorded_build_fingerprint_is_stale() {
    // Regression: the served manage.html lagged the binary.
    //
    // The generated site (including manage.html) is rendered by the backend
    // binary, so a book built by an older binary is stale even when its
    // theme matches — e.g. after an image upgrade that adds a manage-page
    // form. A recorded fingerprint differing from the running binary must
    // trigger the startup refresh, and the refresh must record the current
    // fingerprint so the following startup is a no-op again.
    let h = paper_harness();
    h.pipeline.ensure_initial_book();
    let builds_after_first = h.db.recent_builds(100).unwrap().len();
    assert_eq!(builds_after_first, 1);

    // Simulate a book built by a different (older) binary.
    let fp_path = h.settings.data_dir.join("build-fingerprint");
    assert!(fp_path.is_file());
    fs::write(&fp_path, "0".repeat(64)).unwrap();

    h.pipeline.ensure_initial_book();

    let build = h.db.last_build().unwrap().unwrap();
    assert_eq!(build.status, "success");
    assert_eq!(build.message, "initial build (upgrade refresh)");
    assert_ne!(read(&fp_path).trim(), "0".repeat(64));

    h.pipeline.ensure_initial_book(); // fingerprint current -> no-op
    assert_eq!(
        h.db.recent_builds(100).unwrap().len(),
        builds_after_first + 1
    );
}

#[test]
fn initial_book_rebuilds_when_the_seed_index_page_is_newer() {
    // Image upgrade that ships a new index page: the entrypoint re-syncs
    // static/src/index.md, but the book only holds the page rendered from it,
    // so neither the binary nor the theme fingerprint notices. Without the
    // seed comparison the reader would serve the stale index indefinitely.
    let h = paper_harness();
    h.pipeline.ensure_initial_book();
    let builds_after_first = h.db.recent_builds(100).unwrap().len();

    // Simulate the entrypoint's per-boot re-sync from a newer image.
    let src = h.settings.static_dir.join("src");
    fs::create_dir_all(&src).unwrap();
    let index = src.join("index.md");
    fs::write(&index, "# Paperflow\n\nA revised introduction.\n").unwrap();

    h.pipeline.ensure_initial_book();

    let build = h.db.last_build().unwrap().unwrap();
    assert_eq!(build.status, "success");
    assert_eq!(build.message, "initial build (seed page refresh)");
    assert!(
        read(&h.settings.static_dir.join("book").join("index.html"))
            .contains("A revised introduction."),
        "the rebuilt book did not pick up the re-synced index page"
    );

    h.pipeline.ensure_initial_book(); // seed current -> no-op
    assert_eq!(
        h.db.recent_builds(100).unwrap().len(),
        builds_after_first + 1
    );
}

#[test]
fn initial_book_rebuilds_when_no_build_fingerprint_is_recorded() {
    // The upgrade path onto the mechanism: existing books predate the
    // fingerprint file, so a missing record must refresh them once.
    let h = paper_harness();
    h.pipeline.ensure_initial_book();
    fs::remove_file(h.settings.data_dir.join("build-fingerprint")).unwrap();

    h.pipeline.ensure_initial_book();

    let build = h.db.last_build().unwrap().unwrap();
    assert_eq!(build.status, "success");
    assert_eq!(build.message, "initial build (upgrade refresh)");
    assert!(h.settings.data_dir.join("build-fingerprint").is_file());
}

#[test]
fn a_failed_build_does_not_record_the_fingerprint() {
    // Recording a failed build would make the startup check believe the
    // stale book is current and never refresh it.
    let h = paper_harness();
    h.pipeline.ensure_initial_book();
    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();
    fs::write(
        h.settings.data_dir.join("build-fingerprint"),
        "0".repeat(64),
    )
    .unwrap();

    // Stale fingerprint + broken theme: the rebuild fails ...
    h.pipeline.ensure_initial_book();

    let build = h.db.last_build().unwrap().unwrap();
    assert_eq!(build.status, "error");
    // ... and the stale fingerprint survives, so the next startup refreshes.
    assert_eq!(
        read(&h.settings.data_dir.join("build-fingerprint")).trim(),
        "0".repeat(64)
    );
}

#[test]
fn concurrent_duplicate_doi_papers_reject_second_under_lock() {
    use std::sync::Barrier;

    struct SlowBarrierCleaner(Barrier);
    impl Cleaner for SlowBarrierCleaner {
        fn clean(&self, body_markdown: &str) -> Option<String> {
            // Force both concurrent requests to pass the pre-lock DOI check
            // before either reaches the lock.
            self.0.wait();
            Some(body_markdown.to_string())
        }
    }

    let h = harness(
        Arc::new(NoopFetcher),
        Some(Arc::new(SlowBarrierCleaner(Barrier::new(2)))),
        None,
    );
    let pdf = Arc::new(build_pdf(
        &SAMPLE_LINES,
        Some("Concurrent Paper"),
        Some("A. Author"),
    ));
    // The same DOI on *different* bytes: identical bytes would be caught by
    // the byte-identity dedup instead, and this test is about the DOI race.
    let other = Arc::new(build_pdf(
        &[
            "Concurrent Paper",
            "A. Author",
            "2017",
            "DOI: 10.1234/abc.def.2017.001",
            "Proceedings of the 5th Cool Conference",
            "An extra body line.",
        ],
        Some("Concurrent Paper"),
        Some("A. Author"),
    ));
    let pipeline = Arc::new(h.pipeline);

    let (r1, r2) = std::thread::scope(|s| {
        let p1 = Arc::clone(&pipeline);
        let b1 = Arc::clone(&pdf);
        let j1 = s.spawn(move || p1.process_paper(&b1));

        let p2 = Arc::clone(&pipeline);
        let b2 = Arc::clone(&other);
        let j2 = s.spawn(move || p2.process_paper(&b2));

        (j1.join().unwrap(), j2.join().unwrap())
    });

    let results = [r1, r2];
    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let dup_count = results
        .iter()
        .filter(|r| matches!(r, Err(PipelineError::DuplicatePaper(_))))
        .count();
    assert_eq!(ok_count, 1);
    assert_eq!(dup_count, 1);
    assert_eq!(h.db.list_papers().unwrap().len(), 1);
}

#[test]
fn concurrent_same_title_papers_without_doi_get_distinct_slugs() {
    use std::sync::Barrier;

    struct SlowBarrierCleaner(Barrier);
    impl Cleaner for SlowBarrierCleaner {
        fn clean(&self, body_markdown: &str) -> Option<String> {
            self.0.wait();
            Some(body_markdown.to_string())
        }
    }

    let h = harness(
        Arc::new(NoopFetcher),
        Some(Arc::new(SlowBarrierCleaner(Barrier::new(2)))),
        None,
    );
    let pdf = Arc::new(build_pdf(
        &["Plain body without DOI 2026"],
        Some("Same Title"),
        None,
    ));
    // Different bytes, same title: identical bytes would be rejected by the
    // byte-identity dedup, and this test is about slug collisions.
    let other = Arc::new(build_pdf(
        &["A different plain body without DOI 2026"],
        Some("Same Title"),
        None,
    ));
    let pipeline = Arc::new(h.pipeline);

    let (r1, r2) = std::thread::scope(|s| {
        let p1 = Arc::clone(&pipeline);
        let b1 = Arc::clone(&pdf);
        let j1 = s.spawn(move || p1.process_paper(&b1));

        let p2 = Arc::clone(&pipeline);
        let b2 = Arc::clone(&other);
        let j2 = s.spawn(move || p2.process_paper(&b2));

        (j1.join().unwrap(), j2.join().unwrap())
    });

    let mut slugs = vec![r1.unwrap().paper.slug, r2.unwrap().paper.slug];
    slugs.sort();
    assert_eq!(slugs, vec!["same-title", "same-title-2"]);
}

// --- TestProcessDocument ---------------------------------------------------------------

#[test]
fn markdown_and_text_documents_are_stored_as_is() {
    // The default harness's converter transport panics on any call, so a
    // successful run proves native formats never touch the sidecar.
    let h = paper_harness();

    let outcome = h
        .pipeline
        .process_document("team-notes.md", b"# Notes\n\nHello **world**.\n")
        .unwrap();
    assert_eq!(outcome.document.slug, "team-notes");
    assert_eq!(outcome.document.title, "team-notes");
    assert_eq!(outcome.document.format, "md");
    assert_eq!(outcome.reader_url, "/documents/team-notes.html");

    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("documents")
            .join("team-notes.md"),
    );
    assert!(md.starts_with("# team-notes\n\n| Field | Value |"), "{md}");
    assert!(md.contains("| Format | md |"), "{md}");
    // The content is stored as-is (only the trailing newline is normalized).
    assert!(md.contains("Hello **world**."), "{md}");

    // The built page and the SUMMARY entry exist, and the row is registered.
    assert!(h
        .settings
        .static_dir
        .join("book")
        .join("documents")
        .join("team-notes.html")
        .is_file());
    let summary = read(&h.settings.static_dir.join("src").join("SUMMARY.md"));
    assert!(
        summary.contains("- [team-notes](documents/team-notes.md)"),
        "{summary}"
    );
    assert!(h.db.get_document("team-notes").unwrap().is_some());
    assert_work_clean(&h);

    // Plain text works the same way.
    let txt = h
        .pipeline
        .process_document("scratch.txt", b"plain text body")
        .unwrap();
    assert_eq!(txt.document.slug, "scratch");
    assert_eq!(txt.document.format, "txt");
    let txt_md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("documents")
            .join("scratch.md"),
    );
    assert!(txt_md.contains("plain text body"), "{txt_md}");
}

#[test]
fn sidecar_document_happy_path_uses_converter_output_and_title() {
    let (h, transport) = doc_harness(vec![ok_conversion(
        "# Deck\n\nSlide one content.",
        "Quarterly Deck",
        ".pptx",
    )]);

    let outcome = h
        .pipeline
        .process_document("deck.pptx", b"fake-pptx-bytes")
        .unwrap();

    // The sidecar saw the raw bytes and the file name, nothing else.
    let calls = transport.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].filename, "deck.pptx");
    assert_eq!(calls[0].bytes, b"fake-pptx-bytes");
    assert_eq!(calls[0].url, "http://converter.test/convert");

    // The converter's title wins over the file stem; the format is recorded.
    assert_eq!(outcome.document.title, "Quarterly Deck");
    assert_eq!(outcome.document.slug, "quarterly-deck");
    assert_eq!(outcome.document.format, "pptx");

    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("documents")
            .join("quarterly-deck.md"),
    );
    assert!(md.starts_with("# Quarterly Deck\n"), "{md}");
    assert!(md.contains("| Format | pptx |"), "{md}");
    assert!(md.contains("Slide one content."), "{md}");
    assert!(h.db.get_document("quarterly-deck").unwrap().is_some());
    assert_work_clean(&h);
}

#[test]
fn document_title_falls_back_to_the_file_stem() {
    let (h, _transport) = doc_harness(vec![ok_conversion("body only", "", ".docx")]);
    let outcome = h
        .pipeline
        .process_document("my report.docx", b"bytes")
        .unwrap();
    assert_eq!(outcome.document.title, "my report");
    assert_eq!(outcome.document.slug, "my-report");
}

#[test]
fn pdf_and_unknown_extensions_are_rejected_before_conversion() {
    // PDFs belong to the paper pipeline; unknown types never reach the
    // converter (the empty-script transport would panic).
    let h = paper_harness();
    let err = h
        .pipeline
        .process_document("paper.pdf", b"%PDF-1.4")
        .unwrap_err();
    match err {
        PipelineError::Document(DocumentError::Unsupported(msg)) => {
            assert!(msg.contains(".pdf"), "{msg}");
            assert!(msg.contains("docx"), "{msg}");
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
    let err = h
        .pipeline
        .process_document("payload.exe", b"MZ")
        .unwrap_err();
    assert!(
        matches!(err, PipelineError::Document(DocumentError::Unsupported(_))),
        "{err:?}"
    );
    assert_eq!(h.db.count_documents().unwrap(), 0);
    assert!(h.db.last_build().unwrap().is_none());
}

#[test]
fn empty_upload_and_extensionless_files_are_rejected() {
    let h = paper_harness();
    let err = h.pipeline.process_document("notes.md", b"").unwrap_err();
    match err {
        PipelineError::Document(DocumentError::BadUpload(msg)) => {
            assert!(msg.contains("empty"), "{msg}");
        }
        other => panic!("expected BadUpload, got {other:?}"),
    }
    let err = h.pipeline.process_document("README", b"text").unwrap_err();
    assert!(
        matches!(err, PipelineError::Document(DocumentError::BadUpload(_))),
        "{err:?}"
    );
    assert_eq!(h.db.count_documents().unwrap(), 0);
}

#[test]
fn conversion_failure_records_nothing() {
    let (h, _transport) = doc_harness(vec![Ok((
        422,
        r#"{"detail": "File conversion failed"}"#.to_string(),
    ))]);
    let err = h
        .pipeline
        .process_document("corrupt.docx", b"not-a-docx")
        .unwrap_err();
    match err {
        PipelineError::Document(DocumentError::Conversion(detail)) => {
            assert!(detail.contains("File conversion failed"), "{detail}");
        }
        other => panic!("expected Conversion, got {other:?}"),
    }
    // No partial content anywhere: no row, no build, no file.
    assert_eq!(h.db.count_documents().unwrap(), 0);
    assert!(h.db.last_build().unwrap().is_none());
    let documents_dir = h.settings.static_dir.join("src").join("documents");
    assert!(fs::read_dir(documents_dir).unwrap().next().is_none());
}

#[test]
fn converter_unreachable_and_sidecar_failures_record_nothing() {
    let (h, _transport) = doc_harness(vec![Err("connection refused".to_string())]);
    let err = h
        .pipeline
        .process_document("deck.pptx", b"bytes")
        .unwrap_err();
    assert!(
        matches!(
            err,
            PipelineError::Document(DocumentError::ConverterUnavailable(_))
        ),
        "{err:?}"
    );

    let (h2, _transport2) = doc_harness(vec![Ok((
        500,
        r#"{"detail": "internal conversion error"}"#.to_string(),
    ))]);
    let err = h2
        .pipeline
        .process_document("deck.pptx", b"bytes")
        .unwrap_err();
    match err {
        PipelineError::Document(DocumentError::ConverterUnavailable(msg)) => {
            assert!(msg.contains("500"), "{msg}");
        }
        other => panic!("expected ConverterUnavailable, got {other:?}"),
    }
    assert_eq!(h.db.count_documents().unwrap(), 0);
    assert_eq!(h2.db.count_documents().unwrap(), 0);
}

#[test]
fn empty_conversion_output_is_rejected() {
    // A 200 with no text is a failed conversion, not an empty document.
    let (h, _transport) = doc_harness(vec![ok_conversion("   ", "Empty", ".docx")]);
    let err = h
        .pipeline
        .process_document("empty.docx", b"bytes")
        .unwrap_err();
    match err {
        PipelineError::Document(DocumentError::Conversion(msg)) => {
            assert!(msg.contains("no text"), "{msg}");
        }
        other => panic!("expected Conversion, got {other:?}"),
    }
    assert_eq!(h.db.count_documents().unwrap(), 0);
}

#[test]
fn sidecar_size_cap_maps_to_too_large() {
    // The API layer pre-checks MAX_UPLOAD_MB, so reaching the sidecar's own
    // cap means a config mismatch — it must still surface as 413-shaped.
    let (h, _transport) = doc_harness(vec![Ok((
        413,
        r#"{"detail": "body exceeds the 1 MB limit"}"#.to_string(),
    ))]);
    let err = h
        .pipeline
        .process_document("big.xlsx", b"bytes")
        .unwrap_err();
    assert!(
        matches!(err, PipelineError::Document(DocumentError::TooLarge(_))),
        "{err:?}"
    );
    assert_eq!(h.db.count_documents().unwrap(), 0);
}

#[test]
fn document_slug_collision_gets_suffix() {
    // No natural unique key: a re-upload gets the next free suffix, like
    // papers without a DOI.
    let h = paper_harness();
    let first = h.pipeline.process_document("notes.md", b"# One\n").unwrap();
    let second = h.pipeline.process_document("notes.md", b"# Two\n").unwrap();
    assert_eq!(first.document.slug, "notes");
    assert_eq!(second.document.slug, "notes-2");
    assert!(h.db.get_document("notes-2").unwrap().is_some());
}

#[test]
fn document_failed_build_rolls_back_row_and_discards_work() {
    let h = paper_harness();
    // Delete the live theme CSS: the staged build refuses to run without it.
    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();

    let err = h
        .pipeline
        .process_document("notes.md", b"# Body\n")
        .unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");

    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "error");
    let documents_dir = h.settings.static_dir.join("src").join("documents");
    assert!(fs::read_dir(documents_dir).unwrap().next().is_none());
    assert_eq!(h.db.count_documents().unwrap(), 0);
    assert_work_clean(&h);
}

// --- TestDeleteDocument --------------------------------------------------------------------

#[test]
fn document_delete_removes_file_and_row() {
    let h = paper_harness();
    let outcome = h
        .pipeline
        .process_document("deletable.md", b"# Bye\n")
        .unwrap();
    let slug = outcome.document.slug;

    assert!(h.pipeline.delete_document(&slug).unwrap());
    assert!(h.db.get_document(&slug).unwrap().is_none());
    assert!(!h
        .settings
        .static_dir
        .join("src")
        .join("documents")
        .join(format!("{slug}.md"))
        .exists());
    let summary = read(&h.settings.static_dir.join("src").join("SUMMARY.md"));
    assert!(!summary.contains(format!("documents/{slug}.md").as_str()));
    assert!(!h.pipeline.delete_document(&slug).unwrap());
}

#[test]
fn document_delete_build_failure_rolls_back_db_row() {
    let h = paper_harness();
    let outcome = h
        .pipeline
        .process_document("sticky.md", b"# Body\n")
        .unwrap();
    let slug = outcome.document.slug;

    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();

    let err = h.pipeline.delete_document(&slug).unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");

    // The live book still has the document and the database row was restored.
    assert!(h.db.get_document(&slug).unwrap().is_some());
    assert!(h
        .settings
        .static_dir
        .join("src")
        .join("documents")
        .join(format!("{slug}.md"))
        .is_file());
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "error");
}

// --- TestRenameDocument ---------------------------------------------------------------------

#[test]
fn document_rename_updates_heading_db_summary_and_book() {
    let h = paper_harness();
    let outcome = h
        .pipeline
        .process_document("renameable.md", b"# Old\n")
        .unwrap();
    let slug = outcome.document.slug;

    assert!(h.pipeline.rename_document(&slug, "New Doc Title").unwrap());

    let row = h.db.get_document(&slug).unwrap().unwrap();
    assert_eq!(row.title, "New Doc Title");
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("documents")
            .join(format!("{slug}.md")),
    );
    assert!(md.starts_with("# New Doc Title\n"), "{md}");
    let summary = read(&h.settings.static_dir.join("src").join("SUMMARY.md"));
    assert!(summary.contains(&format!("- [New Doc Title](documents/{slug}.md)")));
    let built = read(
        &h.settings
            .static_dir
            .join("book")
            .join("documents")
            .join(format!("{slug}.html")),
    );
    assert!(built.contains("New Doc Title"));
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "success");

    assert!(!h.pipeline.rename_document("nope", "x").unwrap());
    // Same-title rename is a no-op that does not rebuild.
    let builds_before = h.db.recent_builds(100).unwrap().len();
    assert!(h.pipeline.rename_document(&slug, "New Doc Title").unwrap());
    assert_eq!(h.db.recent_builds(100).unwrap().len(), builds_before);
}

#[test]
fn document_rename_build_failure_rolls_back_title() {
    let h = paper_harness();
    let outcome = h
        .pipeline
        .process_document("sticky-doc.md", b"# Body\n")
        .unwrap();
    let slug = outcome.document.slug;

    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();

    let err = h
        .pipeline
        .rename_document(&slug, "Should Not Stick")
        .unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");

    let row = h.db.get_document(&slug).unwrap().unwrap();
    assert_eq!(row.title, "sticky-doc");
    let md = read(
        &h.settings
            .static_dir
            .join("src")
            .join("documents")
            .join(format!("{slug}.md")),
    );
    assert!(md.starts_with("# sticky-doc\n"), "{md}");
    let last = h.db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "error");
}

// --- Publication journal (crash consistency) ------------------------------------------------

/// Recursive directory copy, for hand-building a staged generation.
fn copy_tree(src: &std::path::Path, dst: &std::path::Path) {
    if src.is_file() {
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::copy(src, dst).unwrap();
        return;
    }
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        copy_tree(&entry.path(), &dst.join(entry.file_name()));
    }
}

#[test]
fn a_crash_between_the_database_and_the_files_is_reverted_on_restart() {
    // The audit's scenario: a replacement deletes the old row and inserts
    // the new one *before* the build, and the process dies before the
    // publication marker is written, so the in-process rollback never runs.
    // The crash state is the journal snapshot plus the mutated rows, and a
    // restart puts the database back where the files are.
    let h = paper_harness();
    let pdf = build_pdf(
        &["Edition One", "first body text"],
        Some("Edition One"),
        None,
    );
    let first = h.pipeline.process_paper(&pdf).unwrap();
    let slug = first.paper.slug.clone();
    let digest_before =
        h.db.digest_of(DigestKind::Paper, &slug)
            .unwrap()
            .expect("the published paper has a digest");

    // The crash state: the journaled snapshot and the replacement's
    // mutations, with no commit and therefore no marker. Simulated with
    // the same database calls the pipeline makes — an in-process failure
    // would instead run the compensation.
    h.db.begin_publication("replace_paper").unwrap();
    h.db.delete_paper(&slug).unwrap();
    h.db.delete_digests_for(DigestKind::Paper, &slug).unwrap();
    let replacement = PaperRecord {
        id: 0,
        slug: slug.clone(),
        title: "Edition Two".to_string(),
        authors: String::new(),
        year: String::new(),
        venue: String::new(),
        doi: String::new(),
        markdown_path: format!("papers/{slug}.md"),
        created_at: "t-later".to_string(),
    };
    h.db.insert_paper(&replacement, false).unwrap();
    h.db.record_digest(DigestKind::Paper, "second-digest", &slug, "t-later")
        .unwrap();
    // The torn state is real: the row at the slug is the replacement, not
    // the original the live tree still holds …
    assert_eq!(h.db.get_paper(&slug).unwrap().unwrap().title, "Edition Two");

    // … while the live tree is still the previous generation. A restart:
    // filesystem recovery finds nothing to finish (no marker — the commit
    // never began), and the reconciliation reverts the journal.
    let coordinator = BookCoordinator::new(&h.settings).unwrap();
    assert!(!coordinator.recovery_saw_marker());
    reconcile_publication(&h.db, &coordinator);

    // The database is back where the files are.
    assert!(h.db.pending_publication().unwrap().is_none());
    let restored = h.db.get_paper(&slug).unwrap().expect("the row is restored");
    assert_eq!(restored.title, "Edition One");
    assert_eq!(restored.created_at, first.paper.created_at);
    assert_eq!(
        h.db.digest_of(DigestKind::Paper, &slug).unwrap().as_deref(),
        Some(digest_before.as_str())
    );
    assert!(h
        .db
        .find_digest(DigestKind::Paper, "second-digest")
        .unwrap()
        .is_none());

    // Restart twice: the reconciliation is safe to repeat.
    let coordinator = BookCoordinator::new(&h.settings).unwrap();
    reconcile_publication(&h.db, &coordinator);
    assert!(h.db.get_paper(&slug).unwrap().is_some());
    assert!(h.db.pending_publication().unwrap().is_none());
    assert_work_clean(&h);
}

#[test]
fn a_successful_publish_resolves_the_journal() {
    // The commit's confirmation hook clears the journal inside the critical
    // section: after a successful publication nothing is pending, so a
    // later crash can never mistake this generation for an interrupted one.
    let h = paper_harness();
    let pdf = build_pdf(
        &["Published Paper", "some body text"],
        Some("Published Paper"),
        None,
    );
    h.pipeline.process_paper(&pdf).unwrap();
    assert!(h.db.pending_publication().unwrap().is_none());
    assert_work_clean(&h);
}

#[test]
fn a_failed_publish_leaves_the_journal_and_a_restart_clears_it() {
    // The deterministic build failure (the theme file is missing from the
    // live tree): the commit fails, the in-process compensation puts the
    // database and the tree back — and the journal is left pending, which
    // proves the operation journaled before it mutated. A restart reverts
    // it to the snapshot (which equals the compensated state), clearing it.
    let h = paper_harness();
    fs::remove_file(h.settings.static_dir.join("theme").join("style.css")).unwrap();
    let pdf = build_pdf(
        &["Doomed Paper", "some body text"],
        Some("Doomed Paper"),
        None,
    );
    let err = h.pipeline.process_paper(&pdf).unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");

    assert!(
        h.db.pending_publication().unwrap().is_some(),
        "the operation must journal before its first mutation"
    );
    assert!(h.db.list_papers().unwrap().is_empty());

    let coordinator = BookCoordinator::new(&h.settings).unwrap();
    reconcile_publication(&h.db, &coordinator);
    assert!(h.db.pending_publication().unwrap().is_none());
    assert!(h.db.list_papers().unwrap().is_empty());
    assert_work_clean(&h);
}

#[test]
fn a_crash_mid_swap_is_resolved_as_published_on_restart() {
    // The marker survived: startup recovery finishes the interrupted swap,
    // so the live tree holds the new generation and the database already
    // describes it. The reconciliation resolves the journal instead of
    // reverting, and the post-mutation rows stay.
    let h = paper_harness();
    let pdf = build_pdf(
        &["First Paper", "first body text"],
        Some("First Paper"),
        None,
    );
    let first = h.pipeline.process_paper(&pdf).unwrap();

    // A second operation crashed mid-swap: journal + mutation + a complete
    // staged generation under `.publish.new` + the marker.
    h.db.begin_publication("publish_paper").unwrap();
    let second = PaperRecord {
        id: 0,
        slug: "second-paper".to_string(),
        title: "Second Paper".to_string(),
        authors: String::new(),
        year: String::new(),
        venue: String::new(),
        doi: String::new(),
        markdown_path: "papers/second-paper.md".to_string(),
        created_at: "t-later".to_string(),
    };
    h.db.insert_paper(&second, false).unwrap();
    let static_dir = &h.settings.static_dir;
    let publish_new = static_dir.join(".publish.new");
    copy_tree(&static_dir.join("src"), &publish_new.join("src"));
    copy_tree(&static_dir.join("book"), &publish_new.join("book"));
    fs::write(static_dir.join(".publish.pending"), "t\n").unwrap();

    let coordinator = BookCoordinator::new(&h.settings).unwrap();
    assert!(coordinator.recovery_saw_marker());
    reconcile_publication(&h.db, &coordinator);

    // The journal is resolved — the mutation stays — and the machinery is
    // cleaned up by the recovery.
    assert!(h.db.pending_publication().unwrap().is_none());
    let slugs: Vec<String> =
        h.db.list_papers()
            .unwrap()
            .iter()
            .map(|paper| paper.slug.clone())
            .collect();
    assert!(slugs.contains(&first.paper.slug), "{slugs:?}");
    assert!(slugs.contains(&"second-paper".to_string()), "{slugs:?}");
    assert!(!publish_new.exists());
    assert!(!static_dir.join(".publish.pending").exists());
    assert!(!static_dir.join(".publish.old").exists());
}

#[test]
fn a_blocked_recovery_leaves_the_journal_untouched() {
    // The sabotage the F10 tests use: `.publish.old` exists as a plain
    // file, so recovery cannot retire the live component and blocks. While
    // the filesystem truth is unknown the reconciliation must not touch
    // the journal — commits are refused anyway until the state clears.
    let h = paper_harness();
    let pdf = build_pdf(
        &["Blocked Paper", "some body text"],
        Some("Blocked Paper"),
        None,
    );
    h.pipeline.process_paper(&pdf).unwrap();
    h.db.begin_publication("publish_paper").unwrap();

    let static_dir = &h.settings.static_dir;
    let publish_new = static_dir.join(".publish.new");
    copy_tree(&static_dir.join("src"), &publish_new.join("src"));
    copy_tree(&static_dir.join("book"), &publish_new.join("book"));
    fs::write(static_dir.join(".publish.pending"), "t\n").unwrap();
    fs::write(static_dir.join(".publish.old"), "not a directory").unwrap();

    let coordinator = BookCoordinator::new(&h.settings).unwrap();
    assert!(coordinator.publication_blocked());
    reconcile_publication(&h.db, &coordinator);

    assert_eq!(
        h.db.pending_publication().unwrap().as_deref(),
        Some("publish_paper")
    );
    // The sabotage and the marker survive for the next restart.
    assert!(static_dir.join(".publish.pending").exists());
    assert!(static_dir.join(".publish.old").is_file());
}

#[test]
fn a_rollback_underway_is_retracted_never_cemented_as_published() {
    // The F18 shape end to end: a commit fails *after* its swap ran and
    // its compensation fails while restoring — the marker survives, the
    // live tree is left holding the rejected generation while the
    // pipeline's compensation rolls the database back. A restart that
    // read the marker alone as "the swap completed" would resolve the
    // journal and cement that torn state. The journal's rollback intent
    // says the opposite: the files are retracted to the previous
    // generation and the journal is reverted.
    let h = paper_harness();
    let first_pdf = build_pdf(
        &["Keeper Paper", "first body text"],
        Some("Keeper Paper"),
        None,
    );
    let first = h.pipeline.process_paper(&first_pdf).unwrap();
    let slug = first.paper.slug.clone();
    let live_md = h
        .settings
        .static_dir
        .join("src")
        .join("papers")
        .join(format!("{slug}.md"));
    assert!(live_md.is_file());

    // The doomed publication: the commit is refused after the swap ran,
    // and the compensation's restore rename is refused with it — the
    // deterministic stand-ins for I/O failures no filesystem sabotage
    // reaches (the sabotage moves away with the retired component).
    h.pipeline.coordinator().set_faults(Faults {
        fail_commit_after_swap: true,
        fail_restore_rename: true,
    });
    let doomed_pdf = build_pdf(
        &["Doomed Paper", "doomed body text"],
        Some("Doomed Paper"),
        None,
    );
    let err = h.pipeline.process_paper(&doomed_pdf).unwrap_err();
    assert!(matches!(err, PipelineError::Build(_)), "{err:?}");

    // The post-failure state: the journal is pending *with the rollback
    // intent*, the marker survived, and the database is already back to
    // the keeper alone (the in-process compensation rolled it back).
    assert_eq!(
        h.db.pending_publication().unwrap().as_deref(),
        Some("publish_paper")
    );
    assert_eq!(
        h.db.publication_phase().unwrap().as_deref(),
        Some(JOURNAL_PHASE_ROLLING_BACK)
    );
    let papers = h.db.list_papers().unwrap();
    assert_eq!(papers.len(), 1);
    assert_eq!(papers[0].slug, slug);

    // The restart: the phase is read before the coordinator recovers, so
    // recovery retracts the files instead of finishing the swap …
    let coordinator =
        BookCoordinator::new_with_journal(&h.settings, Some(JOURNAL_PHASE_ROLLING_BACK)).unwrap();
    assert!(!coordinator.publication_blocked());
    // … and the reconciliation reverts the journal because the phase
    // says so — the marker evidence only decides the `""` case.
    reconcile_publication(&h.db, &coordinator);

    // The live tree is the previous generation again: the keeper's file
    // is back and the rejected generation left no trace.
    assert!(live_md.is_file());
    let papers_dir = h.settings.static_dir.join("src").join("papers");
    let entries: Vec<String> = fs::read_dir(&papers_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec![format!("{slug}.md")], "{entries:?}");
    // The journal is cleared and the publication machinery is gone.
    assert!(h.db.pending_publication().unwrap().is_none());
    let static_dir = &h.settings.static_dir;
    for name in [".publish.new", ".publish.old", ".publish.pending"] {
        assert!(!static_dir.join(name).exists(), "{name} must be cleaned up");
    }

    // A further restart is a no-op: nothing is pending and nothing is
    // retained, whatever the phase argument happens to say.
    let coordinator =
        BookCoordinator::new_with_journal(&h.settings, Some(JOURNAL_PHASE_ROLLING_BACK)).unwrap();
    reconcile_publication(&h.db, &coordinator);
    assert!(h.db.pending_publication().unwrap().is_none());
    assert_eq!(h.db.list_papers().unwrap().len(), 1);
    assert_work_clean(&h);
}
