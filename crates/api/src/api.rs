//! axum HTTP layer: the REST contract for the admin UI and programmatic use
//! (port of `backend/api.py`).
//!
//! Required endpoints:
//!
//! * ``POST /api/papers/upload`` — process a new paper PDF
//!   (409 on duplicate DOI or byte-identical re-upload, 400 on a non-PDF or
//!   unreadable PDF, 413 on size overflow).
//! * ``GET /api/system/status`` — pipeline health, storage usage, build status.
//! * ``GET /api/system/ai`` — the LLM passes and whether the endpoint answers.
//! * ``POST /api/system/ai`` — store the management page's AI tickboxes and
//!   rebuild, so ``manage.html`` shows the state that was just saved. A pass
//!   absent from the body is left alone.
//!
//! Small additional endpoints the Web UI needs (library inspector, content
//! deletion, web-article ingestion):
//!
//! * ``GET /api/papers`` / ``GET /api/papers/{slug}`` / ``DELETE /api/papers/{slug}``
//! * ``GET /api/web`` / ``POST /api/web`` / ``GET /api/web/{slug}`` /
//!   ``DELETE /api/web/{slug}`` — ingest web articles by URL (409 on duplicate URL)
//! * ``POST /api/documents/upload`` — ingest a Pipeline C document (409 on a
//!   byte-identical re-upload; *different* bytes with a colliding title still
//!   get a ``-2`` slug suffix)
//! * ``POST /api/papers/{slug}/rename`` / ``POST /api/web/{slug}/rename`` — rename
//!   an item's title (404 unknown slug, 400 empty title); accept JSON or a form
//!   ``title`` field, since the zero-JS management page posts plain forms.
//!   Browsers (``Accept`` contains ``text/html``) get a 303 back to the
//!   management page; JSON clients get the renamed record.
//! * ``POST /api/papers/{slug}/delete`` / ``POST /api/web/{slug}/delete`` — form
//!   friendly deletion for the zero-JS management page (HTML forms cannot send
//!   ``DELETE``); browsers get a 303 back to the management page, other clients
//!   ``{"slug": ..., "deleted": true}``, 404 unknown slug. JSON clients keep
//!   using ``DELETE``.
//! * Form-based uploads and web ingestion (``POST /api/papers/upload`` and
//!   ``POST /api/web`` from the management page) also answer the browser with a
//!   303; JSON clients keep the 201 JSON contract on both.
//! * ``POST /api/papers/{slug}/replace`` / ``POST /api/documents/{slug}/replace``
//!   / ``POST /api/web/{slug}/replace`` — overwrite an item after a duplicate
//!   was rejected (410 once the stashed upload has expired or been used). An
//!   upload replaces itself with bytes held briefly by ``UploadStash``, because
//!   a browser cannot resend a file input; an article re-posts its URL. The
//!   replacement is bound to the stored item's immutable row id (carried by
//!   the stash or, for articles, by a ``target_id`` form field): a
//!   confirmation whose target was deleted and whose slug reused by another
//!   item answers 409 instead of destroying the newer one — the id is never
//!   reused, so even records sharing a slug and a whole-second ``created_at``
//!   stay apart.
//! * ``GET /health`` — liveness probe (200 JSON, no database access)
//!
//! The 303 target is an absolute ``{reader_url}/manage.html`` URL (``READER_URL``
//! in the environment): the management page is served by the reader, a
//! different origin from the API, so a relative ``Location`` would 404 in the
//! browser.
//!
//! **Failure representation.** Every form-capable endpoint answers a browser
//! (``Accept`` contains ``text/html``) with a small themed HTML error page that
//! links back to the management page — and, for a duplicate, to the item that
//! is already stored — instead of a raw JSON blob. The status code is
//! unchanged; JSON clients keep the documented ``detail`` body byte for byte.
//! Read-only and ``DELETE`` endpoints have no form caller and always answer
//! JSON.
//!
//! Bodies are parsed manually (no framework validation layer) so every status
//! code and ``detail`` string matches the Python contract byte for byte; JSON
//! responses use typed structs so key order matches the pydantic models.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use paperflow_core::config::Settings;
use paperflow_core::db::Database;
use paperflow_core::models::{
    AiPass, BuildRecord, DigestKind, DocumentRecord, IngestJob, PaperRecord, WebRecord,
};
use paperflow_core::timeutil::utc_now_iso;
use serde::Serialize;

use crate::ai::AiPanel;
use crate::converter::ConverterClient;
use crate::ingest_jobs::{IngestQueue, KIND_PAPER};
use crate::orchestrator::{
    digest_hex, reconcile_publication, DocumentError, Pipeline, PipelineError, ReplaceTarget,
    WebFetcher,
};
use crate::site_coord::{BookCoordinator, BuildError};
use crate::stash::UploadStash;

// --- Request/response models ---------------------------------------------------
//
// Field order mirrors the pydantic models exactly (JSON key stability),
// except for the additive `id` first field: the row's immutable identity,
// which replacement confirmations bind to (a programmatic client reads it
// here, a browser gets it from the duplicate page's hidden field).

#[derive(Serialize)]
struct PaperResponse {
    id: i64,
    slug: String,
    title: String,
    authors: String,
    year: String,
    venue: String,
    doi: String,
    markdown_path: String,
    created_at: String,
    has_summary: bool,
    reader_url: String,
}

#[derive(Serialize)]
struct WebResponse {
    id: i64,
    slug: String,
    url: String,
    title: String,
    markdown_path: String,
    created_at: String,
    reader_url: String,
}

#[derive(Serialize)]
struct DocumentResponse {
    id: i64,
    slug: String,
    title: String,
    /// Source file format without the dot, e.g. `docx` or `md`.
    format: String,
    markdown_path: String,
    created_at: String,
    reader_url: String,
}

#[derive(Serialize)]
struct BuildResponse {
    id: i64,
    status: String,
    started_at: String,
    finished_at: String,
    message: String,
}

#[derive(Serialize)]
struct StatusResponse {
    ok: bool,
    processing: bool,
    paper_count: usize,
    document_count: i64,
    web_count: i64,
    last_build: Option<BuildResponse>,
    data_dir_bytes: u64,
    static_dir_bytes: u64,
}

#[derive(Serialize)]
struct DetailResponse {
    detail: String,
}

#[derive(Serialize)]
struct DuplicatePaperResponse {
    detail: String,
    existing: PaperResponse,
}

#[derive(Serialize)]
struct DuplicateWebResponse {
    detail: String,
    existing: WebResponse,
}

#[derive(Serialize)]
struct DuplicateDocumentResponse {
    detail: String,
    existing: DocumentResponse,
}

#[derive(Serialize)]
struct DeleteResponse {
    slug: String,
    deleted: bool,
}

fn paper_response(paper: &PaperRecord, has_summary: bool) -> PaperResponse {
    PaperResponse {
        id: paper.id,
        slug: paper.slug.clone(),
        title: paper.title.clone(),
        authors: paper.authors.clone(),
        year: paper.year.clone(),
        venue: paper.venue.clone(),
        doi: paper.doi.clone(),
        markdown_path: paper.markdown_path.clone(),
        created_at: paper.created_at.clone(),
        has_summary,
        reader_url: format!("/papers/{}.html", paper.slug),
    }
}

fn web_response(web: &WebRecord) -> WebResponse {
    WebResponse {
        id: web.id,
        slug: web.slug.clone(),
        url: web.url.clone(),
        title: web.title.clone(),
        markdown_path: web.markdown_path.clone(),
        created_at: web.created_at.clone(),
        reader_url: format!("/web/{}.html", web.slug),
    }
}

fn document_response(document: &DocumentRecord) -> DocumentResponse {
    DocumentResponse {
        id: document.id,
        slug: document.slug.clone(),
        title: document.title.clone(),
        format: document.format.clone(),
        markdown_path: document.markdown_path.clone(),
        created_at: document.created_at.clone(),
        reader_url: format!("/documents/{}.html", document.slug),
    }
}

fn build_response(build: &BuildRecord) -> BuildResponse {
    BuildResponse {
        id: build.id,
        status: build.status.clone(),
        started_at: build.started_at.clone(),
        finished_at: build.finished_at.clone(),
        message: build.message.clone(),
    }
}

// --- Response helpers -----------------------------------------------------------

fn json(status: StatusCode, value: impl Serialize) -> Response {
    (status, axum::Json(value)).into_response()
}

fn detail(status: StatusCode, message: &str) -> Response {
    json(
        status,
        DetailResponse {
            detail: message.to_string(),
        },
    )
}

/// 500 for unhandled internal errors, matching FastAPI's default body.
fn internal_error() -> Response {
    detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
}

/// True when the caller is a browser expecting an HTML page.
///
/// Browsers send ``text/html`` in ``Accept`` on form submissions, while
/// programmatic clients (curl, the bot) send ``*/*`` or a JSON media type.
/// This is the discriminator that lets form-driven endpoints answer a browser
/// with a 303 to the management page while keeping the JSON contract for
/// programmatic clients.
fn wants_html(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .map(|accept| accept.contains("text/html"))
        .unwrap_or(false)
}

/// 303 back to the zero-JS management page.
///
/// The Location must be an absolute ``{reader_url}/manage.html`` URL: the
/// page is served by the reader, a different origin from the API, so a
/// relative path would 404 in the browser.
fn manage_redirect(settings: &Settings) -> Response {
    (
        StatusCode::SEE_OTHER,
        [(
            axum::http::header::LOCATION,
            format!("{}/manage.html", settings.reader_url),
        )],
    )
        .into_response()
}

