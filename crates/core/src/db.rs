//! SQLite persistence layer (port of `backend/db.py`).
//!
//! The schema is **frozen** for existing volumes: the original table
//! definitions stay byte-equivalent to the Python ones, and new tables may
//! only be added additively (`CREATE TABLE IF NOT EXISTS`), so existing
//! volumes keep working. The `documents` table (multi-format ingestion)
//! is such an addition. The database file is
//! `storage/data/paperflow.db`, renamed from the original `hub.db` (a
//! pre-Paperflow leftover) by a one-time file rename on existing volumes.
//! A single connection sits behind a mutex (ingestion is serialized anyway),
//! in WAL mode, with one commit per statement like the Python layer.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use rusqlite::{params, Connection, OptionalExtension};
use thiserror::Error;

use crate::models::{BuildRecord, DigestKind, DocumentRecord, PaperRecord, WebRecord};

/// Local alias so method signatures read `Result<T>` (errors are [`DbError`]).
type Result<T> = std::result::Result<T, DbError>;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("database IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite error: {0}")]
    Sql(#[from] rusqlite::Error),
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS papers (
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
CREATE INDEX IF NOT EXISTS idx_papers_doi ON papers (doi);

CREATE TABLE IF NOT EXISTS builds (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    status TEXT NOT NULL,
    started_at TEXT NOT NULL,
    finished_at TEXT NOT NULL,
    message TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS web_articles (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    slug TEXT NOT NULL UNIQUE,
    url TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    markdown_path TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_web_articles_url ON web_articles (url);

-- Additive (multi-format ingestion): no lookup key besides the unique slug,
-- so no extra index. Existing volumes gain the table on next open.
CREATE TABLE IF NOT EXISTS documents (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    slug TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    format TEXT NOT NULL DEFAULT '',
    markdown_path TEXT NOT NULL,
    created_at TEXT NOT NULL
);

-- Additive (upload dedup): SHA-256 of the ingested byte stream per library
-- item. The original PDF/documents are not retained, so the digest of the
-- upload is the only durable "already uploaded" key next to a paper's DOI and
-- a web article's URL. Rows are recorded when an item is published and purged
-- when it is deleted, which makes a deleted item re-uploadable. No extra
-- index: the primary key serves the digest lookup.
CREATE TABLE IF NOT EXISTS content_digests (
    kind TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    slug TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (kind, sha256)
);

-- Additive (runtime AI toggles): the management page switches each LLM pass on
-- or off without a restart. A row exists only once the operator has touched
-- that switch; a missing row means "fall back to the environment default", so
-- an instance that never opens the page behaves exactly as before. Existing
-- volumes gain the table on next open. No extra index: the primary key is the
-- only lookup.
CREATE TABLE IF NOT EXISTS ai_settings (
    pass TEXT PRIMARY KEY,
    enabled INTEGER NOT NULL
);
"#;

/// Thread-safe wrapper around a single SQLite connection.
pub struct Database {
    conn: Mutex<Connection>,
}

impl Database {
    /// Open (creating if needed) the database at `path` and apply the schema.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // The connection is only ever touched through this mutex; a poisoned
        // lock means a prior statement panicked mid-query, and the database
        // file itself is still consistent (one commit per statement).
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    // --- Papers ------------------------------------------------------------------

    pub fn insert_paper(&self, paper: &PaperRecord, has_summary: bool) -> Result<()> {
        self.lock().execute(
            "INSERT INTO papers (slug, title, authors, year, venue, doi, \
             markdown_path, has_summary, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                paper.slug,
                paper.title,
                paper.authors,
                paper.year,
                paper.venue,
                paper.doi,
                paper.markdown_path,
                i32::from(has_summary),
                paper.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_paper(&self, slug: &str) -> Result<Option<PaperRecord>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT slug, title, authors, year, venue, doi, markdown_path, created_at \
                 FROM papers WHERE slug = ?1",
                params![slug],
                paper_row,
            )
            .optional()?)
    }

    pub fn get_paper_with_summary(&self, slug: &str) -> Result<Option<(PaperRecord, bool)>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT slug, title, authors, year, venue, doi, markdown_path, created_at, \
                 has_summary FROM papers WHERE slug = ?1",
                params![slug],
                |row| Ok((paper_row(row)?, row.get::<_, i32>("has_summary")? != 0)),
            )
            .optional()?)
    }

    pub fn rename_paper(&self, slug: &str, title: &str) -> Result<bool> {
        let changed = self.lock().execute(
            "UPDATE papers SET title = ?1 WHERE slug = ?2",
            params![title, slug],
        )?;
        Ok(changed > 0)
    }

    pub fn find_paper_by_doi(&self, doi: &str) -> Result<Option<PaperRecord>> {
        if doi.is_empty() {
            return Ok(None);
        }
        Ok(self
            .lock()
            .query_row(
                "SELECT slug, title, authors, year, venue, doi, markdown_path, created_at \
                 FROM papers WHERE doi = ?1",
                params![doi],
                paper_row,
            )
            .optional()?)
    }

    pub fn list_papers(&self) -> Result<Vec<PaperRecord>> {
        Ok(self
            .lock()
            .prepare(
                "SELECT slug, title, authors, year, venue, doi, markdown_path, created_at \
                      FROM papers ORDER BY created_at DESC",
            )?
            .query_map([], paper_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_papers_with_summary(&self) -> Result<Vec<(PaperRecord, bool)>> {
        Ok(self
            .lock()
            .prepare(
                "SELECT slug, title, authors, year, venue, doi, markdown_path, created_at, \
                      has_summary FROM papers ORDER BY created_at DESC",
            )?
            .query_map([], |row| {
                Ok((paper_row(row)?, row.get::<_, i32>("has_summary")? != 0))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn delete_paper(&self, slug: &str) -> Result<bool> {
        let changed = self
            .lock()
            .execute("DELETE FROM papers WHERE slug = ?1", params![slug])?;
        Ok(changed > 0)
    }

    // --- Web articles ---------------------------------------------------------------

    pub fn insert_web_article(&self, web: &WebRecord) -> Result<()> {
        self.lock().execute(
            "INSERT INTO web_articles (slug, url, title, markdown_path, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                web.slug,
                web.url,
                web.title,
                web.markdown_path,
                web.created_at
            ],
        )?;
        Ok(())
    }

    pub fn get_web(&self, slug: &str) -> Result<Option<WebRecord>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT slug, url, title, markdown_path, created_at \
                 FROM web_articles WHERE slug = ?1",
                params![slug],
                web_row,
            )
            .optional()?)
    }

    pub fn find_web_by_url(&self, url: &str) -> Result<Option<WebRecord>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT slug, url, title, markdown_path, created_at \
                 FROM web_articles WHERE url = ?1",
                params![url],
                web_row,
            )
            .optional()?)
    }

    pub fn list_webs(&self) -> Result<Vec<WebRecord>> {
        Ok(self
            .lock()
            .prepare(
                "SELECT slug, url, title, markdown_path, created_at \
                      FROM web_articles ORDER BY created_at DESC",
            )?
            .query_map([], web_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn delete_web(&self, slug: &str) -> Result<bool> {
        let changed = self
            .lock()
            .execute("DELETE FROM web_articles WHERE slug = ?1", params![slug])?;
        Ok(changed > 0)
    }

    pub fn rename_web(&self, slug: &str, title: &str) -> Result<bool> {
        let changed = self.lock().execute(
            "UPDATE web_articles SET title = ?1 WHERE slug = ?2",
            params![title, slug],
        )?;
        Ok(changed > 0)
    }

    pub fn count_webs(&self) -> Result<i64> {
        Ok(self
            .lock()
            .query_row("SELECT COUNT(*) FROM web_articles", [], |row| row.get(0))?)
    }

    // --- Documents ---------------------------------------------------------------

    pub fn insert_document(&self, document: &DocumentRecord) -> Result<()> {
        self.lock().execute(
            "INSERT INTO documents (slug, title, format, markdown_path, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                document.slug,
                document.title,
                document.format,
                document.markdown_path,
                document.created_at
            ],
        )?;
        Ok(())
    }

    pub fn get_document(&self, slug: &str) -> Result<Option<DocumentRecord>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT slug, title, format, markdown_path, created_at \
                 FROM documents WHERE slug = ?1",
                params![slug],
                document_row,
            )
            .optional()?)
    }

    pub fn list_documents(&self) -> Result<Vec<DocumentRecord>> {
        Ok(self
            .lock()
            .prepare(
                "SELECT slug, title, format, markdown_path, created_at \
                      FROM documents ORDER BY created_at DESC",
            )?
            .query_map([], document_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn delete_document(&self, slug: &str) -> Result<bool> {
        let changed = self
            .lock()
            .execute("DELETE FROM documents WHERE slug = ?1", params![slug])?;
        Ok(changed > 0)
    }

    pub fn rename_document(&self, slug: &str, title: &str) -> Result<bool> {
        let changed = self.lock().execute(
            "UPDATE documents SET title = ?1 WHERE slug = ?2",
            params![title, slug],
        )?;
        Ok(changed > 0)
    }

    pub fn count_documents(&self) -> Result<i64> {
        Ok(self
            .lock()
            .query_row("SELECT COUNT(*) FROM documents", [], |row| row.get(0))?)
    }

    // --- Upload digests --------------------------------------------------------------

    /// Record that `slug` in library `kind` was ingested from the byte stream
    /// with this SHA-256 hex digest.
    ///
    /// Callers hold the ingestion lock and have already checked
    /// [`Database::find_digest`], so the `(kind, sha256)` primary key is the
    /// race-safe backstop rather than the normal path; a violation surfaces as
    /// [`DbError::Sql`] and the caller rolls the item back.
    pub fn record_digest(
        &self,
        kind: DigestKind,
        sha256: &str,
        slug: &str,
        created_at: &str,
    ) -> Result<()> {
        self.lock().execute(
            "INSERT INTO content_digests (kind, sha256, slug, created_at) \
             VALUES (?1, ?2, ?3, ?4)",
            params![kind.as_str(), sha256, slug, created_at],
        )?;
        Ok(())
    }

    /// The slug stored for this digest in library `kind`, if any.
    pub fn find_digest(&self, kind: DigestKind, sha256: &str) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT slug FROM content_digests WHERE kind = ?1 AND sha256 = ?2",
                params![kind.as_str(), sha256],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// The digest recorded for `slug` in library `kind`, if any. Items
    /// ingested before the digest table existed have no row.
    pub fn digest_of(&self, kind: DigestKind, slug: &str) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT sha256 FROM content_digests WHERE kind = ?1 AND slug = ?2",
                params![kind.as_str(), slug],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Forget every digest recorded for `slug` in library `kind`, so the item
    /// can be ingested again after deletion.
    pub fn delete_digests_for(&self, kind: DigestKind, slug: &str) -> Result<()> {
        self.lock().execute(
            "DELETE FROM content_digests WHERE kind = ?1 AND slug = ?2",
            params![kind.as_str(), slug],
        )?;
        Ok(())
    }

    // --- AI passes -----------------------------------------------------------------

    /// The operator's stored preference for one AI pass, or `None` when they
    /// have never touched it (the caller then falls back to the environment
    /// default). `pass` is one of [`crate::models::AiPass::as_str`].
    pub fn ai_pass_enabled(&self, pass: &str) -> Result<Option<bool>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT enabled FROM ai_settings WHERE pass = ?1",
                params![pass],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .map(|value| value != 0))
    }

    /// Record the operator's preference for one AI pass, replacing any earlier
    /// choice.
    pub fn set_ai_pass(&self, pass: &str, enabled: bool) -> Result<()> {
        self.lock().execute(
            "INSERT INTO ai_settings (pass, enabled) VALUES (?1, ?2) \
             ON CONFLICT(pass) DO UPDATE SET enabled = excluded.enabled",
            params![pass, i64::from(enabled)],
        )?;
        Ok(())
    }

    // --- Builds --------------------------------------------------------------------

    pub fn insert_build(
        &self,
        status: &str,
        started_at: &str,
        finished_at: &str,
        message: &str,
    ) -> Result<()> {
        self.lock().execute(
            "INSERT INTO builds (status, started_at, finished_at, message) VALUES (?1, ?2, ?3, ?4)",
            params![status, started_at, finished_at, message],
        )?;
        Ok(())
    }

    pub fn last_build(&self) -> Result<Option<BuildRecord>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT id, status, started_at, finished_at, message FROM builds \
                        ORDER BY id DESC LIMIT 1",
                [],
                build_row,
            )
            .optional()?)
    }

    pub fn recent_builds(&self, limit: i64) -> Result<Vec<BuildRecord>> {
        Ok(self
            .lock()
            .prepare(
                "SELECT id, status, started_at, finished_at, message FROM builds \
                      ORDER BY id DESC LIMIT ?1",
            )?
            .query_map(params![limit], build_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

fn paper_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PaperRecord> {
    Ok(PaperRecord {
        slug: row.get("slug")?,
        title: row.get("title")?,
        authors: row.get("authors")?,
        year: row.get("year")?,
        venue: row.get("venue")?,
        doi: row.get("doi")?,
        markdown_path: row.get("markdown_path")?,
        created_at: row.get("created_at")?,
    })
}

fn web_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WebRecord> {
    Ok(WebRecord {
        slug: row.get("slug")?,
        url: row.get("url")?,
        title: row.get("title")?,
        markdown_path: row.get("markdown_path")?,
        created_at: row.get("created_at")?,
    })
}

fn document_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DocumentRecord> {
    Ok(DocumentRecord {
        slug: row.get("slug")?,
        title: row.get("title")?,
        format: row.get("format")?,
        markdown_path: row.get("markdown_path")?,
        created_at: row.get("created_at")?,
    })
}

fn build_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BuildRecord> {
    Ok(BuildRecord {
        id: row.get("id")?,
        status: row.get("status")?,
        started_at: row.get("started_at")?,
        finished_at: row.get("finished_at")?,
        message: row.get("message")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_methods_propagate_sql_errors_instead_of_returning_none() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("paperflow.db")).unwrap();
        db.lock()
            .execute_batch(
                "DROP TABLE papers; DROP TABLE web_articles; DROP TABLE documents; \
                 DROP TABLE content_digests; DROP TABLE ai_settings; DROP TABLE builds;",
            )
            .unwrap();

        assert!(matches!(db.get_paper("x"), Err(DbError::Sql(_))));
        assert!(matches!(
            db.get_paper_with_summary("x"),
            Err(DbError::Sql(_))
        ));
        assert!(matches!(
            db.find_paper_by_doi("10.1000/x"),
            Err(DbError::Sql(_))
        ));
        assert!(matches!(db.get_web("x"), Err(DbError::Sql(_))));
        assert!(matches!(
            db.find_web_by_url("https://example.com"),
            Err(DbError::Sql(_))
        ));
        assert!(matches!(db.get_document("x"), Err(DbError::Sql(_))));
        assert!(matches!(
            db.find_digest(DigestKind::Paper, "abc"),
            Err(DbError::Sql(_))
        ));
        assert!(matches!(
            db.digest_of(DigestKind::Document, "x"),
            Err(DbError::Sql(_))
        ));
        assert!(matches!(
            db.ai_pass_enabled("summarization"),
            Err(DbError::Sql(_))
        ));
        assert!(matches!(
            db.set_ai_pass("summarization", true),
            Err(DbError::Sql(_))
        ));
        assert!(matches!(db.last_build(), Err(DbError::Sql(_))));
    }

    #[test]
    fn digests_round_trip_and_are_scoped_per_kind() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("paperflow.db")).unwrap();

        assert_eq!(db.find_digest(DigestKind::Paper, "abc").unwrap(), None);
        assert_eq!(db.digest_of(DigestKind::Paper, "x").unwrap(), None);

        db.record_digest(
            DigestKind::Paper,
            "abc",
            "some-paper",
            "2024-01-01T00:00:00Z",
        )
        .unwrap();
        assert_eq!(
            db.find_digest(DigestKind::Paper, "abc").unwrap(),
            Some("some-paper".to_string())
        );
        assert_eq!(
            db.digest_of(DigestKind::Paper, "some-paper").unwrap(),
            Some("abc".to_string())
        );
        // The other library is untouched by the same digest...
        assert_eq!(db.find_digest(DigestKind::Document, "abc").unwrap(), None);
        db.record_digest(
            DigestKind::Document,
            "abc",
            "some-doc",
            "2024-01-02T00:00:00Z",
        )
        .unwrap();
        assert_eq!(
            db.find_digest(DigestKind::Document, "abc").unwrap(),
            Some("some-doc".to_string())
        );
        // ...and a second record of the same pair is a primary-key violation.
        assert!(db
            .record_digest(
                DigestKind::Paper,
                "abc",
                "other-paper",
                "2024-01-03T00:00:00Z"
            )
            .is_err());

        db.delete_digests_for(DigestKind::Paper, "some-paper")
            .unwrap();
        assert_eq!(db.find_digest(DigestKind::Paper, "abc").unwrap(), None);
        // Deleting one library's digest leaves the other's in place.
        assert_eq!(
            db.find_digest(DigestKind::Document, "abc").unwrap(),
            Some("some-doc".to_string())
        );
    }
}
