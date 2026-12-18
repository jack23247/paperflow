# Paperflow

Paperflow is a self-hosted knowledge hub for e-ink devices. It converts papers,
web articles, office documents and e-books into Markdown and publishes them as
a static, zero-JavaScript website optimized for Kindle and older browsers.

Content can be managed through a web interface, REST API or optional Telegram bot.
The stack runs with Docker Compose.

## Quick start

Requires Docker with the Compose plugin. From the repository root:

```bash
cp .env.example .env  # Optional: defaults work out of the box
# Start backend, converter and reader
docker compose up --build
# Alternatively, include the Telegram bot
docker compose --profile bot up --build
```

Wait for the backend and reader to become healthy. The first startup seeds
persistent storage and builds the site automatically.

| Service | URL |
|---|---|
| Reader | http://localhost:8080 |
| Management | http://localhost:8080/manage.html |
| Backend API | http://localhost:8000 |

Set `TELEGRAM_BOT_TOKEN` to enable the bot; without a token it remains idle.
The bot profile can also be enabled with `COMPOSE_PROFILES=bot` in `.env`.

## Requirements

This section defines the intended behavior of Paperflow. Implementation
discrepancies must be documented rather than silently changing requirements.

### 3. Ingestion pipelines

All pipelines publish Markdown to the source tree, update `SUMMARY.md` and
rebuild the static site in-process. The library is organized into Papers, Web
and Documents.

Every generated document passes through the same character filter
(`paperflow_core::text::strip_unicode`) before it is written, so the character
set of a page never depends on which ingestion produced it. Invisible
characters are dropped — control characters other than the newline and tab that
Markdown is written in, zero-width and bidi marks, the replacement character and
private-use glyphs, all of which PDF extraction produces from embedded fonts and
none of which an e-ink panel can draw. Typographic punctuation is folded to its
ASCII equivalent: ligatures, curly quotes, dashes, the ellipsis and the exotic
space widths a word processor leaves behind. Accented letters, non-Latin scripts
and mathematical symbols are kept, because those are content rather than litter:
a paper in Greek stays in Greek.

#### Pipeline A: Papers

- Accept PDF uploads through the API, management page or Telegram bot.
- Extract Markdown and metadata (title, authors, year, venue and DOI) from the PDF without external lookups.
- Optionally generate a comprehensive LLM summary covering key takeaways, abstract, background and conclusions. Prepend it under **Generated Summary**; publish the extracted content even if summarization fails.
- Store metadata in SQLite and reference `src/papers/<slug>.md`, with a metadata table at the beginning of the page. Do not retain the original PDF.
- Reject a re-upload of bytes that are already stored, and reject a duplicate DOI, both with HTTP 409 and a visible error in the management UI. The byte check is the digest of the uploaded PDF, so it also covers papers whose metadata carries no DOI. Papers that differ in content but carry no DOI may still receive suffixed slugs (`-2`, `-3`, …). A browser upload is queued rather than answered inline, so a duplicate DOI — which is only known once the pipeline runs — is reported on the upload's status page instead; byte-identical re-uploads are still rejected inline, because their digest is known before any work starts.

#### Pipeline B: Web articles

- Accept a URL, fetch the page and convert its article body to Markdown without crawling other pages.
- Store the URL in SQLite and publish to `src/web/<slug>.md`.
- Reject duplicate URLs with HTTP 409 and a visible UI error. Retain published content until explicitly deleted.

#### Pipeline C: Documents and e-books

- Accept `.docx`, `.pptx`, `.xlsx`, `.epub`, `.md` and `.txt` uploads.
- Convert office formats and EPUB using the converter service; store Markdown and plain text as-is.
- Persist records in SQLite and publish to `src/documents/<slug>.md`.
- Documents have no natural unique key beyond the upload itself: a re-upload of *different* bytes receives a suffixed slug, while byte-identical re-uploads are rejected with HTTP 409 (the digest of the uploaded bytes is their dedup key).
- Apply `MAX_UPLOAD_MB` to papers and documents alike. Reject failed conversions with an appropriate HTTP error; never publish partial content.