/// 303 to the page that reports on a queued ingestion.
///
/// Absolute for the same reason as [`manage_redirect`], and a redirect rather
/// than the page itself because the upload was a POST: answering it with the
/// page directly would make a refresh re-send the file.
fn ingest_job_redirect(settings: &Settings, id: i64) -> Response {
    (
        StatusCode::SEE_OTHER,
        [(
            axum::http::header::LOCATION,
            format!("{}/api/ingest/jobs/{id}", settings.reader_url),
        )],
    )
        .into_response()
}

/// The page a queued ingestion reports its progress on.
///
/// It carries a `<meta http-equiv="refresh">` while the job is still open,
/// which is how a zero-JavaScript page polls: the constraint that every page
/// works without JavaScript rules out the usual spinner, and a status page that
/// reloads itself needs no scripting at all. Once the job is terminal the tag
/// is dropped, so a finished page stops asking to be reloaded.
fn render_ingest_job(settings: &Settings, job: &IngestJob) -> Response {
    let manage = format!("{}/manage.html", settings.reader_url);
    let open = !matches!(job.status.as_str(), "done" | "failed" | "abandoned");
    let (heading, body) = match job.status.as_str() {
        "done" => (
            "Published".to_string(),
            format!(
                "<p>Your paper is in the library.</p>\n\
                 <p><a href=\"{}/papers/{}.html\">Read it</a></p>",
                settings.reader_url,
                crate::sitegen::html_escape(&job.result_slug)
            ),
        ),
        // `preparing` is the moment between the job row existing and its
        // bytes being held; it answers like `queued`.
        "queued" | "preparing" => (
            "Waiting to start".to_string(),
            "<p>Your paper is queued behind any ingestion already running.</p>\n\
             <p>With the AI features on, publishing takes several minutes. This \
             page refreshes itself; you can also leave it and come back.</p>"
                .to_string(),
        ),
        "running" => (
            "Processing".to_string(),
            "<p>Your paper is being extracted, summarised and published.</p>\n\
             <p>With the AI features on this takes several minutes. This page \
             refreshes itself; you can also leave it and come back.</p>"
                .to_string(),
        ),
        _ => {
            let mut body = format!("<p>{}</p>", crate::sitegen::html_escape(&job.message));
            // A duplicate fails with the slug of the item already stored, which
            // is the one part of the inline 409 worth keeping now that the check
            // happens on the background rather than in the request.
            if !job.result_slug.is_empty() {
                body.push_str(&format!(
                    "\n<p>It is already published as \
                     <a href=\"{}{}\">that item</a>.</p>",
                    settings.reader_url,
                    crate::sitegen::html_escape(&format!("/papers/{}.html", job.result_slug))
                ));
            }
            ("Not published".to_string(), body)
        }
    };
    let refresh = if open {
        "\n<meta http-equiv=\"refresh\" content=\"10\">"
    } else {
        ""
    };
    let html = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"robots\" content=\"noindex\">\n\
         <title>{heading} — {}</title>{refresh}\n\
         <link rel=\"stylesheet\" href=\"{}/theme/{}\">\n\
         </head>\n<body>\n<header id=\"menu-bar\">\n  <span class=\"page-label\">\
           <a class=\"contents-link\" href=\"{manage}\">Manage</a> · {heading}\
         </span>\n</header>\n<main id=\"content\">\n<article>\n<h1>{heading}</h1>\n\
         {body}\n<p><a href=\"{manage}\">Back to Manage</a></p>\n</article>\n</main>\n\
         </body>\n</html>\n",
        crate::sitegen::html_escape(&settings.site_title),
        settings.reader_url,
        crate::sitegen::STYLE_NAME,
    );
    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/html; charset=utf-8".to_string(),
        )],
        html,
    )
        .into_response()
}

/// The replacement a duplicate page offers.
///
/// A browser will not repopulate a `<input type="file">`, so the page cannot
/// simply re-send the upload it just rejected. The bytes are therefore held
/// briefly by [`UploadStash`] under `key`, and the form posts that key to the
/// stored item's own replace endpoint, which hands them back.
struct ReplaceOffer {
    /// The stored item's replace endpoint, relative so that the form posts to
    /// whatever origin served the page (the reader's `/api/` proxy in a
    /// deployment, the backend itself in a test).
    action: String,
    /// The hidden field the form posts back. An upload carries the stash key
    /// that recovers its bytes; an article carries the URL, which the browser
    /// can resend on its own and so needs no stash at all.
    field: &'static str,
    value: String,
    /// A second hidden field, for the kinds whose identity cannot travel in
    /// the stash: the web replace endpoint binds the confirmation to the
    /// stored row with its `created_at`, which a reused slug cannot prove.
    extra: Option<(&'static str, String)>,
}

/// A short human label for an error status, used as the page heading.
fn status_label(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "Bad request",
        StatusCode::UNPROCESSABLE_ENTITY => "Unprocessable request",
        StatusCode::PAYLOAD_TOO_LARGE => "Upload too large",
        StatusCode::UNSUPPORTED_MEDIA_TYPE => "Unsupported format",
        StatusCode::CONFLICT => "Already in the library",
        StatusCode::GONE => "Replacement expired",
        StatusCode::NOT_FOUND => "Not found",
        StatusCode::BAD_GATEWAY => "Converter unavailable",
        StatusCode::INTERNAL_SERVER_ERROR => "Internal error",
        _ => "Request failed",
    }
}

/// A themed, zero-JS HTML error page for a failed form submission.
///
/// The management page posts plain HTML forms, so a failure would otherwise
/// land the user on a raw JSON blob. This reuses the generated book's
/// stylesheet and page chrome (``#menu-bar`` / ``#content``, already styled by
/// ``theme/style.css``) so the page matches the site, and links back to
/// ``manage.html`` — plus, for a duplicate, to the item that is already stored.
///
/// A duplicate can also carry a [`ReplaceOffer`], which turns the page into the
/// one action that was impossible from a plain form: overwriting the stored
/// item with the upload that was just rejected.
///
/// The stylesheet href is absolute (``{reader_url}/theme/style.css``) because
/// this page is served from the API origin, not from the book root. Rendering
/// is self-contained on purpose: an error response must not involve the site
/// generator or touch the committed book tree.
fn html_error(
    settings: &Settings,
    status: StatusCode,
    message: &str,
    existing_reader_url: Option<&str>,
    replace: Option<&ReplaceOffer>,
) -> Response {
    let manage = format!("{}/manage.html", settings.reader_url);
    let mut body = format!(
        "<h1>{}</h1>\n<p>{}</p>",
        status_label(status),
        crate::sitegen::html_escape(message)
    );
    if let Some(existing) = existing_reader_url {
        body.push_str(&format!(
            "\n<p>It is already published as <a href=\"{}{}\">that item</a>.</p>",
            settings.reader_url,
            crate::sitegen::html_escape(existing)
        ));
    }
    if let Some(offer) = replace {
        // Said plainly, including what a failure does *not* do: the stored
        // item leaves the library only when the replacement commits.
        body.push_str(
            "
<p>Replacing it ingests this upload and removes the item above. If the \
replacement fails, the library is left as it was. The replacement is \
ingested again, so it may land on a different address.</p>",
        );
        let extra = match &offer.extra {
            Some((name, value)) => format!(
                "\n  <input type=\"hidden\" name=\"{}\" value=\"{}\">",
                name,
                crate::sitegen::html_escape(value)
            ),
            None => String::new(),
        };
        body.push_str(&format!(
            "
<form method=\"post\" action=\"{}\">
  <input type=\"hidden\" name=\"{}\" value=\"{}\">{extra}
  <input type=\"submit\" value=\"Replace the existing item\">
</form>",
            crate::sitegen::html_escape(&offer.action),
            offer.field,
            crate::sitegen::html_escape(&offer.value),
        ));
    }
    body.push_str(&format!("\n<p><a href=\"{manage}\">Back to Manage</a></p>"));
    let html = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"robots\" content=\"noindex\">\n\
         <title>{} — {}</title>\n\
         <link rel=\"stylesheet\" href=\"{}/theme/{}\">\n\
         </head>\n<body>\n<header id=\"menu-bar\">\n  <span class=\"page-label\">\
           <a class=\"contents-link\" href=\"{manage}\">Manage</a> · {}\
         </span>\n</header>\n<main id=\"content\">\n<article>\n{body}\n</article>\n</main>\n\
         </body>\n</html>\n",
        status_label(status),
        crate::sitegen::html_escape(&settings.site_title),
        settings.reader_url,
        crate::sitegen::STYLE_NAME,
        status_label(status),
    );
    (
        status,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/html; charset=utf-8".to_string(),
        )],
        html,
    )
        .into_response()
}

/// Stash a rejected upload and describe how the duplicate page can replace the
/// stored item with it.
///
/// `None` when the upload is larger than the whole stash, in which case the
/// page offers no replacement rather than one that could not work.
fn offer_replace(
    stash: &UploadStash,
    bytes: &[u8],
    slug: &str,
    record_id: i64,
    filename: Option<&str>,
    action: &str,
) -> Option<ReplaceOffer> {
    let key = digest_hex(bytes);
    if !stash.put(&key, slug, record_id, filename, bytes.to_vec()) {
        return None;
    }
    Some(ReplaceOffer {
        action: action.to_string(),
        field: "key",
        value: key,
        extra: None,
    })
}

/// The error answer for a form-capable request.
///
/// Programmatic clients (curl, the bot) keep the documented JSON ``detail``
/// body and status code byte for byte; a browser that submitted a management
/// form (``Accept`` contains ``text/html``) gets the themed HTML page instead,
/// which is what makes an ingestion failure visible in the management UI.
fn request_error(
    headers: &HeaderMap,
    settings: &Settings,
    status: StatusCode,
    message: &str,
    existing_reader_url: Option<&str>,
) -> Response {
    if wants_html(headers) {
        html_error(settings, status, message, existing_reader_url, None)
    } else {
        detail(status, message)
    }
}

