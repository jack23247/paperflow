//! Queued ingestion: the upload form answers at once and a worker does the work.
//!
//! A paper with the AI passes on takes minutes, which is far too long for a
//! browser to wait on one response — the reader stops waiting well before that
//! and the page in front of the user goes blank. The form therefore checks
//! what is cheap to check, parks the upload in [`IngestQueue`] and answers with
//! a status page. [`spawn_worker`] runs the pipeline in the background and
//! records the outcome, which that page reads on every reload.
//!
//! Two things are deliberately *not* queued. Document and web ingestion still
//! run inside their own request, and the JSON API is unchanged for every kind:
//! the bot and other programmatic clients keep the inline `201`/`409` contract,
//! including the typed duplicate answers the status page cannot reproduce.
//! Only the browser form takes this path, which is what [`crate::api::wants_html`]
//! already distinguishes. A browser replacement of a stored paper is queued
//! too, for the same reason: it runs the whole pipeline over new bytes, and the
//! user who clicked *Replace* is no less willing to wait for an answer than the
//! one who filled in the upload form.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use paperflow_core::db::Database;
use paperflow_core::models::IngestJob;
use paperflow_core::timeutil::{utc_cutoff_iso, utc_now_iso};

use crate::orchestrator::{Pipeline, PipelineError, ReplaceTarget};

/// The job kind this module queues.
pub const KIND_PAPER: &str = "paper";

/// How long the worker waits before looking for another job.
const IDLE_POLL: Duration = Duration::from_millis(500);

/// Why a job a previous process left open can never be run.
pub const ABANDONED: &str = "the backend restarted before this upload could be processed";

/// What a queued job needs in order to run: the bytes, and the identity of
/// the item to overwrite when the job is a replacement rather than a fresh
/// ingestion.
///
/// The target travels with the bytes rather than in a column of the job row.
/// The row's shape is a contract with volumes already in the field, and a
/// replacement that could not name its target is one that should never run.
/// The full [`ReplaceTarget`] (not just the slug) travels for the same
/// reason: by the time the worker runs, the target's slug may belong to a
/// different item, and only the bound identity can tell.
struct Queued {
    bytes: Vec<u8>,
    replace: Option<ReplaceTarget>,
}

/// The uploaded bytes waiting for the worker, keyed by job id.
///
/// Held in memory like [`crate::stash::UploadStash`], and for the same reason:
/// the staging directory is for the book tree and is wiped on restart, so
/// writing uploads there would buy no durability and would mix user bytes into
/// what [`crate::orchestrator`] treats as scratch. The cap bounds what a run of
/// uploads can hold, so a queue that is already deep answers with an error
/// rather than growing without limit.
pub struct IngestQueue {
    pending: Mutex<HashMap<i64, Queued>>,
    max_bytes: usize,
}

/// The queue is already holding as much as it is allowed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueFull;

impl IngestQueue {
    /// A queue that may hold `max_bytes` of uploads in total.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            max_bytes,
        }
    }

    /// Hold the bytes for a queued ingestion.
    pub fn store(&self, id: i64, bytes: Vec<u8>) -> Result<(), QueueFull> {
        self.hold(id, bytes, None)
    }

    /// Hold the bytes for a queued replacement of an already stored item.
    ///
    /// A replacement ingests the new copy first and removes the stored item
    /// only when the replacement commits, so a failure leaves the library
    /// exactly as it was. The target still travels with the bytes rather than
    /// being recovered later: the row's shape is a contract with volumes
    /// already in the field, and a replacement that could not name its target
    /// is one that should never run.
    pub fn store_replacing(
        &self,
        id: i64,
        bytes: Vec<u8>,
        replace: ReplaceTarget,
    ) -> Result<(), QueueFull> {
        self.hold(id, bytes, Some(replace))
    }

    /// Take a job's work. The entry goes with it: a job is processed once.
    fn take(&self, id: i64) -> Option<Queued> {
        self.lock().remove(&id)
    }

    /// Drop a job's held bytes without running it. Used when the job never
    /// reached `queued` (a full queue, or a failed transition), so the
    /// capacity it reserved is released instead of lingering.
    pub fn release(&self, id: i64) {
        self.take(id);
    }

    fn hold(
        &self,
        id: i64,
        bytes: Vec<u8>,
        replace: Option<ReplaceTarget>,
    ) -> Result<(), QueueFull> {
        let mut pending = self.lock();
        let held: usize = pending.values().map(|queued| queued.bytes.len()).sum();
        if held.saturating_add(bytes.len()) > self.max_bytes {
            return Err(QueueFull);
        }
        pending.insert(id, Queued { bytes, replace });
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<i64, Queued>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The running worker, for the caller that has to stop it.
pub struct WorkerHandle {
    stop: Arc<AtomicBool>,
    db: Arc<Database>,
}

impl WorkerHandle {
    /// Stop taking jobs and close out anything still open.
    ///
    /// The server drains HTTP requests on shutdown but this task is not one of
    /// them, so without this a job would be cut off mid-ingestion and its
    /// status page would keep refreshing for an answer that can never come.
    pub fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Err(exc) = self.db.abandon_open_ingest_jobs(&utc_now_iso(), ABANDONED) {
            tracing::warn!("could not close out open ingest jobs: {exc}");
        }
    }
}

