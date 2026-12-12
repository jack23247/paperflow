//! Error types for the bot (port of `bot.main.TelegramApiError` /
//! `TelegramRateLimited`, plus the transport-level failures the Python code
//! gets from `httpx.HTTPError`).

/// Every failure the bot can observe.
///
/// Mapping from the Python originals:
/// * `Api` — `TelegramApiError` (ok:false envelope, non-429 bad HTTP,
///   non-JSON responses, missing `file_path`).
/// * `RateLimited` — `TelegramRateLimited` (HTTP 429); `retry_after` is
///   clamped to at least 1 like the Python constructor.
/// * `Transport` — `httpx.HTTPError` (connection, timeout, ...).
/// * `Stop` / `Cancelled` — control-flow exceptions used by the test suite
///   (`StopLoop`) and runtime cancellation (`asyncio.CancelledError`); both
///   always propagate unwrapped out of the poll/park loops.
#[derive(Debug, Clone, thiserror::Error)]
pub enum BotError {
    /// The Bot API returned an error response.
    #[error("{0}")]
    Api(String),
    /// The Bot API asked us to slow down (HTTP 429).
    #[error("rate limited; retry after {retry_after}s")]
    RateLimited { retry_after: i64 },
    /// A transport failure (the `httpx.HTTPError` equivalent).
    #[error("transport error: {0}")]
    Transport(String),
    /// Test control: abort the current operation, propagating unwrapped.
    #[error("stop")]
    Stop,
    /// Task cancellation; always propagates.
    #[error("cancelled")]
    Cancelled,
}

impl BotError {
    /// Build a `RateLimited` error the way `TelegramRateLimited.__init__`
    /// does: the retry-after value is clamped to at least one second.
    pub fn rate_limited(raw: i64) -> Self {
        Self::RateLimited {
            retry_after: raw.max(1),
        }
    }
}
