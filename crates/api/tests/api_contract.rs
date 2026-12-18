//! End-to-end HTTP contract tests for the API (tower oneshot, no network).
//!
//! Port of `backend/tests/test_api.py`: web-article fetching is injected via
//! the `web_fetcher` hook; site builds run the in-process generator against
//! the conftest workdir tree. Every status code, detail string and JSON shape
//! assertion mirrors the Python suite.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use common::{
    build_pdf, make_workdir, ok_conversion, test_settings, FakeConverterTransport, SAMPLE_LINES,
};
use http_body_util::BodyExt;
use paperflow_api::api::{self, Api};
use paperflow_api::converter::ConverterClient;
use paperflow_api::orchestrator::WebFetcher;
use paperflow_core::models::FetchedArticle;
use serde_json::{json, Value};

// --- Harness ---------------------------------------------------------------------

/// The stub fetcher the Python tests inject: always succeeds with "My Article".
struct ArticleFetcher;

impl WebFetcher for ArticleFetcher {
    fn fetch(&self, url: &str) -> (Option<FetchedArticle>, String) {
        (
            Some(FetchedArticle {
                url: url.to_string(),
                title: "My Article".to_string(),
                body_markdown: "## Heading\n\nSome extracted body text.".to_string(),
                fetched_at: "2026-01-01T00:00:00Z".to_string(),
            }),
            String::new(),
        )
    }
}

/// The failing fetcher: every URL is unreachable.
struct FailingFetcher;

impl WebFetcher for FailingFetcher {
    fn fetch(&self, _url: &str) -> (Option<FetchedArticle>, String) {
        (None, "could not reach host".to_string())
    }
}

/// Build the app around a fresh workdir and run the lifespan startup hook
/// (the Python `with TestClient(app)` context does the same).
fn setup(fetcher: Option<Arc<dyn WebFetcher>>) -> (tempfile::TempDir, Api) {
    setup_with(fetcher, None)
}

/// Like [`setup`], but with an injected converter client (document tests).
/// `None` builds the real client against `CONVERTER_URL`, which no contract
/// test may rely on.
fn setup_with(
    fetcher: Option<Arc<dyn WebFetcher>>,
    converter: Option<Arc<ConverterClient>>,
) -> (tempfile::TempDir, Api) {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let settings = test_settings(&workdir);
    let api = api::create_app(settings, fetcher, converter).unwrap();
    api.pipeline.ensure_initial_book();
    (temp, api)
}

/// Run the uploads a browser form queued.
///
/// Production hands them to a background worker; a contract test builds the
/// app without one, and a paper is only recorded as stored once its job has
/// actually run. Draining here leaves the library in the state it was in when
/// the upload still ran inside the request, which is what these assertions are
/// about — the queueing itself is covered separately.
fn drain(api: &Api) -> usize {
    // The retention window matches the configuration default; these tests
    // are about the queue, not about job history.
    paperflow_api::ingest_jobs::drain_pending(
        &api.pipeline,
        &api.db,
        &api.queue,
        api.settings.ingest_job_retention_days,
    )
}

async fn send(app: &axum::Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = tower::ServiceExt::oneshot(app.clone(), request)
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

fn json_body(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|e| panic!("invalid JSON body: {e}"))
}

fn empty_request(method: Method, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap()
}

fn json_request(method: Method, uri: &str, value: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(value.to_string()))
        .unwrap()
}

fn form_request(uri: &str, pairs: &[(&str, &str)]) -> Request<Body> {
    let body = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs.iter().copied())
        .finish();
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap()
}

/// A form submission from the management page: a browser sends
/// `Accept: text/html`, so a failure must answer with the HTML error page.
fn form_request_with_html(uri: &str, pairs: &[(&str, &str)]) -> Request<Body> {
    let mut request = form_request(uri, pairs);
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    request
}

/// The replacement form's action from an HTML duplicate page.
fn offer_action(page: &str) -> Option<String> {
    page.split_once("<form method=\"post\" action=\"")
        .and_then(|(_, rest)| rest.split('"').next())
        .map(str::to_string)
}

fn upload_request(pdf: &[u8], filename: &str) -> Request<Body> {
    let boundary = "----paperflowtestboundary7654321";
    let mut body: Vec<u8> = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/pdf\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(pdf);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    Request::builder()
        .method(Method::POST)
        .uri("/api/papers/upload")
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap()
}

async fn upload(app: &axum::Router, pdf: &[u8], name: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    send(app, upload_request(pdf, name)).await
}

/// A document upload request: same multipart shape as papers, targeting
/// `/api/documents/upload`. The part content type is deliberately generic —
/// the extension in the filename drives the pipeline, never the MIME type.
fn document_upload_request(bytes: &[u8], filename: &str) -> Request<Body> {
    let boundary = "----paperflowtestboundary7654321";
    let mut body: Vec<u8> = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    Request::builder()
        .method(Method::POST)
        .uri("/api/documents/upload")
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap()
}

async fn upload_document(
    app: &axum::Router,
    bytes: &[u8],
    name: &str,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    send(app, document_upload_request(bytes, name)).await
}

/// App with a scripted converter transport (document tests).
fn doc_setup(responses: Vec<Result<(u16, String), String>>) -> (tempfile::TempDir, Api) {
    let transport = FakeConverterTransport::new(responses);
    let concrete: Arc<FakeConverterTransport> = Arc::clone(&transport);
    let dyn_transport: Arc<dyn paperflow_api::converter::ConverterTransport> = concrete;
    let client = Arc::new(ConverterClient::with_transport(
        "http://converter.test",
        dyn_transport,
    ));
    setup_with(None, Some(client))
}

fn article(url: &str, title: &str) -> FetchedArticle {
    FetchedArticle {
        url: url.to_string(),
        title: title.to_string(),
        body_markdown: "## Heading\n\nSome extracted body text.".to_string(),
        fetched_at: "2026-01-01T00:00:00Z".to_string(),
    }
}

// --- Papers ----------------------------------------------------------------------

#[tokio::test]
async fn upload_publishes_and_lists() {
    let (_temp, api) = setup(None);
    let pdf = build_pdf(
        &SAMPLE_LINES,
        Some("Attention Is All You Need"),
        Some("A. Singh"),
    );

    let (status, _headers, body) = upload(&api.router, &pdf, "paper.pdf").await;
    assert_eq!(status, StatusCode::CREATED);
    let created = json_body(&body);
    assert_eq!(created["title"], "Attention Is All You Need");
    assert_eq!(created["doi"], "10.1234/abc.def.2017.001");
    assert_eq!(created["has_summary"], false);
    assert_eq!(
        created["reader_url"],
        format!("/papers/{}.html", created["slug"].as_str().unwrap())
    );

    let (status, _headers, body) =
        send(&api.router, empty_request(Method::GET, "/api/papers")).await;
    assert_eq!(status, StatusCode::OK);
    let listed = json_body(&body);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["slug"], created["slug"]);

    let uri = format!("/api/papers/{}", created["slug"].as_str().unwrap());
    let (status, _headers, body) = send(&api.router, empty_request(Method::GET, &uri)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["slug"], created["slug"]);
}

