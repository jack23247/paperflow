//! Port of `backend/tests/test_db.py`.

use paperflow_core::db::Database;
use paperflow_core::models::{DigestKind, DocumentRecord, PaperRecord, WebRecord};

fn temp_db() -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("paperflow.db")).unwrap();
    (dir, db)
}

// The id is assigned by the insert; a record built here carries 0 until the
// caller stamps it back (see `Database::insert_paper`).
fn paper(slug: &str, created_at: &str) -> PaperRecord {
    PaperRecord {
        id: 0,
        slug: slug.to_string(),
        title: format!("Title {slug}"),
        authors: "A Author".to_string(),
        year: "2024".to_string(),
        venue: "Venue".to_string(),
        doi: format!("10.1000/{slug}"),
        markdown_path: format!("papers/{slug}.md"),
        created_at: created_at.to_string(),
    }
}

fn web(slug: &str, url: &str, created_at: &str) -> WebRecord {
    WebRecord {
        id: 0,
        slug: slug.to_string(),
        url: url.to_string(),
        title: format!("Web {slug}"),
        markdown_path: format!("web/{slug}.md"),
        created_at: created_at.to_string(),
    }
}

fn document(slug: &str, created_at: &str) -> DocumentRecord {
    DocumentRecord {
        id: 0,
        slug: slug.to_string(),
        title: format!("Doc {slug}"),
        format: "docx".to_string(),
        markdown_path: format!("documents/{slug}.md"),
        created_at: created_at.to_string(),
    }
}

#[test]
fn paper_roundtrip_and_summary_flag() {
    let (_dir, db) = temp_db();
    let mut record = paper("alpha", "2024-01-01T00:00:00Z");
    record.id = db.insert_paper(&record, true).unwrap();

    assert_eq!(db.get_paper("alpha").unwrap(), Some(record.clone()));
    let (found, has_summary) = db.get_paper_with_summary("alpha").unwrap().unwrap();
    assert_eq!(found, record);
    assert!(has_summary);
    assert_eq!(db.get_paper_with_summary("missing").unwrap(), None);
}

#[test]
fn paper_listing_is_newest_first() {
    let (_dir, db) = temp_db();
    db.insert_paper(&paper("old", "2024-01-01T00:00:00Z"), false)
        .unwrap();
    db.insert_paper(&paper("new", "2025-01-01T00:00:00Z"), false)
        .unwrap();
    let listed = db.list_papers().unwrap();
    assert_eq!(
        listed.iter().map(|p| p.slug.as_str()).collect::<Vec<_>>(),
        ["new", "old"]
    );
    let with_summary = db.list_papers_with_summary().unwrap();
    assert!(with_summary.iter().all(|(_, has)| !*has));
}

#[test]
fn duplicate_slug_is_rejected() {
    let (_dir, db) = temp_db();
    db.insert_paper(&paper("dup", "2024-01-01T00:00:00Z"), false)
        .unwrap();
    assert!(db
        .insert_paper(&paper("dup", "2024-01-02T00:00:00Z"), false)
        .is_err());
}

#[test]
fn the_row_id_separates_records_that_share_slug_and_timestamp() {
    // F16: a slug is reused as soon as its row is gone, and `created_at`
    // only distinguishes rows to the second — two successive records can
    // share both. The AUTOINCREMENT id never collides, and it is what
    // replacement confirmations are bound to, so a stale confirmation can
    // never match the newer row.
    let (_dir, db) = temp_db();
    let original = paper("note", "2026-12-18T00:00:00Z");
    let original_id = db.insert_paper(&original, false).unwrap();
    assert!(db.delete_paper("note").unwrap());

    // The successor collides on slug and timestamp — the same second.
    let successor = PaperRecord {
        title: "A different note".to_string(),
        ..original
    };
    let successor_id = db.insert_paper(&successor, false).unwrap();
    assert_ne!(original_id, successor_id, "AUTOINCREMENT never reuses ids");

    let row = db.get_paper("note").unwrap().unwrap();
    assert_eq!(row.id, successor_id);
    assert_eq!(row.created_at, "2026-12-18T00:00:00Z");
    assert_eq!(row.title, "A different note");
}