/// 500 for an unhandled internal error, readable in both representations.
fn request_internal_error(headers: &HeaderMap, settings: &Settings) -> Response {
    request_error(
        headers,
        settings,
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal Server Error",
        None,
    )
}

// --- Request body parsing -------------------------------------------------------

/// Read a ``title`` field from a JSON or form-encoded request body.
///
/// The zero-JS management page can only submit plain HTML forms (browsers
/// send ``application/x-www-form-urlencoded`` and no custom headers), while
/// REST clients keep using JSON; both encodings are accepted.
///
/// ``Err(response)`` carries the documented 400 (or 500 for a JSON body that
/// is valid but not an object, which the Python original also 500s on), in the
/// representation the caller asked for.
fn title_from_request(
    content_type: &str,
    body: &[u8],
    headers: &HeaderMap,
    settings: &Settings,
) -> Result<String, Response> {
    if content_type.contains("json") {
        let payload: serde_json::Value = serde_json::from_slice(body).map_err(|_| {
            request_error(
                headers,
                settings,
                StatusCode::BAD_REQUEST,
                "expected a form field or a JSON object with 'title'",
                None,
            )
        })?;
        let value = match &payload {
            serde_json::Value::Object(map) => map.get("title"),
            // Python: `payload.get` on a non-dict raises AttributeError -> 500.
            _ => return Err(request_internal_error(headers, settings)),
        };
        let Some(value) = value else {
            return Ok(String::new());
        };
        match value {
            serde_json::Value::String(text) => Ok(text.trim().to_string()),
            serde_json::Value::Null => Ok(String::new()),
            _ => Err(request_error(
                headers,
                settings,
                StatusCode::BAD_REQUEST,
                "title must be a string",
                None,
            )),
        }
    } else {
        // Form path: FormData values are always strings; a missing field (or
        // an unparseable body) yields the empty title -> "must not be empty".
        let pairs = crate::web_fetch::parse_urlencoded_form(body);
        let value = pairs
            .iter()
            .rev()
            .find(|(key, _)| key == "title")
            .map(|(_, value)| value.clone());
        Ok(value.map(|v| v.trim().to_string()).unwrap_or_default())
    }
}

/// Validate an article URL the way the pydantic ``WebRequest`` model does:
/// non-empty, absolute http(s) URL with a network location.
fn validate_article_url(value: &str) -> Result<String, ()> {
    // Field(min_length=1).
    if value.is_empty() {
        return Err(());
    }
    let parsed = reqwest::Url::parse(value).map_err(|_| ())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(());
    }
    if parsed.host().is_none() {
        return Err(());
    }
    Ok(value.to_string())
}

/// Read the article URL from a JSON or form-encoded request body.
///
/// The zero-JS management page submits a plain form with a ``url`` field;
/// REST clients keep sending JSON. Both encodings go through the same
/// validator, so a non-http(s) URL still fails with 422.
fn url_from_request(
    content_type: &str,
    body: &[u8],
    headers: &HeaderMap,
    settings: &Settings,
) -> Result<String, Response> {
    if content_type.contains("json") {
        let payload: serde_json::Value = serde_json::from_slice(body).map_err(|_| {
            request_error(
                headers,
                settings,
                StatusCode::UNPROCESSABLE_ENTITY,
                "malformed JSON body",
                None,
            )
        })?;
        let value = match &payload {
            serde_json::Value::Object(map) => map.get("url"),
            _ => None,
        };
        let text = match value {
            Some(serde_json::Value::String(text)) => text.clone(),
            _ => {
                return Err(request_error(
                    headers,
                    settings,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "url must be an absolute http(s) URL",
                    None,
                ))
            }
        };
        validate_article_url(&text).map_err(|_| {
            request_error(
                headers,
                settings,
                StatusCode::UNPROCESSABLE_ENTITY,
                "url must be an absolute http(s) URL",
                None,
            )
        })
    } else {
        let pairs = crate::web_fetch::parse_urlencoded_form(body);
        let value = pairs
            .iter()
            .rev()
            .find(|(key, _)| key == "url")
            .map(|(_, value)| value.clone());
        let Some(text) = value.filter(|v| !v.is_empty()) else {
            return Err(request_error(
                headers,
                settings,
                StatusCode::BAD_REQUEST,
                "expected a form field or a JSON object with 'url'",
                None,
            ));
        };
        validate_article_url(&text).map_err(|_| {
            request_error(
                headers,
                settings,
                StatusCode::UNPROCESSABLE_ENTITY,
                "url must be an absolute http(s) URL",
                None,
            )
        })
    }
}

/// The value of a plain HTML form field; the last one sent wins.
fn form_field(body: &[u8], name: &str) -> Option<String> {
    crate::web_fetch::parse_urlencoded_form(body)
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
        .filter(|value| !value.is_empty())
}

