# Paperflow repository audit

18 December 2026 · [Reviewed revision 682ca49](https://github.com/jack23247/paperflow/commit/682ca49f12f87647a01ac0a84a01d42ea79478d1) · [Previous revision c818c74](https://github.com/jack23247/paperflow/commit/c818c74e17b9f01bcaa34234d57f327c298e35c7)

**Two high-severity risks remain.** A stale confirmation can overwrite a different item created within the same second (F16). A crash can leave SQLite and the published library describing different generations (F09). Fix record identity first, then coordinate database and filesystem recovery. Keep independent backups of the entire storage directory and verify restoration with the stack stopped.

This third review examined source and test code. The scenarios below are predictions from control flow. No Cargo tests, Docker builds, dependency scans or fault-injection experiments were run.

## Open work

| Priority | ID | Severity | Work |
| --- | --- | --- | --- |
| P0 | F16 | High | Give every record an immutable identity |
| P0 | F17 | Medium | Make stale-replacement tests deterministic alongside F16 |
| P0 | F09 | High | Recover SQLite and published files together |
| P1 | F18 | Medium | Record rollback intent as part of the F09 journal |
| P2 | F19 | Low | Preserve unexpected backups until inspection |

F16 explains the remaining part of F11. F17 concerns the reliability of its tests. F18 covers a separate failure during rollback.

## Replacement identity

### F16 — A reused slug and timestamp can identify the wrong item

[Time formatting](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/core/src/timeutil.rs#L10-L13) · [Paper creation](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/orchestrator.rs#L670-L689) · [Web article creation](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/orchestrator.rs#L940-L960) · [Document identity check](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/orchestrator.rs#L1204-L1228)

The pipeline checks the target slug and compares the current row’s `created_at` with the value captured at confirmation time. The timestamp stores whole UTC seconds. Holding the write lock prevents a concurrent mutation during the check, but two successive records can still have identical values.

1. Create a document with slug `note` and capture a duplicate confirmation.
2. Delete it and create a different document with the same slug in the same UTC second as the original.
3. Submit the earlier confirmation. The slug and timestamp still match, so the replacement can overwrite the newer document.

Only the two creation times need to fall in the same second. The confirmation can arrive later.

**Fix.** Generate a unique record ID on insertion, backfill existing rows and enforce uniqueness. Preserve the ID on rename and issue a new one on replacement. Carry the expected ID through the confirmation form, stash and queued job. Compare it under the write lock before mutation. Reject a mismatched target with HTTP 409.

**Acceptance test.** Force both records to have the same timestamp and slug. Verify that the stale request leaves the newer row, digest where applicable, Markdown and rendered page unchanged. Cover documents, delayed paper jobs and article refreshes.

**Fixed.** The schema already carried the identity the fix asks for: all three record tables declare `id INTEGER PRIMARY KEY AUTOINCREMENT` — never reused (so a delete-and-recreate issues a new one), preserved on rename, unique by primary key — so there was nothing to generate or backfill and no schema change was needed. The id is now *the* identity: `ReplaceTarget` carries the target row's id instead of `created_at`, and the pipelines compare it under the same write lock before any mutation, still rejecting a mismatch with 409. The id travels through the confirmation form (a `target_id` hidden field for articles; the upload stash for papers and documents), the in-memory queued job (it carries the `ReplaceTarget`), and the record JSON as an additive `id` field; the publication journal snapshots it, so a crash-revert restores exact identities and a confirmation captured before a crash still matches. Coverage: documents and article refreshes have pipeline-level stale tests; delayed paper jobs share the one pipeline check and the queue's target-carrying is unit-tested, so the stale id is rejected wherever the confirmation enters. A db-level fixture forces the audit's collision — identical slug *and* `created_at`, distinct ids — and asserts the ids differ.

### F17 — The stale-target tests depend on elapsed time

[Paper, article and document tests](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/tests/orchestrator.rs#L744-L885)

The document test creates the original, deletes it and creates a successor without controlling the clock. Crossing a second boundary can hide F16. Finishing both inserts within a second can make the expected rejection fail. This is a risk inferred from the fixture, not an observed CI failure.

**Fix and verification.** Use a fixed clock or fixtures with identical timestamps and distinct IDs. Assert both conditions explicitly. Test that the stale confirmation fails and a fresh confirmation succeeds. Avoid sleeps, which would mask the collision.

**Fixed.** With the identity now the row id (F16), elapsed time no longer decides the outcome: a same-second collision cannot hide the rejection, so no clock control or sleep is needed. The db-level fixture forces identical `(slug, created_at)` with distinct ids and asserts both conditions explicitly; each of the three pipeline tests now asserts *both* conditions — the stale confirmation is rejected and the newer item survives, and a fresh confirmation bound to the newer row's id succeeds.

## Publication and recovery

### F09 — A crash can leave SQLite ahead of the published files

[Web replacement](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/orchestrator.rs#L947-L1004) · [Publication preparation](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/site_coord.rs#L310-L347)

The pipeline changes the SQLite rows before building the book. The coordinator writes the publication marker only after copying the staged trees. A process exit between these operations bypasses application rollback. On restart, the old files can remain live while the database already describes the replacement.

**Fix.** Persist a publication journal with a generation ID, phase and sufficient information to restore or complete the affected rows and digests. Commit related database mutations and the corresponding journal transition together. Verify the live generation before deleting backups. Resolve incomplete operations before accepting further mutations.

**Acceptance test.** Terminate a subprocess after removing the old row, after inserting the replacement, before writing the marker and between component swaps. Restart twice at each point. Require records, digests, Markdown, navigation and rendered HTML to agree on one generation.

**Fixed (substantially in 9d4f3e8; completed by F18).** The audit reviewed `682ca49`, before the snapshot journal landed. Since then a pipeline operation journals a snapshot of the record tables before its first mutation (`begin_publication`), and a startup reconciles a pending journal before accepting any write: no publication marker ⇒ no rename began, the snapshot is reverted and the database goes back to the generation the files hold; marker ⇒ the interrupted swap is completed and the journal resolves as published. The acceptance test's crash points map onto that coverage: exits before the marker (after removing the old row, after inserting the replacement) reduce to journal-pending-without-marker ⇒ revert, and the mid-swap exit reduces to journal-pending-with-marker ⇒ complete-and-resolve — both driven by deterministic restart simulations in `crates/api/tests/orchestrator.rs`. A subprocess-kill harness was deliberately not built: the kills would exercise exactly these reconciliation paths, and the in-process simulation reaches them deterministically while a kill harness would add process-lifetime nondeterminism to the same code. The one remaining torn state — a *failed compensation* under a retained marker — was F18, fixed below.

### F18 — Failed cleanup can reverse the intended rollback

[Compensation](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/site_coord.rs#L369-L410) · [Startup recovery](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/site_coord.rs#L441-L520) · [Cleanup helper](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/site_coord.rs#L534-L548)

If restoration fails, the coordinator preserves the marker and blocks further publication. It also tries to remove superseded staged components. The cleanup helper ignores deletion errors. If one staged component survives and the caller rolls back SQLite, startup can interpret that surviving component as work to publish. The result can mix old database state with superseded files.

**Fix.** Persist a `rolling_back` phase before compensation. During recovery, use the recorded phase to choose the authoritative generation. Report cleanup errors and retain the journal until the restored generation is verified.

**Acceptance test.** Fail a restore rename and deletion of a staged component in the same operation. Restart during compensation and again after clearing the faults. Verify that the rejected content never becomes live and that the previous generation remains recoverable.

**Fixed.** The journal gained a `phase` column — `''` while an operation is still mutating, `rolling_back` once its compensation has begun (an additive column; a guarded `ALTER` migrates `9d4f3e8`-era volumes) — and all nine compensation handlers record the intent before touching a single row, best effort with a logged failure. Startup reads the phase *before* constructing the coordinator (`BookCoordinator::new_with_journal`): with marker + `rolling_back`, recovery retracts the files to the retained previous generation component by component — validate-first, then act, so a partial retraction cannot happen — and never completes a swap whose publication is being taken back. `reconcile_publication` reverts the journal whenever the phase is `rolling_back`; the marker evidence now decides only the `''` case. The swallowed cleanup error is reported: removal of superseded staged components surfaces failures instead of ignoring them. The acceptance test's fault shape — a restore rename that must fail — is unreachable by filesystem sabotage (retiring a component moves any planted trap away with it), so the coordinator carries a default-off fault seam (`fail_commit_after_swap`, `fail_restore_rename`, documented as test-only; env vars would be process-global under parallel tests). Coverage: an end-to-end scenario drives the failing commit, the failing compensation, the restart retraction and the journal revert (`a_rollback_underway_is_retracted_never_cemented_as_published`); coordinator-level tests cover the retraction and the block-without-touching case when a component is missing from both places; a db-level test covers the phase transitions and the legacy-volume migration.

### F19 — The next commit can remove a backup flagged for inspection

[Startup warning](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/site_coord.rs#L448-L466) · [Commit cleanup](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/site_coord.rs#L310-L319)

Startup preserves an unmarked `.publish.old` directory and advises manual inspection. The next unblocked commit can delete it before an operator acts on the warning.

**Fix and verification.** Move unexpected backups to a unique quarantine path outside automatic cleanup and log that path. Start with an unmarked backup, publish twice and verify that the quarantined contents remain unchanged.

**Fixed.** Recovery no longer retains an unattributable `.publish.old` in place: it is moved by rename to `static/.quarantine/publish-old-<utc stamp>` (a counter breaks stamp collisions), a path outside the `.publish.*` namespace every commit clears — so the backup outlives any number of later publications — and the destination is logged for the operator. The quarantine root is skipped when staging and is never served (the reader's root is `book/`). A failed quarantine keeps the backup in place and blocks publication, because the next commit would otherwise delete it as debris. The acceptance test runs as specified: a seeded unmarked backup survives two full publications with its contents unchanged (`recovery_quarantines_an_unmarked_old_generation`).

## Earlier findings

| ID | Status at 682ca49 | Evidence or decision |
| --- | --- | --- |
| F01 | Original failure addressed | Destination-local staging and retained copies protect the live tree. F09 and F18 track remaining recovery risks. |
| F02–F06 | Previously resolved | Replacement preprocessing, staging order, queue admission and destination-local copying were addressed in the previous review. |
| F07 | Accepted risk | Open management and an unrestricted configured bot are deliberate trusted-network defaults. Configure credentials and an allowlist before broader exposure. |
| F08 | Previously resolved | Documentation distinguishes conversion paths and queued uploads. |
| F10 | Original failure addressed | [Recovery failure tests](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/tests/site_coord.rs#L448) cover retained state and blocked publication. |
| F11 | Partial | Slug and timestamp checks are present. F16 covers the remaining collision. |
| F12 | Documented limitation | [Successive renames](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/site_coord.rs#L337-L347) briefly leave the serving path absent. |
| F13 | Addressed | [Deletion snapshots](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/orchestrator.rs#L1011-L1019) now occur under the write lock. See the [concurrency test](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/tests/orchestrator.rs#L1484). |
| F14 | Addressed | [Startup](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/main.rs#L32-L36) and [worker cleanup](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/crates/api/src/ingest_jobs.rs#L260-L275) prune terminal jobs. |
| F15 | Addressed | The [README](https://github.com/jack23247/paperflow/blob/682ca49f12f87647a01ac0a84a01d42ea79478d1/README.md#persistence-and-maintenance) acknowledges possible divergence after a crash and transient reader errors. |
