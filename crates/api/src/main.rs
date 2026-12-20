//! Entry point: starts the Paperflow API server on the configured port.

use paperflow_api::{api, ingest_jobs};
use paperflow_core::timeutil::utc_now_iso;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let settings = paperflow_core::config::load()?;
    let api = api::create_app(settings.clone(), None, None)?;

    // A queued upload's bytes are held in memory, so anything the previous
    // process left open can never run.
    if let Err(exc) = api
        .db
        .abandon_open_ingest_jobs(&utc_now_iso(), ingest_jobs::ABANDONED)
    {
        tracing::warn!("could not close out ingest jobs left open by the last run: {exc}");
    }

    // Prune the backlog so a long-stopped volume's table stays bounded.
    ingest_jobs::prune_terminal(&api.db, settings.ingest_job_retention_days);

    tracing::info!(
        "Starting API on {}:{} (data={} static={} tz={})",
        settings.api_host,
        settings.api_port,
        settings.data_dir.display(),
        settings.static_dir.display(),
        settings.tz,
    );

    // Build the default book so a fresh volume's reader has something to
    // serve; failures are logged and swallowed inside ensure_initial_book.
    let pipeline = api.pipeline.clone();
    tokio::task::spawn_blocking(move || pipeline.ensure_initial_book())
        .await
        .map_err(|e| format!("startup build task failed: {e}"))?;

    // The background worker for queued uploads: it runs the work the upload
    // form answers straight away about.
    let worker = ingest_jobs::spawn_worker(
        api.pipeline.clone(),
        api.db.clone(),
        api.queue.clone(),
        settings.ingest_job_retention_days,
    );

    let addr = format!("{}:{}", settings.api_host, settings.api_port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;

    // Docker stop/restart sends SIGTERM (Ctrl-C sends SIGINT); both must
    // drain in-flight requests and let the Database close — which checkpoints
    // the WAL into the main database file — before the process exits. A hard
    // kill strands committed rows in the un-checkpointed WAL.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| format!("installing the SIGTERM handler: {e}"))?;
    axum::serve(listener, api.router)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
        })
        .await?;
    // The server drains HTTP requests on shutdown, but the worker is not one of
    // them: stop it taking jobs and close out anything still running.
    worker.stop();
    Ok(())
}