#### Pipeline D: Management

Provide a REST API and a zero-JS management page (`manage.html`) for uploading
papers and documents, ingesting URLs, and managing stored content. The book
itself serves as the library inspector. A submission that runs to completion
inside its own request receives an HTTP 303 redirect to the management page when
it succeeds. A browser uploading a paper is the exception: with the AI passes on,
publishing takes minutes, longer than the reader will wait, so the upload is
queued and answered at once with a 303 to a status page saying what is
happening. That page reloads itself until the job finishes, which needs no
JavaScript, and the management page names the switched-on passes that call the
model beside the form so the wait is expected rather than surprising. A failed submission
instead receives a small themed HTML error page carrying the reason and a link
back to the management page (and, for a duplicate, to the item that is already
stored). There is no separate administrative application or client-side progress
bar.

A queued upload's bytes are held in memory and are not durable: a restart marks
anything still open as abandoned rather than leaving its status page refreshing
for an answer that can never come. Finished jobs are history: done, failed and
abandoned records are pruned after `INGEST_JOB_RETENTION_DAYS` (default 7), at
startup and after each job completes, and a pruned job's status page then
answers 404. Jobs still queued or running are never pruned. Re-uploading bytes
that are already stored is still answered inline, before the upload is queued,
because the digest is known without doing any work.

A duplicate can be overwritten from that page. A browser will not repopulate a
file input, so the rejected upload's bytes are held in memory for half an hour
under a cap of one upload's worth, and the page posts a key back to
`/api/{papers,documents,web}/{slug}/replace`; an article re-posts its URL, which
needs no stash. A replacement ingests the new copy through the normal pipeline
and removes the stored item only when that replacement commits, so a failed
replacement leaves the library exactly as it was. The new item's own metadata
decides its address: a replacement whose title yields the same slug keeps the
item's URL, and one that does not lands on a new address with the old item
removed by the same commit. A browser replacing a **paper** takes the same
queued path as an upload, for the same reason: a replacement runs the whole
pipeline over new bytes, and the person who pressed *Replace* is no less
willing to wait for an answer than the one who filled in the form. Documents
and articles still run inside their own request.

Pressing the button twice is refused: a key works once. A replacement is also
bound to the *immutable identity* of the stored item — its row id, which is
never reused — not just its slug: a slug is reused as soon as its row is gone,
and `created_at` only distinguishes rows to the second. For uploads the
identity rides in the stash; the article replace endpoint takes it as a
`target_id` form field (the duplicate page posts it; direct API callers must
too — the record JSON exposes `id`). A confirmation whose target was deleted
and whose slug has since been taken by a different item is refused with 409
rather than overwriting the newer one; one whose target is simply gone
degrades to a plain publication.

### 4. Technical constraints

- All generated pages must be usable without JavaScript.
- Persist SQLite state, Markdown sources and generated output. Preserve compatibility with existing storage and the SQLite schema.
- The backend coordinates all source-tree changes and site builds. Serialize ingestion and stage changes in a temporary directory before committing them atomically to the source tree.
- Failed fetches, conversions and builds must not corrupt existing content or expose partial output. Discard unfinished temporary work on restart.
- Keep the converter internal, stateless, size-capped and isolated: no published ports, plugins, LLM calls or network egress. Rust accesses it over HTTP only.
- The reader serves generated files read-only; content mutations go through the backend API.
- Configure deployment through environment variables, with Compose health checks and restart policies.

### 5. Reader and scope

#### D. E-ink reader

Use a forced-light, high-contrast, monospace theme with vendored fonts, a
structured table of contents and book-style pagination. Navigation must work
without JavaScript on older browsers and Kindle devices.

Courier Prime is vendored under the theme so every glyph comes from the server,
but the reader withholds the faces from user agents that cannot use them or
would render them badly: nginx answers 404 for `theme/fonts/*.ttf` when the
`User-Agent` matches a list of old browsers, and the stylesheet's own stack
(`"Courier Prime", "Courier New", monospace`) then settles on a builtin font
without transferring four files that would never be drawn. The list is a
heuristic and deliberately conservative — a modern browser missing from it keeps
its font, which is the safe way to be wrong.

