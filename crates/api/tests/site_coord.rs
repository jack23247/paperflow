//! Tests for the BookCoordinator staging/commit protocol, SUMMARY updates and
//! the in-process site generator.
//!
//! Port of `backend/tests/test_site_coord.py`.

mod common;

use std::fs;
use std::path::Path;

use common::{make_workdir, test_settings};
use paperflow_api::site_coord::{
    update_summary_md, BookCoordinator, DOCUMENTS_END, DOCUMENTS_START, PAPERS_END, PAPERS_START,
    WEB_END, WEB_START,
};
use paperflow_api::sitegen::SiteGenerator;
use tempfile::TempDir;

fn summary_path(workdir: &common::Workdir) -> std::path::PathBuf {
    workdir.static_dir.join("src").join("SUMMARY.md")
}

// --- TestSummaryUpdates ------------------------------------------------------------------

#[test]
fn rewrites_managed_sections_preserving_other_content() {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let summary = summary_path(&workdir);
    update_summary_md(
        &summary,
        &[(
            "Sample Paper".to_string(),
            "papers/sample-paper.md".to_string(),
        )],
        &[(
            "Sample Doc".to_string(),
            "documents/sample-doc.md".to_string(),
        )],
        &[("My Article".to_string(), "web/my-article.md".to_string())],
    )
    .unwrap();
    let text = fs::read_to_string(&summary).unwrap();
    assert!(text.contains("- [Intro](index.md)")); // user content preserved
    assert!(text.contains(&format!(
        "{PAPERS_START}\n- [Sample Paper](papers/sample-paper.md)\n{PAPERS_END}"
    )));
    assert!(text.contains(&format!(
        "{DOCUMENTS_START}\n- [Sample Doc](documents/sample-doc.md)\n{DOCUMENTS_END}"
    )));
    assert!(text.contains(&format!(
        "{WEB_START}\n- [My Article](web/my-article.md)\n{WEB_END}"
    )));
}

#[test]
fn idempotent_rewrite() {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let summary = summary_path(&workdir);
    let entries = vec![(
        "Sample Paper".to_string(),
        "papers/sample-paper.md".to_string(),
    )];
    update_summary_md(&summary, &entries, &[], &[]).unwrap();
    let first = fs::read_to_string(&summary).unwrap();
    update_summary_md(&summary, &entries, &[], &[]).unwrap();
    // No duplication.
    assert_eq!(fs::read_to_string(&summary).unwrap(), first);
}

#[test]
fn missing_markers_get_sections_appended() {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let summary = workdir.static_dir.join("src").join("PLAIN.md");
    fs::write(&summary, "# Summary\n\n- [Index](index.md)\n").unwrap();
    update_summary_md(
        &summary,
        &[],
        &[],
        &[("W".to_string(), "web/w.md".to_string())],
    )
    .unwrap();
    let text = fs::read_to_string(&summary).unwrap();
    assert!(text.contains(WEB_START) && text.contains(WEB_END));
    assert!(text.contains("- [W](web/w.md)"));
}

#[test]
fn empty_entries_clears_section_body() {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let summary = summary_path(&workdir);
    update_summary_md(
        &summary,
        &[],
        &[],
        &[("W".to_string(), "web/w.md".to_string())],
    )
    .unwrap();
    update_summary_md(&summary, &[], &[], &[]).unwrap();
    let text = fs::read_to_string(&summary).unwrap();
    assert!(text.contains(&format!("{WEB_START}\n\n{WEB_END}")));
}

// --- TestCoordinator ------------------------------------------------------------------------

struct CoordHarness {
    _temp: TempDir,
    settings: paperflow_core::config::Settings,
}

fn coord_harness() -> CoordHarness {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let settings = test_settings(&workdir);
    CoordHarness {
        _temp: temp,
        settings,
    }
}