#[tokio::test]
async fn get_unknown_paper_404() {
    let (_temp, api) = setup(None);
    let (status, _headers, _body) =
        send(&api.router, empty_request(Method::GET, "/api/papers/nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn duplicate_doi_409_with_existing() {
    let (_temp, api) = setup(None);
    let pdf = build_pdf(&SAMPLE_LINES, None, None);

    let (status, _headers, body) = upload(&api.router, &pdf, "paper.pdf").await;
    assert_eq!(status, StatusCode::CREATED);
    let first = json_body(&body);

    // A *different* PDF that carries the same DOI: the byte-identity dedup
    // must not fire, so the DOI check is what answers 409. Re-uploading the
    // very same bytes is covered by duplicate_bytes_409.
    let other_lines = [
        "Attention Is All You Need (revision)",
        "A. Singh, B. Lee",
        "2017",
        "DOI: 10.1234/abc.def.2017.001",
        "Proceedings of the 5th Cool Conference",
        "An extra body line.",
    ];
    let other = build_pdf(&other_lines, None, None);
    assert_ne!(other, pdf, "the fixture must differ in bytes");

    let (status, _headers, body) = upload(&api.router, &other, "again.pdf").await;
    assert_eq!(status, StatusCode::CONFLICT);
    let body = json_body(&body);
    assert_eq!(body["existing"]["slug"], first["slug"]);
    assert!(body["detail"].as_str().unwrap().contains("DOI"));

    let (_status, _headers, body) =
        send(&api.router, empty_request(Method::GET, "/api/papers")).await;
    assert_eq!(json_body(&body).as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn duplicate_bytes_409_without_a_doi() {
    // The regression this fixes: a paper whose metadata carries no DOI used to
    // be ingested twice (the slug just gained a `-2` suffix), so re-uploading
    // an already-uploaded paper from the management page looked like a success.
    let (_temp, api) = setup(None);
    let lines = ["No DOI Here", "A. Singh", "2017", "Some body text."];
    let pdf = build_pdf(&lines, None, None);

    let (status, _headers, body) = upload(&api.router, &pdf, "paper.pdf").await;
    assert_eq!(status, StatusCode::CREATED);
    let first = json_body(&body);
    assert_eq!(first["doi"], "", "the fixture must carry no DOI");

    let (status, _headers, body) = upload(&api.router, &pdf, "again.pdf").await;
    assert_eq!(status, StatusCode::CONFLICT);
    let body = json_body(&body);
    assert_eq!(body["existing"]["slug"], first["slug"]);
    assert!(body["detail"]
        .as_str()
        .unwrap()
        .contains(&first["slug"].as_str().unwrap().to_string()));

    let (_status, _headers, body) =
        send(&api.router, empty_request(Method::GET, "/api/papers")).await;
    assert_eq!(json_body(&body).as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn duplicate_bytes_409_is_html_for_a_browser_form() {
    // The management page posts a plain form: a duplicate must answer with a
    // readable page, not a JSON blob and not a 303 that hides the failure.
    let (_temp, api) = setup(None);
    let lines = ["No DOI Here Either", "A. Singh", "2017", "Some body text."];
    let pdf = build_pdf(&lines, None, None);

    let mut request = upload_request(&pdf, "paper.pdf");
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, _headers, _body) = send(&api.router, request).await;
    // The success path is unchanged: a browser form post still redirects.
    assert_eq!(status, StatusCode::SEE_OTHER);
    // ...but it now queues rather than publishing inline, and the digest that
    // makes the second upload a duplicate is only recorded once the job runs.
    drain(&api);

    let mut request = upload_request(&pdf, "again.pdf");
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, headers, body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/html")));
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("Already in the library"));
    assert!(body.contains("/manage.html"));
}

#[tokio::test]
async fn a_browser_upload_answers_at_once_and_reports_on_a_job_page() {
    // The reported problem: with the AI passes on, publishing takes minutes and
    // the browser had nothing to show while it did. The form now answers
    // straight away and points at a page that says what is happening.
    let (_temp, api) = setup(None);
    let lines = ["Queued Paper", "A. Singh", "2017", "Some body text."];
    let pdf = build_pdf(&lines, None, None);

    let mut request = upload_request(&pdf, "paper.pdf");
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, headers, _body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("the redirect names the job page")
        .to_string();
    // Absolute, because the reader is a different origin from the API.
    let path = location
        .split_once("/api/ingest/jobs/")
        .expect("the redirect points at a job")
        .1;

    // Before the job runs the page says so, and asks to be reloaded: that
    // reload is the whole of the polling, with no JavaScript involved.
    let (status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/ingest/jobs/{path}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let page = String::from_utf8(body.to_vec()).unwrap();
    assert!(page.contains("Waiting to start"), "{page}");
    assert!(page.contains("http-equiv=\"refresh\""), "{page}");
    assert!(!page.contains("<script"), "{page}");
    // The paper is not published yet: the work is still queued.
    assert!(api.db.list_papers().unwrap().is_empty());

    // Once it runs, the same page reports the outcome and stops refreshing.
    assert_eq!(drain(&api), 1);
    let (_status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/ingest/jobs/{path}")),
    )
    .await;
    let page = String::from_utf8(body.to_vec()).unwrap();
    assert!(page.contains("Published"), "{page}");
    assert!(
        !page.contains("http-equiv=\"refresh\""),
        "a finished page must stop asking to be reloaded"
    );
    assert_eq!(api.db.list_papers().unwrap().len(), 1);
}

#[tokio::test]
async fn a_browser_replacement_is_queued_like_an_upload() {
    // The reported problem: replacing a stored paper ran the whole pipeline
    // inside the request, so the browser waited minutes and then landed on
    // Manage with no word about what had happened. A replacement is the same
    // wait as an upload, so it takes the same path.
    let (_temp, api) = setup(None);
    let pdf = build_pdf(
        &["Replaced Paper", "A. Singh", "2017", "Some body text."],
        None,
        None,
    );

    let mut upload = upload_request(&pdf, "paper.pdf");
    upload
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, _headers, _body) = send(&api.router, upload).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(drain(&api), 1);
    assert_eq!(api.db.list_papers().unwrap().len(), 1);

    // The same bytes again are answered inline as a duplicate, offering to
    // replace: the digest is known before any work starts.
    let mut again = upload_request(&pdf, "paper.pdf");
    again
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, _headers, body) = send(&api.router, again).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let offered = String::from_utf8(body.to_vec()).unwrap();
    let action = offered
        .split_once("<form method=\"post\" action=\"")
        .and_then(|(_, rest)| rest.split('"').next())
        .map(str::to_string)
        .expect("the duplicate page offers a replacement");
    let key = offered
        .split_once("name=\"key\" value=\"")
        .and_then(|(_, rest)| rest.split('"').next())
        .map(str::to_string)
        .expect("the offer carries the stashed upload");

    // Choosing Replace answers at once and points at a job page.
    let (status, headers, _body) = send(
        &api.router,
        form_request_with_html(&action, &[("key", key.as_str())]),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("the redirect names the job page")
        .to_string();
    let path = location
        .split_once("/api/ingest/jobs/")
        .expect("the redirect points at a job")
        .1
        .to_string();

    let (_status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/ingest/jobs/{path}")),
    )
    .await;
    let page = String::from_utf8(body.to_vec()).unwrap();
    assert!(page.contains("Waiting to start"), "{page}");
    assert!(page.contains("http-equiv=\"refresh\""), "{page}");

    // And once it runs the replacement is in place, on that same page.
    assert_eq!(drain(&api), 1);
    let (_status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/ingest/jobs/{path}")),
    )
    .await;
    let page = String::from_utf8(body.to_vec()).unwrap();
    assert!(page.contains("Published"), "{page}");
    assert_eq!(api.db.list_papers().unwrap().len(), 1);
}

// --- Job history retention -------------------------------------------------------------------

#[tokio::test]
async fn job_history_is_pruned_and_a_pruned_jobs_page_answers_404() {
    // Terminal jobs are history: a status page is read once, shortly after
    // the job finishes, so old rows are pruned after the retention window
    // (the config default, a week) instead of accumulating without bound.
    let (_temp, api) = setup(None);
    let pdf = build_pdf(&["Pruned History Paper", "Some body text."], None, None);

    // An old terminal job, crafted through the public database methods with
    // a `finished_at` years in the past.
    let old = api
        .db
        .insert_ingest_job("paper", "2020-01-01T00:00:00Z")
        .unwrap();
    api.db
        .finish_ingest_job(old, "done", "2020-01-02T00:00:00Z", "ancient-paper", "")
        .unwrap();

    // A real upload goes through the queue and runs on drain; the job
    // completion prunes, so the old row is gone by the time it finishes.
    let mut upload = upload_request(&pdf, "paper.pdf");
    upload
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, headers, _body) = send(&api.router, upload).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let fresh = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("the redirect names the job page")
        .split_once("/api/ingest/jobs/")
        .expect("the redirect points at a job")
        .1
        .to_string();

    assert_eq!(drain(&api), 1);

    // The recent job's page still renders…
    let (status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/ingest/jobs/{fresh}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let page = String::from_utf8(body.to_vec()).unwrap();
    assert!(page.contains("Published"), "{page}");

    // …and the pruned one's page 404s.
    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/ingest/jobs/{old}")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// --- Stale replacement confirmations --------------------------------------------------------

#[tokio::test]
async fn a_stale_queued_replacement_fails_and_the_newer_paper_survives() {
    // The audit's scenario on the queued path: a confirmation left open while
    // the original is deleted and its slug taken by a different paper. The
    // queued replacement carries the bound identity, the worker refuses it,
    // and the newer paper survives.
    let (_temp, api) = setup(None);
    let first = build_pdf(
        &["Stale Target Paper", "first body text"],
        Some("Stale Target Paper"),
        None,
    );
    let mut upload = upload_request(&first, "paper.pdf");
    upload
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, _headers, _body) = send(&api.router, upload).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(drain(&api), 1);
    let papers = api.db.list_papers().unwrap();
    assert_eq!(papers.len(), 1);
    let slug = papers[0].slug.clone();

    // The same bytes again are answered inline as a duplicate with an offer.
    let mut again = upload_request(&first, "paper.pdf");
    again
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, _headers, body) = send(&api.router, again).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let page = String::from_utf8(body.to_vec()).unwrap();
    let key = hidden_field(&page, "key").expect("the offer carries the stashed upload");

    // The original is deleted and a different paper takes its slug.
    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::DELETE, &format!("/api/papers/{slug}")),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let second = build_pdf(
        &["Stale Target Paper", "second body text"],
        Some("Stale Target Paper"),
        None,
    );
    let mut upload2 = upload_request(&second, "paper.pdf");
    upload2
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, _headers, _body) = send(&api.router, upload2).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(drain(&api), 1);
    let papers = api.db.list_papers().unwrap();
    assert_eq!(papers.len(), 1);
    assert_eq!(papers[0].slug, slug, "the fixture must reuse the slug");

    // The stale confirmation queues a replacement job like any other …
    let (status, headers, _body) = send(
        &api.router,
        form_request_with_html(
            &format!("/api/papers/{slug}/replace"),
            &[("key", key.as_str())],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let path = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("the redirect names the job page")
        .split_once("/api/ingest/jobs/")
        .expect("the redirect points at a job")
        .1
        .to_string();

    // … and the worker refuses it: the job fails saying the target changed,
    // while the newer paper survives row and digest alike.
    assert_eq!(drain(&api), 1);
    let job = api
        .db
        .ingest_job(path.parse().unwrap())
        .unwrap()
        .expect("the job exists");
    assert_eq!(job.status, "failed");
    assert!(
        job.message.contains("has changed"),
        "unexpected message: {}",
        job.message
    );
    let papers = api.db.list_papers().unwrap();
    assert_eq!(papers.len(), 1);
    let dup = api.pipeline.process_paper(&second).unwrap_err();
    assert!(
        matches!(
            dup,
            paperflow_api::orchestrator::PipelineError::DuplicateDigestPaper(_)
        ),
        "{dup:?}"
    );
}

#[tokio::test]
async fn a_stale_document_confirmation_is_refused_and_the_newer_document_survives() {
    // The stash flow end to end: the offer binds the confirmation to the
    // stored row, and a confirmation left open across a delete-and-reuse is
    // refused with 409 instead of destroying the newer item.
    let (_temp, api) = doc_setup(vec![]);
    let bytes = b"# Note\n\nfirst body\n".to_vec();
    let (status, _headers, body) = upload_document(&api.router, &bytes, "note.md").await;
    assert_eq!(status, StatusCode::CREATED);
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    // Identical bytes again, from a browser: 409 with a replacement offer.
    let mut again = document_upload_request(&bytes, "note.md");
    again
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, _headers, body) = send(&api.router, again).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let page = String::from_utf8(body.to_vec()).unwrap();
    let action = offer_action(&page).expect("the duplicate page offers a replacement");
    let key = hidden_field(&page, "key").expect("the offer carries the stashed upload");

    // The original is deleted and a different document takes its slug.
    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::DELETE, &format!("/api/documents/{slug}")),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let newer = b"second body text\n".to_vec();
    let (status, _headers, body) = upload_document(&api.router, &newer, "note.txt").await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        json_body(&body)["slug"].as_str().unwrap(),
        slug,
        "the fixture must reuse the slug"
    );

    // The stale confirmation is refused …
    let (status, _headers, _body) =
        send(&api.router, form_request(&action, &[("key", key.as_str())])).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // … and the newer document survives, digest included.
    let (status, _headers, _body) = upload_document(&api.router, &newer, "whatever.txt").await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "the newer item's digest must survive"
    );
    let (status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/documents/{slug}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["slug"].as_str().unwrap(), slug);
}