The list itself is configuration, not code. It lives in
`reader/nginx/old-user-agents.conf`, one case-insensitive pattern per line with
`#` comments, and is bind-mounted read-only into the reader. Retuning it is an
edit plus a restart, with no image rebuild:

```bash
$EDITOR reader/nginx/old-user-agents.conf
docker compose restart reader
```

An empty list is valid: the entrypoint writes an empty snippet, the nginx
include is a no-op, and everyone is served the fonts. The entrypoint
(`reader/nginx/entrypoint.sh`) turns the list into that snippet at container
start, the same way it materializes the optional basic-auth snippet.

OCR for scanned PDFs and automatic paper retrieval from arXiv or other sources
are outside the current scope.

## Architecture

```mermaid
flowchart TD
    Browser["Browser / e-ink device"] --> Reader["Reader :8080 (nginx)"]
    Reader -->|"/api/* proxy"| Backend["Backend :8000 (Rust / axum)"]
    Telegram["Telegram"] --> Bot["Bot (optional)"]
    Bot -->|HTTP| Backend
    Backend -->|HTTP| Converter["Converter :8000 (internal, markitdown)"]
    Backend --> Storage["SQLite + Markdown + site build"]
    Storage -->|Read-only site| Reader
```

| Component | Responsibility |
|---|---|
| `crates/api` | HTTP API, ingestion, PDF processing (pdfmd Markdown extraction, pure Rust), optional LLM summarization, persistence, site and management-page generation |
| `crates/core` | Shared configuration, models, SQLite access, slug and time helpers |
| `crates/bot` | Optional Telegram long-polling ingress; backend access exclusively over HTTP |
| `converter/` | Internal Python/markitdown service converting DOCX, PPTX, XLSX and EPUB byte streams to Markdown. It also accepts PDFs, but Paperflow never sends them there: papers are extracted in pure Rust by the API and documents refuse PDFs |
| `reader/` | nginx static server and API proxy; serves the generated book and management page |
| `reader/static/` | Markdown source (`src/`), theme (`theme/`) and generated site (`book/`) |

The backend and bot use multi-stage Rust images under `docker/backend/` and
`docker/bot/`. The converter and reader have their own Dockerfiles and Compose
files. The root `docker-compose.yml` includes all four services as the
`paperflow` project. The bot is opt-in. The reader and bot Compose files can
also be run independently and include their dependencies automatically.

## Managing content

Open `/manage.html` using the **Manage** link in the reader hub. Upload a file,
submit an article URL, or use the rename/delete forms. Successful submissions
redirect to `{READER_URL}/manage.html` after rebuilding the site — except a
browser paper upload, which is queued and redirects to a status page that
reports the outcome (see the ingestion requirements above).

Management forms post same-origin to relative `/api/*` paths, which the
reader's nginx proxies to the backend — no API base URL configuration is
needed. JSON clients without `Accept: text/html` receive normal JSON
responses.

Document, article and programmatic paper ingestions finish inside the one
request that started them, so the proxy's timeouts are set to 900 s rather
than nginx's 60 s default: the backend's own slowest step is capped at 900 s,
and a proxy that gave up first turned a slow but successful upload into a 504
while the paper was published anyway. A gateway failure that still happens (a
backend restart, or something slower than 900 s) answers with the themed
`50x.html` the backend generates into the book, which says the item may well
have been published regardless.

Duplicate and failed submissions are visible in the browser: the API answers a
form post (`Accept: text/html`) with a themed error page reusing the book's
stylesheet, while keeping the documented status code. Programmatic clients keep
the JSON `detail` body unchanged.

### AI features

When `OPENAI_BASE_URL` is set, the management page gains an **AI features**
section with a tickbox per pass: summarization, Markdown cleanup, the summary
of changes and metadata repair. Saving rebuilds the site, so the page shows the
state that was stored,
and a switch applies from the next ingestion — pages already published keep what
they were built with.