#[test]
fn stage_copies_tree_and_build_commits() {
    let h = coord_harness();
    let settings = &h.settings;
    // Theme assets (style.css, vendored fonts) must be staged too, or the
    // generator in the staged tree has nothing to copy into book/theme/.
    let coord = BookCoordinator::new(settings).unwrap();
    let work = coord.stage().unwrap();
    assert!(work.join("static").join("src").join("SUMMARY.md").exists());
    assert!(work.join("static").join("theme").join("style.css").exists());
    assert!(work
        .join("static")
        .join("theme")
        .join("fonts")
        .join("test.woff2")
        .exists());
    // Staging must not have touched the live tree.
    assert!(!settings.static_dir.join("book").exists());

    coord.build(&work, None).unwrap();
    assert!(work.join("static").join("book").is_dir());

    // Add a new page in the staged src after the build, then commit.
    fs::write(
        work.join("static")
            .join("src")
            .join("papers")
            .join("new.md"),
        "# New paper\n",
    )
    .unwrap();
    coord.commit(&work).unwrap();

    // Live src now contains the new page; live book was swapped in. The book
    // was built *before* new.md was added, so it reflects the src state at
    // build time (a fresh build would pick the page up).
    assert!(settings
        .static_dir
        .join("src")
        .join("papers")
        .join("new.md")
        .exists());
    assert!(settings.static_dir.join("book").join("index.html").exists());
    assert!(!settings
        .static_dir
        .join("book")
        .join("papers")
        .join("new.html")
        .exists());
    // A confirmed commit leaves no publication machinery behind.
    for name in [
        ".book.old",
        ".publish.new",
        ".publish.old",
        ".publish.pending",
    ] {
        assert!(
            !settings.static_dir.join(name).exists(),
            "{name} must not survive a confirmed commit"
        );
    }
}

#[test]
fn commit_replaces_stale_source_files() {
    // The generation swap replaces the live src wholesale: a file that the
    // staged tree no longer carries is gone after the commit, exactly as the
    // old empty-then-copy mirror did it — without ever emptying the live
    // tree in place.
    let h = coord_harness();
    let settings = &h.settings;
    let stale = settings
        .static_dir
        .join("src")
        .join("papers")
        .join("stale.md");
    fs::write(&stale, "# Stale\n").unwrap();

    let coord = BookCoordinator::new(settings).unwrap();
    let work = coord.stage().unwrap();
    coord.build(&work, None).unwrap();
    // The item is removed from the staged tree mid-operation, the way a
    // delete pipeline does; the commit must not carry it into the live tree.
    fs::remove_file(
        work.join("static")
            .join("src")
            .join("papers")
            .join("stale.md"),
    )
    .unwrap();
    coord.commit(&work).unwrap();

    assert!(
        !settings
            .static_dir
            .join("src")
            .join("papers")
            .join("stale.md")
            .exists(),
        "the committed generation must not carry stale files"
    );
    assert!(settings.static_dir.join("src").join("SUMMARY.md").is_file());
}

#[test]
fn failed_build_raises_and_leaves_live_tree_untouched() {
    let h = coord_harness();
    let settings = &h.settings;
    let coord = BookCoordinator::new(settings).unwrap();
    let work = coord.stage().unwrap();
    // Delete the staged SUMMARY.md so the generator must fail.
    fs::remove_file(work.join("static").join("src").join("SUMMARY.md")).unwrap();
    let err = coord.build(&work, None).unwrap_err();
    assert!(
        err.0.contains("site generation failed"),
        "unexpected error: {}",
        err.0
    );
    assert!(!settings.static_dir.join("book").exists());
    coord.discard(&work);
}

#[test]
fn stage_io_error_wraps_into_build_error() {
    // An unreadable file in the live tree must surface as a clean BuildError
    // (API 500 with detail), not leak as a raw 500.
    let h = coord_harness();
    let settings = &h.settings;
    // Root can read chmod-000 files: probe and skip in that case.
    let probe = settings.static_dir.join("src").join("probe.md");
    fs::write(&probe, "x").unwrap();
    set_permissions(&probe, 0).unwrap();
    let readable = fs::read_to_string(&probe).is_ok();
    set_permissions(&probe, 0o644).unwrap();
    fs::remove_file(&probe).unwrap();
    if readable {
        eprintln!("skipping: running as root (chmod-000 files stay readable)");
        return;
    }

    let target = settings.static_dir.join("src").join("SUMMARY.md");
    set_permissions(&target, 0).unwrap();
    let result = BookCoordinator::new(settings).and_then(|coord| coord.stage());
    set_permissions(&target, 0o644).unwrap();
    let err = result.unwrap_err();
    assert!(
        err.0.contains("staging the book tree failed"),
        "unexpected error: {}",
        err.0
    );
    // The failed scratch dir must have been discarded.
    let work = settings.work_dir();
    assert!(fs::read_dir(work).unwrap().next().is_none());
}