/// Start the background worker. Call it once, from a runtime.
pub fn spawn_worker(
    pipeline: Arc<Pipeline>,
    db: Arc<Database>,
    queue: Arc<IngestQueue>,
    retention_days: u64,
) -> WorkerHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let task_stop = Arc::clone(&stop);
    let task_db = Arc::clone(&db);
    tokio::spawn(async move {
        loop {
            if task_stop.load(Ordering::Relaxed) {
                return;
            }
            match task_db.claim_ingest_job(&utc_now_iso()) {
                Ok(Some(job)) => {
                    let pipeline = Arc::clone(&pipeline);
                    let db = Arc::clone(&task_db);
                    let queue = Arc::clone(&queue);
                    let job_id = job.id;
                    if let Err(exc) = tokio::task::spawn_blocking(move || {
                        process_claimed(&pipeline, &db, &queue, job, retention_days)
                    })
                    .await
                    {
                        tracing::error!("ingest job {job_id} could not be run: {exc}");
                    }
                }
                Ok(None) => tokio::time::sleep(IDLE_POLL).await,
                Err(exc) => {
                    tracing::error!("could not claim an ingest job: {exc}");
                    tokio::time::sleep(IDLE_POLL).await;
                }
            }
        }
    });
    WorkerHandle { stop, db }
}

/// Run every queued job now, on the calling thread, and report how many ran.
///
/// The background worker is what production uses. Tests build the app without
/// one, and a paper is only recorded as stored once its job has actually run,
/// so they drive the queue themselves rather than racing a worker that was
/// never started.
pub fn drain_pending(
    pipeline: &Pipeline,
    db: &Database,
    queue: &IngestQueue,
    retention_days: u64,
) -> usize {
    let mut ran = 0;
    while let Ok(Some(job)) = db.claim_ingest_job(&utc_now_iso()) {
        process_claimed(pipeline, db, queue, job, retention_days);
        ran += 1;
    }
    ran
}

/// Run one claimed job to a terminal status.
///
/// Synchronous throughout: the pipeline blocks and holds its own lock for the
/// whole run, so the worker wraps this in `spawn_blocking` and [`drain_pending`]
/// calls it directly.
fn process_claimed(
    pipeline: &Pipeline,
    db: &Database,
    queue: &IngestQueue,
    job: IngestJob,
    retention_days: u64,
) {
    let Some(queued) = queue.take(job.id) else {
        // The row survived a restart the bytes did not. `abandon_open_ingest_jobs`
        // normally catches this at startup; this is the race it cannot.
        let _ = db.finish_ingest_job(
            job.id,
            "failed",
            &utc_now_iso(),
            "",
            "the uploaded bytes were lost",
        );
        prune_terminal(db, retention_days);
        return;
    };
    let Queued { bytes, replace } = queued;
    let ran = match replace.as_ref() {
        Some(target) => pipeline.replace_paper(&bytes, target),
        None => pipeline.process_paper(&bytes),
    };
    let (status, slug, message) = match ran {
        Ok(outcome) => ("done", outcome.paper.slug, String::new()),
        Err(exc) => {
            // A failed replacement changes nothing: the stored item is only
            // removed when the replacement commits, so the plain failure
            // message is the whole story.
            let (slug, message) = failure_detail(&exc);
            ("failed", slug, message)
        }
    };
    if let Err(exc) = db.finish_ingest_job(job.id, status, &utc_now_iso(), &slug, &message) {
        tracing::error!(
            "could not record the outcome of ingest job {}: {exc}",
            job.id
        );
    }
    // Keep the table bounded while the process runs: pruning after each job
    // costs one small DELETE, and the startup prune covers the backlog.
    prune_terminal(db, retention_days);
}

/// Delete terminal (done/failed/abandoned) ingest jobs older than the
/// retention window. Best-effort housekeeping: a failure is logged and never
/// fatal, and active jobs are never candidates.
pub fn prune_terminal(db: &Database, retention_days: u64) {
    let cutoff = utc_cutoff_iso(retention_days);
    match db.prune_terminal_ingest_jobs(&cutoff) {
        Ok(0) => {}
        Ok(count) => tracing::debug!("pruned {count} terminal ingest job(s)"),
        Err(exc) => tracing::warn!("could not prune terminal ingest jobs: {exc}"),
    }
}