The tickboxes only appear while the configured model is answering. Reachability
is probed (`GET {OPENAI_BASE_URL}/models`, cached for a minute) rather than
assumed, because every LLM failure is fail-soft: an endpoint that cannot be
reached looks exactly like a paper that simply got no summary. When a model *is*
configured but not answering, the section says so in one line — *the configured
model is not reachable* — instead of offering switches that would silently do
nothing, and it does not name the endpoint: what a reader needs is that the model
is not answering.

The management page is built rather than live, so that line is a snapshot and can
outlive the outage it describes. Beside it sits a **Re-check** button, which
measures the endpoint again and rebuilds; it changes no switch. Note that
`OPENAI_BASE_URL` reaches the page only through the backend container, so a stale
value there reads as an unreachable model even when the endpoint answers from the
host.

A pass you have never toggled reports `(environment default)`, so a surprising
tick can be traced back to `.env`. Choices are stored in the database and
survive a restart; an instance that never opens the page keeps behaving exactly
as the environment describes.

The same state is available to clients as `GET /api/system/ai`, which lists the
passes in display order with their labels, and `POST /api/system/ai` accepts
either the page's form or a JSON object of pass names to booleans
(`{"md_cleanup": false}`); a pass it does not mention is left alone. Its reply
carries the refreshed panel, so a client can redraw itself without a second read.

#### Disclosure when the model adjusts the full text

When the Markdown cleanup pass changes an extracted paper body, the published
page discloses it in two places, because a paper runs to thousands of lines and
neither half belongs in the middle of it. The second half — the measured summary
— has a tickbox of its own (**Show summary of changes**, auto-enabled with the
endpoint and free of model calls); switching it off hides the summary and the
link to it, but never the disclosure that the text was adjusted.

Under **Full Text**, where a reader meets it first, is the disclaimer, ending
with a link to the summary:

```markdown
This text was adjusted by an AI model after extraction. It is instructed to remove only page
furniture left over from the PDF layout, such as running headers, footers, page numbers and
duplicated lines, and never to rewrite, reorder, summarize or invent content. [See the summary
of changes at the end.](#model-changes)
```

At the very end of the page, past the references, are the measured counts and a
diff of the changed lines:

````markdown
<h3 id="model-changes">Summary of changes</h3>

- 87 lines removed
- 28 lines added

