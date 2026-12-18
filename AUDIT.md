# Paperflow repository audit

**Verdict: Good architectural foundations, but I would fix the data-integrity issues before trusting it with an irreplaceable library.**

Reviewed [jack23247/paperflow](https://github.com/jack23247/paperflow/tree/main) at commit [`a7dc9fc`](https://github.com/jack23247/paperflow/commit/a7dc9fc4638243f721b4938188dc777c945a1987).

This was a static source review focused on ingestion, persistence, background processing, deployment configuration and relevant tests. Git access failed due to a certificate error, so I inspected the source through GitHub. I couldn't run the test suite or dependency scanners.

> **Update (2026-12-18).** F01, F02, F03, F04, F05, F06 and F08 have been fixed and were removed from this document; their IDs are retired, not reused. F07 is partially addressed (startup warnings only). What remains: the residual half of F07.

## 1. Findings

| ID | Severity | Finding |
|---|---|---|
| F07 | 🟠 Medium | Default deployment permits unauthenticated management (partially addressed) |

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

The failure-injection cases from the original list are all covered now: the
staging-retry, worker-claim-race, queue-capacity and replacement-failure cases
by the fixes to F03, F04, F06 and F02, and the publication cases (disk-full or
termination during publication, cross-filesystem publication) by the
generation-based commit and its startup-recovery tests. What is still worth
adding is a broader harness for the remaining persistence boundaries.

## 4. Recommended remediation order

| Priority | Work | Effort |
|---|---|---|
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