/// The message and already-published slug for a failed ingestion.
///
/// A duplicate keeps the slug so the status page can link to the item that is
/// already there, which is the one part of the inline `409` worth preserving
/// now that the check happens on the background rather than in the request.
fn failure_detail(exc: &PipelineError) -> (String, String) {
    match exc {
        PipelineError::DuplicatePaper(existing) => (
            existing.slug.clone(),
            format!(
                "a paper with this DOI is already published as {}.",
                existing.slug
            ),
        ),
        PipelineError::DuplicateDigestPaper(existing) => (
            existing.slug.clone(),
            format!(
                "an identical PDF is already published as {}.",
                existing.slug
            ),
        ),
        other => (String::new(), other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestrator::PaperError;

    #[test]
    fn stored_bytes_come_back_once() {
        let queue = IngestQueue::new(1024);
        queue.store(7, b"pdf".to_vec()).unwrap();
        assert_eq!(
            queue.take(7).map(|queued| queued.bytes).as_deref(),
            Some(&b"pdf"[..])
        );
        // A job is processed once: the entry goes with the bytes.
        assert!(queue.take(7).is_none());
    }

    #[test]
    fn a_replacement_carries_the_item_it_overwrites() {
        // A queued replacement has to know what it is replacing — bound to
        // its identity, not just its slug: the target travels with the bytes
        // and is not recovered from the database later, and by run time the
        // slug may belong to a different item.
        let queue = IngestQueue::new(1024);
        queue.store(1, b"pdf".to_vec()).unwrap();
        queue
            .store_replacing(
                2,
                b"pdf".to_vec(),
                ReplaceTarget {
                    slug: "old-slug".to_string(),
                    created_at: "t0".to_string(),
                },
            )
            .unwrap();
        assert!(queue.take(1).unwrap().replace.is_none());
        let replace = queue.take(2).unwrap().replace.expect("target");
        assert_eq!(replace.slug, "old-slug");
        assert_eq!(replace.created_at, "t0");
    }

    #[test]
    fn the_cap_refuses_rather_than_growing() {
        let queue = IngestQueue::new(6);
        queue.store(1, b"aaaa".to_vec()).unwrap();
        // Exactly fills the cap, so it is admitted.
        queue.store(2, b"bb".to_vec()).unwrap();
        // One byte more than is left, and this asks for three.
        assert_eq!(queue.store(3, b"ccc".to_vec()), Err(QueueFull));
        // A refused upload must not displace one already waiting.
        assert_eq!(
            queue.take(1).map(|queued| queued.bytes).as_deref(),
            Some(&b"aaaa"[..])
        );
    }

    #[test]
    fn a_collected_upload_frees_its_share_of_the_cap() {
        let queue = IngestQueue::new(6);
        queue.store(1, b"aaaa".to_vec()).unwrap();
        assert_eq!(queue.store(2, b"bbb".to_vec()), Err(QueueFull));
        // Once the waiting job has been collected there is room again.
        queue.take(1);
        queue.store(2, b"bbbbbb".to_vec()).unwrap();
        assert_eq!(
            queue.take(2).map(|queued| queued.bytes).as_deref(),
            Some(&b"bbbbbb"[..])
        );
    }

    #[test]
    fn a_duplicate_failure_names_the_item_already_there() {
        use paperflow_core::models::PaperRecord;
        let existing = PaperRecord {
            slug: "some-paper".to_string(),
            title: "Some Paper".to_string(),
            authors: String::new(),
            year: String::new(),
            venue: String::new(),
            doi: "10.0000/some".to_string(),
            markdown_path: "papers/some-paper.md".to_string(),
            created_at: "2026-12-13T00:00:00Z".to_string(),
        };
        let (slug, message) =
            failure_detail(&PipelineError::DuplicatePaper(Box::new(existing.clone())));
        assert_eq!(slug, "some-paper");
        assert!(message.contains("some-paper"), "{message}");

        let (slug, message) =
            failure_detail(&PipelineError::DuplicateDigestPaper(Box::new(existing)));
        assert_eq!(slug, "some-paper");
        assert!(message.contains("identical PDF"), "{message}");
    }

    #[test]
    fn any_other_failure_carries_its_own_message_and_no_slug() {
        let (slug, message) = failure_detail(&PipelineError::Paper(PaperError(
            "could not read PDF".into(),
        )));
        assert!(slug.is_empty());
        assert!(message.contains("could not read PDF"), "{message}");
    }
}
