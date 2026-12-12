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

use crate::models::{BuildRecord, DocumentRecord, PaperRecord, WebRecord};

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
                 DROP TABLE builds;",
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
        assert!(matches!(db.last_build(), Err(DbError::Sql(_))));
    }
}
