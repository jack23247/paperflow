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

    coord.build(&work).unwrap();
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
    assert!(!settings.static_dir.join(".book.old").exists());
}

#[test]
fn failed_build_raises_and_leaves_live_tree_untouched() {
    let h = coord_harness();
    let settings = &h.settings;
    let coord = BookCoordinator::new(settings).unwrap();
    let work = coord.stage().unwrap();
    // Delete the staged SUMMARY.md so the generator must fail.
    fs::remove_file(work.join("static").join("src").join("SUMMARY.md")).unwrap();
    let err = coord.build(&work).unwrap_err();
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
    let pages = generator()
        .build_book(static_dir, "Test", "http://localhost:8000")
        .unwrap();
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
    // The management page is written into the book root; its global forms post
    // to the public API base (the zero-JS page needs no proxy).
    let manage = fs::read_to_string(book.join("manage.html")).unwrap();
    assert!(manage.contains("action=\"http://localhost:8000/api/papers/upload\""));
    assert!(manage.contains("action=\"http://localhost:8000/api/web\""));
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
fn manage_page_items_target_public_api() {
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
    generator()
        .build_book(static_dir, "Test", "http://api.example:8000")
        .unwrap();
    let manage = fs::read_to_string(static_dir.join("book").join("manage.html")).unwrap();
    // Per-article rows keep the slug in the path; static form actions can
    // address it without JavaScript.
    assert!(manage.contains("action=\"http://api.example:8000/api/papers/sample-paper/rename\""));
    assert!(manage.contains("action=\"http://api.example:8000/api/papers/sample-paper/delete\""));
    assert!(manage.contains("action=\"http://api.example:8000/api/documents/sample-doc/rename\""));
    assert!(manage.contains("action=\"http://api.example:8000/api/documents/sample-doc/delete\""));
    assert!(manage.contains("action=\"http://api.example:8000/api/web/my-article/rename\""));
    assert!(manage.contains("action=\"http://api.example:8000/api/web/my-article/delete\""));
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
    generator()
        .build_book(static_dir, "Test", "http://localhost:8000")
        .unwrap();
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
    generator()
        .build_book(static_dir, "Test", "http://localhost:8000")
        .unwrap();
    let summary = summary_path(&workdir);
    let text = fs::read_to_string(&summary).unwrap();
    fs::write(&summary, text.replace("- [Intro](index.md)\n", "")).unwrap();
    generator()
        .build_book(static_dir, "Test", "http://localhost:8000")
        .unwrap();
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
    let pages = generator()
        .build_book(static_dir, "Test", "http://localhost:8000")
        .unwrap();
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
        let err = generator()
            .build_book(static_dir, "Test", "http://localhost:8000")
            .unwrap_err();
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