<div class="diff">
<div class="diff-hunk">
<h4>Hunk 1</h4>
<h5>Removed</h5>
<div class="diff-line"><span class="diff-no">7</span> - Journal of Testing <span class="diff-repeat">also lines 19, 31</span></div>
<div class="diff-line"><span class="diff-no">8</span> - 7</div>
<h6>Added</h6>
<div class="diff-line"><span class="diff-no">7</span> + ```</div>
</div>
</div>
````

The diff is emitted as HTML rather than Markdown: a fenced block would need a
fence longer than any line it lists, and a table would split the two sides into
columns. Each hunk is headed by number, then split by direction, the removed
lines under a Removed heading and the added under Added. The block carries no
blank lines of its own, which is what lets the renderer pass it through as one
piece of HTML.

The counts are measured by comparing the cleaned body with the extracted one, not
asked of the model: the cleanup prompt requires the reply to be *only* the cleaned
Markdown, so it cannot also report what it did, and a comparison cannot be talked
into understating. A line added, repairing an unclosed code fence say, is reported
just as openly as a line removed. The diff itself comes from the [`similar`] crate,
run over the two bodies line by line.

[`similar`]: https://github.com/mitsuhiko/similar

Three things shape the diff.

**Line numbers** are the ones the lines really had: a removed line is numbered as
it stood in the extracted text, an added line as it stands in the cleaned one.
Blank lines are dropped before the comparison, so whitespace churn is not
reported as a change, and each number is mapped back to the line it really
carried.

**Unchanged lines are left out.** The notice shows only what moved; the text
around a change is what the page itself is for. Changes that sit close together
still fall into one hunk, so related edits read as a group, and the unchanged
lines between them only decide where one hunk ends, never what is listed.

**A line that recurred is said once, with every number it went from.** A running
header repeated down three hundred pages is one line of furniture, and printing
it three hundred times would bury the changes that are not furniture. Nothing is
dropped — the count above still totals every occurrence, and the `also lines`
note lists the rest — but the notice stays readable on an e-ink display, where
every line costs a page turn. The original PDF is not retained, so this diff is
the only record of what was removed; there is no cap on it, and none is needed
once repetition is folded.

A line's direction is carried by the `-` and `+` markers in the markup as text,
so an engine that never applies the stylesheet still shows which way round a
line went, and by the Removed and Added headings around each group. There is no
ground, stroke or weight on the line itself: the shading and the strike and
underline were removed so the notice reads as plain text rather than as a
shaded diff. Line text is escaped on the way in, because the renderer runs with
raw HTML enabled and an unescaped angle bracket would be read as a tag and the
line would vanish from the page.

The summary heading is raw HTML because the anchor has to reach the page: comrak
derives no ids from headings, and the site generator renders with raw HTML
enabled. Both halves take their anchor from one constant, so the link cannot
drift from its target.

Neither half appears when nothing was adjusted. Whitespace and blank-line churn
does not count, nor does the trim the pass applies to its own reply, so the
disclosure means real content lines moved. Papers, web articles and documents are
unaffected: cleanup runs on paper bodies only.

> **Upgrade note.** Upload digests are recorded from the moment this behaviour
> ships. Original PDFs and documents are not retained, so items ingested
> *before* the upgrade have no recorded digest and a byte-identical re-upload
> of those still succeeds. From then on every ingestion is covered.

### Telegram

The optional bot accepts PDFs, supported documents and article links, forwards
them to the corresponding API endpoints and replies with the reader link.
Telegram uploads are capped at 20 MB. Configure the token and optional user
allowlist in `.env`. The bot publishes no ports.

The bot offers the same AI switches as the management page, from `/ai`. Telegram
has no forms, so the panel is a message with an inline button per pass showing
its current state; pressing one stores the opposite state and redraws the message
in place. The buttons obey the same rule as the page's tickboxes — they appear
only while the configured model is answering, and the panel explains instead when
it is not. A pass you have never switched reports `(env)`, meaning the `.env`
default is still in force.

The allowlist covers button presses as well as messages: a forwarded panel is not
a control surface for someone who may not talk to the bot.

### API reference

| Method | Endpoint | Purpose |
|---|---|---|
| POST | `/api/papers/upload` | Upload PDF (409 on identical bytes; a duplicate DOI is reported inline for JSON clients and on the upload's status page for browser uploads, which are queued) |
| POST | `/api/papers/{slug}/replace` | Overwrite a paper with a stashed duplicate (410 once the key is spent; 409 if the target's slug was reused by another item) |
| GET | `/api/papers` | List papers |
| DELETE | `/api/papers/{slug}` | Delete paper |
| POST | `/api/documents/upload` | Upload document (409 on identical bytes) |
| POST | `/api/documents/{slug}/replace` | Overwrite a document with a stashed duplicate (409 if the target's slug was reused by another item) |
| GET | `/api/documents` | List documents |
| GET | `/api/documents/{slug}` | Retrieve document |
| DELETE | `/api/documents/{slug}` | Delete document |
| POST | `/api/documents/{slug}/rename` | Rename document |
| POST | `/api/web` | Ingest article URL |
| POST | `/api/web/{slug}/replace` | Overwrite an article by fetching its URL again (requires a `target_id` field binding the replacement to the stored row's id; 400 without it, 409 if stale) |
| GET | `/api/web` | List articles |
| DELETE | `/api/web/{slug}` | Delete article |
| GET | `/api/system/status` | Pipeline health, storage and build status |
| GET | `/api/system/ai` | The LLM passes and whether the endpoint answers |
| POST | `/api/system/ai` | Store the AI tickboxes and rebuild |
| POST | `/api/system/ai/recheck` | Measure the endpoint again and rebuild; changes no switch |
| GET | `/health` | Liveness probe (no database access) |

```bash
curl -F 'file=@paper.pdf' http://localhost:8000/api/papers/upload
curl -F 'file=@notes.md' http://localhost:8000/api/documents/upload
curl -H 'Content-Type: application/json' \
     -d '{"url":"https://example.com/article"}' http://localhost:8000/api/web