/// Report a failed replacement.
///
/// A replacement ingests the new copy first and removes the stored item only
/// when the replacement commits, so a failure here changes nothing. The
/// status follows the underlying cause, and the message says the stored item
/// is untouched: a status code cannot convey that, and it is the part a
/// caller cannot infer. Being blunt here is the point.
fn replacement_failed(headers: &HeaderMap, settings: &Settings, exc: &PipelineError) -> Response {
    let status = match exc {
        PipelineError::Paper(_) | PipelineError::Document(_) | PipelineError::Web(_) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        // The target is gone or belongs to another item now: the confirmation
        // is stale, and the caller should reload rather than retry.
        PipelineError::StaleReplacement => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    request_error(
        headers,
        settings,
        status,
        &format!("the replacement failed; the stored item is untouched: {exc}"),
        None,
    )
}

// --- multipart parsing ----------------------------------------------------------

/// Extract the boundary parameter from a ``multipart/form-data`` content type.
fn boundary_from_content_type(content_type: &str) -> Option<String> {
    for parameter in content_type.split(';').skip(1) {
        let Some((name, value)) = parameter.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("boundary") {
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(value);
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    (0..=(haystack.len() - needle.len()))
        .find(|&start| &haystack[start..start + needle.len()] == needle)
}

/// One parsed multipart part: header block + content bytes.
struct MultipartPart {
    headers: Vec<(String, String)>,
    data: Vec<u8>,
}

fn header_value<'a>(part: &'a MultipartPart, name: &str) -> Option<&'a str> {
    part.headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// Parse a ``multipart/form-data`` body into its parts.
///
/// Hand-rolled (instead of the axum extractor) so every failure surfaces as
/// the documented 422 and the whole body is read before the size check,
/// exactly like the Python original. Returns ``None`` when the body is not
/// well-formed multipart.
fn parse_multipart(content_type: &str, body: &[u8]) -> Option<Vec<MultipartPart>> {
    let boundary = boundary_from_content_type(content_type)?;
    let delim = format!("--{boundary}").into_bytes();
    let mut parts = Vec::new();
    let mut rest = body;
    loop {
        // Locate the next boundary delimiter.
        let start = find_subslice(rest, &delim)?;
        let mut after = &rest[start + delim.len()..];
        // A closing delimiter ("--boundary--") ends the body.
        if after.starts_with(b"--") {
            return Some(parts);
        }
        // Skip the CRLF after the boundary.
        if after.starts_with(b"\r\n") {
            after = &after[2..];
        } else if after.is_empty() {
            return None;
        }
        // The part runs until the next boundary delimiter.
        let end = find_subslice(after, &delim)?;
        let mut part = &after[..end];
        // Strip the CRLF that precedes the delimiter.
        if part.ends_with(b"\r\n") {
            part = &part[..part.len() - 2];
        }
        // Split headers from content at the first blank line (skip the whole
        // CRLF CRLF separator).
        let split = find_subslice(part, b"\r\n\r\n")
            .map(|idx| idx + 4)
            .unwrap_or(0);
        let header_block = &part[..split];
        let data = part[split.min(part.len())..].to_vec();
        let headers: Vec<(String, String)> = header_block
            .split(|byte| *byte == b'\n')
            .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
            .filter(|line| !line.is_empty())
            .filter_map(|line| {
                let (name, value) = split_line_name_value(line)?;
                Some((name.to_string(), value.to_string()))
            })
            .collect();
        parts.push(MultipartPart { headers, data });
        rest = &after[end..];
    }
}

fn split_line_name_value(line: &[u8]) -> Option<(&str, &str)> {
    let text = std::str::from_utf8(line).ok()?;
    let (name, value) = text.split_once(':')?;
    Some((name.trim(), value.trim()))
}

/// Extract the ``file`` upload (content bytes) from a multipart body.
///
/// ``None`` when the body is not multipart or carries no ``file`` field —
/// the caller answers 422, like FastAPI's missing-``UploadFile`` contract.
fn multipart_upload(content_type: &str, body: &[u8]) -> Option<Vec<u8>> {
    multipart_upload_named(content_type, body).map(|(_, data)| data)
}

/// Like [`multipart_upload`], but also returns the uploaded file name from
/// the part's ``Content-Disposition``. Documents need it for the extension
/// (routing and the format allowlist); the name is never used as a path.
fn multipart_upload_named(content_type: &str, body: &[u8]) -> Option<(String, Vec<u8>)> {
    let parts = parse_multipart(content_type, body)?;
    for part in &parts {
        let Some(disposition) = header_value(part, "content-disposition") else {
            continue;
        };
        let mut name: Option<String> = None;
        let mut file_name = String::new();
        for parameter in disposition.split(';').skip(1) {
            let parameter = parameter.trim();
            if let Some(value) = parameter.strip_prefix("name=") {
                name = Some(value.trim_matches('"').to_string());
            } else if let Some(value) = parameter.strip_prefix("filename=") {
                file_name = value.trim_matches('"').to_string();
            }
        }
        if name.as_deref() == Some("file") {
            return Some((file_name, part.data.clone()));
        }
    }
    None
}

// --- Application state ----------------------------------------------------------

#[derive(Clone)]
struct AppState {
    settings: Settings,
    db: Arc<Database>,
    pipeline: Arc<Pipeline>,
    stash: Arc<UploadStash>,
    /// The uploads waiting for the background worker.
    queue: Arc<IngestQueue>,
}

/// The built application: router plus the handles the startup sequence and
/// the tests need (mirrors FastAPI's ``app.state``).
pub struct Api {
    pub router: Router,
    pub pipeline: Arc<Pipeline>,
    pub db: Arc<Database>,
    /// The uploads waiting for the background worker.
    pub queue: Arc<IngestQueue>,
    pub settings: Settings,
}

/// Build the application around a fresh Pipeline.
///
/// ``web_fetcher`` and ``converter`` exist for tests; production code passes
/// ``None`` for both and gets the real HTTP fetcher and a real converter
/// client (over ``Settings.converter_url``). The caller runs
/// [`Pipeline::ensure_initial_book`] once at startup (the FastAPI lifespan
/// hook equivalent) before serving.
pub fn create_app(
    settings: Settings,
    web_fetcher: Option<Arc<dyn WebFetcher>>,
    converter: Option<Arc<ConverterClient>>,
) -> Result<Api, StartupError> {
    std::fs::create_dir_all(&settings.data_dir)?;
    let db = Arc::new(Database::open(&settings.data_dir.join("paperflow.db"))?);
    // The journal's phase is read before the coordinator recovers: a
    // rollback intent changes what a retained publication marker means —
    // the files are retracted to the previous generation instead of the
    // interrupted swap being finished (audit F18).
    let journal_phase = match db.publication_phase() {
        Ok(phase) => phase,
        Err(exc) => {
            tracing::error!("could not read the publication journal's phase: {exc}");
            None
        }
    };
    // BookCoordinator::new also wipes stale work dirs (spec: restart drops work).
    let coordinator = BookCoordinator::new_with_journal(&settings, journal_phase.as_deref())?;
    // A publication the previous process left between the database and the
    // files is reconciled here — before any write is accepted (the initial
    // book build and the worker both come later).
    reconcile_publication(&db, &coordinator);
    let converter = converter.unwrap_or_else(|| Arc::new(ConverterClient::new(&settings)));
    let pipeline = match web_fetcher {
        Some(fetcher) => Arc::new(Pipeline::with_components(
            settings.clone(),
            Arc::clone(&db),
            coordinator,
            fetcher,
            converter,
            None,
            None,
            None,
        )),
        None => Arc::new(Pipeline::new(
            settings.clone(),
            Arc::clone(&db),
            coordinator,
            converter,
        )?),
    };
    let queue = Arc::new(IngestQueue::new(
        settings.max_upload_mb.saturating_mul(1024 * 1024) as usize,
    ));
    let state = AppState {
        settings: settings.clone(),
        db: Arc::clone(&db),
        pipeline: Arc::clone(&pipeline),
        stash: Arc::new(UploadStash::new(
            settings.max_upload_mb.saturating_mul(1024 * 1024) as usize,
        )),
        queue: Arc::clone(&queue),
    };

    // No body limit anywhere: every endpoint reads the whole body first and
    // applies its own documented size contract (upload: 413 over the limit).
    let router = Router::new()
        .route("/api/papers", get(list_papers))
        .route("/api/papers/upload", post(upload_paper))
        .route("/api/papers/{slug}", get(get_paper).delete(delete_paper))
        .route("/api/papers/{slug}/rename", post(rename_paper))
        .route("/api/papers/{slug}/delete", post(form_delete_paper))
        .route("/api/papers/{slug}/replace", post(form_replace_paper))
        .route("/api/documents", get(list_documents))
        .route("/api/documents/upload", post(upload_document))
        .route(
            "/api/documents/{slug}",
            get(get_document).delete(delete_document),
        )
        .route("/api/documents/{slug}/rename", post(rename_document))
        .route("/api/documents/{slug}/delete", post(form_delete_document))
        .route("/api/documents/{slug}/replace", post(form_replace_document))
        .route("/api/web", get(list_web).post(publish_web))
        .route("/api/web/{slug}", get(get_web).delete(delete_web))
        .route("/api/web/{slug}/rename", post(rename_web))
        .route("/api/web/{slug}/delete", post(form_delete_web))
        .route("/api/web/{slug}/replace", post(form_replace_web))
        .route("/health", get(health))
        .route("/api/system/status", get(system_status))
        .route("/api/system/ai", get(get_ai).post(post_ai))
        .route("/api/system/ai/recheck", post(post_ai_recheck))
        .route("/api/ingest/jobs/{id}", get(ingest_job_status))
        .layer(DefaultBodyLimit::disable())
        .with_state(state);

    Ok(Api {
        router,
        pipeline,
        db,
        queue,
        settings,
    })
}

/// Startup failures of [`create_app`] (unreadable data dir/database, work dir).
#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Db(#[from] paperflow_core::db::DbError),
    #[error(transparent)]
    Build(#[from] BuildError),
    #[error(transparent)]
    Pipeline(#[from] PipelineError),
}

// --- Handlers -------------------------------------------------------------------

async fn list_papers(State(state): State<AppState>) -> Response {
    let db = state.db;
    let rows = tokio::task::spawn_blocking(move || db.list_papers_with_summary()).await;
    match rows {
        Ok(Ok(rows)) => json(
            StatusCode::OK,
            rows.iter()
                .map(|(paper, has_summary)| paper_response(paper, *has_summary))
                .collect::<Vec<_>>(),
        ),
        _ => internal_error(),
    }
}

async fn get_paper(State(state): State<AppState>, Path(slug): Path<String>) -> Response {
    let db = state.db;
    let slug_clone = slug.clone();
    let row = tokio::task::spawn_blocking(move || db.get_paper_with_summary(&slug_clone)).await;
    match row {
        Ok(Ok(Some((paper, has_summary)))) => {
            json(StatusCode::OK, paper_response(&paper, has_summary))
        }
        Ok(Ok(None)) => detail(StatusCode::NOT_FOUND, &format!("paper not found: {slug}")),
        _ => internal_error(),
    }
}

/// ``GET /api/ingest/jobs/{id}`` — the page a queued upload reports on.
///
/// The upload's 303 sends the browser here, and the page reloads itself until
/// the job reaches a terminal status. That reload is the whole of the polling:
/// it needs no JavaScript, which the zero-JS constraint otherwise rules out.
async fn ingest_job_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    match state.db.ingest_job(id) {
        Ok(Some(job)) => render_ingest_job(&state.settings, &job),
        Ok(None) => request_error(
            &headers,
            &state.settings,
            StatusCode::NOT_FOUND,
            "no such ingestion job",
            None,
        ),
        Err(exc) => {
            tracing::error!("could not read ingest job {id}: {exc}");
            request_internal_error(&headers, &state.settings)
        }
    }
}

async fn upload_paper(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let Some(data) = multipart_upload(&content_type, &body) else {
        // FastAPI's missing-UploadFile contract.
        return request_error(
            &headers,
            &state.settings,
            StatusCode::UNPROCESSABLE_ENTITY,
            "a file field is required",
            None,
        );
    };
    let max_bytes = state.settings.max_upload_mb.saturating_mul(1024 * 1024) as usize;
    if data.len() > max_bytes {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!("upload exceeds {} MB limit", state.settings.max_upload_mb),
            None,
        );
    }
    // The paper pipeline takes PDFs only, and the management form's `accept`
    // attribute is advisory (a browser lets the user pick any file). Checking
    // the magic bytes enforces it for every client without rejecting a real
    // PDF that happens to carry an odd or missing extension.
    if !data.starts_with(b"%PDF-") {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::BAD_REQUEST,
            "the upload is not a PDF file",
            None,
        );
    }

    // A browser cannot wait this out: with the AI passes on, publishing takes
    // minutes, and the reader stops waiting well before that. The form is
    // therefore answered at once and the work handed to the background worker,
    // which reports on a page the browser can leave and return to. Programmatic
    // clients keep the inline answer, duplicate cases included, because they
    // want the typed outcome and the bot branches on it.
    if wants_html(&headers) {
        // A re-upload of bytes already stored is the one failure worth keeping
        // inline: the digest is known before any work starts, so the duplicate
        // page with its replace offer can still be answered here rather than
        // after a wait the user has already been told to leave.
        if let Ok(Some(slug)) = state.db.find_digest(DigestKind::Paper, &digest_hex(&data)) {
            // The offer binds the confirmation to the stored row's identity,
            // so the record is fetched here; if it is already gone the item
            // is not replaceable and the upload proceeds as a fresh one.
            let record_id = state.db.get_paper(&slug).ok().flatten().map(|row| row.id);
            if let Some(record_id) = record_id {
                let detail = format!("an identical PDF is already stored as {slug}");
                let reader_url = format!("/papers/{slug}.html");
                let replace = offer_replace(
                    &state.stash,
                    &data,
                    &slug,
                    record_id,
                    None,
                    &format!("/api/papers/{slug}/replace"),
                );
                return html_error(
                    &state.settings,
                    StatusCode::CONFLICT,
                    &detail,
                    Some(&reader_url),
                    replace.as_ref(),
                );
            }
        }
        return match state.db.insert_ingest_job(KIND_PAPER, &utc_now_iso()) {
            Ok(id) => match state.queue.store(id, data.to_vec()) {
                // The bytes are held, so the job may now become claimable.
                // Until this flip the worker cannot see it: a job is never
                // claimed before its bytes exist.
                Ok(()) => match state.db.mark_ingest_job_queued(id) {
                    Ok(()) => ingest_job_redirect(&state.settings, id),
                    Err(exc) => {
                        // The job can never be claimed: close it out and
                        // release the bytes so nothing is stranded.
                        let _ = state.db.finish_ingest_job(
                            id,
                            "failed",
                            &utc_now_iso(),
                            "",
                            "the upload could not be queued",
                        );
                        state.queue.release(id);
                        tracing::error!("could not queue the upload: {exc}");
                        request_internal_error(&headers, &state.settings)
                    }
                },
                // The queue is full: close the row out before answering, so
                // no worker later claims a job whose bytes were never stored
                // and records a misleading "lost upload" failure for it.
                Err(_) => {
                    let _ = state.db.finish_ingest_job(
                        id,
                        "failed",
                        &utc_now_iso(),
                        "",
                        "the upload was not accepted: the queue is already full",
                    );
                    request_error(
                        &headers,
                        &state.settings,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "uploads are already queued; try again once one has finished",
                        None,
                    )
                }
            },
            Err(exc) => {
                tracing::error!("could not queue the upload: {exc}");
                request_internal_error(&headers, &state.settings)
            }
        };
    }

    let pipeline = state.pipeline;
    // The upload is handed back rather than dropped: a duplicate answer needs
    // its bytes to stash for a possible replacement, and copying a PDF just to
    // keep it around would be wasteful.
    let (outcome, data) = match tokio::task::spawn_blocking(move || {
        let outcome = pipeline.process_paper(&data);
        (outcome, data)
    })
    .await
    {
        Ok(pair) => pair,
        Err(_) => return request_internal_error(&headers, &state.settings),
    };
    match outcome {
        Ok(outcome) => {
            if wants_html(&headers) {
                return manage_redirect(&state.settings);
            }
            json(
                StatusCode::CREATED,
                paper_response(&outcome.paper, outcome.has_summary),
            )
        }
        Err(PipelineError::DuplicatePaper(existing)) => {
            let detail = format!(
                "paper with DOI {} is already stored",
                if existing.doi.is_empty() {
                    existing.slug.as_str()
                } else {
                    existing.doi.as_str()
                }
            );
            let reader_url = format!("/papers/{}.html", existing.slug);
            if wants_html(&headers) {
                let replace = offer_replace(
                    &state.stash,
                    &data,
                    &existing.slug,
                    existing.id,
                    None,
                    &format!("/api/papers/{}/replace", existing.slug),
                );
                return html_error(
                    &state.settings,
                    StatusCode::CONFLICT,
                    &detail,
                    Some(&reader_url),
                    replace.as_ref(),
                );
            }
            json(
                StatusCode::CONFLICT,
                DuplicatePaperResponse {
                    detail,
                    existing: paper_response(&existing, false),
                },
            )
        }
        Err(PipelineError::DuplicateDigestPaper(existing)) => {
            let detail = format!("an identical PDF is already stored as {}", existing.slug);
            let reader_url = format!("/papers/{}.html", existing.slug);
            if wants_html(&headers) {
                let replace = offer_replace(
                    &state.stash,
                    &data,
                    &existing.slug,
                    existing.id,
                    None,
                    &format!("/api/papers/{}/replace", existing.slug),
                );
                return html_error(
                    &state.settings,
                    StatusCode::CONFLICT,
                    &detail,
                    Some(&reader_url),
                    replace.as_ref(),
                );
            }
            json(
                StatusCode::CONFLICT,
                DuplicatePaperResponse {
                    detail,
                    existing: paper_response(&existing, false),
                },
            )
        }
        Err(PipelineError::Paper(exc)) => request_error(
            &headers,
            &state.settings,
            StatusCode::BAD_REQUEST,
            &exc.to_string(),
            None,
        ),
        Err(PipelineError::Build(exc)) => request_error(
            &headers,
            &state.settings,
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("site build failed, paper not published: {exc}"),
            None,
        ),
        Err(_) => request_internal_error(&headers, &state.settings),
    }
}

