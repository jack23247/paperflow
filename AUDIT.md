# Paperflow repository audit

**Verdict: Good architectural foundations, but I would fix the data-integrity issues before trusting it with an irreplaceable library.**

Reviewed [jack23247/paperflow](https://github.com/jack23247/paperflow/tree/main) at commit [`a7dc9fc`](https://github.com/jack23247/paperflow/commit/a7dc9fc4638243f721b4938188dc777c945a1987).

This was a static source review focused on ingestion, persistence, background processing, deployment configuration and relevant tests. Git access failed due to a certificate error, so I inspected the source through GitHub. I couldn't run the test suite or dependency scanners.

> **Update (2026-12-18).** F03, F04, F06 and F08 have been fixed and were removed from this document; their IDs are retired, not reused. F07 is partially addressed (startup warnings only). What remains: F01, F02, F05 and the residual half of F07.

## 1. Findings

| ID | Severity | Finding |
|---|---|---|
| F01 | 🔴 High | Non-atomic filesystem publication can destroy existing content |
| F02 | 🔴 High | Replacement permanently deletes the original before validating its successor |
| F05 | 🟠 Medium | Cross-filesystem publication can expose incomplete output |
| F07 | 🟠 Medium | Default deployment permits unauthenticated management (partially addressed) |

### F01 — Filesystem publication is not atomic

[site_coord.rs, lines 205–252](https://github.com/jack23247/paperflow/blob/a7dc9fc/crates/api/src/site_coord.rs#L205-L252)

`SiteCoordinator::commit()` performs these operations in sequence.

1. Removes the existing live Markdown sources.
2. Copies the staged sources into the live directory.
3. Renames the existing book to `.book.old`.
4. Moves the newly generated book into place.
5. Removes the backup.

A disk-full condition, permissions error or process termination during this sequence can leave the library partially deleted.

The database rollback performed by the caller cannot restore the removed Markdown files. This is especially serious because Paperflow deliberately discards original PDFs.

**Recommended fix**

- Build complete, immutable generations on the destination filesystem.
- Atomically switch a `current` reference to the completed generation.
- Retain the previous generation until successful publication is confirmed.
- Implement startup recovery for interrupted commits.

### F02 — Replacement can cause permanent data loss

[Paper replacement](https://github.com/jack23247/paperflow/blob/a7dc9fc/crates/api/src/orchestrator.rs#L643-L659) · [Web replacement](https://github.com/jack23247/paperflow/blob/a7dc9fc/crates/api/src/orchestrator.rs#L815-L825) · [Document replacement](https://github.com/jack23247/paperflow/blob/a7dc9fc/crates/api/src/orchestrator.rs#L1033-L1044)

All three replacement implementations follow the same destructive pattern.

```rust
self.delete_paper(existing_slug)?;
self.process_paper(pdf_bytes)
```

For example, refreshing a previously archived article when its original website is unavailable deletes the archived copy before discovering that the fetch failed.

The behavior is documented and intentional, but it conflicts with the broader requirement that failed conversions and fetches preserve existing content.

**Recommended fix:** Process the replacement first, validate it, and publish both the removal and insertion in a single coordinated operation.

### F05 — Cross-filesystem fallback exposes partial builds

[site_coord.rs, lines 282–294](https://github.com/jack23247/paperflow/blob/a7dc9fc/crates/api/src/site_coord.rs#L282-L294)

When a rename fails with `EXDEV`, `move_dir()` falls back to copying the generated book directly into its serving directory.

Paperflow uses separate data and static storage mounts, making this path particularly relevant to deployment.

During copying, nginx can encounter incomplete output. A failed copy can leave that incomplete output in place.

**Recommended fix:** Copy into a temporary sibling directory on the destination filesystem, validate it, and only then switch publication.

### F07 — Management is open by default

[Access control documentation](https://github.com/jack23247/paperflow/tree/main#access-control) · [Configuration](https://github.com/jack23247/paperflow/tree/main#configuration)

The documented defaults leave management credentials empty. The Telegram bot also permits all users when its allowlist is empty.

This may be acceptable for a trusted, isolated personal deployment. It is an unsafe default for an instance exposed beyond that boundary.

> **Partially addressed.** Both processes now emit a prominent startup warning when management is unauthenticated or the Telegram allowlist is empty. The default remains open by design; the opt-in hardening below is still outstanding.

**Recommended fix**

- Require explicit opt-in for unauthenticated management. *(deferred — breaking change for existing deployments)*
- Emit a prominent startup warning when authentication is disabled. *(done)*
- Require an explicit Telegram allowlist or an explicit public-access setting. *(warning only; enforcement deferred)*
- Document HTTPS deployment and the intended trust boundary. *(partially documented in the access-control section)*

## 2. What the repository does well

| Area | Assessment |
|---|---|
| Architecture | Clear separation between API, shared core, bot, converter and reader |
| Technology choices | Rust, SQLite and static HTML are appropriate for the intended workload |
| Reader design | Strong focus on constrained devices and zero-JavaScript compatibility |
| AI integration | Optional processing, graceful degradation and disclosure of modified content |
| Deduplication | Combining content digests with DOI and URL identity is sensible |
| Testing | Substantial integration coverage of ordinary failures and rollback behavior |
| Documentation | Detailed requirements and operational instructions |
| Deployment | Internal converter and read-only reader are sound design choices |

The project has a coherent purpose. I would retain its architecture and avoid a wholesale rewrite.

## 3. Testing gaps

The repository already has meaningful tests in [orchestrator.rs](https://github.com/jack23247/paperflow/blob/main/crates/api/tests/orchestrator.rs), [api_contract.rs](https://github.com/jack23247/paperflow/blob/main/crates/api/tests/api_contract.rs) and [site_coord.rs](https://github.com/jack23247/paperflow/blob/main/crates/api/tests/site_coord.rs).

The most valuable additions would be failure-injection tests at persistence boundaries.

| Test case | Expected invariant |
|---|---|
| Disk fills during source publication | Previous library remains intact |
| Process terminates during book swap | Restart restores a complete generation |
| Replacement conversion fails | Original item remains available |
| Article refresh times out | Archived article survives |
| Publication crosses filesystem boundaries | Reader never serves partial output |

(The staging-retry, worker-claim-race and queue-capacity cases from the
original list are covered by the fixes to F03, F04 and F06 and have
regression tests in the repository.)

## 4. Recommended remediation order

| Priority | Work | Effort |
|---|---|---|
| P0 | Make replacements transactional | Medium |
| P0 | Implement crash-safe filesystem publication | Large |
| P1 | Add failure-injection integration tests | Medium |
| P1 | Harden deployment defaults (residual half of F07) | Small |
| P2 | Add database/filesystem reconciliation | Medium |

## 5. Overall assessment

| Category | Rating |
|---|---|
| Architecture | Good |
| Code organization | Good |
| Maintainability | Good |
| Test design | Good, with important failure-path gaps |
| Data integrity | Needs substantial improvement |
| Deployment defaults | Needs hardening |
| Production readiness | Limited |

**The biggest issue is the consistency boundary between SQLite, Markdown sources and the generated book.** Paperflow maintains three representations of the library, but its rollback mechanisms do not reliably coordinate all three.

I would prioritize fixing that boundary before adding more ingestion formats or AI features.

This review did not include runtime verification, a dependency vulnerability scan, or a comprehensive security assessment of the web fetcher, document parser and HTML renderer. No repository files were modified.