curl http://localhost:8000/api/system/status
curl http://localhost:8000/health
```

## Configuration

See `.env.example` for the full annotated list.

| Variable | Default | Purpose |
|---|---|---|
| `TZ` | `UTC` | IANA timezone for logs and startup diagnostics |
| `SITE_TITLE` | `Paperflow` | Reader title and hub name |
| `OPENAI_BASE_URL`, `OPENAI_API_KEY`, `OPENAI_MODEL` | empty | Optional OpenAI-compatible endpoint, key and model. Must be reachable **from the backend container**, not just from the host |
| `ENABLE_SUMMARIZATION` | empty (auto) | `true`/`false`; auto enables when `OPENAI_BASE_URL` is set. Initial value only — the management page can override it |
| `ENABLE_MD_CLEANUP` | empty (auto) | `true`/`false`; strips PDF page furniture from the extracted Markdown. Initial value only |
| `ENABLE_CLEANUP_SUMMARY` | empty (auto) | `true`/`false`; publishes the measured diff of what the cleanup pass changed. Initial value only |
| `ENABLE_META_REPAIR` | empty (auto) | `true`/`false`; asks the model to fill weak metadata. Initial value only |
| `BACKEND_PORT` / `READER_PORT` | `8000` / `8080` | Host ports; the backend binds to `127.0.0.1` only, the reader is the only published port |
| `MAX_UPLOAD_MB` | `50` | Paper and document upload limit |
| `INGEST_JOB_RETENTION_DAYS` | `7` | How long finished ingestion jobs are kept before pruning; a pruned job's status page answers 404 |
| `TELEGRAM_BOT_TOKEN` | empty | Bot token; empty disables bot |
| `TELEGRAM_ALLOWED_USER_IDS` | empty | Comma-separated IDs or case-insensitive `@usernames`; empty allows anyone. Prefer stable IDs |
| `PAPERFLOW_API_URL` | `http://127.0.0.1:8000` | Backend URL for bot; Compose uses `http://backend:8000` |
| `READER_URL` | `http://localhost:8080` | Browser-facing reader URL for redirects and bot links |
| `MANAGE_USER` / `MANAGE_PASSWORD` | empty | Optional management basic authentication |
| `CONVERTER_URL` | Compose: `http://converter:8000` | Internal conversion service URL |

Compose sets `DATA_DIR=/data` and `STATIC_DIR=/static`. Standalone Compose
runs from `reader/` or `docker/bot/` use their own `.env` if present.

### Access control

Set both `MANAGE_USER` and `MANAGE_PASSWORD` to enable HTTP basic authentication
for `manage.html` and the reader's `/api/` proxy. nginx generates the htpasswd
file at startup and uses a shared authentication realm. The book remains public
and the bot continues to access the backend directly.

While these are unset, the reader prints a prominent startup warning that
management is unauthenticated — treat it as a signal that the reader must stay
on a trusted network. The bot behaves the same way: with `TELEGRAM_ALLOWED_USER_IDS`
empty it warns at startup that any Telegram user can command it.

Open-by-default is a deliberate choice, not an oversight: Paperflow is designed
for a trusted network (home LAN, Tailscale, a VPN), and the backend carries no
authentication of its own. An instance exposed beyond a trusted network should
set `MANAGE_USER`/`MANAGE_PASSWORD`, a Telegram allowlist, or both — or sit
behind a reverse proxy that terminates TLS and authenticates.

**Important:** the backend's host port binds to `127.0.0.1` only, so the API
is not reachable from the network; management traffic reaches the backend
exclusively through the reader's `/api/` proxy, where this authentication
applies. For authenticated API requests use
`curl -u '<user>:<password>' http://localhost:8080/api/...`. Never commit
real credentials.