fn set_permissions(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[test]
fn cleanup_orphans_removes_stale_work_dirs() {
    let h = coord_harness();
    let settings = &h.settings;
    let stale = settings.work_dir().join("stale-dir");
    fs::create_dir_all(&stale).unwrap();
    fs::write(stale.join("junk.md"), "x").unwrap();
    let _coord = BookCoordinator::new(settings).unwrap();
    assert!(!stale.exists());
}

// --- Publication recovery -------------------------------------------------------------------

/// Write a marker file into a fake generation part so tests can tell
/// generations apart by content.
fn seed_part(dir: &Path, part: &str, marker: &str) {
    fs::create_dir_all(dir.join(part)).unwrap();
    fs::write(dir.join(part).join("marker.txt"), marker).unwrap();
}

fn marker_of(static_dir: &Path, part: &str) -> String {
    fs::read_to_string(static_dir.join(part).join("marker.txt")).unwrap()
}

#[test]
fn recovery_completes_an_interrupted_swap() {
    // The state a crash leaves after the marker but before (or during) the
    // renames: the live tree holds the old generation, the complete new one
    // waits in .publish.new. Startup must finish the swap, not discard it.
    let h = coord_harness();
    let settings = &h.settings;
    let static_dir = &settings.static_dir;
    seed_part(static_dir, "src", "old-src");
    seed_part(static_dir, "book", "old-book");
    let publish_new = static_dir.join(".publish.new");
    seed_part(&publish_new, "src", "new-src");
    seed_part(&publish_new, "book", "new-book");
    fs::write(static_dir.join(".publish.pending"), "t\n").unwrap();

    let _coord = BookCoordinator::new(settings).unwrap();

    assert_eq!(marker_of(static_dir, "src"), "new-src");
    assert_eq!(marker_of(static_dir, "book"), "new-book");
    for name in [".publish.new", ".publish.old", ".publish.pending"] {
        assert!(!static_dir.join(name).exists(), "{name} must be cleaned up");
    }
}

#[test]
fn recovery_finishes_a_half_done_component_swap() {
    // A crash between the two renames of one component: src is already the
    // new generation (its old copy sits in .publish.old), book has not been
    // swapped yet. Recovery must complete the book swap and leave src alone.
    let h = coord_harness();
    let settings = &h.settings;
    let static_dir = &settings.static_dir;
    seed_part(static_dir, "src", "new-src");
    let publish_old = static_dir.join(".publish.old");
    seed_part(&publish_old, "src", "old-src");
    let publish_new = static_dir.join(".publish.new");
    seed_part(&publish_new, "book", "new-book");
    fs::write(static_dir.join(".publish.pending"), "t\n").unwrap();

    let _coord = BookCoordinator::new(settings).unwrap();

    assert_eq!(marker_of(static_dir, "src"), "new-src");
    assert_eq!(marker_of(static_dir, "book"), "new-book");
    assert!(!static_dir.join(".publish.old").exists());
    assert!(!static_dir.join(".publish.new").exists());
    assert!(!static_dir.join(".publish.pending").exists());
}

#[test]
fn recovery_restores_a_component_that_went_missing() {
    // The defensive rule: a component missing from the live tree with no new
    // copy staged is restored from the retained previous generation rather
    // than left absent.
    let h = coord_harness();
    let settings = &h.settings;
    let static_dir = &settings.static_dir;
    seed_part(static_dir, "book", "old-book");
    let publish_old = static_dir.join(".publish.old");
    seed_part(&publish_old, "src", "old-src");
    let publish_new = static_dir.join(".publish.new");
    seed_part(&publish_new, "book", "new-book");
    fs::write(static_dir.join(".publish.pending"), "t\n").unwrap();
    // src goes missing from the live tree entirely (the workdir fixture
    // creates it, so take it out again).
    fs::remove_dir_all(static_dir.join("src")).unwrap();

    let _coord = BookCoordinator::new(settings).unwrap();

    assert_eq!(marker_of(static_dir, "src"), "old-src");
    assert_eq!(marker_of(static_dir, "book"), "new-book");
    assert!(!static_dir.join(".publish.old").exists());
}

#[test]
fn recovery_discards_an_unmarked_partial_copy() {
    // No marker means the copy never finished, so no swap may have begun:
    // the partial copy is discarded and the live tree is untouched.
    let h = coord_harness();
    let settings = &h.settings;
    let static_dir = &settings.static_dir;
    seed_part(static_dir, "src", "live-src");
    seed_part(static_dir, "book", "live-book");
    let publish_new = static_dir.join(".publish.new");
    seed_part(&publish_new, "src", "partial-src");
    // No .publish.pending marker.

    let _coord = BookCoordinator::new(settings).unwrap();

    assert_eq!(marker_of(static_dir, "src"), "live-src");
    assert_eq!(marker_of(static_dir, "book"), "live-book");
    assert!(!publish_new.exists());
}

#[test]
fn recovery_cleans_state_after_a_confirmed_swap() {
    // The crash window inside a commit's final cleanup: the swap finished
    // (nothing staged, the live tree is the new generation) but the marker
    // and the backup survived. Recovery verifies the live tree and clears
    // the debris; the legacy `.book.old` of older versions goes too.
    let h = coord_harness();
    let settings = &h.settings;
    let static_dir = &settings.static_dir;
    seed_part(static_dir, "src", "live-src");
    seed_part(static_dir, "book", "live-book");
    fs::create_dir_all(static_dir.join(".book.old")).unwrap();
    fs::write(static_dir.join(".book.old").join("index.html"), "x").unwrap();
    fs::write(static_dir.join(".publish.pending"), "t\n").unwrap();
    fs::create_dir_all(static_dir.join(".publish.old")).unwrap();

    let coord = BookCoordinator::new(settings).unwrap();

    assert!(!coord.publication_blocked());
    assert!(!static_dir.join(".book.old").exists());
    assert!(!static_dir.join(".publish.pending").exists());
    assert!(!static_dir.join(".publish.old").exists());
    assert_eq!(marker_of(static_dir, "src"), "live-src");
}

#[test]
fn recovery_quarantines_an_unmarked_old_generation() {
    // A `.publish.old` without a marker has no provenance: no swap can be
    // attributed to it, so recovery does not adopt it as generation state.
    // It may still hold the only copy of something needed, though, so it
    // is moved to a unique quarantine path outside the `.publish.*`
    // namespace every commit clears — never silently discarded, and never
    // deleted by a later publication. Publication stays unblocked: the
    // live tree is untouched and whole.
    let h = coord_harness();
    let settings = &h.settings;
    let static_dir = &settings.static_dir;
    seed_part(static_dir, "src", "live-src");
    seed_part(static_dir, "book", "live-book");
    seed_part(&static_dir.join(".publish.old"), "book", "mystery-book");

    let coord = BookCoordinator::new(settings).unwrap();

    assert!(!coord.publication_blocked());
    assert!(!static_dir.join(".publish.old").exists());
    assert_eq!(marker_of(static_dir, "src"), "live-src");
    let quarantined = quarantined_dir(static_dir);
    assert_eq!(marker_of(&quarantined, "book"), "mystery-book");

    // Two full publications: the quarantined backup survives both, and
    // nothing else reappears under the publication machinery's names.
    for _ in 0..2 {
        let work = coord.stage().unwrap();
        coord.build(&work, None).unwrap();
        coord.commit(&work).unwrap();
    }
    assert_eq!(marker_of(&quarantined, "book"), "mystery-book");
    for name in [".publish.new", ".publish.old", ".publish.pending"] {
        assert!(!static_dir.join(name).exists(), "{name} must be cleaned up");
    }
}

/// The single entry of the quarantine area, panicking if there is not
/// exactly one.
fn quarantined_dir(static_dir: &Path) -> std::path::PathBuf {
    let quarantine = static_dir.join(".quarantine");
    let entries: Vec<std::path::PathBuf> = fs::read_dir(&quarantine)
        .unwrap_or_else(|e| panic!("read {}: {e}", quarantine.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected one quarantined backup: {entries:?}"
    );
    entries.into_iter().next().unwrap()
}

#[test]
fn failed_recovery_retains_the_state_and_blocks_until_restart() {
    // Sabotage: `.publish.old` exists as a plain file, so recovery cannot
    // create the retirement directory. The recovery must fail *without*
    // discarding anything — the marker, the retained copies and the live
    // tree all survive — and block every later commit. After the obstacle
    // is cleared, a restart completes the interrupted swap.
    let h = coord_harness();
    let settings = &h.settings;
    let static_dir = &settings.static_dir;
    seed_part(static_dir, "src", "old-src");
    seed_part(static_dir, "book", "old-book");
    let publish_new = static_dir.join(".publish.new");
    seed_part(&publish_new, "src", "new-src");
    seed_part(&publish_new, "book", "new-book");
    fs::write(static_dir.join(".publish.pending"), "t\n").unwrap();
    fs::write(static_dir.join(".publish.old"), "not a directory").unwrap();

    let coord = BookCoordinator::new(settings).unwrap();
    assert!(
        coord.publication_blocked(),
        "a failed recovery must block publication"
    );
    // Nothing was discarded: the marker, the sabotage and both staged
    // generations are all still on disk for the next restart.
    assert!(static_dir.join(".publish.pending").exists());
    assert!(static_dir.join(".publish.old").is_file());
    assert!(publish_new.join("src").join("marker.txt").is_file());
    assert_eq!(marker_of(static_dir, "src"), "old-src");
    assert_eq!(marker_of(static_dir, "book"), "old-book");

    // While blocked, no commit may run — not even one that would clean the
    // retained state away.
    let work = coord.stage().unwrap();
    coord.build(&work, None).unwrap();
    let err = coord.commit(&work).unwrap_err();
    assert!(err.0.contains("blocked"), "unexpected error: {}", err.0);
    assert!(static_dir.join(".publish.pending").exists());

    // Clear the obstacle and restart: recovery now completes the swap.
    fs::remove_file(static_dir.join(".publish.old")).unwrap();
    let coord2 = BookCoordinator::new(settings).unwrap();
    assert!(!coord2.publication_blocked());
    assert_eq!(marker_of(static_dir, "src"), "new-src");
    assert_eq!(marker_of(static_dir, "book"), "new-book");
    for name in [".publish.new", ".publish.old", ".publish.pending"] {
        assert!(!static_dir.join(name).exists(), "{name} must be cleaned up");
    }
}

#[test]
fn a_retracted_publication_rolls_the_files_back_not_forward() {
    // The F18 crash shape: a commit whose compensation died mid-restore.
    // The marker survived and the live tree holds the *new* generation,
    // while the journal records that the operation is rolling its database
    // changes back. A restart must not read the marker as "finish the
    // swap": the previous generation is authoritative, so the retained
    // copies go back in place and the rejected generation is discarded.
    let h = coord_harness();
    let settings = &h.settings;
    let static_dir = &settings.static_dir;
    let publish_new = static_dir.join(".publish.new");
    // Post-crash filesystem: live = new generation, `.publish.old` = the
    // retained previous one, marker present, and the rejected generation's
    // staged copy may or may not have been cleaned (simulate it left).
    seed_part(static_dir, "src", "new-src");
    seed_part(static_dir, "book", "new-book");
    let publish_old = static_dir.join(".publish.old");
    seed_part(&publish_old, "src", "old-src");
    seed_part(&publish_old, "book", "old-book");
    seed_part(&publish_new, "src", "rejected-src");
    seed_part(&publish_new, "book", "rejected-book");
    fs::write(static_dir.join(".publish.pending"), "t\n").unwrap();

    let coord = BookCoordinator::new_with_journal(settings, Some("rolling_back")).unwrap();

    assert!(!coord.publication_blocked());
    // The retained previous generation is back where it belongs …
    assert_eq!(marker_of(static_dir, "src"), "old-src");
    assert_eq!(marker_of(static_dir, "book"), "old-book");
    // … the rejected generation and every trace of the interrupted swap
    // are gone.
    for name in [".publish.new", ".publish.old", ".publish.pending"] {
        assert!(!static_dir.join(name).exists(), "{name} must be cleaned up");
    }
}

#[test]
fn a_retraction_with_a_missing_component_blocks_instead_of_guessing() {
    // A component is in neither place — not retired, not live: sabotage or
    // corruption the retraction cannot reason about. Validation runs
    // before any rename, so the retraction blocks without touching
    // anything and keeps the whole state for the operator.
    let h = coord_harness();
    let settings = &h.settings;
    let static_dir = &settings.static_dir;
    seed_part(static_dir, "src", "new-src");
    let publish_old = static_dir.join(".publish.old");
    seed_part(&publish_old, "src", "old-src");
    // book was never retired and is not live: nothing can restore it.
    fs::write(static_dir.join(".publish.pending"), "t\n").unwrap();

    let coord = BookCoordinator::new_with_journal(settings, Some("rolling_back")).unwrap();

    assert!(coord.publication_blocked());
    // Nothing was touched: the live src is untouched and every copy
    // survives for the next restart.
    assert_eq!(marker_of(static_dir, "src"), "new-src");
    assert!(!static_dir.join("book").exists());
    assert!(static_dir.join(".publish.pending").exists());
    assert_eq!(marker_of(&publish_old, "src"), "old-src");
}

#[test]
fn a_failed_commit_leaves_the_live_tree_untouched_and_no_machinery() {
    // Sabotage the staged tree after the build: the copy into the
    // publication area fails before anything live is touched, and the
    // commit must report the failure with the live tree exactly as it was
    // and no publication machinery left behind.
    let h = coord_harness();
    let settings = &h.settings;
    let static_dir = &settings.static_dir;

    let coord = BookCoordinator::new(settings).unwrap();
    let work = coord.stage().unwrap();
    coord.build(&work, None).unwrap();
    fs::remove_dir_all(work.join("static").join("src")).unwrap();

    let err = coord.commit(&work).unwrap_err();
    assert!(
        err.0.contains("committing the book tree failed"),
        "unexpected error: {}",
        err.0
    );
    assert!(static_dir.join("src").join("SUMMARY.md").is_file());
    assert!(!static_dir.join("book").exists());
    for name in [".publish.new", ".publish.old", ".publish.pending"] {
        assert!(
            !static_dir.join(name).exists(),
            "{name} must not survive a failed commit"
        );
    }
}

// --- TestSiteGenerator ----------------------------------------------------------------------

/// The in-process, zero-JS replacement for `mdbook build`.
fn generator() -> SiteGenerator {
    SiteGenerator::new()
}

#[test]
fn build_renders_pages_toc_and_theme() {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let static_dir = &workdir.static_dir;
    let pages = generator().build_book(static_dir, "Test").unwrap();
    assert_eq!(pages, 1); // only index.md is listed in SUMMARY
    let book = static_dir.join("book");
    let index = fs::read_to_string(book.join("index.html")).unwrap();
    let toc = fs::read_to_string(book.join("toc.html")).unwrap();
    assert!(index.contains("<h1>Intro</h1>"));
    // Content pages get the slim bar: Hub link plus the page title.
    assert!(index.contains(r#"<a class="contents-link" href="toc.html">Hub</a> · Intro</span>"#));
    assert!(index.contains(r#"<link rel="stylesheet" href="theme/style.css">"#));
    // The landing page's title is the Hub label plus the instance name.
    assert!(toc.contains("<title>Hub — Test</title>"));
    assert!(toc.contains(r#"<a href="index.html">Intro</a>"#));
    // The hub's bar shows the Hub label, the Manage link and the instance name.
    assert!(toc.contains(
        r#"<span class="page-label">Hub · <a class="contents-link" href="manage.html">Manage</a> · Test</span>"#
    ));
    // The management page is written into the book root; its global forms
    // post same-origin to relative /api/ actions (the reader proxies them).
    let manage = fs::read_to_string(book.join("manage.html")).unwrap();
    assert!(manage.contains("action=\"/api/papers/upload\""));
    assert!(manage.contains("action=\"/api/web\""));
    // Theme and vendored font were copied into the built site.
    assert!(book.join("theme").join("style.css").is_file());
    assert!(book
        .join("theme")
        .join("fonts")
        .join("test.woff2")
        .is_file());
    // Zero JavaScript: no built page may contain a script tag.
    for (path, page) in walk_html(&book) {
        assert!(
            !page.to_lowercase().contains("<script"),
            "{} contains a script tag",
            path.display()
        );
    }
}

#[test]
fn manage_page_items_target_api_paths() {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let static_dir = &workdir.static_dir;
    let src = static_dir.join("src");
    fs::write(
        src.join("papers").join("sample-paper.md"),
        "# Sample\n\nbody\n",
    )
    .unwrap();
    fs::write(src.join("web").join("my-article.md"), "# Article\n\nbody\n").unwrap();
    fs::write(
        src.join("documents").join("sample-doc.md"),
        "# Doc\n\nbody\n",
    )
    .unwrap();
    fs::write(
        src.join("SUMMARY.md"),
        format!(
            "# Summary\n\n- [Intro](index.md)\n\n# Papers\n\n{PAPERS_START}\n- [Sample Paper](papers/sample-paper.md)\n{PAPERS_END}\n\n# Documents\n\n{DOCUMENTS_START}\n- [Sample Doc](documents/sample-doc.md)\n{DOCUMENTS_END}\n\n# Web\n\n{WEB_START}\n- [My Article](web/my-article.md)\n{WEB_END}\n"
        ),
    )
    .unwrap();
    generator().build_book(static_dir, "Test").unwrap();
    let manage = fs::read_to_string(static_dir.join("book").join("manage.html")).unwrap();
    // Per-article rows keep the slug in the path; static form actions can
    // address it without JavaScript.
    assert!(manage.contains("action=\"/api/papers/sample-paper/rename\""));
    assert!(manage.contains("action=\"/api/papers/sample-paper/delete\""));
    assert!(manage.contains("action=\"/api/documents/sample-doc/rename\""));
    assert!(manage.contains("action=\"/api/documents/sample-doc/delete\""));
    assert!(manage.contains("action=\"/api/web/my-article/rename\""));
    assert!(manage.contains("action=\"/api/web/my-article/delete\""));
    // manage.html is not a SUMMARY entry, so the TOC never lists it (the only
    // manage.html link in toc.html is the hub bar's Manage link).
    let toc = fs::read_to_string(static_dir.join("book").join("toc.html")).unwrap();
    assert!(!toc.contains(">manage.html</a>"));
}

#[test]
fn pipe_tables_render_as_html_tables() {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let static_dir = &workdir.static_dir;
    fs::write(
        static_dir.join("src").join("index.md"),
        "# Intro\n\n| Field | Value |\n| --- | --- |\n| Authors | A, B |\n| Year | 2018 |\n",
    )
    .unwrap();
    generator().build_book(static_dir, "Test").unwrap();
    let index = fs::read_to_string(static_dir.join("book").join("index.html")).unwrap();
    assert!(index.contains("<table>"));
    assert!(index.contains("<th>Field</th>"));
    assert!(index.contains("<td>Authors</td>"));
    assert!(!index.contains("| Field |")); // no raw pipe text leaks through
}

#[test]
fn rebuild_replaces_stale_pages() {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let static_dir = &workdir.static_dir;
    generator().build_book(static_dir, "Test").unwrap();
    let summary = summary_path(&workdir);
    let text = fs::read_to_string(&summary).unwrap();
    fs::write(&summary, text.replace("- [Intro](index.md)\n", "")).unwrap();
    generator().build_book(static_dir, "Test").unwrap();
    // Stale page gone.
    assert!(!static_dir.join("book").join("index.html").exists());
    assert!(static_dir.join("book").join("toc.html").is_file());
}

#[test]
fn hub_sections_and_nested_entry_links() {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let static_dir = &workdir.static_dir;
    let src = static_dir.join("src");
    fs::create_dir_all(src.join("web")).unwrap();
    fs::write(
        src.join("web").join("nested-article.md"),
        "# Article\n\nbody\n",
    )
    .unwrap();
    let summary = src.join("SUMMARY.md");
    fs::write(
        &summary,
        "# Summary\n\n- [Intro](index.md)\n- [Ext](https://example.com/)\n\n# Web\n\n- [My Article](web/nested-article.md)\n",
    )
    .unwrap();
    let pages = generator().build_book(static_dir, "Test").unwrap();
    assert_eq!(pages, 2); // the external link is not rendered
    let book = static_dir.join("book");
    let toc = fs::read_to_string(book.join("toc.html")).unwrap();
    assert!(toc.contains("<h2>Web</h2>"));
    assert!(toc.contains(r#"<a href="web/nested-article.html">My Article</a>"#));
    assert!(!toc.contains("example.com"));
    let nested = fs::read_to_string(book.join("web").join("nested-article.html")).unwrap();
    assert!(nested.contains(r#"<a class="contents-link" href="../toc.html">Hub</a>"#));
    assert!(nested.contains(r#"<link rel="stylesheet" href="../theme/style.css">"#));
}

#[test]
fn render_page_escapes_title() {
    let html = generator().render_page("<b>\"quoted\"</b>", "", "S & Co", "../", false);
    assert!(!html.contains("<b>"));
    assert!(html.contains("&lt;b&gt;"));
    assert!(html.contains("href=\"../toc.html\""));
    assert!(html.contains("S &amp; Co"));
}

#[test]
fn generation_errors() {
    let cases: [(&str, &str); 3] = [
        ("missing-summary", "SUMMARY.md"),
        ("missing-target", "entry target missing"),
        ("missing-theme", "style.css"),
    ];
    for (corrupt, expected) in cases {
        let temp = tempfile::tempdir().unwrap();
        let workdir = make_workdir(temp.path());
        let static_dir = &workdir.static_dir;
        match corrupt {
            "missing-summary" => {
                fs::remove_file(summary_path(&workdir)).unwrap();
            }
            "missing-target" => {
                fs::write(
                    summary_path(&workdir),
                    "# Summary\n\n- [Gone](papers/gone.md)\n",
                )
                .unwrap();
            }
            "missing-theme" => {
                fs::remove_file(static_dir.join("theme").join("style.css")).unwrap();
            }
            _ => unreachable!(),
        }
        let err = generator().build_book(static_dir, "Test").unwrap_err();
        assert!(
            err.to_string().contains(expected),
            "corrupt={corrupt}: {err}"
        );
        if corrupt == "missing-summary" {
            assert!(err.to_string().starts_with("missing "), "{err}");
        }
    }
}

#[test]
fn parse_summary_preamble_and_empty_sections_dropped() {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let summary = summary_path(&workdir);
    fs::write(
        &summary,
        "# Summary\n\n- [A](a.md)\n\n# Empty\n\n# Filled\n\n- [B](b.md)\n",
    )
    .unwrap();
    let sections = generator().parse_summary(&summary).unwrap();
    let titles: Vec<Option<&str>> = sections.iter().map(|s| s.title.as_deref()).collect();
    assert_eq!(titles, vec![None, Some("Filled")]);
    let labels: Vec<&str> = sections[0]
        .entries
        .iter()
        .map(|e| e.label.as_str())
        .collect();
    assert_eq!(labels, vec!["A"]);
    let labels: Vec<&str> = sections[1]
        .entries
        .iter()
        .map(|e| e.label.as_str())
        .collect();
    assert_eq!(labels, vec!["B"]);
}

// --- helpers ---------------------------------------------------------------------------------

/// Every `*.html` file under `root` as `(path, contents)` (Python's
/// `book.rglob("*.html")`).
fn walk_html(root: &Path) -> Vec<(std::path::PathBuf, String)> {
    let mut stack = vec![root.to_path_buf()];
    let mut pages = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "html") {
                pages.push((path.clone(), fs::read_to_string(&path).unwrap()));
            }
        }
    }
    pages
}
