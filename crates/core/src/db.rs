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

use crate::models::{BuildRecord, DigestKind, DocumentRecord, IngestJob, PaperRecord, WebRecord};

/// Local alias so method signatures read `Result<T>` (errors are [`DbError`]).
type Result<T> = std::result::Result<T, DbError>;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("database IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("publication journal payload is malformed: {0}")]
    MalformedJournal(String),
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

-- Additive (queued ingestion): the upload form answers immediately and a
-- background worker does the work, so the browser needs somewhere to read the
-- outcome. The uploaded bytes are held in memory and are not durable, so a job
-- left open across a restart is marked abandoned rather than left refreshing
-- forever. Existing volumes gain the table on next open. No extra index: the
-- queue is drained in id order, and terminal rows are pruned after a
-- retention window, so the table stays small.
CREATE TABLE IF NOT EXISTS ingest_jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    started_at TEXT NOT NULL DEFAULT '',
    finished_at TEXT NOT NULL DEFAULT '',
    result_slug TEXT NOT NULL DEFAULT '',
    message TEXT NOT NULL DEFAULT ''
);

-- Additive (crash-safe publication): a single-row write-ahead journal. A
-- pipeline operation snapshots the record tables here before its first
-- mutation; a crash mid-publication is reconciled at startup — the snapshot
-- is restored (the live tree is still the previous generation) or the row is
-- resolved (the interrupted swap was completed) — before any write is
-- accepted. The phase records rollback intent: `''` while the operation is
-- still mutating, `rolling_back` once its compensation has begun, so a
-- retained publication marker is never mistaken for "the new generation is
-- authoritative". Existing volumes gain the table (and the column) on next
-- open.
CREATE TABLE IF NOT EXISTS publication_journal (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    op TEXT NOT NULL,
    phase TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    payload TEXT NOT NULL
);
"#;