#[test]
fn find_by_doi_ignores_empty() {
    let (_dir, db) = temp_db();
    assert!(db.find_paper_by_doi("").unwrap().is_none());
    db.insert_paper(&paper("beta", "2024-01-01T00:00:00Z"), false)
        .unwrap();
    let found = db.find_paper_by_doi("10.1000/beta").unwrap();
    assert_eq!(found.map(|p| p.slug), Some("beta".to_string()));
    assert!(db.find_paper_by_doi("10.9999/none").unwrap().is_none());
}

#[test]
fn rename_and_delete_paper() {
    let (_dir, db) = temp_db();
    db.insert_paper(&paper("gamma", "2024-01-01T00:00:00Z"), false)
        .unwrap();
    assert!(db.rename_paper("gamma", "New Title").unwrap());
    assert_eq!(db.get_paper("gamma").unwrap().unwrap().title, "New Title");
    assert!(!db.rename_paper("ghost", "X").unwrap());
    assert!(db.delete_paper("gamma").unwrap());
    assert!(!db.delete_paper("gamma").unwrap());
}

#[test]
fn web_article_roundtrip() {
    let (_dir, db) = temp_db();
    let mut record = web("post", "https://example.com/post", "2024-06-01T00:00:00Z");
    record.id = db.insert_web_article(&record).unwrap();

    assert_eq!(db.get_web("post").unwrap(), Some(record.clone()));
    assert_eq!(
        db.find_web_by_url("https://example.com/post").unwrap(),
        Some(record)
    );
    assert_eq!(db.count_webs().unwrap(), 1);
    assert!(db.rename_web("post", "Renamed").unwrap());
    assert_eq!(db.get_web("post").unwrap().unwrap().title, "Renamed");
    assert!(db.delete_web("post").unwrap());
    assert!(!db.delete_web("post").unwrap());
    assert_eq!(db.count_webs().unwrap(), 0);
}

#[test]
fn duplicate_web_url_is_rejected() {
    let (_dir, db) = temp_db();
    db.insert_web_article(&web("one", "https://example.com/a", "2024-01-01T00:00:00Z"))
        .unwrap();
    assert!(db
        .insert_web_article(&web("two", "https://example.com/a", "2024-01-02T00:00:00Z"))
        .is_err());
}

#[test]
fn document_roundtrip_and_listing() {
    let (_dir, db) = temp_db();
    let mut record = document("notes", "2024-06-01T00:00:00Z");
    record.id = db.insert_document(&record).unwrap();

    assert_eq!(db.get_document("notes").unwrap(), Some(record.clone()));
    assert_eq!(db.get_document("missing").unwrap(), None);
    assert_eq!(db.count_documents().unwrap(), 1);

    // Newest first, like papers and web articles.
    db.insert_document(&document("newer", "2025-01-01T00:00:00Z"))
        .unwrap();
    let listed = db.list_documents().unwrap();
    assert_eq!(
        listed.iter().map(|d| d.slug.as_str()).collect::<Vec<_>>(),
        ["newer", "notes"]
    );

    assert!(db.rename_document("notes", "Renamed").unwrap());
    assert_eq!(db.get_document("notes").unwrap().unwrap().title, "Renamed");
    assert!(!db.rename_document("ghost", "X").unwrap());
    assert!(db.delete_document("notes").unwrap());
    assert!(!db.delete_document("notes").unwrap());
    assert_eq!(db.count_documents().unwrap(), 1);
}

#[test]
fn duplicate_document_slug_is_rejected() {
    let (_dir, db) = temp_db();
    db.insert_document(&document("dup", "2024-01-01T00:00:00Z"))
        .unwrap();
    assert!(db
        .insert_document(&document("dup", "2024-01-02T00:00:00Z"))
        .is_err());
}