async fn delete_paper(State(state): State<AppState>, Path(slug): Path<String>) -> Response {
    let pipeline = state.pipeline;
    let slug_clone = slug.clone();
    let result = tokio::task::spawn_blocking(move || pipeline.delete_paper(&slug_clone)).await;
    match result {
        Ok(Ok(true)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(false)) => detail(StatusCode::NOT_FOUND, &format!("paper not found: {slug}")),
        _ => internal_error(),
    }
}

async fn rename_paper(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let title = match title_from_request(&content_type, &body, &headers, &state.settings) {
        Ok(title) => title,
        Err(response) => return response,
    };
    if title.is_empty() {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::BAD_REQUEST,
            "title must not be empty",
            None,
        );
    }
    let pipeline = state.pipeline;
    let (slug_clone, title_clone) = (slug.clone(), title.clone());
    let result =
        tokio::task::spawn_blocking(move || pipeline.rename_paper(&slug_clone, &title_clone)).await;
    let renamed = match result {
        Ok(Ok(renamed)) => renamed,
        Ok(Err(PipelineError::Build(exc))) => {
            return request_error(
                &headers,
                &state.settings,
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("site build failed, title not changed: {exc}"),
                None,
            )
        }
        _ => return request_internal_error(&headers, &state.settings),
    };
    if !renamed {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::NOT_FOUND,
            &format!("paper not found: {slug}"),
            None,
        );
    }
    let db = state.db;
    let slug_clone = slug.clone();
    let row = tokio::task::spawn_blocking(move || db.get_paper_with_summary(&slug_clone)).await;
    let Ok(Ok(Some((paper, has_summary)))) = row else {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::NOT_FOUND,
            &format!("paper not found: {slug}"),
            None,
        );
    };
    if wants_html(&headers) {
        return manage_redirect(&state.settings);
    }
    json(StatusCode::OK, paper_response(&paper, has_summary))
}

async fn form_delete_paper(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Response {
    let pipeline = state.pipeline;
    let slug_clone = slug.clone();
    let result = tokio::task::spawn_blocking(move || pipeline.delete_paper(&slug_clone)).await;
    match result {
        Ok(Ok(true)) => {
            if wants_html(&headers) {
                return manage_redirect(&state.settings);
            }
            json(
                StatusCode::OK,
                DeleteResponse {
                    slug,
                    deleted: true,
                },
            )
        }
        Ok(Ok(false)) => request_error(
            &headers,
            &state.settings,
            StatusCode::NOT_FOUND,
            &format!("paper not found: {slug}"),
            None,
        ),
        _ => request_internal_error(&headers, &state.settings),
    }
}

/// Replace a stored paper with an upload that was rejected as a duplicate.
///
/// The bytes come back out of the stash rather than the request, because the
/// page offering this button cannot resend the file. The replacement is
/// ingested before the stored item is removed, so a failure afterwards is
/// reported as what it is — with the library unchanged — rather than passing
/// for an ordinary rejected upload.
async fn form_replace_paper(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(key) = form_field(&body, "key") else {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::BAD_REQUEST,
            "expected a form field 'key' naming the stashed upload",
            None,
        );
    };
    let Some(stashed) = state.stash.take(&key) else {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::GONE,
            "that upload is no longer held here; upload it again to replace the item",
            None,
        );
    };
    // The confirmation must name the item it was offered for: the URL and the
    // stash are one confirmation, and a mismatch means the page is stale.
    if stashed.slug != slug {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::CONFLICT,
            "the item being replaced has changed; reload the page and try again",
            None,
        );
    }
    // The target travels with the bytes, bound to the stored row's identity:
    // the pipeline re-checks it under the write lock, so a confirmation left
    // open across a delete-and-slug-reuse cannot overwrite the newer item.
    let target = ReplaceTarget {
        slug,
        id: stashed.record_id,
    };
    // A replacement runs the whole pipeline over the new bytes, which with the
    // AI passes on takes minutes: the same wait the upload form was made
    // asynchronous to avoid, and the user who clicked *Replace* is no less
    // willing to wait for an answer than the one who filled in the form. So the
    // browser is answered at once and pointed at the job page, exactly as an
    // upload is. Programmatic clients keep the inline answer.
    if wants_html(&headers) {
        return match state.db.insert_ingest_job(KIND_PAPER, &utc_now_iso()) {
            Ok(id) => match state.queue.store_replacing(id, stashed.bytes, target) {
                // The bytes are held, so the job may now become claimable;
                // see the upload path for why the flip comes second.
                Ok(()) => match state.db.mark_ingest_job_queued(id) {
                    Ok(()) => ingest_job_redirect(&state.settings, id),
                    Err(exc) => {
                        let _ = state.db.finish_ingest_job(
                            id,
                            "failed",
                            &utc_now_iso(),
                            "",
                            "the replacement could not be queued",
                        );
                        state.queue.release(id);
                        tracing::error!("could not queue the replacement: {exc}");
                        request_internal_error(&headers, &state.settings)
                    }
                },
                // The stashed bytes went with the request, so a full queue costs
                // the user a re-upload rather than the stored item: nothing has
                // been deleted yet, and the duplicate page is waiting for them.
                // The job row is closed out so no worker later claims a job
                // whose bytes were never stored.
                Err(_) => {
                    let _ = state.db.finish_ingest_job(
                        id,
                        "failed",
                        &utc_now_iso(),
                        "",
                        "the replacement was not accepted: the queue is already full",
                    );
                    request_error(
                        &headers,
                        &state.settings,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "uploads are already queued; try again once one has finished",
                        None,
                    )
                }
            },
            Err(exc) => {
                tracing::error!("could not queue the replacement: {exc}");
                request_internal_error(&headers, &state.settings)
            }
        };
    }
    let pipeline = state.pipeline;
    let outcome =
        tokio::task::spawn_blocking(move || pipeline.replace_paper(&stashed.bytes, &target)).await;
    let outcome = match outcome {
        Ok(result) => result,
        Err(_) => return request_internal_error(&headers, &state.settings),
    };
    match outcome {
        Ok(outcome) => {
            if wants_html(&headers) {
                return manage_redirect(&state.settings);
            }
            json(
                StatusCode::CREATED,
                paper_response(&outcome.paper, outcome.has_summary),
            )
        }
        Err(exc) => replacement_failed(&headers, &state.settings, &exc),
    }
}

