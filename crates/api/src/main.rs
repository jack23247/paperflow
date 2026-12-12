//! Entry point: starts the Paperflow API server on the configured port
//! (port of `backend/main.py`).

use paperflow_api::api;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Logging: RUST_LOG controls the level, defaulting to info (the Python
    // original configures logging.basicConfig(level=INFO)).
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let settings = paperflow_core::config::load()?;
    let api = api::create_app(settings.clone(), None, None)?;

    tracing::info!(
        "Starting API on {}:{} (data={} static={} tz={})",
        settings.api_host,
        settings.api_port,
        settings.data_dir.display(),
        settings.static_dir.display(),
        settings.tz,
    );

    // Lifespan startup hook: build the default book so the reader has
    // something to serve on a fresh volume. Failures are logged and swallowed
    // inside ensure_initial_book (the first upload builds the book anyway).
    let pipeline = api.pipeline.clone();
    tokio::task::spawn_blocking(move || pipeline.ensure_initial_book())
        .await
        .map_err(|e| format!("startup build task failed: {e}"))?;

    let addr = format!("{}:{}", settings.api_host, settings.api_port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;

    // Docker stop/restart sends SIGTERM (Ctrl-C sends SIGINT); both must
    // drain in-flight requests and then let the Database close — which
    // checkpoints the WAL into the main database file — before the process
    // exits. A hard kill strands committed rows in the un-checkpointed WAL
    // (the Python original closed its connection through uvicorn's SIGTERM
    // handling; found by the Docker end-to-end restart test).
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
    Ok(())
}