`OPENAI_BASE_URL` is resolved **inside the backend container**, so a hostname
that only the host can resolve will not work there. Docker's resolver does not
inherit a host VPN or Tailscale resolver, which makes a MagicDNS name a common
failure: the endpoint answers on the host and every call from the container
fails. The management page's AI section reports this as "not reachable" rather
than leaving it invisible.

## Persistence and maintenance

| Host directory | Contents | Access |
|---|---|---|
| `storage/data` | SQLite and transient build workspace | Backend read-write (`/data`) |
| `storage/static` | Markdown sources, theme and built site | Backend read-write, reader read-only (`/static`) |

Empty storage directories are seeded automatically on first boot.

Paperflow stages a complete generation (`src/` and `book/`) on the destination
filesystem (`storage/static/.publish.new`), marks it complete, then swaps each
tree into place with directory renames while the previous generation waits in
`.publish.old`; interrupted swaps are finished (or, for an unfinished copy,
discarded) deterministically when the backend starts, and a failed recovery
retains all copies and blocks publishing until a restart resolves it. A
publication that mutates the database also journals a snapshot of the record
tables before its first mutation, and startup reconciles the journal against
the filesystem evidence before accepting any write: with the journal's phase
`rolling_back` — a failed operation is putting its database changes back — the
retained previous generation is authoritative and the files are retracted to
it, whatever the marker says; otherwise, with the publication marker present
the interrupted swap is completed and the journal resolved (database and files
agree on the new generation); and without a marker no swap began, so the
journal's snapshot is restored and the database goes back to where the
files are. A crash therefore cannot leave the records describing an
item whose files never landed — but keep regular backups of the entire
`storage` directory regardless. During a publish, a component is briefly
absent between its two renames (microseconds in practice), so a reader
requesting exactly then may see a transient error page. The `.publish.*`
entries are internal: they exist only for the moments of a publish, are never
served, and can be deleted while the stack is down. A `.publish.old` found at
startup without its completion marker has no attributable publication; it is
moved to `storage/static/.quarantine/` (logged, never served, never cleaned up
automatically) — inspect it, then delete it manually.

Two things in `storage/static` are owned by the image rather than by you, and
are re-synced from it on every boot: `theme/` (the stylesheet and the vendored
fonts) and `src/index.md`. Neither can be edited through the API, so an
upgraded image replaces them and the book is rebuilt to match. Everything else
under `src/` is this instance's own content and is left alone. To change the
index page, edit `reader/static/src/index.md` and rebuild.

### Backup and restore

Stop the stack before copying state to avoid concurrent writes:

```bash
docker compose down
tar czf paperflow-backup-$(date +%F).tar.gz storage/
docker compose up -d
```

If using the bot profile, include it when restarting. To restore, stop the stack,
extract the archive so `storage/` is in place, and restart.

### Theme and image updates

Edit `reader/static/theme/` and rebuild:

```bash
docker compose up -d --build
```

The theme is baked into the backend image and synchronized into persistent
storage on every boot. A plain `docker compose up` reuses the old image.
The backend rebuilds the site on startup when output is missing or the theme
or backend binary fingerprint has changed.

## Local development

Use a recent stable Rust toolchain (edition 2021; the `lopdf` dependency
needs 1.88+). Site generation is in-process. PDF extraction is pure Rust
(pdfmd for the Markdown body, lopdf for the info dictionary) — there are no
native PDF libraries to install. Conversion-backed ingestion
also requires a reachable converter service.

```bash
cargo run -p paperflow-api
cargo run -p paperflow-bot  # Requires TELEGRAM_BOT_TOKEN
```

Local state defaults to `data/` and `reader/static/`. Generated `book/` output
is ignored by Git. Tests live alongside modules and in `crates/*/tests/`;
the documented unit tests use local fixtures and mocked HTTP transports.

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace
cargo audit
```

See `AGENTS.md` for engineering and Git conventions.

## Verification status

The existing documentation records successful arm64 Docker builds and
end-to-end checks for startup, PDF and web ingestion, duplicate rejection,
reader/API proxying and persistence across restarts. Live Telegram verification
remains pending a bot token.