// --- Document handlers ----------------------------------------------------------------

async fn list_documents(State(state): State<AppState>) -> Response {
    let db = state.db;
    let rows = tokio::task::spawn_blocking(move || db.list_documents()).await;
    match rows {
        Ok(Ok(rows)) => json(
            StatusCode::OK,
            rows.iter().map(document_response).collect::<Vec<_>>(),
        ),
        _ => internal_error(),
    }
}

async fn upload_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let Some((filename, data)) = multipart_upload_named(&content_type, &body) else {
        // FastAPI's missing-UploadFile contract.
        return request_error(
            &headers,
            &state.settings,
            StatusCode::UNPROCESSABLE_ENTITY,
            "a file field is required",
            None,
        );
    };
    let max_bytes = state.settings.max_upload_mb.saturating_mul(1024 * 1024) as usize;
    if data.len() > max_bytes {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!("upload exceeds {} MB limit", state.settings.max_upload_mb),
            None,
        );
    }

    let pipeline = state.pipeline;
    // Handed back rather than dropped, as for a paper upload: a duplicate
    // answer needs the bytes and the name to offer a replacement.
    let (outcome, filename, data) = match tokio::task::spawn_blocking(move || {
        let outcome = pipeline.process_document(&filename, &data);
        (outcome, filename, data)
    })
    .await
    {
        Ok(triple) => triple,
        Err(_) => return request_internal_error(&headers, &state.settings),
    };
    match outcome {
        Ok(outcome) => {
            if wants_html(&headers) {
                return manage_redirect(&state.settings);
            }
            json(StatusCode::CREATED, document_response(&outcome.document))
        }
        Err(PipelineError::DuplicateDigestDocument(existing)) => {
            let detail = format!(
                "an identical document is already stored as {}",
                existing.slug
            );
            let reader_url = format!("/documents/{}.html", existing.slug);
            if wants_html(&headers) {
                let replace = offer_replace(
                    &state.stash,
                    &data,
                    &existing.slug,
                    existing.id,
                    Some(filename.as_str()),
                    &format!("/api/documents/{}/replace", existing.slug),
                );
                return html_error(
                    &state.settings,
                    StatusCode::CONFLICT,
                    &detail,
                    Some(&reader_url),
                    replace.as_ref(),
                );
            }
            json(
                StatusCode::CONFLICT,
                DuplicateDocumentResponse {
                    detail,
                    existing: document_response(&existing),
                },
            )
        }
        // The pipeline's document errors carry their HTTP semantics
        // (DocumentError): bad upload 400, unsupported format 415, size
        // limit 413, failed conversion 422, sidecar problems 502.
        Err(PipelineError::Document(err)) => match err {
            DocumentError::BadUpload(message) => request_error(
                &headers,
                &state.settings,
                StatusCode::BAD_REQUEST,
                &message,
                None,
            ),
            DocumentError::Unsupported(message) => request_error(
                &headers,
                &state.settings,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                &message,
                None,
            ),
            DocumentError::TooLarge(message) => request_error(
                &headers,
                &state.settings,
                StatusCode::PAYLOAD_TOO_LARGE,
                &message,
                None,
            ),
            DocumentError::Conversion(message) => request_error(
                &headers,
                &state.settings,
                StatusCode::UNPROCESSABLE_ENTITY,
                &message,
                None,
            ),
            DocumentError::ConverterUnavailable(message) => request_error(
                &headers,
                &state.settings,
                StatusCode::BAD_GATEWAY,
                &message,
                None,
            ),
        },
        Err(PipelineError::Build(exc)) => request_error(
            &headers,
            &state.settings,
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("site build failed, document not published: {exc}"),
            None,
        ),
        Err(_) => request_internal_error(&headers, &state.settings),
    }
}

async fn get_document(State(state): State<AppState>, Path(slug): Path<String>) -> Response {
    let db = state.db;
    let slug_clone = slug.clone();
    let row = tokio::task::spawn_blocking(move || db.get_document(&slug_clone)).await;
    match row {
        Ok(Ok(Some(document))) => json(StatusCode::OK, document_response(&document)),
        Ok(Ok(None)) => detail(
            StatusCode::NOT_FOUND,
            &format!("document not found: {slug}"),
        ),
        _ => internal_error(),
    }
}

async fn delete_document(State(state): State<AppState>, Path(slug): Path<String>) -> Response {
    let pipeline = state.pipeline;
    let slug_clone = slug.clone();
    let result = tokio::task::spawn_blocking(move || pipeline.delete_document(&slug_clone)).await;
    match result {
        Ok(Ok(true)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(false)) => detail(
            StatusCode::NOT_FOUND,
            &format!("document not found: {slug}"),
        ),
        _ => internal_error(),
    }
}

async fn rename_document(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let title = match title_from_request(&content_type, &body, &headers, &state.settings) {
        Ok(title) => title,
        Err(response) => return response,
    };
    if title.is_empty() {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::BAD_REQUEST,
            "title must not be empty",
            None,
        );
    }
    let pipeline = state.pipeline;
    let (slug_clone, title_clone) = (slug.clone(), title.clone());
    let result =
        tokio::task::spawn_blocking(move || pipeline.rename_document(&slug_clone, &title_clone))
            .await;
    let renamed = match result {
        Ok(Ok(renamed)) => renamed,
        Ok(Err(PipelineError::Build(exc))) => {
            return request_error(
                &headers,
                &state.settings,
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("site build failed, title not changed: {exc}"),
                None,
            )
        }
        _ => return request_internal_error(&headers, &state.settings),
    };
    if !renamed {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::NOT_FOUND,
            &format!("document not found: {slug}"),
            None,
        );
    }
    let db = state.db;
    let slug_clone = slug.clone();
    let row = tokio::task::spawn_blocking(move || db.get_document(&slug_clone)).await;
    let Ok(Ok(Some(document))) = row else {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::NOT_FOUND,
            &format!("document not found: {slug}"),
            None,
        );
    };
    if wants_html(&headers) {
        return manage_redirect(&state.settings);
    }
    json(StatusCode::OK, document_response(&document))
}

async fn form_delete_document(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Response {
    let pipeline = state.pipeline;
    let slug_clone = slug.clone();
    let result = tokio::task::spawn_blocking(move || pipeline.delete_document(&slug_clone)).await;
    match result {
        Ok(Ok(true)) => {
            if wants_html(&headers) {
                return manage_redirect(&state.settings);
            }
            json(
                StatusCode::OK,
                DeleteResponse {
                    slug,
                    deleted: true,
                },
            )
        }
        Ok(Ok(false)) => request_error(
            &headers,
            &state.settings,
            StatusCode::NOT_FOUND,
            &format!("document not found: {slug}"),
            None,
        ),
        _ => request_internal_error(&headers, &state.settings),
    }
}

/// Replace a stored document with an upload that was rejected as a duplicate.
/// See [`form_replace_paper`] for the stash and the failure semantics.
async fn form_replace_document(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(key) = form_field(&body, "key") else {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::BAD_REQUEST,
            "expected a form field 'key' naming the stashed upload",
            None,
        );
    };
    let Some(stashed) = state.stash.take(&key) else {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::GONE,
            "that upload is no longer held here; upload it again to replace the item",
            None,
        );
    };
    // The confirmation must name the item it was offered for: the URL and the
    // stash are one confirmation, and a mismatch means the page is stale.
    if stashed.slug != slug {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::CONFLICT,
            "the item being replaced has changed; reload the page and try again",
            None,
        );
    }
    let Some(filename) = stashed.filename.clone() else {
        return request_internal_error(&headers, &state.settings);
    };
    // The target travels with the bytes, bound to the stored row's identity
    // (see the paper replace handler for why).
    let target = ReplaceTarget {
        slug,
        id: stashed.record_id,
    };
    let pipeline = state.pipeline;
    let outcome = tokio::task::spawn_blocking(move || {
        pipeline.replace_document(&filename, &stashed.bytes, &target)
    })
    .await;
    let outcome = match outcome {
        Ok(result) => result,
        Err(_) => return request_internal_error(&headers, &state.settings),
    };
    match outcome {
        Ok(outcome) => {
            if wants_html(&headers) {
                return manage_redirect(&state.settings);
            }
            json(StatusCode::CREATED, document_response(&outcome.document))
        }
        Err(exc) => replacement_failed(&headers, &state.settings, &exc),
    }
}

async fn list_web(State(state): State<AppState>) -> Response {
    let db = state.db;
    let rows = tokio::task::spawn_blocking(move || db.list_webs()).await;
    match rows {
        Ok(Ok(rows)) => json(
            StatusCode::OK,
            rows.iter().map(web_response).collect::<Vec<_>>(),
        ),
        _ => internal_error(),
    }
}

async fn get_web(State(state): State<AppState>, Path(slug): Path<String>) -> Response {
    let db = state.db;
    let slug_clone = slug.clone();
    let row = tokio::task::spawn_blocking(move || db.get_web(&slug_clone)).await;
    match row {
        Ok(Ok(Some(web))) => json(StatusCode::OK, web_response(&web)),
        Ok(Ok(None)) => detail(
            StatusCode::NOT_FOUND,
            &format!("web article not found: {slug}"),
        ),
        _ => internal_error(),
    }
}