/// The journal phase a failed operation records before it rolls its database
/// changes back. While the phase holds this value, the *previous* generation
/// is authoritative: startup recovery retracts the files to it instead of
/// finishing the interrupted swap, and reconciliation reverts the journal.
pub const JOURNAL_PHASE_ROLLING_BACK: &str = "rolling_back";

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
        // Additive migration: a volume created before the journal carried a
        // phase keeps its row; the column is added with the default. Fresh
        // volumes already have it from the schema above.
        let has_phase: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('publication_journal') WHERE name = 'phase'",
            [],
            |row| row.get(0),
        )?;
        if has_phase == 0 {
            conn.execute_batch(
                "ALTER TABLE publication_journal ADD COLUMN phase TEXT NOT NULL DEFAULT '';",
            )?;
        }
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

    /// Insert a paper row and return the `AUTOINCREMENT` id it was assigned.
    ///
    /// The id is the row's immutable identity — never reused, so it names
    /// exactly one paper even after its slug is deleted and taken by another
    /// item. Callers stamp it back onto the record they hand out.
    pub fn insert_paper(&self, paper: &PaperRecord, has_summary: bool) -> Result<i64> {
        let conn = self.lock();
        conn.execute(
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
        Ok(conn.last_insert_rowid())
    }

    pub fn get_paper(&self, slug: &str) -> Result<Option<PaperRecord>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT id, slug, title, authors, year, venue, doi, markdown_path, created_at \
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
                "SELECT id, slug, title, authors, year, venue, doi, markdown_path, \
                 created_at, has_summary FROM papers WHERE slug = ?1",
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
                "SELECT id, slug, title, authors, year, venue, doi, markdown_path, created_at \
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
                "SELECT id, slug, title, authors, year, venue, doi, markdown_path, created_at \
                      FROM papers ORDER BY created_at DESC",
            )?
            .query_map([], paper_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_papers_with_summary(&self) -> Result<Vec<(PaperRecord, bool)>> {
        Ok(self
            .lock()
            .prepare(
                "SELECT id, slug, title, authors, year, venue, doi, markdown_path, \
                      created_at, has_summary FROM papers ORDER BY created_at DESC",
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

    /// Insert a web-article row and return its assigned immutable id (see
    /// [`Database::insert_paper`]).
    pub fn insert_web_article(&self, web: &WebRecord) -> Result<i64> {
        let conn = self.lock();
        conn.execute(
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
        Ok(conn.last_insert_rowid())
    }

    pub fn get_web(&self, slug: &str) -> Result<Option<WebRecord>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT id, slug, url, title, markdown_path, created_at \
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
                "SELECT id, slug, url, title, markdown_path, created_at \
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
                "SELECT id, slug, url, title, markdown_path, created_at \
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

    /// Insert a document row and return its assigned immutable id (see
    /// [`Database::insert_paper`]).
    pub fn insert_document(&self, document: &DocumentRecord) -> Result<i64> {
        let conn = self.lock();
        conn.execute(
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
        Ok(conn.last_insert_rowid())
    }

    pub fn get_document(&self, slug: &str) -> Result<Option<DocumentRecord>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT id, slug, title, format, markdown_path, created_at \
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
                "SELECT id, slug, title, format, markdown_path, created_at \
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

    // --- Ingest jobs ----------------------------------------------------------------

    /// Queue an ingestion and return its id. The job starts in `preparing`
    /// and stays unclaimable until [`Database::mark_ingest_job_queued`]
    /// flips it: the caller stores the uploaded bytes first, so a worker can
    /// never claim a job whose bytes are not held yet.
    pub fn insert_ingest_job(&self, kind: &str, created_at: &str) -> Result<i64> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO ingest_jobs (kind, status, created_at) VALUES (?1, 'preparing', ?2)",
            params![kind, created_at],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Make a `preparing` job claimable. Call it only once the job's bytes
    /// are held by the in-memory ingest queue; a no-op for any other status.
    pub fn mark_ingest_job_queued(&self, id: i64) -> Result<()> {
        self.lock().execute(
            "UPDATE ingest_jobs SET status = 'queued' WHERE id = ?1 AND status = 'preparing'",
            params![id],
        )?;
        Ok(())
    }

    /// One job by id, for the page that reports its progress.
    pub fn ingest_job(&self, id: i64) -> Result<Option<IngestJob>> {
        let sql = format!("SELECT {INGEST_JOB_COLUMNS} FROM ingest_jobs WHERE id = ?1");
        Ok(self
            .lock()
            .query_row(&sql, params![id], ingest_job_row)
            .optional()?)
    }

    /// Claim the oldest queued job and mark it running, or `None` when the
    /// queue is empty.
    ///
    /// The claim is a conditional update rather than a read followed by a
    /// write, so a job can never be handed to two workers even if a second
    /// one is ever started.
    pub fn claim_ingest_job(&self, started_at: &str) -> Result<Option<IngestJob>> {
        let conn = self.lock();
        let Some(id) = conn
            .query_row(
                "SELECT id FROM ingest_jobs WHERE status = 'queued' ORDER BY id LIMIT 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let taken = conn.execute(
            "UPDATE ingest_jobs SET status = 'running', started_at = ?1 \
             WHERE id = ?2 AND status = 'queued'",
            params![started_at, id],
        )?;
        if taken == 0 {
            return Ok(None);
        }
        let sql = format!("SELECT {INGEST_JOB_COLUMNS} FROM ingest_jobs WHERE id = ?1");
        Ok(Some(conn.query_row(&sql, params![id], ingest_job_row)?))
    }

    /// Close a job out as `done`, `failed` or `abandoned`.
    pub fn finish_ingest_job(
        &self,
        id: i64,
        status: &str,
        finished_at: &str,
        result_slug: &str,
        message: &str,
    ) -> Result<()> {
        self.lock().execute(
            "UPDATE ingest_jobs SET status = ?2, finished_at = ?3, result_slug = ?4, \
             message = ?5 WHERE id = ?1",
            params![id, status, finished_at, result_slug, message],
        )?;
        Ok(())
    }

    /// The jobs a browser may still be waiting on, newest first.
    pub fn open_ingest_jobs(&self, limit: i64) -> Result<Vec<IngestJob>> {
        let sql = format!(
            "SELECT {INGEST_JOB_COLUMNS} FROM ingest_jobs \
             WHERE status IN ('preparing', 'queued', 'running') ORDER BY id DESC LIMIT ?1"
        );
        Ok(self
            .lock()
            .prepare(&sql)?
            .query_map(params![limit], ingest_job_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Abandon every unfinished job, returning how many.
    ///
    /// The uploaded bytes live in memory, so a job whose process went away —
    /// including one still `preparing`, whose bytes were never stored — can
    /// never run. Saying so beats leaving a status page refreshing forever.
    pub fn abandon_open_ingest_jobs(&self, finished_at: &str, message: &str) -> Result<usize> {
        Ok(self.lock().execute(
            "UPDATE ingest_jobs SET status = 'abandoned', finished_at = ?1, message = ?2 \
             WHERE status IN ('preparing', 'queued', 'running')",
            params![finished_at, message],
        )?)
    }

    /// Delete terminal jobs finished before `cutoff` (an ISO timestamp),
    /// returning how many went.
    ///
    /// A job's outcome is read once, shortly after it finishes, so keeping
    /// every finished job forever would grow the table without bound. Only
    /// terminal rows are candidates: `preparing`, `queued` and `running`
    /// jobs — the ones a browser may still be waiting on — are never
    /// touched. Every terminal writer stamps `finished_at`, so no ambiguous
    /// row exists.
    pub fn prune_terminal_ingest_jobs(&self, cutoff: &str) -> Result<usize> {
        Ok(self.lock().execute(
            "DELETE FROM ingest_jobs WHERE status IN ('done', 'failed', 'abandoned') \
             AND finished_at < ?1",
            params![cutoff],
        )?)
    }

    // --- Publication journal ---------------------------------------------------------

    /// Snapshot the record tables and journal the snapshot as the pending
    /// publication, in one transaction.
    ///
    /// Call this before the first record mutation of a pipeline operation.
    /// A crash after that point leaves the journal behind, and startup
    /// reconciliation either restores the snapshot (no publication marker:
    /// the live tree is still the previous generation, so the database is
    /// ahead of the files) or resolves it (marker present: the interrupted
    /// swap is completed, so database and files agree on the new
    /// generation). A leftover journal is overwritten by the next operation:
    /// an operation that failed and rolled back leaves the database exactly
    /// at its own snapshot, so the next snapshot is equivalent.
    pub fn begin_publication(&self, op: &str) -> Result<()> {
        let mut conn = self.lock();
        let txn = conn.transaction()?;
        let snapshot = serde_json::json!({
            "papers": snapshot_rows(&txn, "papers", &PUBLICATION_PAPER_COLUMNS)?,
            "web_articles": snapshot_rows(&txn, "web_articles", &PUBLICATION_WEB_COLUMNS)?,
            "documents": snapshot_rows(&txn, "documents", &PUBLICATION_DOCUMENT_COLUMNS)?,
            "content_digests": snapshot_rows(&txn, "content_digests", &PUBLICATION_DIGEST_COLUMNS)?,
        });
        txn.execute(
            "INSERT OR REPLACE INTO publication_journal (id, op, created_at, payload) \
             VALUES (1, ?1, ?2, ?3)",
            params![op, crate::timeutil::utc_now_iso(), snapshot.to_string()],
        )?;
        txn.commit()?;
        Ok(())
    }

    /// The op label of the pending publication, if the journal holds one.
    pub fn pending_publication(&self) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT op FROM publication_journal WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// The phase of the pending publication, if the journal holds one:
    /// `""` while the operation is still mutating,
    /// [`JOURNAL_PHASE_ROLLING_BACK`] once its compensation has begun.
    /// Startup reads this before the coordinator recovers: the phase, not
    /// the marker alone, says which generation is authoritative.
    pub fn publication_phase(&self) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT phase FROM publication_journal WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Record the rollback intent: a failed operation is about to put its
    /// database changes back. Best effort — callers log a failure — and
    /// gone with the journal row: resolving or reverting removes it, and
    /// the next operation's snapshot starts over at `""`.
    pub fn set_publication_rolling_back(&self) -> Result<()> {
        self.lock().execute(
            "UPDATE publication_journal SET phase = ?1 WHERE id = 1",
            params![JOURNAL_PHASE_ROLLING_BACK],
        )?;
        Ok(())
    }

    /// Clear the journal: the pending publication is confirmed and needs no
    /// recovery.
    pub fn resolve_publication(&self) -> Result<()> {
        self.lock()
            .execute("DELETE FROM publication_journal WHERE id = 1", [])?;
        Ok(())
    }

    /// Restore the journaled snapshot over the record tables and clear the
    /// journal, in one transaction. No-op when nothing is pending.
    ///
    /// This is the crash counterpart of the pipelines' row-by-row rollback:
    /// where that one restores only the rows an operation touched, this
    /// replaces whole tables, so a database left torn by a crash mid-mutation
    /// comes back exactly as it was before the operation began.
    pub fn revert_publication(&self) -> Result<()> {
        let mut conn = self.lock();
        let txn = conn.transaction()?;
        let payload: Option<String> = txn
            .query_row(
                "SELECT payload FROM publication_journal WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(payload) = payload {
            let snapshot: serde_json::Value = serde_json::from_str(&payload)
                .map_err(|exc| DbError::MalformedJournal(format!("payload: {exc}")))?;
            restore_table(
                &txn,
                "papers",
                &PUBLICATION_PAPER_COLUMNS,
                &snapshot["papers"],
            )?;
            restore_table(
                &txn,
                "web_articles",
                &PUBLICATION_WEB_COLUMNS,
                &snapshot["web_articles"],
            )?;
            restore_table(
                &txn,
                "documents",
                &PUBLICATION_DOCUMENT_COLUMNS,
                &snapshot["documents"],
            )?;
            restore_table(
                &txn,
                "content_digests",
                &PUBLICATION_DIGEST_COLUMNS,
                &snapshot["content_digests"],
            )?;
            txn.execute("DELETE FROM publication_journal WHERE id = 1", [])?;
        }
        txn.commit()?;
        Ok(())
    }
}

/// The columns each record table contributes to the publication snapshot,
/// in snapshot order. The `AUTOINCREMENT` id is part of the snapshot on
/// purpose: it is the row's immutable identity (a replacement confirmation
/// is bound to it), so a revert must restore rows with their original ids,
/// not fresh rowids.
const PUBLICATION_PAPER_COLUMNS: [&str; 10] = [
    "id",
    "slug",
    "title",
    "authors",
    "year",
    "venue",
    "doi",
    "markdown_path",
    "has_summary",
    "created_at",
];
const PUBLICATION_WEB_COLUMNS: [&str; 6] =
    ["id", "slug", "url", "title", "markdown_path", "created_at"];
const PUBLICATION_DOCUMENT_COLUMNS: [&str; 6] = [
    "id",
    "slug",
    "title",
    "format",
    "markdown_path",
    "created_at",
];
const PUBLICATION_DIGEST_COLUMNS: [&str; 4] = ["kind", "sha256", "slug", "created_at"];

/// Every row of one table as JSON value arrays, for the snapshot.
fn snapshot_rows(
    txn: &rusqlite::Transaction,
    table: &str,
    columns: &[&str],
) -> Result<Vec<Vec<serde_json::Value>>> {
    let sql = format!("SELECT {} FROM {table}", columns.join(", "));
    let mut statement = txn.prepare(&sql)?;
    let rows = statement
        .query_map([], |row| {
            (0..columns.len())
                .map(|index| row_value_to_json(row, index))
                .collect::<rusqlite::Result<Vec<_>>>()
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn row_value_to_json(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<serde_json::Value> {
    Ok(match row.get::<_, rusqlite::types::Value>(index)? {
        rusqlite::types::Value::Null => serde_json::Value::Null,
        rusqlite::types::Value::Integer(value) => serde_json::json!(value),
        rusqlite::types::Value::Real(value) => serde_json::json!(value),
        rusqlite::types::Value::Text(value) => serde_json::Value::String(value),
        rusqlite::types::Value::Blob(value) => {
            serde_json::Value::Array(value.iter().map(|byte| serde_json::json!(byte)).collect())
        }
    })
}

/// Replace one table with the snapshot's rows: delete everything, then
/// re-insert each row. Runs inside the caller's transaction.
fn restore_table(
    txn: &rusqlite::Transaction,
    table: &str,
    columns: &[&str],
    rows: &serde_json::Value,
) -> Result<()> {
    let rows = rows
        .as_array()
        .ok_or_else(|| DbError::MalformedJournal(format!("{table} rows are not an array")))?;
    txn.execute(&format!("DELETE FROM {table}"), [])?;
    let placeholders = (1..=columns.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "INSERT INTO {table} ({}) VALUES ({placeholders})",
        columns.join(", ")
    );
    for row in rows {
        let values = row
            .as_array()
            .ok_or_else(|| DbError::MalformedJournal(format!("{table} row is not an array")))?;
        if values.len() != columns.len() {
            return Err(DbError::MalformedJournal(format!(
                "{table} row has {} value(s), expected {}",
                values.len(),
                columns.len()
            )));
        }
        let params = values
            .iter()
            .map(json_value_to_sql)
            .collect::<Result<Vec<_>>>()?;
        txn.execute(&sql, rusqlite::params_from_iter(params))?;
    }
    Ok(())
}

fn json_value_to_sql(value: &serde_json::Value) -> Result<rusqlite::types::Value> {
    Ok(match value {
        serde_json::Value::String(text) => rusqlite::types::Value::Text(text.clone()),
        serde_json::Value::Number(number) => rusqlite::types::Value::Integer(
            number
                .as_i64()
                .ok_or_else(|| DbError::MalformedJournal("non-integer number".to_string()))?,
        ),
        serde_json::Value::Null => rusqlite::types::Value::Null,
        other => {
            return Err(DbError::MalformedJournal(format!(
                "unexpected JSON value {other}"
            )));
        }
    })
}

const INGEST_JOB_COLUMNS: &str =
    "id, kind, status, created_at, started_at, finished_at, result_slug, message";

fn ingest_job_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<IngestJob> {
    Ok(IngestJob {
        id: row.get("id")?,
        kind: row.get("kind")?,
        status: row.get("status")?,
        created_at: row.get("created_at")?,
        started_at: row.get("started_at")?,
        finished_at: row.get("finished_at")?,
        result_slug: row.get("result_slug")?,
        message: row.get("message")?,
    })
}

fn paper_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PaperRecord> {
    Ok(PaperRecord {
        id: row.get("id")?,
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
        id: row.get("id")?,
        slug: row.get("slug")?,
        url: row.get("url")?,
        title: row.get("title")?,
        markdown_path: row.get("markdown_path")?,
        created_at: row.get("created_at")?,
    })
}

fn document_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DocumentRecord> {
    Ok(DocumentRecord {
        id: row.get("id")?,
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

    #[test]
    fn ingest_jobs_are_claimed_once_and_closed_out() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("paperflow.db")).unwrap();

        assert_eq!(db.claim_ingest_job("t").unwrap(), None);
        let first = db.insert_ingest_job("paper", "t").unwrap();
        let second = db.insert_ingest_job("paper", "t").unwrap();
        assert!(second > first, "jobs are claimed in the order they arrived");

        // A fresh job is `preparing`: its bytes are not held yet, so no
        // worker may claim it until the caller marks it queued.
        assert_eq!(db.ingest_job(first).unwrap().unwrap().status, "preparing");
        assert_eq!(db.claim_ingest_job("t0").unwrap(), None);
        db.mark_ingest_job_queued(first).unwrap();
        db.mark_ingest_job_queued(second).unwrap();

        let claimed = db.claim_ingest_job("t1").unwrap().unwrap();
        assert_eq!(claimed.id, first);
        assert_eq!(claimed.status, "running");
        assert_eq!(claimed.started_at, "t1");

        db.finish_ingest_job(first, "done", "t2", "some-paper", "")
            .unwrap();
        let done = db.ingest_job(first).unwrap().unwrap();
        assert_eq!(done.status, "done");
        assert_eq!(done.result_slug, "some-paper");
        assert_eq!(done.finished_at, "t2");

        // Only the second is still open, so only it can be claimed.
        assert_eq!(db.open_ingest_jobs(10).unwrap().len(), 1);
        assert_eq!(db.claim_ingest_job("t3").unwrap().unwrap().id, second);
        assert_eq!(db.claim_ingest_job("t4").unwrap(), None);
    }

    #[test]
    fn restarting_abandons_the_jobs_whose_bytes_are_gone() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("paperflow.db")).unwrap();
        // A job that never got its bytes stored (`preparing`) is as lost as
        // one mid-run: the bytes lived in the process that is now gone.
        let preparing = db.insert_ingest_job("paper", "t").unwrap();
        let queued = db.insert_ingest_job("paper", "t").unwrap();
        db.mark_ingest_job_queued(queued).unwrap();
        let running = db.insert_ingest_job("paper", "t").unwrap();
        db.mark_ingest_job_queued(running).unwrap();
        db.claim_ingest_job("t1").unwrap().unwrap();

        assert_eq!(db.abandon_open_ingest_jobs("t2", "gone").unwrap(), 3);

        for id in [preparing, queued, running] {
            let job = db.ingest_job(id).unwrap().unwrap();
            assert_eq!(job.status, "abandoned");
            assert_eq!(job.message, "gone");
            assert_eq!(job.finished_at, "t2");
        }
        // Abandoning twice changes nothing, so a restart is idempotent.
        assert_eq!(db.abandon_open_ingest_jobs("t3", "gone").unwrap(), 0);
    }

    #[test]
    fn pruning_drops_only_terminal_jobs_finished_before_the_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("paperflow.db")).unwrap();

        // Two terminal jobs finished years before the cutoff...
        let old_done = db.insert_ingest_job("paper", "t0").unwrap();
        db.finish_ingest_job(old_done, "done", "2020-01-01T00:00:00Z", "some-paper", "")
            .unwrap();
        let old_failed = db.insert_ingest_job("paper", "t0").unwrap();
        db.finish_ingest_job(old_failed, "failed", "2020-01-02T00:00:00Z", "", "nope")
            .unwrap();
        // ...two jobs abandoned years ago (one `preparing`, one `queued`)...
        let preparing = db.insert_ingest_job("paper", "t0").unwrap();
        let queued = db.insert_ingest_job("paper", "t0").unwrap();
        db.mark_ingest_job_queued(queued).unwrap();
        db.abandon_open_ingest_jobs("2020-01-03T00:00:00Z", "gone")
            .unwrap();
        // ...one terminal job finished after the cutoff...
        let recent = db.insert_ingest_job("paper", "t0").unwrap();
        db.finish_ingest_job(recent, "done", "2026-12-09T00:00:00Z", "recent-paper", "")
            .unwrap();
        // ...and the active statuses a browser may still be waiting on.
        let running = db.insert_ingest_job("paper", "t0").unwrap();
        let still_queued = db.insert_ingest_job("paper", "t0").unwrap();
        db.mark_ingest_job_queued(running).unwrap();
        db.mark_ingest_job_queued(still_queued).unwrap();
        db.claim_ingest_job("2026-12-10T00:00:00Z")
            .unwrap()
            .unwrap();

        let pruned = db
            .prune_terminal_ingest_jobs("2026-12-08T00:00:00Z")
            .unwrap();
        assert_eq!(
            pruned, 4,
            "the two old terminal jobs and both abandoned rows"
        );
        for id in [old_done, old_failed, preparing, queued] {
            assert!(
                db.ingest_job(id).unwrap().is_none(),
                "job {id} should be pruned"
            );
        }
        assert!(
            db.ingest_job(recent).unwrap().is_some(),
            "a recent job stays"
        );
        assert_eq!(db.ingest_job(running).unwrap().unwrap().status, "running");
        assert_eq!(
            db.ingest_job(still_queued).unwrap().unwrap().status,
            "queued"
        );
        // Pruning again changes nothing: it is safe to repeat.
        assert_eq!(
            db.prune_terminal_ingest_jobs("2026-12-08T00:00:00Z")
                .unwrap(),
            0
        );
    }

    #[test]
    fn the_publication_journal_snapshots_and_restores_the_record_tables() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("paperflow.db")).unwrap();

        // A small library: one paper with a digest and a summary flag, one
        // document, one article. The ids are stamped back from the inserts:
        // the snapshot carries them, and the revert must restore the exact
        // identities.
        let mut paper = PaperRecord {
            id: 0,
            slug: "some-paper".to_string(),
            title: "Some Paper".to_string(),
            authors: "A. Author".to_string(),
            year: "2024".to_string(),
            venue: String::new(),
            doi: "10.1000/x".to_string(),
            markdown_path: "papers/some-paper.md".to_string(),
            created_at: "t0".to_string(),
        };
        paper.id = db.insert_paper(&paper, true).unwrap();
        db.record_digest(DigestKind::Paper, "abc", "some-paper", "t0")
            .unwrap();
        let mut document = DocumentRecord {
            id: 0,
            slug: "some-doc".to_string(),
            title: "Some Doc".to_string(),
            format: "md".to_string(),
            markdown_path: "documents/some-doc.md".to_string(),
            created_at: "t0".to_string(),
        };
        document.id = db.insert_document(&document).unwrap();
        let mut article = WebRecord {
            id: 0,
            slug: "some-site".to_string(),
            url: "https://example.com".to_string(),
            title: "Some Site".to_string(),
            markdown_path: "web/some-site.md".to_string(),
            created_at: "t0".to_string(),
        };
        article.id = db.insert_web_article(&article).unwrap();

        // The journal snapshots the whole library and names the operation.
        db.begin_publication("test-op").unwrap();
        assert_eq!(
            db.pending_publication().unwrap().as_deref(),
            Some("test-op")
        );

        // A replacement gone wrong: the paper and its digest are replaced by
        // another paper, the article is deleted.
        let replacement = PaperRecord {
            id: 0,
            slug: "other-paper".to_string(),
            title: "Other Paper".to_string(),
            ..paper.clone()
        };
        db.delete_paper("some-paper").unwrap();
        db.delete_digests_for(DigestKind::Paper, "some-paper")
            .unwrap();
        db.insert_paper(&replacement, false).unwrap();
        db.record_digest(DigestKind::Paper, "def", "other-paper", "t1")
            .unwrap();
        db.delete_web("some-site").unwrap();

        // Reverting puts every table back exactly as it was snapshotted —
        // including the summary flag and the old digest — and clears the
        // journal.
        db.revert_publication().unwrap();
        assert_eq!(db.pending_publication().unwrap(), None);
        let (restored, had_summary) = db.get_paper_with_summary("some-paper").unwrap().unwrap();
        assert_eq!(restored, paper);
        assert!(had_summary);
        assert!(db.get_paper("other-paper").unwrap().is_none());
        assert_eq!(
            db.find_digest(DigestKind::Paper, "abc").unwrap().as_deref(),
            Some("some-paper")
        );
        assert!(db.find_digest(DigestKind::Paper, "def").unwrap().is_none());
        assert_eq!(db.get_web("some-site").unwrap(), Some(article));
        assert_eq!(db.get_document("some-doc").unwrap(), Some(document));
        // Reverting again is a no-op, not an error.
        db.revert_publication().unwrap();
    }

    #[test]
    fn the_journal_is_resolved_on_success_and_overwritten_when_left_pending() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("paperflow.db")).unwrap();
        let paper = PaperRecord {
            id: 0,
            slug: "some-paper".to_string(),
            title: "Some Paper".to_string(),
            authors: String::new(),
            year: String::new(),
            venue: String::new(),
            doi: String::new(),
            markdown_path: "papers/some-paper.md".to_string(),
            created_at: "t0".to_string(),
        };
        db.insert_paper(&paper, false).unwrap();

        // Resolving (the confirmed-publication path) just clears the journal;
        // the mutations stay.
        db.begin_publication("op").unwrap();
        db.rename_paper("some-paper", "New Title").unwrap();
        db.resolve_publication().unwrap();
        assert_eq!(db.pending_publication().unwrap(), None);
        assert_eq!(
            db.get_paper("some-paper").unwrap().unwrap().title,
            "New Title"
        );
        // Resolving with nothing pending is a no-op.
        db.resolve_publication().unwrap();

        // A leftover journal is overwritten by the next operation's snapshot:
        // reverting then restores *that* operation's starting state, not the
        // older one. This is what makes a failed-and-rolled-back operation
        // self-healing — its rollback leaves the database at its own snapshot,
        // so the next operation snapshots the same state and overwriting is a
        // no-op in effect.
        db.begin_publication("op-1").unwrap();
        db.rename_paper("some-paper", "First Title").unwrap();
        db.begin_publication("op-2").unwrap();
        db.rename_paper("some-paper", "Second Title").unwrap();
        db.revert_publication().unwrap();
        assert_eq!(
            db.get_paper("some-paper").unwrap().unwrap().title,
            "First Title",
            "revert undoes the latest operation only"
        );
    }

    #[test]
    fn the_phase_tracks_the_rollback_intent_and_migrates_legacy_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paperflow.db");
        let db = Database::open(&path).unwrap();

        // A fresh snapshot is mutating: the empty phase is the default.
        db.begin_publication("op").unwrap();
        assert_eq!(db.publication_phase().unwrap().as_deref(), Some(""));

        // Recording the intent is what the compensation handlers do before
        // they touch rows; the next snapshot starts over at "".
        db.set_publication_rolling_back().unwrap();
        assert_eq!(
            db.publication_phase().unwrap().as_deref(),
            Some(JOURNAL_PHASE_ROLLING_BACK)
        );
        db.revert_publication().unwrap();
        assert!(db.publication_phase().unwrap().is_none());
        db.begin_publication("op-2").unwrap();
        assert_eq!(
            db.publication_phase().unwrap().as_deref(),
            Some(""),
            "a new snapshot must not inherit the previous operation's intent"
        );
        db.revert_publication().unwrap();

        // A volume from before the column existed (the journal shipped in
        // 9d4f3e8 without a phase): opening it adds the column and keeps
        // the pending row — a legacy journal was always mid-mutation, so
        // its phase is the default "".
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE legacy_journal (
                     id INTEGER PRIMARY KEY CHECK (id = 1),
                     op TEXT NOT NULL,
                     created_at TEXT NOT NULL,
                     payload TEXT NOT NULL
                 );
                 INSERT INTO legacy_journal VALUES (1, 'legacy-op', 't0', '{}');
                 DROP TABLE publication_journal;
                 ALTER TABLE legacy_journal RENAME TO publication_journal;",
            )
            .unwrap();
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(
            db.pending_publication().unwrap().as_deref(),
            Some("legacy-op")
        );
        assert_eq!(db.publication_phase().unwrap().as_deref(), Some(""));
        db.set_publication_rolling_back().unwrap();
        assert_eq!(
            db.publication_phase().unwrap().as_deref(),
            Some(JOURNAL_PHASE_ROLLING_BACK)
        );
    }
}
