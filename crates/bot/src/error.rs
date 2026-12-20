//! Error types for the bot.

/// Every failure the bot can observe.
#[derive(Debug, Clone, thiserror::Error)]
pub enum BotError {
    /// The Bot API returned an error response.
    #[error("{0}")]
    Api(String),
    /// The Bot API asked us to slow down (HTTP 429).
    #[error("rate limited; retry after {retry_after}s")]
    RateLimited { retry_after: i64 },
    /// A transport failure (connection, timeout, ...).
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
    /// Build a `RateLimited` error; the retry-after value is clamped to at
    /// least one second.
    pub fn rate_limited(raw: i64) -> Self {
        Self::RateLimited {
            retry_after: raw.max(1),
        }
    }
}