#[test]
fn documents_table_is_additive_for_existing_volumes() {
    // An "old" database (papers + web_articles + builds only, the Python
    // schema) must gain the documents table on open without losing rows —
    // the compatibility contract for existing storage/data volumes.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paperflow.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE papers (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                slug TEXT NOT NULL UNIQUE,
                title TEXT NOT NULL,
                authors TEXT NOT NULL DEFAULT '',
                year TEXT NOT NULL DEFAULT '',
                venue TEXT NOT NULL DEFAULT '',
                doi TEXT NOT NULL DEFAULT '',
                markdown_path TEXT NOT NULL,
                has_summary INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );
            CREATE TABLE web_articles (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                slug TEXT NOT NULL UNIQUE,
                url TEXT NOT NULL UNIQUE,
                title TEXT NOT NULL,
                markdown_path TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE builds (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                status TEXT NOT NULL,
                started_at TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                message TEXT NOT NULL DEFAULT ''
            );
            INSERT INTO papers (slug, title, markdown_path, created_at)
                VALUES ('legacy', 'Legacy Paper', 'papers/legacy.md', '2024-01-01T00:00:00Z');",
        )
        .unwrap();
    }
    let db = Database::open(&path).unwrap();
    // Existing data survived...
    assert_eq!(
        db.get_paper("legacy").unwrap().unwrap().title,
        "Legacy Paper"
    );
    // ...and the new table is usable.
    db.insert_document(&document("migrated", "2024-02-01T00:00:00Z"))
        .unwrap();
    assert_eq!(db.get_document("migrated").unwrap().unwrap().format, "docx");
    // ...and so is the additive digest table.
    db.record_digest(DigestKind::Paper, "abc", "legacy", "2024-02-02T00:00:00Z")
        .unwrap();
    assert_eq!(
        db.find_digest(DigestKind::Paper, "abc").unwrap(),
        Some("legacy".to_string())
    );
    // ...and so is the additive AI-switch table.
    db.set_ai_pass("summarization", false).unwrap();
    assert_eq!(db.ai_pass_enabled("summarization").unwrap(), Some(false));
}

#[test]
fn ai_pass_preferences_round_trip_and_default_to_absent() {
    let (_dir, db) = temp_db();
    // No row means "the operator has not chosen", which is what lets the
    // environment default apply.
    assert_eq!(db.ai_pass_enabled("summarization").unwrap(), None);

    db.set_ai_pass("summarization", true).unwrap();
    assert_eq!(db.ai_pass_enabled("summarization").unwrap(), Some(true));

    // Setting it again replaces rather than duplicating or appending.
    db.set_ai_pass("summarization", false).unwrap();
    assert_eq!(db.ai_pass_enabled("summarization").unwrap(), Some(false));

    // Passes are independent.
    assert_eq!(db.ai_pass_enabled("md_cleanup").unwrap(), None);
    db.set_ai_pass("md_cleanup", true).unwrap();
    assert_eq!(db.ai_pass_enabled("md_cleanup").unwrap(), Some(true));
    assert_eq!(db.ai_pass_enabled("summarization").unwrap(), Some(false));

    // The preference outlives the connection.
    let path = _dir.path().join("paperflow.db");
    drop(db);
    let reopened = Database::open(&path).unwrap();
    assert_eq!(
        reopened.ai_pass_enabled("summarization").unwrap(),
        Some(false)
    );
    assert_eq!(reopened.ai_pass_enabled("md_cleanup").unwrap(), Some(true));
}

#[test]
fn builds_record_latest_first() {
    let (_dir, db) = temp_db();
    assert!(db.last_build().unwrap().is_none());
    db.insert_build(
        "success",
        "2024-01-01T00:00:00Z",
        "2024-01-01T00:00:01Z",
        "note",
    )
    .unwrap();
    db.insert_build(
        "error",
        "2024-01-02T00:00:00Z",
        "2024-01-02T00:00:01Z",
        "boom",
    )
    .unwrap();
    let last = db.last_build().unwrap().unwrap();
    assert_eq!(last.status, "error");
    assert_eq!(last.message, "boom");
    let recent = db.recent_builds(10).unwrap();
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].status, "error");
}
