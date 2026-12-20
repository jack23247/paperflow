# AGENTS.md — Paperflow

## Workflow

- Consult `README.md` for project requirements, architecture and conventions. Treat source code as the reference for current behavior.
- Inspect relevant code, configuration, tests and Git status before making changes.
- Work autonomously. Prefer focused changes, existing conventions and minimal dependencies.
- Ask for clarification only when ambiguity materially affects requirements, architecture, security or data integrity.
- Preserve existing functionality and unrelated user changes.
- Use available tools and non-interactive commands where practical.

## Architectural constraints

- Preserve boundaries between `crates/api`, `crates/core`, `crates/bot`, `reader/` and `converter/`.
- The bot and reader communicate with the backend exclusively through HTTP interfaces.
- The SQLite schema is frozen; existing `storage/data` volumes must remain compatible.
- Keep the management page zero-JS and preserve its form submission and redirect behavior.
- The converter is the only Python service: internal, stateless, isolated and accessed exclusively over HTTP.
- Keep site generation independent of the bot and management page.
- Preserve API contracts. Document significant architectural changes in `README.md`.

## Comments and documentation

- Comment only when necessary. Never restate obvious code.
- Prefer one-line comments. Avoid multi-paragraph explanations.
- Keep module and function summaries brief and easy to scan.
- Clarify non-obvious behavior, assumptions, units, and data values.
- Exclude development history, design debates, and provenance from comments and documentation.
- You can assume the developers have ADHD.

## Rust and dependencies

- Preserve the existing Rust edition, toolchain and workspace conventions.
- Use `cargo add` for new dependencies; prefer workspace dependencies when shared.
- Let Cargo maintain `Cargo.lock`; avoid unrelated dependency upgrades.
- Use `thiserror` for library errors and reserve `Box<dyn Error>` for `main`.
- Propagate recoverable errors with `?` and context instead of `unwrap()` or `expect()`.
- Validate external input and document public items.

## Verification

Run checks proportional to the changes:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace
```

Run `cargo audit` when dependencies change.

Verify affected API contracts, dependent components, startup, container builds and site generation as appropriate.

Respect pre-commit hooks. Do not weaken tests or suppress warnings to pass checks. Distinguish existing failures from regressions and report blocked checks.

## Git

- Commit verified functional milestones using atomic Conventional Commits.
- Stage only task-related changes and inspect the staged diff.
- Preserve user changes, existing branches and history.
- Never amend, force-push or rewrite history without explicit authorization.
- Never rely on stored Git identities or modify persistent Git identity configuration.
- Always supply author and committer identities explicitly through command-line parameters.
- Agent identity: `agent@<fqdn>`, resolved at execution time using `hostname -f`.
- User identity: jack23247@pm.me. Use only when explicitly requested.

Default agent commit:

```bash
git -c user.name="agent" \
    -c user.email="agent@$(hostname -f)" \
    commit -m "type(scope): description"
```
## Security

- Never commit or expose secrets, populated environment files or build artifacts.
- Maintain `.env.example` when configuration changes.
- Preserve authentication, authorization, validation and service isolation.
- Never delete persistent data or volumes, or perform destructive operations outside the repository, without explicit authorization.

## Completion

Review the final diff and update `README.md` and configuration examples where necessary.

Report changes, verification results, commits and outstanding limitations concisely. Never claim that failed or unexecuted checks passed.
