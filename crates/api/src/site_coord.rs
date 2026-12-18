//! Book source-tree coordinator (port of `backend/site_coord.py`).
//!
//! All mutations of the book tree go through [`BookCoordinator`], which
//! guarantees (under the caller-held processing lock):
//!
//! * work happens in a scratch directory `<data>/work/<id>/static`;
//! * the live tree is only touched at commit time;
//! * a commit publishes a *generation* — the complete `src/` and `book/`
//!   trees — staged under `static/.publish.new` on the destination
//!   filesystem, then swapped in with directory renames while the previous
//!   generation waits in `static/.publish.old`. The live tree is never
//!   emptied in place, and the only step that may cross filesystems copies
//!   into a directory nothing is served from;
//! * a failed build, a failed commit or a crash never corrupts the live
//!   tree: a failed commit compensates its own half-done swap, and a crash
//!   between the renames is completed (or discarded) deterministically by
//!   [`BookCoordinator::new`] at startup, so the reader is never served a
//!   half-written `book/` directory nor left without one;
//! * a failed compensation or a failed recovery never discards the retained
//!   previous generation: the marker and the retained copies survive,
//!   publication is blocked until the backend restarts and the recovery
//!   succeeds, and a startup whose recovery fails blocks publication for
//!   the same reason — losing the retained copy is always worse than a
//!   paused pipeline;
//! * when the caller's journal records a rollback intent (`rolling_back`),
//!   a retained marker no longer means "finish the swap": the previous
//!   generation is authoritative, so startup recovery retracts the files to
//!   it instead — a retracted publication can never become the live one
//!   (see [`paperflow_core::db::JOURNAL_PHASE_ROLLING_BACK`]);
//! * builds run the in-process zero-JS site generator
//!   ([`crate::sitegen::SiteGenerator`]), which emits every page with a
//!   static `Hub` link back to `toc.html` — no subprocess, no JavaScript.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use paperflow_core::config::Settings;
use paperflow_core::db::JOURNAL_PHASE_ROLLING_BACK;
use thiserror::Error;

use crate::ai::AiPanel;
use crate::sitegen::{SiteGenerator, TOC_PAGE};

pub const PAPERS_START: &str = "<!-- managed:papers:start -->";
pub const PAPERS_END: &str = "<!-- managed:papers:end -->";
pub const DOCUMENTS_START: &str = "<!-- managed:documents:start -->";
pub const DOCUMENTS_END: &str = "<!-- managed:documents:end -->";
pub const WEB_START: &str = "<!-- managed:web:start -->";
pub const WEB_END: &str = "<!-- managed:web:end -->";

// --- Publication layout ---------------------------------------------------------------
//
// Hidden areas under the static directory that make commits crash-safe.
// Nothing here is ever served: the reader's root is `book/`, and the
// dot-prefixed names are excluded from staging copies.

/// The staged copy of the generation about to be published.
const PUBLISH_NEW: &str = ".publish.new";
/// The previous generation, retained until the swap is confirmed.
const PUBLISH_OLD: &str = ".publish.old";
/// The marker proving `.publish.new` holds a complete generation and a swap
/// may be half-done. Its presence is what makes startup recovery finish
/// rather than discard an interrupted publication.
const PUBLISH_PENDING: &str = ".publish.pending";
/// The legacy backup name kept by versions before this protocol; cleaned up
/// on startup so upgraded volumes converge on the new layout.
const LEGACY_OLD_BOOK: &str = ".book.old";
/// Where an unattributable `.publish.old` (one that survived startup
/// without a marker) is moved: a unique directory per backup, outside the
/// `.publish.*` namespace the commit cleans up, so it outlives every later
/// publication until an operator inspects and deletes it.
const QUARANTINE: &str = ".quarantine";

/// The trees that make up one generation, in swap order.
const GENERATION_PARTS: [&str; 2] = ["src", "book"];

/// Top-level names a staging copy must not carry: build outputs and the
/// publication machinery itself.
const STAGE_SKIP: [&str; 6] = [
    "book",
    LEGACY_OLD_BOOK,
    PUBLISH_NEW,
    PUBLISH_OLD,
    PUBLISH_PENDING,
    QUARANTINE,
];

