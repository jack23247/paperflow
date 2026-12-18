//! Entry point for the Paperflow Telegram bot (port of `bot.main.main`).

use std::sync::Arc;

use paperflow_bot::{
    load_bot_settings, park, poll_loop, BotError, BotSettings, PaperflowClient, ReqwestTransport,
    TelegramApi, TokioSleeper,
};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    if let Err(err) = amain().await {
        tracing::error!("bot stopped: {err}");
        std::process::exit(1);
    }
}

async fn amain() -> Result<(), BotError> {
    let settings = load_bot_settings();
    if !settings.enabled() {
        tracing::warn!(
            "TELEGRAM_BOT_TOKEN is not set; the bot is disabled and will park. \
             Set it in .env to enable."
        );
        return park(&TokioSleeper).await;
    }
    // Loud on purpose: with an empty allowlist, any Telegram user who finds
    // the bot can command it — fine for a personal deployment, unsafe the
    // moment the bot handle is discoverable.
    if settings.allowed_user_ids.is_empty() && settings.allowed_usernames.is_empty() {
        tracing::warn!(
            "TELEGRAM_ALLOWED_USER_IDS is not set; ANY Telegram user who finds the \
             bot can command it. Set an allowlist of stable user IDs in .env to \
             restrict access."
        );
    }
    tracing::info!(
        "starting Paperflow Telegram bot (paperflow={}, reader={})",
        settings.paperflow_api_url,
        settings.reader_url
    );
    run(settings).await
}

/// Wire the clients around the production transport and poll forever.
async fn run(settings: BotSettings) -> Result<(), BotError> {
    let transport = Arc::new(ReqwestTransport::standard()?);
    let api = TelegramApi::new(
        settings.bot_token.clone(),
        settings.telegram_api_base.clone(),
        transport.clone(),
    );
    let paperflow = PaperflowClient::new(settings.paperflow_api_url.clone(), transport);
    poll_loop(&settings, &api, &paperflow, &TokioSleeper).await
}