async fn publish_web(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let url = match url_from_request(&content_type, &body, &headers, &state.settings) {
        Ok(url) => url,
        Err(response) => return response,
    };
    let pipeline = state.pipeline;
    let outcome = tokio::task::spawn_blocking(move || pipeline.publish_web_article(&url)).await;
    let outcome = match outcome {
        Ok(result) => result,
        Err(_) => return request_internal_error(&headers, &state.settings),
    };
    match outcome {
        Ok(outcome) => {
            if wants_html(&headers) {
                return manage_redirect(&state.settings);
            }
            json(StatusCode::CREATED, web_response(&outcome.web))
        }
        Err(PipelineError::DuplicateWeb(existing)) => {
            let detail = format!("article from {} is already stored", existing.url);
            let reader_url = format!("/web/{}.html", existing.slug);
            if wants_html(&headers) {
                return html_error(
                    &state.settings,
                    StatusCode::CONFLICT,
                    &detail,
                    Some(&reader_url),
                    Some(&ReplaceOffer {
                        action: format!("/api/web/{}/replace", existing.slug),
                        field: "url",
                        value: existing.url.clone(),
                        // The web replace has no stash to carry the target's
                        // identity, so the form posts it alongside the URL.
                        extra: Some(("target_id", existing.id.to_string())),
                    }),
                );
            }
            json(
                StatusCode::CONFLICT,
                DuplicateWebResponse {
                    detail,
                    existing: web_response(&existing),
                },
            )
        }
        Err(PipelineError::Web(exc)) => request_error(
            &headers,
            &state.settings,
            StatusCode::BAD_REQUEST,
            &exc.to_string(),
            None,
        ),
        Err(PipelineError::Build(exc)) => request_error(
            &headers,
            &state.settings,
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("site build failed, article not published: {exc}"),
            None,
        ),
        _ => request_internal_error(&headers, &state.settings),
    }
}

async fn delete_web(State(state): State<AppState>, Path(slug): Path<String>) -> Response {
    let pipeline = state.pipeline;
    let slug_clone = slug.clone();
    let result =
        tokio::task::spawn_blocking(move || pipeline.delete_web_article(&slug_clone)).await;
    match result {
        Ok(Ok(true)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(false)) => detail(
            StatusCode::NOT_FOUND,
            &format!("web article not found: {slug}"),
        ),
        _ => internal_error(),
    }
}

async fn rename_web(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let title = match title_from_request(&content_type, &body, &headers, &state.settings) {
        Ok(title) => title,
        Err(response) => return response,
    };
    if title.is_empty() {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::BAD_REQUEST,
            "title must not be empty",
            None,
        );
    }
    let pipeline = state.pipeline;
    let (slug_clone, title_clone) = (slug.clone(), title.clone());
    let result =
        tokio::task::spawn_blocking(move || pipeline.rename_web_article(&slug_clone, &title_clone))
            .await;
    let renamed = match result {
        Ok(Ok(renamed)) => renamed,
        Ok(Err(PipelineError::Build(exc))) => {
            return request_error(
                &headers,
                &state.settings,
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("site build failed, title not changed: {exc}"),
                None,
            )
        }
        _ => return request_internal_error(&headers, &state.settings),
    };
    if !renamed {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::NOT_FOUND,
            &format!("web article not found: {slug}"),
            None,
        );
    }
    let db = state.db;
    let slug_clone = slug.clone();
    let row = tokio::task::spawn_blocking(move || db.get_web(&slug_clone)).await;
    let Ok(Ok(Some(web))) = row else {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::NOT_FOUND,
            &format!("web article not found: {slug}"),
            None,
        );
    };
    if wants_html(&headers) {
        return manage_redirect(&state.settings);
    }
    json(StatusCode::OK, web_response(&web))
}

async fn form_delete_web(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Response {
    let pipeline = state.pipeline;
    let slug_clone = slug.clone();
    let result =
        tokio::task::spawn_blocking(move || pipeline.delete_web_article(&slug_clone)).await;
    match result {
        Ok(Ok(true)) => {
            if wants_html(&headers) {
                return manage_redirect(&state.settings);
            }
            json(
                StatusCode::OK,
                DeleteResponse {
                    slug,
                    deleted: true,
                },
            )
        }
        Ok(Ok(false)) => request_error(
            &headers,
            &state.settings,
            StatusCode::NOT_FOUND,
            &format!("web article not found: {slug}"),
            None,
        ),
        _ => request_internal_error(&headers, &state.settings),
    }
}

/// Replace a stored web article by fetching its URL again.
///
/// Unlike an upload this needs no stash: the form posts the URL back, so the
/// bytes were never the problem. See [`form_replace_paper`] for the failure
/// semantics.
async fn form_replace_web(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(url) = form_field(&body, "url") else {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::BAD_REQUEST,
            "expected a form field 'url'",
            None,
        );
    };
    // The web replace has no stash to carry the target's identity, so the
    // duplicate page posts it as a hidden field: the confirmation is bound to
    // the stored row it was offered for, and a slug reused by a different
    // article in the meantime is rejected instead of overwritten.
    let Some(target_id) = form_field(&body, "target_id") else {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::BAD_REQUEST,
            "expected a form field 'target_id' naming the stored item being replaced",
            None,
        );
    };
    let Ok(target_id) = target_id.parse::<i64>() else {
        return request_error(
            &headers,
            &state.settings,
            StatusCode::BAD_REQUEST,
            "the 'target_id' form field is not a record id",
            None,
        );
    };
    let target = ReplaceTarget {
        slug,
        id: target_id,
    };
    let pipeline = state.pipeline;
    let outcome =
        tokio::task::spawn_blocking(move || pipeline.replace_web_article(&url, &target)).await;
    let outcome = match outcome {
        Ok(result) => result,
        Err(_) => return request_internal_error(&headers, &state.settings),
    };
    match outcome {
        Ok(outcome) => {
            if wants_html(&headers) {
                return manage_redirect(&state.settings);
            }
            json(StatusCode::CREATED, web_response(&outcome.web))
        }
        Err(exc) => replacement_failed(&headers, &state.settings, &exc),
    }
}

async fn health() -> Response {
    json(StatusCode::OK, serde_json::json!({"status": "ok"}))
}

async fn system_status(State(state): State<AppState>) -> Response {
    let pipeline = state.pipeline;
    let report = tokio::task::spawn_blocking(move || pipeline.status()).await;
    let Ok(Ok(report)) = report else {
        return internal_error();
    };
    json(
        StatusCode::OK,
        StatusResponse {
            ok: report.ok,
            processing: report.processing,
            paper_count: report.paper_count,
            document_count: report.document_count,
            web_count: report.web_count,
            last_build: report.last_build.as_ref().map(build_response),
            data_dir_bytes: report.data_dir_bytes,
            static_dir_bytes: report.static_dir_bytes,
        },
    )
}

// --- AI switches ----------------------------------------------------------------

#[derive(Serialize)]
struct AiPassResponse {
    /// The key a client posts back to switch this pass.
    key: &'static str,
    /// The name a client shows the operator next to the switch.
    label: &'static str,
    enabled: bool,
    /// Whether the operator chose this from the management page. `false` means
    /// the environment default is still in force.
    chosen: bool,
}

#[derive(Serialize)]
struct AiStatusResponse {
    /// Whether an endpoint is configured at all.
    configured: bool,
    /// Whether the configured endpoint answered a recent probe.
    reachable: bool,
    model: String,
    /// Every pass, in display order.
    passes: Vec<AiPassResponse>,
}

fn ai_status_response(panel: &AiPanel) -> AiStatusResponse {
    AiStatusResponse {
        configured: panel.configured,
        reachable: panel.reachable,
        model: panel.model.clone(),
        passes: panel
            .passes
            .iter()
            .map(|state| AiPassResponse {
                key: state.pass.as_str(),
                label: state.pass.label(),
                enabled: state.enabled,
                chosen: state.chosen,
            })
            .collect(),
    }
}

/// `GET /api/system/ai` — the LLM passes and whether the endpoint answers.
///
/// `reachable` is probed, not assumed: an endpoint that cannot be reached is
/// indistinguishable from a missing summary at ingestion time, because every
/// LLM failure is fail-soft.
async fn get_ai(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let pipeline = state.pipeline;
    let panel = tokio::task::spawn_blocking(move || pipeline.ai().panel()).await;
    let Ok(panel) = panel else {
        return request_internal_error(&headers, &state.settings);
    };
    json(StatusCode::OK, ai_status_response(&panel))
}

/// Read the requested switches out of a request body.
///
/// The management page posts a form; API clients post JSON. A pass absent from
/// the body is left alone, so a client can change one switch without restating
/// the others.
fn ai_updates_from_request(
    content_type: &str,
    body: &[u8],
    headers: &HeaderMap,
    settings: &Settings,
) -> Result<Vec<(AiPass, bool)>, Response> {
    if content_type.contains("json") {
        let payload: serde_json::Value = serde_json::from_slice(body).map_err(|_| {
            request_error(
                headers,
                settings,
                StatusCode::BAD_REQUEST,
                "expected a JSON object",
                None,
            )
        })?;
        let serde_json::Value::Object(map) = payload else {
            return Err(request_error(
                headers,
                settings,
                StatusCode::BAD_REQUEST,
                "expected a JSON object of pass names to booleans",
                None,
            ));
        };
        let mut updates = Vec::new();
        for (key, value) in map {
            // Unknown keys are ignored: a client may post a superset.
            let Some(pass) = AiPass::from_key(&key) else {
                continue;
            };
            match value {
                serde_json::Value::Bool(flag) => updates.push((pass, flag)),
                _ => {
                    return Err(request_error(
                        headers,
                        settings,
                        StatusCode::BAD_REQUEST,
                        "each AI pass must be a boolean",
                        None,
                    ))
                }
            }
        }
        Ok(updates)
    } else {
        let pairs = crate::web_fetch::parse_urlencoded_form(body);
        let mut updates = Vec::new();
        for pass in AiPass::ALL {
            // Last value wins. The page posts a hidden "off" for every pass and,
            // when a box is ticked, the checkbox's "on" after it; browsers omit
            // unchecked checkboxes, so an unticked pass posts only "off".
            let Some((_, value)) = pairs.iter().rev().find(|(key, _)| key == pass.as_str()) else {
                continue;
            };
            updates.push((pass, value == "on"));
        }
        Ok(updates)
    }
}

