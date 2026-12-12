//! Golden diff of the Rust site generator against the Python pipeline output.
//!
//! The fixtures in `tests/data/sitegen_golden/` are the byte-exact pages the
//! Python site generator (markdown-it commonmark+table, `html.escape`)
//! produced from the repo's seed `reader/static` tree with
//! `SITE_TITLE=Paperflow` and
//! `PUBLIC_API_URL=http://ganimede.sal.disco.unimib.it:20808`. The Rust
//! generator must reproduce them byte for byte.
//!
//! The Python pipeline no longer exists. Where the Rust output intentionally
//! deviates (e.g. `manage.html` gained the document upload form), the
//! fixtures were regenerated from the Rust generator and the deviation is
//! recorded in the commit that introduced it — never silently.

use std::fs;
use std::path::Path;

use paperflow_api::sitegen::SiteGenerator;

const SITE_TITLE: &str = "Paperflow";
const PUBLIC_API_URL: &str = "http://ganimede.sal.disco.unimib.it:20808";

fn fixture(name: &str) -> String {
    fs::read_to_string(Path::new("tests/data/sitegen_golden").join(name))
        .unwrap_or_else(|e| panic!("missing fixture {name}: {e}"))
}

#[test]
fn seed_tree_matches_python_golden() {
    let temp = tempfile::tempdir().unwrap();
    let static_dir = temp.path().join("static");
    copy_tree(
        Path::new("../../reader/static"),
        &static_dir,
        &["book", ".book.old"],
    );

    let pages = SiteGenerator::new()
        .build_book(&static_dir, SITE_TITLE, PUBLIC_API_URL)
        .expect("build_book failed");
    assert_eq!(pages, 1, "seed tree has exactly one SUMMARY page");

    for name in ["index.html", "toc.html", "manage.html"] {
        let generated = fs::read_to_string(static_dir.join("book").join(name))
            .unwrap_or_else(|e| panic!("book/{name} missing: {e}"));
        assert_eq!(
            generated,
            fixture(name),
            "book/{name} differs from the Python golden"
        );
    }

    // Theme assets are copied verbatim; verify the copy, not the rendering.
    assert!(static_dir.join("book/theme/style.css").is_file());
    for font in ["CourierPrime-Regular.ttf", "CourierPrime-Bold.ttf"] {
        assert_eq!(
            fs::read(static_dir.join("theme/fonts").join(font)).unwrap(),
            fs::read(static_dir.join("book/theme/fonts").join(font)).unwrap(),
            "font {font} was not copied byte-identically"
        );
    }
}

/// The seed tree with one paper and one web article added: exercises the
/// manage page's article sections and nested page paths (`../` rel prefixes).
#[test]
fn articles_tree_matches_python_golden() {
    let temp = tempfile::tempdir().unwrap();
    let static_dir = temp.path().join("static");
    copy_tree(
        Path::new("../../reader/static"),
        &static_dir,
        &["book", ".book.old"],
    );

    let src = static_dir.join("src");
    fs::write(
        src.join("papers/sample-paper.md"),
        "# Sample Paper\n\nA short body with a $formula$ and _emphasis_.\n",
    )
    .unwrap();
    fs::write(
        src.join("web/sample-post.md"),
        "# Sample Post\n\nSome <b>bold</b> & <quote>text</quote>.\n",
    )
    .unwrap();
    fs::write(
        src.join("SUMMARY.md"),
        "# Summary\n\n- [Introduction](index.md)\n\n\
         <!-- managed:papers:start -->\n- [Sample Paper](papers/sample-paper.md)\n\
         <!-- managed:papers:end -->\n\n\
         <!-- managed:web:start -->\n- [Sample Post](web/sample-post.md)\n\
         <!-- managed:web:end -->\n",
    )
    .unwrap();

    let pages = SiteGenerator::new()
        .build_book(&static_dir, SITE_TITLE, PUBLIC_API_URL)
        .expect("build_book failed");
    assert_eq!(pages, 3);

    let golden = Path::new("tests/data/sitegen_golden_articles");
    for name in [
        "index.html",
        "toc.html",
        "manage.html",
        "papers/sample-paper.html",
        "web/sample-post.html",
    ] {
        let generated = fs::read_to_string(static_dir.join("book").join(name))
            .unwrap_or_else(|e| panic!("book/{name} missing: {e}"));
        let expected =
            fs::read_to_string(golden.join(name)).unwrap_or_else(|e| panic!("golden {name}: {e}"));
        assert_eq!(
            generated, expected,
            "book/{name} differs from the Python golden"
        );
    }
}

fn copy_tree(src: &Path, dst: &Path, skip: &[&str]) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if skip.contains(&name.to_string_lossy().as_ref()) {
            continue;
        }
        let target = dst.join(&name);
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target, &[]);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}
