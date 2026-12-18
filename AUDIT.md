# Paperflow repository audit

Reviewed 18 December 2026 at [c818c74](https://github.com/jack23247/paperflow/commit/c818c74e17b9f01bcaa34234d57f327c298e35c7). The [first review](https://github.com/jack23247/paperflow/commit/a7dc9fc4638243f721b4938188dc777c945a1987) provides the baseline.

**F10 is fixed** (recovery failures now retain all copies and block publication until a restart resolves them). **F09 remains the top priority**: a process exit before the publication marker can leave SQLite ahead of the published files. Keep independent backups of the entire storage directory and verify restoration with the stack stopped.

This was a static review of ingestion, publication, queue handling, deployment defaults and relevant tests. The failure scenarios below follow from the code. They were not reproduced at runtime. The review did not run Cargo, dependency scans, Docker builds or fault injection.

## Previous findings

Six original failure modes appear resolved in the reviewed source. F01 and F07 remain partially addressed. F09, F10 and F12 describe the remaining publication risks under F01.

| ID | Status | Evidence |
| --- | --- | --- |
| F01 | Fixed | Publication retains the old generation; restart recovery finishes interrupted swaps and, on any recovery failure, retains all copies and blocks publication until a restart resolves the state (F10). |
| F02 | Fixed for ordinary failures | [Replacement tests](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/tests/orchestrator.rs#L601-L730) cover extraction, fetch and conversion failures before the old item is removed. See F09 and F11 for distinct risks. |
| F03 | Fixed | [All three pipelines](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/tests/orchestrator.rs#L513-L575) stage before changing records or digests. |
| F04 | Fixed | [Workers claim only queued jobs](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/core/src/db.rs#L507-L562). The API stores bytes while the job is preparing. |
| F05 | Fixed | [Publication](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/src/site_coord.rs#L272-L301) copies to a hidden directory on the destination filesystem before renaming. |
| F06 | Fixed | [Rejected uploads](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/src/api.rs#L1110-L1144) enter a terminal failure state and cannot be claimed. History retention is tracked in F14. |
| F07 | Won't fix | The reader and bot warn about open access; open-by-default is a deliberate trusted-network trade-off, documented in the README. |
| F08 | Fixed | The README distinguishes Rust PDF extraction from converter capabilities and queued browser uploads from synchronous requests. |

## High severity

### F10 — Failed recovery can discard the retained generation

[Commit rollback](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/src/site_coord.rs#L310-L330) ignores the result of restoring an old component. [Startup recovery](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/src/site_coord.rs#L348-L400) logs rename errors and continues. Both paths subsequently remove recovery directories and the marker. If a rename fails but cleanup succeeds, the only usable copy of a component can disappear.

**Fix first.** Propagate recovery errors, preserve the marker and all remaining copies, and block further publication until recovery succeeds. Verify that both live components belong to the intended generation before removing backups.

**Regression test.** Force the restore rename to fail after moving the live source aside. Assert that the backup and marker survive, a new mutation cannot clear them, and a second restart after the fault clears restores a complete generation. Repeat for the book and for in-process rollback.

**Fixed.** Startup recovery and commit compensation now stop at the first failure, keep the marker and every retained copy, and set a `publication_blocked` flag that refuses all later commits until a restart retries the recovery. Both live components are verified in place before backups are removed, compensation restores only the components the commit actually retired, and retirement clears older debris instead of failing on it. `failed_recovery_retains_the_state_and_blocks_until_restart` covers the sabotage-then-restart cycle. The in-process compensation path shares the same `block_publication` logic but has no deterministic filesystem-fault injection point short of a test seam; it is covered by the startup-recovery test and code review.

### F09 — SQLite changes can survive an interrupted publication

The [web replacement path](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/src/orchestrator.rs#L904-L935) deletes the old row and inserts the new one before the build. The [publication marker](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/src/site_coord.rs#L272-L301) appears only after both trees have been copied. Termination in between skips application rollback. SQLite can describe a new article while the reader still serves the old one. [Startup checks](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/src/orchestrator.rs#L414-L440) inspect the book and fingerprints without reconciling records, digests and source files.

**Fix.** Persist a generation ID and recovery intent before changing live state. Group related SQLite mutations in a transaction. Record enough information to finish or reverse interrupted publication on restart. Make recovery safe to repeat and complete it before accepting writes.

**Regression test.** Stop a subprocess after deleting the old row, after inserting the replacement, before marking publication and between component swaps. Restart twice at each point. Assert that records, digests, Markdown, navigation and HTML agree on one complete generation.

**Fixed.** Every mutating operation journals a snapshot of the record tables (`publication_journal`, additive, single row) before its first mutation; the commit resolves the journal *inside* its critical section (after the swap is verified, before the marker goes), so "journal pending, marker absent, files new" — the state that would make reconciliation revert a completed publication — cannot exist. Startup reconciliation (`reconcile_publication`, run in `create_app` before any write is accepted) decides from filesystem evidence: marker present ⇒ the interrupted swap was completed, journal resolved; no marker ⇒ no rename began, the snapshot is restored in one transaction, putting the database back where the files are. A blocked recovery (F10 state) leaves the journal untouched, and a failing reconciliation blocks publication. The audit's "group mutations in a transaction" is subsumed rather than taken literally: a torn database is never served (reconciliation precedes every write) and both settle paths are single transactions. Tests: journal semantics at the database level (snapshot/revert/resolve/overwrite), the audit's crash-before-the-marker scenario for a paper replacement (restarted twice), the mid-swap case (journal resolved as published, post-mutation rows stay), the failed-publish leftover (proves operations journal), success (proves the commit resolves), and the blocked-recovery case. Two residuals, documented: the double fault "commit compensation itself failed **and** the process then crashed" keeps the journal and blocks (the operator sees it either way, and F10's retained state is the recovery path); and the snapshot is whole-table, which is trivially correct at personal-library scale.

## Medium severity

### F07 — Management and Telegram access remain open by default

The [reader](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/reader/nginx/entrypoint.sh#L28-L49) warns when credentials are missing. [Compose](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/reader/docker-compose.yml#L48) publishes the reader without a loopback restriction. The [optional bot](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/bot/src/main.rs#L33-L42) warns when the allowlist is empty. Anyone who can reach an unprotected management interface can change the library.

**Recommendation.** Require credentials or an explicit opt-in to open management. Require an allowlist or explicit public mode when enabling the bot. Document the trusted-network assumption and HTTPS setup.

**Regression test.** Check empty and partial credentials, authenticated management, public reading, and disallowed Telegram messages and button presses.

**Won't fix — accepted trade-off.** Paperflow targets a trusted network (home LAN, Tailscale, a VPN): the backend binds loopback-only in the shipped Compose topology, and both the reader and the bot already warn prominently at startup when credentials or an allowlist are missing. Enforcing credentials or an allowlist by default was declined as a scope decision — it would break the zero-configuration quick start that the project optimizes for. The documentation half of the recommendation is taken: the README's access-control section now states the trusted-network assumption explicitly and names the hardening paths (`MANAGE_USER`/`MANAGE_PASSWORD`, a Telegram allowlist, or an authenticating TLS-terminating reverse proxy).

### F11 — A stale replacement can overwrite a different item

The [stash](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/src/stash.rs#L24-L36) records a slug. The [document handler](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/src/api.rs#L1769-L1785) passes the route slug to the pipeline. The [pipeline](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/src/orchestrator.rs#L1134-L1175) permits reuse of that slug. If a user leaves a duplicate confirmation open while the original is deleted and its slug reused, confirming can replace the newer item.

**Fix.** Bind confirmations and queued replacements to a stable record ID and revision. Check the target against the stored identity under the write lock immediately before mutation. Reject stale confirmations with HTTP 409.

**Regression test.** Confirm a replacement after deleting the original and creating a different item at the same slug. Verify that the newer item and digest survive. Repeat with a delayed paper job and an article refresh.

**Fixed.** Records have no exposed stable ID (the schema is frozen), so confirmations are bound to `(slug, created_at)` — the immutable pair that names exactly one row. The stash and the queued-paper target carry it; the web replace endpoint requires a `target_created` form field (a deliberate contract tightening, documented in the README). All three pipelines verify the target under the processing lock before any mutation and answer `PipelineError::StaleReplacement` (HTTP 409); a target whose row is gone still degrades to a plain publication. The confirm handlers also reject a route slug that disagrees with the stash. Regression tests cover the audit's scenario for papers (queued worker path), documents (stash flow) and articles (HTTP level), each asserting the newer item and its digest survive.

### F12 — Readers can encounter a missing book during publication

[Two successive renames](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/src/site_coord.rs#L289-L301) move the live directory aside and install the new one. Between them the live path is absent. A reader can see a transient error even when publication succeeds.

**Fix.** Prepare immutable generations and atomically switch a single reference on the serving filesystem. Keep the prior generation until verification succeeds.

**Regression test.** Pause between the two operations while repeatedly requesting an unchanged page through nginx. Every response should contain a complete page and return HTTP 200.

**Accepted trade-off.** The rename-swap design is a deliberate choice over a switched `current` reference: the symlink layout changes the on-disk contract operators back up and requires reader nginx changes. The window is two renames per component (microseconds in practice) and is now documented in the README persistence section.

### F13 — Rollback can restore an outdated record

[Web deletion](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/src/orchestrator.rs#L949-L970) reads the article before acquiring the write lock. A rename can finish between the read and lock acquisition. If deletion then fails during the build, rollback can restore the earlier title.

**Fix.** Take rollback snapshots under the same lock as the mutation. Check equivalent paper and document paths. Keep expensive fetching and conversion outside the lock.

**Regression test.** Use a synchronization barrier to interleave a rename and a failing delete. Verify that the title from the successful rename survives in SQLite and the reader.

**Fixed.** All six snapshot readers (`delete`/`rename` × paper/web/document) now take the processing lock *before* reading the row, so a concurrent rename can no longer land between the snapshot and the mutation; expensive fetching and conversion remain outside the lock. `web_delete_failure_restores_the_title_as_of_the_lock` covers the audit's scenario deterministically (a rename followed by a build-failing delete must roll back to the renamed title), and `concurrent_rename_and_delete_never_interleave_a_stale_rollback` hammers rename and delete at one slug from multiple threads to verify serialization, deadlock-freedom and a coherent final state.

## Low severity

### F14 — Terminal ingestion jobs can accumulate

The reviewed [job lifecycle](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/core/src/db.rs#L507-L610) retains failed, abandoned and completed jobs. No pruning path was apparent in the reviewed module. Rejected submissions also create history.

**Recommendation.** Choose a configurable retention window or count limit for terminal jobs. Test that pruning preserves active jobs and recent status pages.

**Fixed.** Terminal jobs (`done`/`failed`/`abandoned`) are pruned after a configurable retention window (`INGEST_JOB_RETENTION_DAYS`, default 7 days), pruned at startup — clearing any backlog a long-stopped volume accumulated — and after every job completes, so a running instance stays bounded too. Active jobs (`preparing`/`queued`/`running`) are never candidates, and a pruned job's status page answers 404, which the existing handler already served. Tests cover the semantics at the database level (recent and active jobs survive, old terminal rows of every status go, pruning is idempotent) and at the contract level (an old job is pruned when the next job completes and its status page then 404s while the recent job's page still renders).

### F15 — The README overstates publication guarantees

The [persistence section](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/README.md#persistence-and-maintenance) describes every publish as crash-safe. F09 and F10 limit that guarantee.

**Suggested wording**

> Paperflow stages a complete generation on the destination filesystem and attempts to finish interrupted directory swaps on startup. A crash can leave database records and published files out of sync. Keep regular backups of the entire storage directory.

**Fixed.** The README persistence section now uses this wording (extended with the recovery-blocks-on-failure guarantee and the transient rename window), reviewed after the F10 recovery tests passed.

## Verification priorities

1. Preserve recovery data when restoration fails and test repeated recovery.
2. Exercise database and filesystem recovery together with process termination at each publication phase.
3. Test stale confirmations, concurrent edits and continuous reader access.
4. Verify deployment defaults and job retention against the chosen operating policy.

Existing [publication recovery tests](https://github.com/jack23247/paperflow/blob/c818c74e17b9f01bcaa34234d57f327c298e35c7/crates/api/tests/site_coord.rs#L309-L420) cover interrupted swaps and incomplete copies. The next tests should also force errors during recovery itself.
