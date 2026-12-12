//! The long-polling loop, the disabled-bot park loop, and the polling
//! constants. Port of `bot.main.poll_loop` / `bot.main.park`.

use std::time::Duration;

use serde_json::Value;

use crate::config::BotSettings;
use crate::error::BotError;
use crate::handler::handle_update;
use crate::paperflow::PaperflowClient;
use crate::telegram::TelegramApi;

/// Seconds the Bot API holds each `getUpdates` call.
pub const POLL_TIMEOUT: i64 = 30;
/// Capped exponential backoff for consecutive poll errors (seconds).
pub const MAX_BACKOFF: f64 = 60.0;
/// Cap for Telegram 429 `retry_after` (seconds).
pub const MAX_RETRY_AFTER: f64 = 300.0;
/// Sleep interval (seconds) while the bot is disabled.
pub const PARK_INTERVAL: f64 = 3600.0;
/// The Bot API file-download limit.
pub const TELEGRAM_MAX_DOWNLOAD_BYTES: i64 = 20 * 1024 * 1024;
/// PDF download + paper ingestion (LLM + build).
pub const LONG_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// Injected sleep function (the `bot_main.SleepFn` equivalent): sleeps for
/// `delay` seconds; an error aborts the surrounding loop and propagates to
/// the caller (tests raise `Stop`/`Cancelled` from here).
#[async_trait::async_trait]
pub trait Sleeper: Send + Sync {
    async fn sleep(&self, delay: f64) -> Result<(), BotError>;
}

/// Production sleeper: `tokio::time::sleep`.
pub struct TokioSleeper;

#[async_trait::async_trait]
impl Sleeper for TokioSleeper {
    async fn sleep(&self, delay: f64) -> Result<(), BotError> {
        tokio::time::sleep(Duration::from_secs_f64(delay.max(0.0))).await;
        Ok(())
    }
}

/// Long-poll the Bot API forever, processing each incoming message.
///
/// * 429 responses honor `retry_after` (capped at `MAX_RETRY_AFTER`).
/// * API/transport errors use capped exponential backoff.
/// * A single bad update is logged and never kills the loop.
/// * Errors from `sleep` (test control flow, cancellation) propagate.
pub async fn poll_loop(
    settings: &BotSettings,
    api: &TelegramApi,
    paperflow: &PaperflowClient,
    sleep: &dyn Sleeper,
) -> Result<(), BotError> {
    let mut offset: Option<i64> = None;
    let mut backoff = 1.0f64;
    tracing::info!(
        "polling Bot API {}; forwarding to {}",
        settings.telegram_api_base,
        settings.paperflow_api_url
    );
    loop {
        let updates = match api.get_updates(offset).await {
            Err(BotError::RateLimited { retry_after }) => {
                let delay = (retry_after as f64).min(MAX_RETRY_AFTER);
                tracing::warn!("Telegram rate limit; sleeping {delay}s");
                sleep.sleep(delay).await?;
                continue;
            }
            Err(err @ (BotError::Api(_) | BotError::Transport(_))) => {
                tracing::warn!("poll failed ({err}); retrying in {backoff:.0}s");
                sleep.sleep(backoff).await?;
                backoff = (backoff * 2.0).min(MAX_BACKOFF);
                continue;
            }
            // Control-flow errors (Stop/Cancelled) propagate unwrapped,
            // matching the Python behavior for non-HTTP exceptions.
            Err(other) => return Err(other),
            Ok(updates) => updates,
        };
        backoff = 1.0;
        let ids: Vec<i64> = updates
            .iter()
            .filter_map(|u| u.get("update_id").and_then(Value::as_i64))
            .collect();
        if let Some(max) = ids.iter().max() {
            offset = Some(max + 1);
        }
        for update in &updates {
            // A single bad update is logged and never kills the loop (any
            // error, including control-flow ones — Python `except Exception`).
            if let Err(err) = handle_update(settings, api, paperflow, update).await {
                tracing::error!("unhandled error while processing update: {err}");
            }
        }
    }
}

/// Stay alive while the bot is disabled (an empty token must not crash-loop).
pub async fn park(sleep: &dyn Sleeper) -> Result<(), BotError> {
    tracing::info!("bot disabled; parking (set TELEGRAM_BOT_TOKEN to enable)");
    loop {
        sleep.sleep(PARK_INTERVAL).await?;
    }
}