/// `POST /api/system/ai` — store the tickboxes and rebuild the page.
async fn post_ai(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let updates = match ai_updates_from_request(&content_type, &body, &headers, &state.settings) {
        Ok(updates) => updates,
        Err(response) => return response,
    };
    let pipeline = Arc::clone(&state.pipeline);
    let result = tokio::task::spawn_blocking(move || {
        for (pass, enabled) in &updates {
            pipeline
                .ai()
                .set(*pass, *enabled)
                .map_err(|exc| format!("could not store {pass:?}: {exc}"))?;
        }
        // Reachability may have changed while the switches were off; measure
        // again so the rebuilt page is not drawn from a stale probe.
        pipeline.ai().invalidate_probe();
        pipeline
            .rebuild_for_settings("AI settings changed")
            .map_err(|exc| exc.to_string())
    })
    .await;
    match result {
        Ok(Ok(())) => {
            if wants_html(&headers) {
                return manage_redirect(&state.settings);
            }
            let panel = state.pipeline.ai().panel();
            json(StatusCode::OK, ai_status_response(&panel))
        }
        Ok(Err(message)) => request_error(
            &headers,
            &state.settings,
            StatusCode::INTERNAL_SERVER_ERROR,
            &message,
            None,
        ),
        Err(_) => request_internal_error(&headers, &state.settings),
    }
}

/// ``POST /api/system/ai/recheck`` — measure the endpoint again and rebuild.
///
/// The management page is built rather than live: its AI section is drawn when
/// the book is built, so it can go on reporting a model as unreachable long
/// after the model answers again. This is the button that brings it back in
/// line without touching any switch, and it exists for that reason rather than
/// as a second way to save settings.
async fn post_ai_recheck(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let pipeline = Arc::clone(&state.pipeline);
    let result = tokio::task::spawn_blocking(move || {
        // Drop any recorded answer so the rebuild measures rather than reuses.
        pipeline.ai().invalidate_probe();
        pipeline
            .rebuild_for_settings("AI reachability re-checked")
            .map_err(|exc| exc.to_string())
    })
    .await;
    match result {
        Ok(Ok(())) => {
            if wants_html(&headers) {
                return manage_redirect(&state.settings);
            }
            let panel = state.pipeline.ai().panel();
            json(StatusCode::OK, ai_status_response(&panel))
        }
        Ok(Err(message)) => request_error(
            &headers,
            &state.settings,
            StatusCode::INTERNAL_SERVER_ERROR,
            &message,
            None,
        ),
        Err(_) => request_internal_error(&headers, &state.settings),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A hermetic settings value for the error-representation helpers: the
    /// unit tests only exercise parsing and rendering, never the environment.
    fn unit_settings() -> Settings {
        Settings {
            site_title: "Test".to_string(),
            tz: "UTC".to_string(),
            openai_base_url: String::new(),
            openai_api_key: String::new(),
            openai_model: String::new(),
            enable_summarization: Some(false),
            enable_md_cleanup: Some(false),
            enable_cleanup_summary: Some(false),
            enable_meta_repair: Some(false),
            data_dir: PathBuf::from("/tmp/paperflow-unit/data"),
            static_dir: PathBuf::from("/tmp/paperflow-unit/static"),
            api_host: "127.0.0.1".to_string(),
            api_port: 8000,
            max_upload_mb: 50,
            ingest_job_retention_days: 7,
            reader_url: "http://reader:8080".to_string(),
            converter_url: "http://converter:8000".to_string(),
        }
    }

    /// A JSON-client request (no ``Accept: text/html``).
    fn json_headers() -> HeaderMap {
        HeaderMap::new()
    }

    /// A browser form submission (``Accept`` carries ``text/html``).
    fn browser_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::ACCEPT,
            "text/html,application/xhtml+xml".parse().unwrap(),
        );
        headers
    }

    /// The response body as text.
    async fn body_text(response: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body is readable");
        String::from_utf8(bytes.to_vec()).expect("body is UTF-8")
    }

    #[test]
    fn boundary_extraction() {
        assert_eq!(
            boundary_from_content_type("multipart/form-data; boundary=abc123"),
            Some("abc123".to_string())
        );
        assert_eq!(
            boundary_from_content_type("multipart/form-data; name=x; boundary=\"a b\""),
            Some("a b".to_string())
        );
        assert_eq!(
            boundary_from_content_type("multipart/form-data; charset; boundary=abc123"),
            Some("abc123".to_string())
        );
        assert_eq!(boundary_from_content_type("application/json"), None);
    }

    #[test]
    fn multipart_upload_extraction() {
        let body = b"--boundary13\r\nContent-Disposition: form-data; name=\"file\"; filename=\"p.pdf\"\r\nContent-Type: application/pdf\r\n\r\n%PDF-1.4 bytes\r\n--boundary13--\r\n";
        let data = multipart_upload("multipart/form-data; boundary=boundary13", body);
        assert_eq!(data.as_deref(), Some(&b"%PDF-1.4 bytes"[..]));
    }

    #[test]
    fn multipart_ignores_other_fields() {
        let body = b"--b\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nhello\r\n--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.pdf\"\r\n\r\nPDFDATA\r\n--b--\r\n";
        let data = multipart_upload("multipart/form-data; boundary=b", body);
        assert_eq!(data.as_deref(), Some(&b"PDFDATA"[..]));
    }

    #[test]
    fn multipart_missing_file_is_none() {
        let body =
            b"--b\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nhello\r\n--b--\r\n";
        assert!(multipart_upload("multipart/form-data; boundary=b", body).is_none());
        assert!(multipart_upload("application/json", b"--b--").is_none());
    }

    #[test]
    fn url_validation_contract() {
        assert!(validate_article_url("https://example.com/a-post").is_ok());
        assert!(validate_article_url("http://example.com").is_ok());
        assert!(validate_article_url("ftp://example.com/x").is_err());
        assert!(validate_article_url("not a url").is_err());
        assert!(validate_article_url("   ").is_err());
        assert!(validate_article_url("").is_err());
    }

    #[test]
    fn title_form_parsing() {
        let headers = json_headers();
        let settings = unit_settings();
        // Form path: last value wins, whitespace trimmed.
        let body = b"title=First&title=Second";
        assert_eq!(
            title_from_request(
                "application/x-www-form-urlencoded",
                body,
                &headers,
                &settings
            )
            .unwrap(),
            "Second"
        );
        // Missing field -> empty (-> "title must not be empty" upstream).
        assert_eq!(
            title_from_request(
                "application/x-www-form-urlencoded",
                b"other=1",
                &headers,
                &settings
            )
            .unwrap(),
            ""
        );
        // JSON path.
        assert_eq!(
            title_from_request(
                "application/json",
                br#"{"title": " New "}"#,
                &headers,
                &settings
            )
            .unwrap(),
            "New"
        );
        // Non-string JSON title -> 400.
        assert!(
            title_from_request("application/json", br#"{"title": 42}"#, &headers, &settings)
                .is_err()
        );
        // Malformed JSON -> 400.
        assert!(title_from_request("application/json", b"{", &headers, &settings).is_err());
    }

    #[tokio::test]
    async fn error_pages_are_html_for_browsers_and_json_for_clients() {
        let settings = unit_settings();
        let browser = browser_headers();

        // A browser gets the themed page, still carrying the real status.
        let response = request_error(
            &browser,
            &settings,
            StatusCode::CONFLICT,
            "an identical PDF is already stored as my-paper",
            Some("/papers/my-paper.html"),
        );
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let html = body_text(response).await;
        assert!(html.contains("Already in the library"));
        assert!(html.contains("an identical PDF is already stored as my-paper"));
        assert!(html.contains("http://reader:8080/papers/my-paper.html"));
        assert!(html.contains("http://reader:8080/manage.html"));
        assert!(html.contains("http://reader:8080/theme/style.css"));
        // The page reuses the book's chrome, so it is styled without new CSS.
        assert!(html.contains("<main id=\"content\">"));
        assert!(html.contains("<header id=\"menu-bar\">"));
        assert!(html.starts_with("<!doctype html>"));
        assert!(html.ends_with("</html>\n"));

        // A JSON client keeps the documented detail body.
        let response = request_error(
            &json_headers(),
            &settings,
            StatusCode::CONFLICT,
            "an identical PDF is already stored as my-paper",
            Some("/papers/my-paper.html"),
        );
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = body_text(response).await;
        assert!(body.starts_with('{'));
        assert!(body.contains("\"detail\""));
    }

    #[tokio::test]
    async fn error_pages_escape_the_message() {
        let settings = unit_settings();
        let response = html_error(
            &settings,
            StatusCode::BAD_REQUEST,
            "could not read <script>alert(1)</script>",
            None,
            None,
        );
        let body = body_text(response).await;
        assert!(!body.contains("<script>"));
        assert!(body.contains("&lt;script&gt;"));
    }
}