#[tokio::test]
async fn a_stale_web_confirmation_is_refused_and_the_newer_article_survives() {
    // The web replace has no stash, so the duplicate page posts the stored
    // row's identity as a hidden field; a stale confirmation is refused with
    // 409, and one without the identity field at all is a bad request.
    let (_temp, api) = setup(Some(Arc::new(ArticleFetcher)));
    let (status, _headers, body) = send(
        &api.router,
        json_request(
            Method::POST,
            "/api/web",
            json!({"url": "https://example.com/first"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    // The duplicate page binds its confirmation to the stored row.
    let mut dup = json_request(
        Method::POST,
        "/api/web",
        json!({"url": "https://example.com/first"}),
    );
    dup.headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, _headers, body) = send(&api.router, dup).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let page = String::from_utf8(body.to_vec()).unwrap();
    let url_field = hidden_field(&page, "url").expect("the offer carries the URL");
    let target_created =
        hidden_field(&page, "target_created").expect("the offer binds the row identity");

    // The original is deleted and a different article takes its slug.
    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::DELETE, &format!("/api/web/{slug}")),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _headers, body) = send(
        &api.router,
        json_request(
            Method::POST,
            "/api/web",
            json!({"url": "https://example.com/second"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        json_body(&body)["slug"].as_str().unwrap(),
        slug,
        "the fixture must reuse the slug"
    );

    // The stale confirmation is refused …
    let (status, _headers, _body) = send(
        &api.router,
        form_request(
            &format!("/api/web/{slug}/replace"),
            &[
                ("url", url_field.as_str()),
                ("target_created", target_created.as_str()),
            ],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // … and the newer article survives.
    let (status, _headers, body) = send(&api.router, empty_request(Method::GET, "/api/web")).await;
    assert_eq!(status, StatusCode::OK);
    let listed = json_body(&body);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["url"], "https://example.com/second");

    // A confirmation without the identity field is a bad request: the
    // endpoint cannot tell stale from fresh without it.
    let (status, _headers, _body) = send(
        &api.router,
        form_request(
            &format!("/api/web/{slug}/replace"),
            &[("url", "https://example.com/first")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_queued_upload_that_is_a_duplicate_is_said_on_its_own_page() {
    // A byte-identical re-upload is answered inline (see the tests above), but a
    // different PDF carrying the same DOI is only found once the pipeline runs,
    // so the job page has to carry that outcome.
    let (_temp, api) = setup(None);
    let first = build_pdf(
        &SAMPLE_LINES,
        Some("Attention Is All You Need"),
        Some("A. Singh, B. Lee"),
    );
    let (status, _headers, body) = upload(&api.router, &first, "first.pdf").await;
    assert_eq!(status, StatusCode::CREATED);
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    // A different PDF with the same DOI: the digest differs, so this is queued.
    let second = build_pdf(
        &[
            "Attention Is All You Need",
            "A. Singh, B. Lee",
            "2017",
            "DOI: 10.1234/abc.def.2017.001",
            "Proceedings of the 5th Cool Conference",
            "An extra body line.",
        ],
        Some("Attention Is All You Need"),
        Some("A. Singh, B. Lee"),
    );
    assert_ne!(second, first, "the fixture must differ in bytes");
    let mut request = upload_request(&second, "second.pdf");
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, headers, _body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let path = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("the redirect names the job page")
        .split_once("/api/ingest/jobs/")
        .expect("the redirect points at a job")
        .1
        .to_string();

    drain(&api);
    let (_status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/ingest/jobs/{path}")),
    )
    .await;
    let page = String::from_utf8(body.to_vec()).unwrap();
    assert!(page.contains("Not published"), "{page}");
    assert!(
        page.contains(&slug),
        "the page must name what is already there"
    );
    // Only the one paper: the duplicate was not published a second time.
    assert_eq!(api.db.list_papers().unwrap().len(), 1);
}

/// The value of a hidden input, so a test can play the part of the browser
/// pressing a button on a page the backend rendered.
fn hidden_field(html: &str, name: &str) -> Option<String> {
    let marker = format!("name=\"{name}\" value=\"");
    let start = html.find(&marker)? + marker.len();
    let end = start + html[start..].find('"')?;
    Some(html[start..end].to_string())
}

/// Upload a duplicate from the management page and return the conflict page.
async fn duplicate_page(api: &axum::Router, pdf: &[u8]) -> String {
    let mut request = upload_request(pdf, "again.pdf");
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, _headers, body) = send(api, request).await;
    assert_eq!(status, StatusCode::CONFLICT);
    String::from_utf8(body.to_vec()).unwrap()
}

#[tokio::test]
async fn a_duplicate_page_offers_to_replace_the_stored_item() {
    // A browser will not repopulate a file input, so the only way to offer an
    // overwrite from a zero-JS page is to hold the bytes and post a key back.
    let (_temp, api) = setup(None);
    let lines = ["Replace Me", "A. Singh", "2017", "Some body text."];
    let pdf = build_pdf(&lines, None, None);

    let (status, _headers, body) = upload(&api.router, &pdf, "paper.pdf").await;
    assert_eq!(status, StatusCode::CREATED);
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let page = duplicate_page(&api.router, &pdf).await;
    assert!(page.contains("Replace the existing item"));
    assert!(
        page.contains(&format!("/api/papers/{slug}/replace")),
        "the form must post to the stored item's own endpoint"
    );
    let key = hidden_field(&page, "key").expect("the page carries a stash key");
    assert!(!key.is_empty());
    // The page has to be honest that replacing removes the stored item.
    assert!(page.contains("removes the item above"));
}

#[tokio::test]
async fn pressing_replace_stores_the_upload_that_was_rejected() {
    let (_temp, api) = setup(None);
    let lines = ["Press Replace", "A. Singh", "2017", "Some body text."];
    let pdf = build_pdf(&lines, None, None);

    let (status, _headers, body) = upload(&api.router, &pdf, "paper.pdf").await;
    assert_eq!(status, StatusCode::CREATED);
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let page = duplicate_page(&api.router, &pdf).await;
    let key = hidden_field(&page, "key").expect("a stash key");

    let (status, _headers, _body) = send(
        &api.router,
        form_request(
            &format!("/api/papers/{slug}/replace"),
            &[("key", key.as_str())],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // One paper in, one paper out: the replacement replaced.
    let (_status, _headers, body) =
        send(&api.router, empty_request(Method::GET, "/api/papers")).await;
    let papers = json_body(&body);
    assert_eq!(papers.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_replacement_key_works_only_once() {
    // Single use keeps a stale page from re-running an ingestion, and stops an
    // entry lingering past its TTL.
    let (_temp, api) = setup(None);
    let lines = ["Use Me Once", "A. Singh", "2017", "Some body text."];
    let pdf = build_pdf(&lines, None, None);

    let (status, _headers, body) = upload(&api.router, &pdf, "paper.pdf").await;
    assert_eq!(status, StatusCode::CREATED);
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let page = duplicate_page(&api.router, &pdf).await;
    let key = hidden_field(&page, "key").expect("a stash key");

    let first = send(
        &api.router,
        form_request(
            &format!("/api/papers/{slug}/replace"),
            &[("key", key.as_str())],
        ),
    )
    .await;
    assert_eq!(first.0, StatusCode::CREATED);

    let second = send(
        &api.router,
        form_request(
            &format!("/api/papers/{slug}/replace"),
            &[("key", key.as_str())],
        ),
    )
    .await;
    assert_eq!(second.0, StatusCode::GONE, "the key is spent");
}

#[tokio::test]
async fn replacing_without_a_stashed_upload_says_so() {
    let (_temp, api) = setup(None);
    let (status, _headers, body) = send(
        &api.router,
        form_request(
            "/api/papers/never-stored/replace",
            &[("key", "not-a-real-key")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
    assert!(json_body(&body)["detail"]
        .as_str()
        .unwrap()
        .contains("upload it again"));
}

#[tokio::test]
async fn a_duplicate_article_page_posts_the_url_back() {
    // An article needs no stash: the URL is text, so the browser can resend it.
    let (_temp, api) = setup(Some(Arc::new(ArticleFetcher)));
    let url = "https://example.com/replace-me";
    let (_status, _headers, body) = send(
        &api.router,
        json_request(Method::POST, "/api/web", json!({"url": url})),
    )
    .await;
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let mut request = form_request("/api/web", &[("url", url)]);
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, _headers, body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let page = String::from_utf8(body.to_vec()).unwrap();
    assert!(page.contains("Replace the existing item"));
    assert!(page.contains(&format!("/api/web/{slug}/replace")));
    assert_eq!(
        hidden_field(&page, "url").as_deref(),
        Some(url),
        "the form re-posts the URL rather than a stash key"
    );
}

#[tokio::test]
async fn replacing_an_article_fetches_it_again() {
    let (_temp, api) = setup(Some(Arc::new(ArticleFetcher)));
    let url = "https://example.com/replace-again";
    let (_status, _headers, body) = send(
        &api.router,
        json_request(Method::POST, "/api/web", json!({"url": url})),
    )
    .await;
    let created = json_body(&body);
    let slug = created["slug"].as_str().unwrap().to_string();
    let target_created = created["created_at"].as_str().unwrap().to_string();

    // The replacement is bound to the stored row's identity: the duplicate
    // page posts `target_created` alongside the URL, and so does any client.
    let (status, _headers, _body) = send(
        &api.router,
        form_request(
            &format!("/api/web/{slug}/replace"),
            &[("url", url), ("target_created", target_created.as_str())],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (_status, _headers, body) = send(&api.router, empty_request(Method::GET, "/api/web")).await;
    assert_eq!(json_body(&body).as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn non_pdf_upload_is_400() {
    // The management form's `accept` attribute is advisory, so the backend
    // enforces the PDF contract on the bytes themselves.
    let (_temp, api) = setup(None);
    let (status, _headers, body) = upload(&api.router, b"plain text, not a pdf", "paper.pdf").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(json_body(&body)["detail"]
        .as_str()
        .unwrap()
        .contains("not a PDF"));
}

#[tokio::test]
async fn corrupt_pdf_400() {
    let (_temp, api) = setup(None);
    let (status, _headers, _body) = upload(&api.router, b"not a pdf", "paper.pdf").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn empty_upload_400() {
    let (_temp, api) = setup(None);
    let (status, _headers, _body) = upload(&api.router, b"", "paper.pdf").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn upload_over_size_413() {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let mut settings = test_settings(&workdir);
    settings.max_upload_mb = 1;
    let api = api::create_app(settings, None, None).unwrap();
    api.pipeline.ensure_initial_book();

    let (status, _headers, _body) =
        upload(&api.router, &vec![b'x'; 1024 * 1024 + 1], "big.pdf").await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn build_failure_500_not_published() {
    // Delete the live theme CSS: the in-process build fails with a
    // GenerationError, which the API surfaces as a 500.
    let (_temp, api) = setup(None);
    std::fs::remove_file(api.settings.static_dir.join("theme").join("style.css")).unwrap();

    let (status, _headers, _body) = upload(
        &api.router,
        &build_pdf(&["Fails", "body"], None, None),
        "paper.pdf",
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    let (_status, _headers, body) =
        send(&api.router, empty_request(Method::GET, "/api/papers")).await;
    assert_eq!(json_body(&body), json!([]));

    let (_status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, "/api/system/status"),
    )
    .await;
    let status = json_body(&body);
    assert_eq!(status["ok"], false);
    assert_eq!(status["last_build"]["status"], "error");
}

#[tokio::test]
async fn delete_204_then_404() {
    let (_temp, api) = setup(None);
    let (_status, _headers, body) = upload(
        &api.router,
        &build_pdf(&["Deletable", "body"], None, None),
        "paper.pdf",
    )
    .await;
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let uri = format!("/api/papers/{slug}");
    let (status, _headers, _body) = send(&api.router, empty_request(Method::DELETE, &uri)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _headers, _body) = send(&api.router, empty_request(Method::GET, &uri)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _headers, _body) = send(&api.router, empty_request(Method::DELETE, &uri)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// --- Web articles ------------------------------------------------------------------

#[tokio::test]
async fn publish_list_get_delete() {
    let (_temp, api) = setup(Some(Arc::new(ArticleFetcher)));

    let (status, _headers, body) = send(
        &api.router,
        json_request(
            Method::POST,
            "/api/web",
            json!({"url": "https://example.com/a-post"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let published = json_body(&body);
    assert_eq!(published["url"], "https://example.com/a-post");
    assert_eq!(published["title"], "My Article");
    assert_eq!(published["slug"], "my-article");
    assert_eq!(published["reader_url"], "/web/my-article.html");

    let (_status, _headers, body) = send(&api.router, empty_request(Method::GET, "/api/web")).await;
    let listed = json_body(&body);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["slug"], published["slug"]);

    let uri = format!("/api/web/{}", published["slug"].as_str().unwrap());
    let (status, _headers, _body) = send(&api.router, empty_request(Method::GET, &uri)).await;
    assert_eq!(status, StatusCode::OK);

    let (status, _headers, _body) = send(&api.router, empty_request(Method::DELETE, &uri)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _headers, _body) = send(&api.router, empty_request(Method::GET, &uri)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _headers, _body) = send(&api.router, empty_request(Method::DELETE, &uri)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn duplicate_url_409_with_existing() {
    let (_temp, api) = setup(Some(Arc::new(ArticleFetcher)));
    let url = "https://example.com/dup";

    let (_status, _headers, body) = send(
        &api.router,
        json_request(Method::POST, "/api/web", json!({"url": url})),
    )
    .await;
    let first = json_body(&body);

    let (status, _headers, body) = send(
        &api.router,
        json_request(Method::POST, "/api/web", json!({"url": url})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let body = json_body(&body);
    assert_eq!(body["existing"]["slug"], first["slug"]);
    assert!(body["detail"].as_str().unwrap().contains(url));

    let (_status, _headers, body) = send(&api.router, empty_request(Method::GET, "/api/web")).await;
    assert_eq!(json_body(&body).as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn fetch_failure_400() {
    let (_temp, api) = setup(Some(Arc::new(FailingFetcher)));
    let (status, _headers, body) = send(
        &api.router,
        json_request(
            Method::POST,
            "/api/web",
            json!({"url": "https://example.com/down"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(json_body(&body)["detail"]
        .as_str()
        .unwrap()
        .contains("could not reach host"));

    let (_status, _headers, body) = send(&api.router, empty_request(Method::GET, "/api/web")).await;
    assert_eq!(json_body(&body), json!([]));
}

#[tokio::test]
async fn rejects_non_http_url_422() {
    let (_temp, api) = setup(None);
    let (status, _headers, _body) = send(
        &api.router,
        json_request(
            Method::POST,
            "/api/web",
            json!({"url": "ftp://example.com/x"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _headers, _body) = send(
        &api.router,
        json_request(Method::POST, "/api/web", json!({"url": "not a url"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn publish_with_form() {
    let (_temp, api) = setup(Some(Arc::new(ArticleFetcher)));
    let url = "https://example.com/form-post";
    let (status, _headers, body) =
        send(&api.router, form_request("/api/web", &[("url", url)])).await;
    assert_eq!(status, StatusCode::CREATED);
    let body = json_body(&body);
    assert_eq!(body["url"], url);

    let uri = format!("/api/web/{}", body["slug"].as_str().unwrap());
    let (_status, _headers, body) = send(&api.router, empty_request(Method::GET, &uri)).await;
    assert_eq!(json_body(&body)["title"], "My Article");
}

#[tokio::test]
async fn publish_form_bad_url_400_or_422() {
    let (_temp, api) = setup(Some(Arc::new(ArticleFetcher)));

    // No url field at all (or an empty one) is a 400.
    let (status, _headers, _body) = send(&api.router, form_request("/api/web", &[])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _headers, _body) =
        send(&api.router, form_request("/api/web", &[("url", "")])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The http(s) validator applies on the form path just like JSON.
    let (status, _headers, _body) = send(
        &api.router,
        form_request("/api/web", &[("url", "ftp://example.com/x")]),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _headers, _body) =
        send(&api.router, form_request("/api/web", &[("url", "   ")])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (_status, _headers, body) = send(&api.router, empty_request(Method::GET, "/api/web")).await;
    assert_eq!(json_body(&body), json!([]));
}

#[tokio::test]
async fn publish_form_html_accept_303() {
    let (_temp, api) = setup(Some(Arc::new(ArticleFetcher)));
    let url = "https://example.com/form-303";
    let mut request = form_request("/api/web", &[("url", url)]);
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, headers, _body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers[header::LOCATION],
        format!("{}/manage.html", api.settings.reader_url)
    );

    let (_status, _headers, body) = send(&api.router, empty_request(Method::GET, "/api/web")).await;
    assert_eq!(json_body(&body).as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn unknown_web_slug_404() {
    let (_temp, api) = setup(None);
    let (status, _headers, _body) =
        send(&api.router, empty_request(Method::GET, "/api/web/nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _headers, _body) =
        send(&api.router, empty_request(Method::DELETE, "/api/web/nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// --- Documents ---------------------------------------------------------------------------

#[tokio::test]
async fn document_upload_list_get_delete_roundtrip() {
    // Native formats never touch the converter (setup(None) builds the real
    // client; a conversion attempt would fail with 502, not 201).
    let (_temp, api) = setup(None);
    let (status, _headers, body) = upload_document(
        &api.router,
        b"# Team Notes\n\nHello **world**.\n",
        "team-notes.md",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let created = json_body(&body);
    assert_eq!(created["slug"], "team-notes");
    assert_eq!(created["title"], "team-notes");
    assert_eq!(created["format"], "md");
    assert_eq!(created["markdown_path"], "documents/team-notes.md");
    assert_eq!(created["reader_url"], "/documents/team-notes.html");
    assert!(!created["created_at"].as_str().unwrap().is_empty());

    let (status, _headers, body) =
        send(&api.router, empty_request(Method::GET, "/api/documents")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body).as_array().unwrap().len(), 1);

    let (status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, "/api/documents/team-notes"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["title"], "team-notes");

    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::DELETE, "/api/documents/team-notes"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::GET, "/api/documents/team-notes"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The 404 detail follows the papers/web convention.
    assert!(
        String::from_utf8_lossy(&_body).contains("document not found: team-notes"),
        "{}",
        String::from_utf8_lossy(&_body)
    );
}

#[tokio::test]
async fn document_upload_via_sidecar_201() {
    let (_temp, api) = doc_setup(vec![ok_conversion(
        "# Deck\n\nSlide one content.",
        "Quarterly Deck",
        ".pptx",
    )]);
    let (status, _headers, body) = upload_document(&api.router, b"fake-pptx", "deck.pptx").await;
    assert_eq!(status, StatusCode::CREATED);
    let created = json_body(&body);
    assert_eq!(created["slug"], "quarterly-deck");
    assert_eq!(created["title"], "Quarterly Deck");
    assert_eq!(created["format"], "pptx");
    assert_eq!(created["markdown_path"], "documents/quarterly-deck.md");

    // The page exists in the built book.
    let page = api
        .settings
        .static_dir
        .join("book")
        .join("documents")
        .join("quarterly-deck.html");
    assert!(page.is_file());
}

#[tokio::test]
async fn document_upload_pdf_is_415() {
    // PDFs belong to the paper pipeline; the documents endpoint refuses them.
    let (_temp, api) = setup(None);
    let (status, _headers, body) = upload_document(&api.router, b"%PDF-1.4", "paper.pdf").await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let json = json_body(&body);
    let detail = json["detail"].as_str().unwrap();
    assert!(detail.contains(".pdf"), "{detail}");
}

#[tokio::test]
async fn document_upload_empty_and_missing_field() {
    let (_temp, api) = setup(None);
    let (status, _headers, body) = upload_document(&api.router, b"", "notes.md").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        json_body(&body)["detail"]
            .as_str()
            .unwrap()
            .contains("empty"),
        "{body:?}"
    );

    // Non-multipart body: FastAPI's missing-UploadFile contract.
    let (status, _headers, _body) = send(
        &api.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/documents/upload")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn document_upload_oversize_413() {
    let temp = tempfile::tempdir().unwrap();
    let workdir = make_workdir(temp.path());
    let mut settings = test_settings(&workdir);
    settings.max_upload_mb = 1;
    let api = api::create_app(settings, None, None).unwrap();
    api.pipeline.ensure_initial_book();

    let (status, _headers, body) =
        upload_document(&api.router, &vec![b'x'; 1024 * 1024 + 1], "big.md").await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(
        json_body(&body)["detail"]
            .as_str()
            .unwrap()
            .contains("1 MB limit"),
        "{body:?}"
    );
}

#[tokio::test]
async fn document_conversion_failure_422_records_nothing() {
    let (_temp, api) = doc_setup(vec![Ok((
        422,
        r#"{"detail": "File conversion failed"}"#.to_string(),
    ))]);
    let (status, _headers, body) = upload_document(&api.router, b"not-a-docx", "x.docx").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        json_body(&body)["detail"]
            .as_str()
            .unwrap()
            .contains("File conversion failed"),
        "{body:?}"
    );
    let (_status, _headers, body) =
        send(&api.router, empty_request(Method::GET, "/api/documents")).await;
    assert_eq!(json_body(&body).as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn document_converter_unreachable_502() {
    let (_temp, api) = doc_setup(vec![Err("connection refused".to_string())]);
    let (status, _headers, _body) = upload_document(&api.router, b"bytes", "deck.pptx").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn document_duplicate_bytes_409() {
    // Documents have no DOI or URL, so the digest of the uploaded bytes is
    // their dedup key: a byte-identical re-upload is a conflict, while
    // different bytes with the same title still get a suffixed slug.
    let (_temp, api) = setup(None);
    let (status, _headers, body) = upload_document(&api.router, b"# Notes\n", "notes.md").await;
    assert_eq!(status, StatusCode::CREATED);
    let first = json_body(&body);
    let slug = first["slug"].as_str().unwrap().to_string();

    let (status, _headers, body) = upload_document(&api.router, b"# Notes\n", "copy.md").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json_body(&body)["existing"]["slug"], slug);
    assert!(json_body(&body)["detail"].as_str().unwrap().contains(&slug));

    let (_status, _headers, body) =
        send(&api.router, empty_request(Method::GET, "/api/documents")).await;
    assert_eq!(json_body(&body).as_array().unwrap().len(), 1);

    // Different bytes, same title: not a duplicate.
    let (status, _headers, body) =
        upload_document(&api.router, b"# Notes, revised\n", "notes.md").await;
    assert_eq!(status, StatusCode::CREATED);
    assert_ne!(json_body(&body)["slug"], slug);
}

#[tokio::test]
async fn replacing_a_duplicate_document_keeps_its_name() {
    // A document re-ingest needs the uploaded file's name for the format check
    // and the title fallback, and neither survives in the stored record, so the
    // stash carries it alongside the bytes.
    let (_temp, api) = setup(None);
    let (status, _headers, body) = upload_document(&api.router, b"# Notes\n", "notes.md").await;
    assert_eq!(status, StatusCode::CREATED);
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let mut request = document_upload_request(b"# Notes\n", "copy.md");
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, _headers, body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let page = String::from_utf8(body.to_vec()).unwrap();
    assert!(page.contains("Replace the existing item"));
    let key = hidden_field(&page, "key").expect("a stash key");

    let (status, _headers, _body) = send(
        &api.router,
        form_request(
            &format!("/api/documents/{slug}/replace"),
            &[("key", key.as_str())],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (_status, _headers, body) =
        send(&api.router, empty_request(Method::GET, "/api/documents")).await;
    assert_eq!(json_body(&body).as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn document_delete_makes_its_bytes_uploadable_again() {
    let (_temp, api) = setup(None);
    let (_status, _headers, body) = upload_document(&api.router, b"# Again\n", "again.md").await;
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();
    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::DELETE, &format!("/api/documents/{slug}")),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _headers, _body) = upload_document(&api.router, b"# Again\n", "again.md").await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn form_failures_render_html_for_browsers() {
    // Every management form failure must be readable in the browser: the real
    // status code plus a themed page, never a raw JSON blob.
    let (_temp, api) = setup(None);

    // 415: an unsupported document format.
    let mut request = document_upload_request(b"x", "paper.exe");
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, headers, body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/html")));
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("Unsupported format"), "{body}");
    assert!(body.contains("/manage.html"));

    // 404: renaming an unknown slug from the management form.
    let (status, _headers, body) = send(
        &api.router,
        form_request_with_html("/api/documents/nope/rename", &[("title", "Whatever")]),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("Not found"), "{body}");

    // 400: an empty title from the management form.
    let (status, _headers, body) = send(
        &api.router,
        form_request_with_html("/api/web/x/rename", &[("title", "  ")]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("Bad request"), "{body}");

    // 422: a web form submission with no url field.
    let (status, _headers, body) = send(&api.router, form_request_with_html("/api/web", &[])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("Bad request"), "{body}");
}

#[tokio::test]
async fn document_rename_json_and_form() {
    let (_temp, api) = setup(None);
    let (_status, _headers, body) = upload_document(&api.router, b"# Old\n", "renameable.md").await;
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let uri = format!("/api/documents/{slug}/rename");
    let (status, _headers, body) = send(
        &api.router,
        json_request(Method::POST, &uri, json!({"title": "New Title"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["title"], "New Title");

    let (status, _headers, body) =
        send(&api.router, form_request(&uri, &[("title", "Form Title")])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["title"], "Form Title");

    // Empty title is rejected before any build.
    let (status, _headers, _body) = send(
        &api.router,
        json_request(Method::POST, &uri, json!({"title": "  "})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _headers, _body) = send(
        &api.router,
        json_request(
            Method::POST,
            "/api/documents/nope/rename",
            json!({"title": "X"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn document_form_delete_json_and_html() {
    let (_temp, api) = setup(None);
    let (_status, _headers, body) = upload_document(&api.router, b"# Bye\n", "bye.md").await;
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let (status, _headers, body) = send(
        &api.router,
        empty_request(Method::POST, &format!("/api/documents/{slug}/delete")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body), json!({"slug": slug, "deleted": true}));

    // HTML form posts get the 303 back to manage.html.
    let (_temp2, api2) = setup(None);
    let (_status, _headers, body) = upload_document(&api2.router, b"# Bye2\n", "bye2.md").await;
    let slug2 = json_body(&body)["slug"].as_str().unwrap().to_string();
    let mut request = empty_request(Method::POST, &format!("/api/documents/{slug2}/delete"));
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, headers, _body) = send(&api2.router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers[header::LOCATION],
        format!("{}/manage.html", api2.settings.reader_url)
    );

    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::DELETE, "/api/documents/nope"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn document_upload_html_accept_303() {
    // The manage page's upload form is a plain HTML form: Accept: text/html
    // must redirect back instead of returning JSON.
    let (_temp, api) = setup(None);
    let mut request = document_upload_request(b"# Form\n", "formdoc.md");
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, headers, _body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers[header::LOCATION],
        format!("{}/manage.html", api.settings.reader_url)
    );
}

// --- System status / health ---------------------------------------------------------

#[tokio::test]
async fn fresh_status() {
    let (_temp, api) = setup(None);
    let (status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, "/api/system/status"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = json_body(&body);
    assert_eq!(body["ok"], true);
    assert_eq!(body["processing"], false);
    assert_eq!(body["paper_count"], 0);
    assert_eq!(body["document_count"], 0);
    assert_eq!(body["web_count"], 0);
    // Fresh volume: the startup build makes the default book servable.
    assert_eq!(body["last_build"]["status"], "success");
    assert_eq!(body["last_build"]["message"], "initial build");
    assert!(body["data_dir_bytes"].as_u64().unwrap() > 0);
    assert!(body["static_dir_bytes"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn health_reports_ok() {
    let (_temp, api) = setup(None);
    let (status, _headers, body) = send(&api.router, empty_request(Method::GET, "/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body), json!({"status": "ok"}));
}

// --- Rename ---------------------------------------------------------------------------

async fn upload_paper_title(api: &Api, title: &str) -> String {
    let (_status, _headers, body) = upload(
        &api.router,
        &build_pdf(&["some body text"], Some(title), None),
        "paper.pdf",
    )
    .await;
    json_body(&body)["slug"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn rename_paper_with_json() {
    let (_temp, api) = setup(None);
    let slug = upload_paper_title(&api, "Old Title").await;
    let uri = format!("/api/papers/{slug}/rename");
    let (status, _headers, body) = send(
        &api.router,
        json_request(Method::POST, &uri, json!({"title": "New Title"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["title"], "New Title");
    // The rename triggered a rebuild the book reflects (summary page).
    let (_status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/papers/{slug}")),
    )
    .await;
    assert_eq!(json_body(&body)["title"], "New Title");
}

#[tokio::test]
async fn rename_paper_with_form() {
    let (_temp, api) = setup(None);
    let slug = upload_paper_title(&api, "Form Title").await;
    let uri = format!("/api/papers/{slug}/rename");
    let (status, _headers, body) = send(
        &api.router,
        form_request(&uri, &[("title", "Form New Title")]),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["title"], "Form New Title");
}

#[tokio::test]
async fn rename_web_with_json() {
    let (_temp, api) = setup(Some(Arc::new(ArticleFetcher)));
    let url = "https://example.com/rename-json";
    let (_status, _headers, body) = send(
        &api.router,
        json_request(Method::POST, "/api/web", json!({"url": url})),
    )
    .await;
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let (status, _headers, body) = send(
        &api.router,
        json_request(
            Method::POST,
            &format!("/api/web/{slug}/rename"),
            json!({"title": "Renamed Article"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["title"], "Renamed Article");

    let (_status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/web/{slug}")),
    )
    .await;
    assert_eq!(json_body(&body)["title"], "Renamed Article");
}

#[tokio::test]
async fn rename_web_with_form() {
    let (_temp, api) = setup(Some(Arc::new(ArticleFetcher)));
    let url = "https://example.com/rename-form";
    let (_status, _headers, body) = send(
        &api.router,
        json_request(Method::POST, "/api/web", json!({"url": url})),
    )
    .await;
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let (status, _headers, body) = send(
        &api.router,
        form_request(
            &format!("/api/web/{slug}/rename"),
            &[("title", "Form Renamed")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["title"], "Form Renamed");
}

#[tokio::test]
async fn rename_unknown_slug_404() {
    let (_temp, api) = setup(None);
    let (status, _headers, _body) = send(
        &api.router,
        json_request(
            Method::POST,
            "/api/papers/nope/rename",
            json!({"title": "X"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _headers, _body) = send(
        &api.router,
        json_request(Method::POST, "/api/web/nope/rename", json!({"title": "X"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn rename_empty_or_missing_title_400() {
    let (_temp, api) = setup(None);
    let slug = upload_paper_title(&api, "Keep Me").await;
    let uri = format!("/api/papers/{slug}/rename");

    let (status, _headers, _body) = send(
        &api.router,
        json_request(Method::POST, &uri, json!({"title": "   "})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _headers, _body) = send(&api.router, form_request(&uri, &[("title", "")])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _headers, _body) =
        send(&api.router, json_request(Method::POST, &uri, json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The failed attempts did not change the title.
    let (_status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/papers/{slug}")),
    )
    .await;
    assert_eq!(json_body(&body)["title"], "Keep Me");
}

#[tokio::test]
async fn rename_non_string_title_400() {
    let (_temp, api) = setup(None);
    let slug = upload_paper_title(&api, "Typed").await;
    let (status, _headers, body) = send(
        &api.router,
        json_request(
            Method::POST,
            &format!("/api/papers/{slug}/rename"),
            json!({"title": 42}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(json_body(&body)["detail"]
        .as_str()
        .unwrap()
        .contains("string"));
}

#[tokio::test]
async fn rename_build_failure_500_title_unchanged() {
    let (_temp, api) = setup(None);
    let slug = upload_paper_title(&api, "Sticky").await;
    // Break the theme so the rename's rebuild fails.
    std::fs::remove_file(api.settings.static_dir.join("theme").join("style.css")).unwrap();

    let (status, _headers, _body) = send(
        &api.router,
        json_request(
            Method::POST,
            &format!("/api/papers/{slug}/rename"),
            json!({"title": "Gone"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    let (_status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/papers/{slug}")),
    )
    .await;
    assert_eq!(json_body(&body)["title"], "Sticky");
}

#[tokio::test]
async fn rename_html_accept_303() {
    // A browser form submission (Accept: text/html) is sent back to the
    // management page.
    let (_temp, api) = setup(Some(Arc::new(ArticleFetcher)));
    let url = "https://example.com/rename-303";
    let paper_slug = upload_paper_title(&api, "Old Paper").await;
    let (_status, _headers, body) = send(
        &api.router,
        json_request(Method::POST, "/api/web", json!({"url": url})),
    )
    .await;
    let web_slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    for path in [
        format!("/api/papers/{paper_slug}/rename"),
        format!("/api/web/{web_slug}/rename"),
    ] {
        let mut request = form_request(&path, &[("title", "303 Title")]);
        request
            .headers_mut()
            .insert(header::ACCEPT, "text/html".parse().unwrap());
        let (status, headers, _body) = send(&api.router, request).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(
            headers[header::LOCATION],
            format!("{}/manage.html", api.settings.reader_url)
        );
    }
    // The rename ran (and the book rebuilt) before the redirect.
    let (_status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/papers/{paper_slug}")),
    )
    .await;
    assert_eq!(json_body(&body)["title"], "303 Title");
    let (_status, _headers, body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/web/{web_slug}")),
    )
    .await;
    assert_eq!(json_body(&body)["title"], "303 Title");
}

// --- Form delete ------------------------------------------------------------------------

#[tokio::test]
async fn form_delete_paper_json_contract() {
    let (_temp, api) = setup(None);
    let (_status, _headers, body) = upload(
        &api.router,
        &build_pdf(&["Deletable", "body"], None, None),
        "paper.pdf",
    )
    .await;
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let (status, _headers, body) = send(
        &api.router,
        empty_request(Method::POST, &format!("/api/papers/{slug}/delete")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body), json!({"slug": slug, "deleted": true}));

    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/papers/{slug}")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn form_delete_paper_html_accept_303() {
    let (_temp, api) = setup(None);
    let (_status, _headers, body) = upload(
        &api.router,
        &build_pdf(&["Deletable", "body"], None, None),
        "paper.pdf",
    )
    .await;
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let mut request = empty_request(Method::POST, &format!("/api/papers/{slug}/delete"));
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, headers, _body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers[header::LOCATION],
        format!("{}/manage.html", api.settings.reader_url)
    );

    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/papers/{slug}")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn form_delete_web_json_contract() {
    let url = "https://example.com/form-delete";
    struct OneArticle;
    impl WebFetcher for OneArticle {
        fn fetch(&self, url: &str) -> (Option<FetchedArticle>, String) {
            (Some(article(url, "Form Delete")), String::new())
        }
    }
    let (_temp, api) = setup(Some(Arc::new(OneArticle)));
    let (_status, _headers, body) = send(
        &api.router,
        json_request(Method::POST, "/api/web", json!({"url": url})),
    )
    .await;
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let (status, _headers, body) = send(
        &api.router,
        empty_request(Method::POST, &format!("/api/web/{slug}/delete")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body), json!({"slug": slug, "deleted": true}));

    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/web/{slug}")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn form_delete_web_html_accept_303() {
    let url = "https://example.com/form-delete-303";
    struct OneArticle;
    impl WebFetcher for OneArticle {
        fn fetch(&self, url: &str) -> (Option<FetchedArticle>, String) {
            (Some(article(url, "Form Delete")), String::new())
        }
    }
    let (_temp, api) = setup(Some(Arc::new(OneArticle)));
    let (_status, _headers, body) = send(
        &api.router,
        json_request(Method::POST, "/api/web", json!({"url": url})),
    )
    .await;
    let slug = json_body(&body)["slug"].as_str().unwrap().to_string();

    let mut request = empty_request(Method::POST, &format!("/api/web/{slug}/delete"));
    request
        .headers_mut()
        .insert(header::ACCEPT, "text/html".parse().unwrap());
    let (status, headers, _body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers[header::LOCATION],
        format!("{}/manage.html", api.settings.reader_url)
    );

    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::GET, &format!("/api/web/{slug}")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn form_delete_unknown_404() {
    let (_temp, api) = setup(None);
    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::POST, "/api/papers/nope/delete"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _headers, _body) = send(
        &api.router,
        empty_request(Method::POST, "/api/web/nope/delete"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// --- AI switches ----------------------------------------------------------------
//
// The management page posts a hidden "off" for every pass plus, when a box is
// ticked, the checkbox's "on" after it. These cover both shapes of that
// submission, the JSON form, and what actually reaches the database.

#[tokio::test]
async fn ai_status_lists_every_pass() {
    let (_temp, api) = setup(None);
    let (status, _headers, body) =
        send(&api.router, empty_request(Method::GET, "/api/system/ai")).await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_slice(&body).unwrap();
    // An array, not a map: a client (the Telegram bot's inline keyboard) renders
    // the passes in this order and needs the label to show next to each switch.
    let passes = value.get("passes").unwrap().as_array().unwrap();
    let keys: Vec<&str> = passes
        .iter()
        .map(|pass| pass.get("key").unwrap().as_str().unwrap())
        .collect();
    assert_eq!(
        keys,
        [
            "summarization",
            "md_cleanup",
            "cleanup_summary",
            "meta_repair"
        ]
    );
    for pass in passes {
        let label = pass.get("label").unwrap().as_str().unwrap();
        assert!(!label.is_empty(), "pass has no label");
        assert!(pass.get("enabled").unwrap().is_boolean());
        assert!(pass.get("chosen").unwrap().is_boolean());
    }
}

#[tokio::test]
async fn ai_form_post_stores_an_unticked_pass() {
    let (_temp, api) = setup(None);
    // What the page posts when every box is left unticked: only the hidden
    // fields, because a browser omits unchecked checkboxes.
    let (status, _headers, _body) = send(
        &api.router,
        form_request(
            "/api/system/ai",
            &[
                ("summarization", "off"),
                ("md_cleanup", "off"),
                ("cleanup_summary", "off"),
                ("meta_repair", "off"),
            ],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for key in [
        "summarization",
        "md_cleanup",
        "cleanup_summary",
        "meta_repair",
    ] {
        assert_eq!(
            api.db.ai_pass_enabled(key).unwrap(),
            Some(false),
            "{key} should be stored off"
        );
    }
}

#[tokio::test]
async fn ai_form_post_reads_the_last_value_for_a_key() {
    let (_temp, api) = setup(None);
    // A ticked box posts the hidden "off" *and* the checkbox "on"; the handler
    // must take the later one, or ticking would never stick.
    let (status, _headers, _body) = send(
        &api.router,
        form_request(
            "/api/system/ai",
            &[
                ("summarization", "off"),
                ("summarization", "on"),
                ("md_cleanup", "off"),
                ("cleanup_summary", "off"),
                ("meta_repair", "off"),
            ],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(api.db.ai_pass_enabled("summarization").unwrap(), Some(true));
    assert_eq!(api.db.ai_pass_enabled("md_cleanup").unwrap(), Some(false));
    assert_eq!(
        api.db.ai_pass_enabled("cleanup_summary").unwrap(),
        Some(false)
    );
}

#[tokio::test]
async fn ai_form_post_from_a_browser_redirects_back() {
    let (_temp, api) = setup(None);
    let (status, headers, _body) = send(
        &api.router,
        form_request_with_html("/api/system/ai", &[("summarization", "off")]),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers[header::LOCATION],
        format!("{}/manage.html", api.settings.reader_url)
    );
}

#[tokio::test]
async fn rechecking_ai_rebuilds_and_changes_no_settings() {
    // The management page is built rather than live, so its reachability line
    // can outlive the outage it describes. The re-check button measures again
    // and rebuilds; it must not touch any switch on the way.
    let (_temp, api) = setup(None);
    api.db.set_ai_pass("summarization", true).unwrap();
    api.db.set_ai_pass("md_cleanup", false).unwrap();

    let (status, headers, _body) = send(
        &api.router,
        form_request_with_html("/api/system/ai/recheck", &[]),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers[header::LOCATION],
        format!("{}/manage.html", api.settings.reader_url)
    );
    assert_eq!(api.db.ai_pass_enabled("summarization").unwrap(), Some(true));
    assert_eq!(api.db.ai_pass_enabled("md_cleanup").unwrap(), Some(false));
    // The rebuild happened, so the page a browser lands on is current.
    let build = api.db.recent_builds(1).unwrap().remove(0);
    assert!(build.message.contains("re-checked"), "{build:?}");
}

#[tokio::test]
async fn ai_json_post_updates_only_the_passes_it_names() {
    let (_temp, api) = setup(None);
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/system/ai")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"md_cleanup": false}).to_string()))
        .unwrap();
    let (status, _headers, _body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(api.db.ai_pass_enabled("md_cleanup").unwrap(), Some(false));
    // An unnamed pass is left alone rather than switched off.
    assert_eq!(api.db.ai_pass_enabled("summarization").unwrap(), None);
}

#[tokio::test]
async fn ai_post_ignores_unknown_passes_and_rejects_bad_input() {
    let (_temp, api) = setup(None);
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/system/ai")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"nonsense": true}).to_string()))
        .unwrap();
    let (status, _headers, _body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::OK);

    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/system/ai")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"summarization": "yes"}).to_string()))
        .unwrap();
    let (status, _headers, _body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/system/ai")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("[1,2,3]"))
        .unwrap();
    let (status, _headers, _body) = send(&api.router, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