/// Raised when site generation or the commit fails; the live tree is untouched.
#[derive(Debug, Error)]
#[error("{0}")]
pub struct BuildError(pub String);

/// Test-only fault injection for the commit's failure paths.
///
/// The audit's rollback-intent scenario needs a commit to fail *after* its
/// swap ran, and the compensation to fail while restoring — no filesystem
/// sabotage reaches that: retiring a component moves any planted trap away
/// with it. These flags stand in for those I/O failures deterministically
/// (env vars would be process-global under parallel tests). Default-off:
/// production never sets them, and the checks are inert no-ops otherwise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Faults {
    /// Fail the commit right after the swap ran, so the compensation below
    /// has a half-done swap to undo.
    pub fail_commit_after_swap: bool,
    /// Refuse the compensation's restore rename, as if the retained copy
    /// could not be put back: publication blocks and everything is retained.
    pub fail_restore_rename: bool,
}

impl BuildError {
    pub fn msg(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// Rewrite the managed Papers/Documents/Web sections of SUMMARY.md,
/// preserving other content.
pub fn update_summary_md(
    summary_path: &Path,
    paper_entries: &[(String, String)],
    document_entries: &[(String, String)],
    web_entries: &[(String, String)],
) -> io::Result<()> {
    let text = if summary_path.exists() {
        fs::read_to_string(summary_path)?
    } else {
        "# Summary\n".to_string()
    };

    let papers_body = entries_body(paper_entries);
    let documents_body = entries_body(document_entries);
    let web_body = entries_body(web_entries);
    let text = replace_section(&text, PAPERS_START, PAPERS_END, &papers_body, "Papers");
    let text = replace_section(
        &text,
        DOCUMENTS_START,
        DOCUMENTS_END,
        &documents_body,
        "Documents",
    );
    let text = replace_section(&text, WEB_START, WEB_END, &web_body, "Web");
    if let Some(parent) = summary_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(summary_path, text)
}

fn entries_body(entries: &[(String, String)]) -> String {
    entries
        .iter()
        .map(|(label, path)| format!("- [{label}]({path})"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Replace one managed section: between the markers when both are present,
/// appended as a new `# {title}` section otherwise (empty bodies never add a
/// section).
fn replace_section(content: &str, start: &str, end: &str, body: &str, title: &str) -> String {
    if let Some(start_idx) = content.find(start) {
        if let Some(end_rel) = content[start_idx..].find(end) {
            let head = &content[..start_idx];
            let tail = &content[start_idx + end_rel + end.len()..];
            return format!("{head}{start}\n{body}\n{end}{tail}");
        }
    }
    if body.is_empty() {
        return content.to_string();
    }
    format!(
        "{}\n\n# {title}\n\n{start}\n{body}\n{end}\n",
        content.trim_end()
    )
}

/// Staging, building and committing changes to the book tree.
pub struct BookCoordinator {
    settings: Settings,
    work_root: PathBuf,
    /// Set when a failed compensation or a failed startup recovery left
    /// publication state that was not fully resolved. While set, every
    /// [`BookCoordinator::commit`] is refused so no new mutation can build
    /// on top of — or clean away — the retained copies; only a backend
    /// restart, which retries the recovery, clears it.
    publish_blocked: AtomicBool,
    /// Whether startup recovery found a pending publication marker: an
    /// interrupted swap was finished (or is being finished), so the live
    /// tree holds the *new* generation. Without a marker no rename began and
    /// the live tree is the *previous* generation. The database-side
    /// reconciliation reads this to decide whether a journaled publication
    /// is resolved or reverted.
    recovery_saw_marker: AtomicBool,
    /// Test-only fault injection; see [`Faults`]. Empty in production.
    faults: Mutex<Faults>,
}

impl BookCoordinator {
    /// Prepare the coordinator; also wipes stale work dirs left over from a
    /// previous process (spec: restart drops work) and resolves any
    /// publication the previous process left half-done.
    pub fn new(settings: &Settings) -> Result<Self, BuildError> {
        Self::new_with_journal(settings, None)
    }

    /// [`BookCoordinator::new`] with the publication journal's phase, read
    /// from the database before this call.
    ///
    /// The phase decides what a retained marker means: without a rollback
    /// intent the interrupted swap is *finished* (the live tree holds the
    /// new generation); with [`JOURNAL_PHASE_ROLLING_BACK`] the operation is
    /// being retracted and the *previous* generation is authoritative, so
    /// the files are rolled back to it instead.
    pub fn new_with_journal(
        settings: &Settings,
        journal_phase: Option<&str>,
    ) -> Result<Self, BuildError> {
        let work_root = settings.work_dir();
        fs::create_dir_all(&work_root)
            .map_err(|e| BuildError::msg(format!("could not create the work directory: {e}")))?;
        let coordinator = Self {
            settings: settings.clone(),
            work_root,
            publish_blocked: AtomicBool::new(false),
            recovery_saw_marker: AtomicBool::new(false),
            faults: Mutex::new(Faults::default()),
        };
        coordinator.cleanup_orphans();
        coordinator.recover_publication(journal_phase == Some(JOURNAL_PHASE_ROLLING_BACK));
        Ok(coordinator)
    }

    /// Set the test-only fault injection (see [`Faults`]).
    #[doc(hidden)]
    pub fn set_faults(&self, faults: Faults) {
        let mut current = self
            .faults
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *current = faults;
    }

    fn faults(&self) -> Faults {
        *self
            .faults
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn static_dir(&self) -> &Path {
        &self.settings.static_dir
    }

    /// Whether publication is blocked because a failed compensation or
    /// recovery left unresolved state on disk. See
    /// [`BookCoordinator::publish_blocked`].
    pub fn publication_blocked(&self) -> bool {
        self.publish_blocked.load(Ordering::SeqCst)
    }

    /// Whether startup recovery found a pending publication marker — an
    /// interrupted swap was finished, so the live tree holds the new
    /// generation. See [`BookCoordinator::recovery_saw_marker`].
    pub fn recovery_saw_marker(&self) -> bool {
        self.recovery_saw_marker.load(Ordering::SeqCst)
    }

    // --- staging ----------------------------------------------------------------

    /// Copy the live book tree into a fresh scratch work directory.
    ///
    /// The whole tree is copied (not just `src/`) so that everything the site
    /// generator reads — e.g. `theme/style.css` and `theme/fonts/` — is
    /// present in the staged copy. Build outputs (`book/`, `.book.old`) are
    /// excluded; the generator regenerates them.
    pub fn stage(&self) -> Result<PathBuf, BuildError> {
        let work = self
            .work_root
            .join(uuid::Uuid::new_v4().simple().to_string());
        let staged = work.join("static");
        let result = (|| -> io::Result<()> {
            if self.static_dir().is_dir() {
                copy_tree_filtered(self.static_dir(), &staged, &STAGE_SKIP)?;
            } else {
                fs::create_dir_all(&staged)?;
            }
            let src = staged.join("src");
            if !src.is_dir() {
                fs::create_dir_all(src)?;
            }
            Ok(())
        })();
        if let Err(exc) = result {
            // An unreadable/unremovable file in the live tree must surface as
            // a clean BuildError (API 500 with detail), not a raw 500.
            let _ = fs::remove_dir_all(&work);
            return Err(BuildError::msg(format!(
                "staging the book tree failed: {exc}"
            )));
        }
        Ok(work)
    }

    pub fn discard(&self, work: &Path) {
        let _ = fs::remove_dir_all(work);
    }

    /// Remove all scratch directories left over from a previous process.
    pub fn cleanup_orphans(&self) {
        if !self.work_root.is_dir() {
            return;
        }
        if let Ok(children) = fs::read_dir(&self.work_root) {
            for child in children.filter_map(|entry| entry.ok()) {
                if child.path().is_dir() {
                    let _ = fs::remove_dir_all(child.path());
                }
            }
        }
    }

    // --- build & commit -------------------------------------------------------------

    /// Run the in-process site generator on the staged tree; returns a log line.
    ///
    /// ``ai`` is the panel rendered into ``manage.html``; ``None`` renders no AI
    /// section, which is what a build with no configured model produces.
    pub fn build(&self, work: &Path, ai: Option<&AiPanel>) -> Result<String, BuildError> {
        let staged = work.join("static");
        let generator = match ai {
            Some(panel) => SiteGenerator::new().with_ai(panel.clone()),
            None => SiteGenerator::new(),
        };
        let pages = generator
            .build_book(&staged, &self.settings.site_title)
            .map_err(|exc| BuildError::msg(format!("site generation failed: {exc}")))?;
        tracing::info!("site build ok in {staged:?}; {pages} page(s) rendered");
        Ok(format!(
            "generated {pages} content page(s) + {TOC_PAGE} in {}",
            staged.display()
        ))
    }

    /// Publish a staged generation: stage it on the destination filesystem,
    /// then swap it in with directory renames.
    ///
    /// The live tree is never modified in place. The complete generation
    /// (`src/` + `book/`) first lands in `.publish.new/` — the only step
    /// that may cross filesystems, into a directory nothing is served from —
    /// then a marker proves the copy is complete, then each component is
    /// swapped with two renames while the previous generation waits in
    /// `.publish.old/`. A crash at any point leaves either the old
    /// generation, the new one, or a state [`BookCoordinator::new`]
    /// completes deterministically at startup; a failure inside this
    /// function compensates its own half-done swap so the live tree matches
    /// the database the caller is about to roll back.
    ///
    /// If the compensation itself cannot restore a component, nothing that
    /// startup recovery might still need is removed: the marker and the
    /// retained copies stay on disk, the failure is reported, and every
    /// later [`BookCoordinator::commit`] is refused until a backend restart
    /// resolves the state.
    pub fn commit(&self, work: &Path) -> Result<(), BuildError> {
        self.commit_resolving(work, || Ok(()))
    }

    /// [`commit`] with a confirmation hook.
    ///
    /// `confirm` runs after the swapped-in generation is verified and
    /// *before* the retained copies and the marker are removed. The caller's
    /// publication journal is resolved here, inside the critical section:
    /// a crash can then never leave the state "journal pending, marker
    /// absent, files new", which would be indistinguishable from a crash
    /// before any rename and would make startup reconciliation revert a
    /// publication that actually completed. A failing `confirm` is treated
    /// as a commit failure: the half-confirmed swap is compensated like any
    /// other.
    pub fn commit_resolving(
        &self,
        work: &Path,
        confirm: impl FnOnce() -> Result<(), BuildError>,
    ) -> Result<(), BuildError> {
        if self.publication_blocked() {
            return Err(BuildError::msg(
                "publication is blocked: an earlier commit or recovery failed and its \
                 retained state is unresolved; restart the backend to retry the recovery",
            ));
        }
        let staged = work.join("static");
        let staged_src = staged.join("src");
        let staged_book = staged.join("book");

        if !staged_book.is_dir() {
            return Err(BuildError::msg("staged build produced no book directory"));
        }

        let static_dir = self.static_dir();
        let publish_new = static_dir.join(PUBLISH_NEW);
        let publish_old = static_dir.join(PUBLISH_OLD);
        let pending = static_dir.join(PUBLISH_PENDING);

        // The components this commit retired out of the live tree. Only
        // these may be restored by the compensation: an undeletable
        // `.publish.old` leftover must never be adopted as a generation.
        let mut retired: Vec<&str> = Vec::new();

        let result = (|| -> io::Result<()> {
            // Recovery owns leftover publication state at startup, but a
            // commit must never build on top of it. Reaching here unblocked
            // means startup recovery verified the live tree, so anything
            // left of the publication machinery is debris from a best-effort
            // cleanup or outside interference — safe to clear.
            remove_any(&publish_new);
            remove_any(&publish_old);
            remove_any(&pending);

            // 1. The complete generation, on the destination filesystem.
            fs::create_dir_all(&publish_new)?;
            copy_tree(&staged_src, &publish_new.join("src"))?;
            copy_tree(&staged_book, &publish_new.join("book"))?;

            // 2. The marker: from here a crash means an interrupted swap,
            //    which startup recovery finishes rather than discards.
            fs::write(
                &pending,
                format!("{}\n", paperflow_core::timeutil::utc_now_iso()),
            )?;

            // 3. Swap each component: live out to `.publish.old`, the new
            //    copy in. The old generation stays on disk until step 4
            //    confirms the publication. A non-empty `.publish.old/<part>`
            //    at this point can only be debris of an older generation
            //    (this swap has retired nothing yet), so it is cleared
            //    rather than blocking the rename.
            for part in GENERATION_PARTS {
                let live = static_dir.join(part);
                if live.exists() {
                    fs::create_dir_all(&publish_old)?;
                    remove_any(&publish_old.join(part));
                    fs::rename(&live, publish_old.join(part))?;
                    retired.push(part);
                }
                fs::rename(publish_new.join(part), &live)?;
            }

            // Test seam (see [`Faults`]): a failure injected after the swap
            // ran, so the compensation has a half-done swap to undo — the
            // shape a real I/O failure at verify or confirm time leaves.
            if self.faults().fail_commit_after_swap {
                return Err(io::Error::other(
                    "fault injection: the commit was refused after the swap",
                ));
            }

            // 4. Verify the swapped-in generation is actually in place
            //    before the backup goes: removing `.publish.old` while a
            //    component is missing would destroy the only copy of it.
            for part in GENERATION_PARTS {
                if !static_dir.join(part).exists() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("{part} is missing after the swap"),
                    ));
                }
            }

            // 5. Confirm the publication with the caller (see
            //    [`BookCoordinator::commit_resolving`]) while the marker
            //    still proves what is on disk.
            confirm().map_err(|exc| io::Error::other(exc.to_string()))?;

            // 6. Publication confirmed: the previous generation may go. The
            //    cleanup is best effort — leftovers are harmless and
            //    recovered at startup.
            remove_any(&publish_old);
            remove_any(&publish_new);
            remove_any(&pending);
            Ok(())
        })();
        if let Err(exc) = result {
            // Compensate a half-done swap: put every component this commit
            // retired back in place, and clear the publication machinery.
            // The live tree then matches the database the caller rolls back.
            let faults = self.faults();
            let mut unrestored: Vec<&str> = Vec::new();
            for &part in &retired {
                let old_part = publish_old.join(part);
                if old_part.exists() {
                    remove_any(&static_dir.join(part));
                    let restore = if faults.fail_restore_rename {
                        // Test seam (see [`Faults`]): stand in for a rename
                        // that failed — the retained copy cannot be put back.
                        Some(io::Error::other(
                            "fault injection: the restore rename was refused",
                        ))
                    } else {
                        fs::rename(&old_part, static_dir.join(part)).err()
                    };
                    if let Some(restore) = restore {
                        tracing::error!(
                            "commit rollback could not restore {part} from the retained \
                             generation: {restore}; the retained copy stays on disk"
                        );
                        unrestored.push(part);
                    }
                } else {
                    // Retired, yet the retained copy is gone: the component
                    // cannot be restored. Block so the state gets attention.
                    unrestored.push(part);
                }
            }
            // The staged copy of this generation is superseded either way:
            // the database rolls back to the old generation, so a leftover
            // new copy must not be recoverable as "complete". A removal that
            // fails is reported, not swallowed: the survivor is debris the
            // next recovery has to account for (audit F18).
            for part in GENERATION_PARTS {
                if let Err(exc) = try_remove(&publish_new.join(part)) {
                    tracing::warn!(
                        "could not remove the superseded staged {part}: {exc}; it stays \
                         on disk for the next recovery"
                    );
                }
            }
            if unrestored.is_empty() {
                remove_any(&publish_old);
                remove_any(&publish_new);
                remove_any(&pending);
            } else {
                // The retained copies and the marker are the only way a
                // component can come back: keep them, and block every
                // later commit until a restart resolves the state.
                self.publish_blocked.store(true, Ordering::SeqCst);
                return Err(BuildError::msg(format!(
                    "committing the book tree failed: {exc} (rollback could not restore \
                     {}; publication is blocked until the backend restarts and the \
                     recovery succeeds)",
                    unrestored.join(", ")
                )));
            }
            // A commit failure must surface as a BuildError (the caller rolls
            // the DB change back), not as a raw 500.
            return Err(BuildError::msg(format!(
                "committing the book tree failed: {exc}"
            )));
        }
        tracing::info!("book tree committed from {}", work.display());
        Ok(())
    }

    /// Move an unattributable `.publish.old` into the quarantine area.
    ///
    /// The target is unique per backup (`publish-old-<utc stamp>` with a
    /// counter on collision) and lives outside the `.publish.*` namespace
    /// every commit clears, so the quarantined generation survives as many
    /// later publications as it likes until an operator inspects it. The
    /// move is a rename within the static directory, so it stays on the
    /// destination filesystem.
    fn quarantine_unmarked_backup(&self) -> io::Result<PathBuf> {
        let static_dir = self.static_dir();
        let quarantine_root = static_dir.join(QUARANTINE);
        // Colons would be legal but hostile in a shell; the stamp keeps
        // the ISO-8601 shape otherwise.
        let stamp = paperflow_core::timeutil::utc_now_iso().replace(':', "-");
        let mut suffix = 0;
        let target = loop {
            let name = if suffix == 0 {
                format!("publish-old-{stamp}")
            } else {
                format!("publish-old-{stamp}-{suffix}")
            };
            let candidate = quarantine_root.join(name);
            if fs::symlink_metadata(&candidate).is_err() {
                break candidate;
            }
            suffix += 1;
        };
        fs::create_dir_all(&quarantine_root)?;
        fs::rename(static_dir.join(PUBLISH_OLD), &target)?;
        Ok(target)
    }

    /// Complete or discard a publication the previous process left
    /// half-done.
    ///
    /// The marker proves `.publish.new` holds a complete generation, so an
    /// interrupted swap is *finished*: each component whose new copy is
    /// still staged is swapped into place, and a component that went missing
    /// entirely is restored from the retained previous generation rather
    /// than left absent. A marker-less `.publish.new` is a partial copy
    /// whose swap never began and is discarded; the live tree is untouched
    /// either way. A `.book.old` from a version before this protocol is
    /// cleaned up so upgraded volumes converge on the new layout.
    ///
    /// A recovery that cannot complete — a failed rename, or a component
    /// still missing afterwards — removes nothing else: the marker and all
    /// retained copies survive for the next restart to resolve, and
    /// publication is blocked until then. A `.publish.old` without a marker
    /// has no provenance and is quarantined (with a warning) rather than
    /// silently discarded or left where a later commit would clean it away.
    ///
    /// `rolling_back` is the journal's rollback intent (see
    /// [`BookCoordinator::new_with_journal`]): with it, a retained marker
    /// retracts the files to the previous generation instead of finishing
    /// the swap — a publication whose database changes are being rolled
    /// back can never become the live one.
    fn recover_publication(&self, rolling_back: bool) {
        let static_dir = self.static_dir();
        let publish_new = static_dir.join(PUBLISH_NEW);
        let publish_old = static_dir.join(PUBLISH_OLD);
        let pending = static_dir.join(PUBLISH_PENDING);

        // Recorded before anything is removed: the database-side
        // reconciliation decides between resolving and reverting a journaled
        // publication from this evidence.
        self.recovery_saw_marker
            .store(pending.exists(), Ordering::SeqCst);

        remove_any(&static_dir.join(LEGACY_OLD_BOOK));

        if !pending.exists() {
            // No marker means no rename of a live component began, so the
            // live tree is whole and nothing here is needed to repair it.
            if publish_new.exists() {
                // An incomplete copy: discard it. If the directory cannot
                // even be removed, the next commit's startup cleanup retries
                // and no retained copy is at stake.
                if let Err(exc) = fs::remove_dir_all(&publish_new) {
                    tracing::warn!("could not discard the incomplete publication: {exc}");
                }
            }
            if publish_old.exists() {
                // An unattributable backup: no rename can be credited to
                // it, so it is not generation state — but it may hold the
                // only copy of something an operator needs. Quarantine it
                // somewhere the commit's `.publish.*` cleanup never
                // reaches, so it outlives every later publication.
                match self.quarantine_unmarked_backup() {
                    Ok(target) => tracing::warn!(
                        ".publish.old was retained although no publication \
                         marker exists; quarantined to {} — inspect it, then \
                         delete it manually",
                        target.display()
                    ),
                    Err(exc) => {
                        // It stays in place, and the block keeps commits
                        // from deleting it as debris.
                        return self.block_publication(&format!(
                            "publication recovery could not quarantine the \
                             unmarked {PUBLISH_OLD}: {exc}"
                        ));
                    }
                }
            }
            return;
        }

        if rolling_back {
            // The journal records that the operation is rolling its database
            // changes back, so the *previous* generation is authoritative.
            // The marker here means the swap began — or even finished —
            // before the failure that triggered the rollback: retract it.
            // Put every retained component back in place and discard the
            // rejected generation's staged copy; never finish a swap whose
            // publication is being taken back.
            //
            // Validate first, act second: a partial retraction is exactly
            // the torn state this path exists to prevent, so any component
            // that cannot be restored blocks before a single rename runs.
            for part in GENERATION_PARTS {
                let restorable = publish_old.join(part).exists() || static_dir.join(part).exists();
                if !restorable {
                    // Neither retired nor live: nothing can restore it.
                    return self.block_publication(&format!(
                        "publication recovery found {part} missing with no retained \
                         copy to restore it for the retracted publication"
                    ));
                }
            }
            for part in GENERATION_PARTS {
                let live = static_dir.join(part);
                let old_part = publish_old.join(part);
                if old_part.exists() {
                    // Retired: whatever is live now (the new copy, or
                    // nothing) gives way to the retained previous
                    // generation. A removal that fails surfaces as the
                    // rename failing on a non-empty directory.
                    if live.exists() {
                        remove_any(&live);
                    }
                    if let Err(exc) = fs::rename(&old_part, &live) {
                        return self.block_publication(&format!(
                            "publication recovery could not restore {part} for the \
                             retracted publication: {exc}"
                        ));
                    }
                }
                // Never retired and still in place: already the previous
                // generation.
            }
            // Every component is verified in place by the loops above, so
            // the rejected generation may go. If a removal fails, the
            // marker-less leftover is discarded by the next startup (the
            // live tree is already correct either way).
            remove_any(&publish_old);
            remove_any(&publish_new);
            remove_any(&pending);
            return;
        }

        // The marker is present: a complete generation with a swap that may
        // be half-done. Finish it — but stop at the first failure and keep
        // every copy, so a failed restore can never destroy the retained
        // generation.
        for part in GENERATION_PARTS {
            let live = static_dir.join(part);
            let new_part = publish_new.join(part);
            let old_part = publish_old.join(part);
            if new_part.exists() {
                if live.exists() {
                    // A non-empty `.publish.old/<part>` here can only be
                    // debris of an older generation: this swap has not
                    // retired the component yet (its live copy is still in
                    // place and its new copy still staged). Clearing it keeps
                    // the rename from failing on ENOTEMPTY.
                    remove_any(&old_part);
                    if let Err(exc) =
                        fs::create_dir_all(&publish_old).and_then(|_| fs::rename(&live, &old_part))
                    {
                        return self.block_publication(&format!(
                            "publication recovery could not retire {part}: {exc}"
                        ));
                    }
                }
                if let Err(exc) = fs::rename(&new_part, &live) {
                    return self.block_publication(&format!(
                        "publication recovery could not publish {part}: {exc}"
                    ));
                }
            } else if !live.exists() && old_part.exists() {
                // Defensive: the component went missing mid-swap with no new
                // copy staged. Serve the retained previous generation rather
                // than nothing.
                if let Err(exc) = fs::rename(&old_part, &live) {
                    return self.block_publication(&format!(
                        "publication recovery could not restore {part}: {exc}"
                    ));
                }
            }
        }
        // Verify before removing the backup: the swap is only confirmed
        // once every component is actually in place.
        for part in GENERATION_PARTS {
            if !static_dir.join(part).exists() {
                return self.block_publication(&format!(
                    "publication recovery left {part} missing after completing the swap"
                ));
            }
        }
        remove_any(&publish_old);
        remove_any(&publish_new);
        remove_any(&pending);
    }

    /// Record a failed recovery: keep all publication state on disk and
    /// refuse every later commit until a restart retries the recovery.
    pub fn block_publication(&self, reason: &str) {
        tracing::error!(
            "{reason}; the unresolved state is kept on disk and publication is \
             blocked until the backend restarts and the recovery succeeds"
        );
        self.publish_blocked.store(true, Ordering::SeqCst);
    }
}

/// Remove a path whether it is a directory, a file or absent. The
/// publication machinery tolerates sabotage (a file where a directory
/// belongs) by removing whatever is there instead of failing on a type
/// mismatch.
fn remove_any(path: &Path) {
    let _ = try_remove(path);
}

/// [`remove_any`] with the failure surfaced, for the places that must
/// report a component they could not remove (audit F18) instead of
/// swallowing it.
fn try_remove(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(exc) if exc.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(exc) => Err(exc),
    }
}

/// Recursive directory copy (like `shutil.copytree(dirs_exist_ok=True)`),
/// optionally skipping top-level names (files and directories alike).
fn copy_tree_filtered(src: &Path, dst: &Path, skip_top: &[&str]) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if skip_top.contains(&name.to_string_lossy().as_ref()) {
            continue;
        }
        let target = dst.join(&name);
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    copy_tree_filtered(src, dst, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_section_between_markers() {
        let content = format!(
            "# Summary\n\n- [Intro](index.md)\n\n{PAPERS_START}\n- [Old](papers/old.md)\n{PAPERS_END}\n"
        );
        let out = replace_section(
            &content,
            PAPERS_START,
            PAPERS_END,
            "- [New](papers/new.md)",
            "Papers",
        );
        assert!(out.contains("- [New](papers/new.md)"));
        assert!(!out.contains("papers/old.md"));
        assert!(out.starts_with("# Summary\n\n- [Intro](index.md)\n"));
    }

    #[test]
    fn replace_section_appends_when_markers_missing() {
        let out = replace_section(
            "# Summary\n",
            PAPERS_START,
            PAPERS_END,
            "- [A](a.md)",
            "Papers",
        );
        assert_eq!(
            out,
            format!("# Summary\n\n# Papers\n\n{PAPERS_START}\n- [A](a.md)\n{PAPERS_END}\n")
        );
    }

    #[test]
    fn replace_section_empty_body_never_appends() {
        let out = replace_section("# Summary\n", PAPERS_START, PAPERS_END, "", "Papers");
        assert_eq!(out, "# Summary\n");
    }

    #[test]
    fn update_summary_md_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SUMMARY.md");
        update_summary_md(
            &path,
            &[("Paper A".to_string(), "papers/a.md".to_string())],
            &[("Doc D".to_string(), "documents/d.md".to_string())],
            &[("Site B".to_string(), "web/b.md".to_string())],
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# Summary\n"));
        assert!(text.contains(&format!(
            "{PAPERS_START}\n- [Paper A](papers/a.md)\n{PAPERS_END}"
        )));
        assert!(text.contains(&format!(
            "{DOCUMENTS_START}\n- [Doc D](documents/d.md)\n{DOCUMENTS_END}"
        )));
        assert!(text.contains(&format!("{WEB_START}\n- [Site B](web/b.md)\n{WEB_END}")));
        // Sections appear in the managed order: Papers, Documents, Web.
        let papers_at = text.find(PAPERS_START).unwrap();
        let documents_at = text.find(DOCUMENTS_START).unwrap();
        let web_at = text.find(WEB_START).unwrap();
        assert!(papers_at < documents_at && documents_at < web_at);
        // A second run replaces in place (markers now exist).
        update_summary_md(&path, &[], &[], &[]).unwrap();
        let text2 = fs::read_to_string(&path).unwrap();
        assert!(!text2.contains("papers/a.md"));
        assert!(text2.contains(PAPERS_START));
    }
}
