//! The AI switches, offered from the bot the way the management page offers
//! tickboxes.
//!
//! Telegram has no forms, so a panel is a message plus an inline keyboard: one
//! button per pass, showing its current state, that posts the opposite state to
//! `POST /api/system/ai` and then edits the message in place. The buttons only
//! appear while the configured model is answering, for the same reason the page
//! hides them: a switch that cannot do anything is worse than no switch, and
//! every LLM failure is fail-soft, so an unreachable endpoint looks exactly like
//! a paper that simply got no summary.

use serde_json::{json, Value};

use crate::config::BotSettings;
use crate::error::BotError;
use crate::paperflow::PaperflowClient;
use crate::replies::CANNOT_REACH;
use crate::telegram::TelegramApi;

/// The command that opens the panel.
pub const AI_COMMAND: &str = "/ai";

/// Prefix of the `callback_data` this module mints.
const CALLBACK_PREFIX: &str = "ai:";

/// Shown when no model is configured at all.
pub const AI_NOT_CONFIGURED: &str = "AI features are not configured. Set OPENAI_BASE_URL on the \
Paperflow backend to enable them.";
/// Shown when the backend answered but the body was not a panel.
pub const AI_UNREADABLE: &str =
    "Paperflow sent something I could not read as an AI panel. Please try again.";

/// One LLM pass as reported by the backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiPassState {
    /// The key posted back to switch this pass.
    pub key: String,
    /// The name shown to the operator.
    pub label: String,
    pub enabled: bool,
    /// Whether the operator chose this; `false` means the `.env` default rules.
    pub chosen: bool,
}

/// The whole panel: whether switches make sense, and what each pass is set to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiPanel {
    /// Whether an endpoint is configured at all.
    pub configured: bool,
    /// Whether the configured endpoint answered a recent probe.
    pub reachable: bool,
    pub model: String,
    /// Every pass, in the order the backend listed them.
    pub passes: Vec<AiPassState>,
}

impl AiPanel {
    /// Read a panel out of a `GET`/`POST /api/system/ai` body.
    ///
    /// Anything that is not the documented shape becomes `None`, so the caller
    /// can say so instead of rendering switches it cannot drive.
    pub fn from_value(value: &Value) -> Option<Self> {
        let passes = value.get("passes")?.as_array()?;
        let mut out = Vec::with_capacity(passes.len());
        for pass in passes {
            out.push(AiPassState {
                key: pass.get("key")?.as_str()?.to_string(),
                label: pass
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|label| !label.is_empty())
                    .unwrap_or_default()
                    .to_string(),
                enabled: pass.get("enabled")?.as_bool()?,
                chosen: pass.get("chosen").and_then(Value::as_bool).unwrap_or(false),
            });
        }
        Some(Self {
            configured: value
                .get("configured")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            reachable: value
                .get("reachable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            model: value
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            passes: out,
        })
    }

    /// Whether switches can be offered: an endpoint must exist and be answering.
    pub fn switchable(&self) -> bool {
        self.configured && self.reachable && !self.passes.is_empty()
    }

    /// The message body, shared by the first send and every later edit.
    pub fn text(&self) -> String {
        if !self.configured {
            return AI_NOT_CONFIGURED.to_string();
        }
        if !self.reachable {
            return format!(
                "The configured model ({}) is not reachable. Ingestion carries on and papers \
publish without an AI summary until it answers again.",
                self.model
            );
        }
        let mut out = format!(
            "AI features (model {})\n\nTap a switch to change it. A change applies from the next \
ingestion; pages already published keep what they were built with.",
            self.model
        );
        if self.passes.iter().any(|pass| !pass.chosen) {
            out.push_str("\n\n(env) marks a pass still following its .env default.");
        }
        out
    }

    /// The inline keyboard, or `None` when there is nothing to switch.
    ///
    /// A button's `callback_data` carries the state it would *set*, not the one
    /// it shows, so a press is an absolute write: a stale message cannot flip a
    /// pass the wrong way, and pressing twice is a no-op.
    pub fn keyboard(&self) -> Option<Value> {
        if !self.switchable() {
            return None;
        }
        let rows: Vec<Value> = self
            .passes
            .iter()
            .map(|pass| {
                let name = if pass.label.is_empty() {
                    pass.key.as_str()
                } else {
                    pass.label.as_str()
                };
                let label = if pass.chosen {
                    name.to_string()
                } else {
                    format!("{name} (env)")
                };
                let mark = if pass.enabled { "✅" } else { "⬜" };
                let target = if pass.enabled { "off" } else { "on" };
                json!([{
                    "text": format!("{mark} {label}"),
                    "callback_data": format!("{CALLBACK_PREFIX}{}:{target}", pass.key),
                }])
            })
            .collect();
        Some(Value::Array(rows))
    }
}

/// Parse the `callback_data` of one of our buttons into a pass key and the
/// state to store.
fn parse_callback(data: &str) -> Option<(&str, bool)> {
    let (key, target) = data.strip_prefix(CALLBACK_PREFIX)?.split_once(':')?;
    let enabled = match target {
        "on" => true,
        "off" => false,
        _ => return None,
    };
    if key.is_empty() {
        return None;
    }
    Some((key, enabled))
}

/// The wording for a rejected switch request.
fn ai_failure(status: u16, body: &Value) -> String {
    match body
        .get("detail")
        .and_then(Value::as_str)
        .filter(|detail| !detail.is_empty())
    {
        Some(detail) => format!("Paperflow could not update the AI settings: {detail}"),
        None => format!("Paperflow could not update the AI settings (HTTP {status})."),
    }
}

/// Send the panel for `chat_id`, with a switch per pass while the model is
/// answering.
pub async fn send_panel(
    settings: &BotSettings,
    api: &TelegramApi,
    paperflow: &PaperflowClient,
    chat_id: i64,
) -> Result<(), BotError> {
    let (status, body) = match paperflow.ai_status().await {
        Ok(pair) => pair,
        Err(BotError::Transport(_)) => {
            tracing::error!(
                "could not reach Paperflow at {}",
                settings.paperflow_api_url
            );
            api.send_message(chat_id, CANNOT_REACH).await?;
            return Ok(());
        }
        Err(other) => return Err(other),
    };
    if status != 200 {
        api.send_message(chat_id, &ai_failure(status, &body))
            .await?;
        return Ok(());
    }
    let Some(panel) = AiPanel::from_value(&body) else {
        api.send_message(chat_id, AI_UNREADABLE).await?;
        return Ok(());
    };
    let text = panel.text();
    match panel.keyboard() {
        Some(rows) => {
            api.send_message_with_keyboard(chat_id, &text, &rows)
                .await?;
        }
        None => {
            api.send_message(chat_id, &text).await?;
        }
    }
    Ok(())
}

/// Apply one switch press and refresh the panel message in place.
///
/// The callback is acknowledged before the request goes out: the backend stores
/// the choice and then rebuilds the whole site, which can take long enough that
/// a spinner on the button would look like a hang. A failure is reported as a
/// separate message, because the acknowledgment has already been spent.
pub async fn apply_switch(
    settings: &BotSettings,
    api: &TelegramApi,
    paperflow: &PaperflowClient,
    callback: &Value,
) -> Result<(), BotError> {
    let Some(query_id) = callback.get("id").and_then(Value::as_str) else {
        return Ok(());
    };
    let Some(data) = callback.get("data").and_then(Value::as_str) else {
        return Ok(());
    };
    let Some((key, enabled)) = parse_callback(data) else {
        // Not one of our switches, or a keyboard from an older message: stop
        // the spinner and leave the message alone.
        api.answer_callback_query(query_id, "").await?;
        return Ok(());
    };
    let Some(chat_id) = callback.pointer("/message/chat/id").and_then(Value::as_i64) else {
        api.answer_callback_query(query_id, "").await?;
        return Ok(());
    };
    let Some(message_id) = callback
        .pointer("/message/message_id")
        .and_then(Value::as_i64)
    else {
        api.answer_callback_query(query_id, "").await?;
        return Ok(());
    };

    api.answer_callback_query(query_id, "").await?;

    let (status, body) = match paperflow.set_ai_pass(key, enabled).await {
        Ok(pair) => pair,
        Err(BotError::Transport(_)) => {
            tracing::error!(
                "could not reach Paperflow at {}",
                settings.paperflow_api_url
            );
            api.send_message(chat_id, CANNOT_REACH).await?;
            return Ok(());
        }
        Err(other) => return Err(other),
    };
    if status != 200 {
        api.send_message(chat_id, &ai_failure(status, &body))
            .await?;
        return Ok(());
    }
    // The reply carries the whole panel, so the edit needs no second request.
    let Some(panel) = AiPanel::from_value(&body) else {
        api.send_message(chat_id, AI_UNREADABLE).await?;
        return Ok(());
    };
    let rows = panel.keyboard().unwrap_or_else(|| Value::Array(Vec::new()));
    api.edit_message_text(chat_id, message_id, &panel.text(), &rows)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel_value() -> Value {
        json!({
            "configured": true,
            "reachable": true,
            "model": "gpt-4o-mini",
            "passes": [
                {"key": "summarization", "label": "Summarize papers", "enabled": true, "chosen": true},
                {"key": "md_cleanup", "label": "Clean up extracted Markdown", "enabled": false, "chosen": false},
            ],
        })
    }

    #[test]
    fn a_panel_is_read_in_the_order_the_backend_listed() {
        let panel = AiPanel::from_value(&panel_value()).expect("panel parses");
        let keys: Vec<&str> = panel.passes.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, ["summarization", "md_cleanup"]);
        assert_eq!(panel.model, "gpt-4o-mini");
        assert!(panel.switchable());
    }

    #[test]
    fn a_body_that_is_not_a_panel_is_refused() {
        for body in [
            json!({}),
            json!({"configured": true}),
            json!({"passes": "nope"}),
            json!({"passes": [{"key": "summarization"}]}),
        ] {
            assert!(
                AiPanel::from_value(&body).is_none(),
                "{body} should not parse"
            );
        }
    }

    #[test]
    fn a_pass_without_a_label_falls_back_to_its_key() {
        let body = json!({
            "configured": true,
            "reachable": true,
            "model": "m",
            "passes": [{"key": "summarization", "enabled": true, "chosen": true}],
        });
        let panel = AiPanel::from_value(&body).expect("panel parses");
        assert_eq!(panel.passes[0].label, "");
        let rows = panel.keyboard().expect("keyboard");
        assert_eq!(rows[0][0]["text"], "✅ summarization");
    }

    #[test]
    fn switches_appear_only_while_the_model_answers() {
        let mut body = panel_value();
        body["reachable"] = json!(false);
        let panel = AiPanel::from_value(&body).expect("panel parses");
        assert!(!panel.switchable());
        assert!(panel.keyboard().is_none());
        assert!(panel.text().contains("not reachable"));

        body["configured"] = json!(false);
        body["reachable"] = json!(true);
        let panel = AiPanel::from_value(&body).expect("panel parses");
        assert!(!panel.switchable());
        assert_eq!(panel.text(), AI_NOT_CONFIGURED);
    }

    #[test]
    fn a_button_offers_the_state_it_would_set() {
        let panel = AiPanel::from_value(&panel_value()).expect("panel parses");
        let rows = panel.keyboard().expect("keyboard");
        // The first pass is on, so its button turns it off; the second is off,
        // so its button turns it on.
        assert_eq!(rows[0][0]["callback_data"], "ai:summarization:off");
        assert_eq!(rows[1][0]["callback_data"], "ai:md_cleanup:on");
        assert_eq!(rows[0][0]["text"], "✅ Summarize papers");
        assert_eq!(rows[1][0]["text"], "⬜ Clean up extracted Markdown (env)");
    }

    #[test]
    fn the_body_marks_passes_still_following_the_environment() {
        let panel = AiPanel::from_value(&panel_value()).expect("panel parses");
        assert!(panel.text().contains("gpt-4o-mini"));
        assert!(panel.text().contains(".env default"));

        let mut chosen = panel_value();
        chosen["passes"][1]["chosen"] = json!(true);
        let panel = AiPanel::from_value(&chosen).expect("panel parses");
        assert!(!panel.text().contains(".env default"));
    }

    #[test]
    fn callback_data_round_trips_and_foreign_data_is_refused() {
        assert_eq!(
            parse_callback("ai:summarization:on"),
            Some(("summarization", true))
        );
        assert_eq!(
            parse_callback("ai:md_cleanup:off"),
            Some(("md_cleanup", false))
        );
        for data in [
            "summarization:on",
            "ai::on",
            "ai:summarization:maybe",
            "ai:summarization",
            "",
        ] {
            assert_eq!(parse_callback(data), None, "{data:?} should not parse");
        }
    }

    #[test]
    fn a_failure_reply_prefers_the_backend_detail() {
        assert_eq!(
            ai_failure(400, &json!({"detail": "each AI pass must be a boolean"})),
            "Paperflow could not update the AI settings: each AI pass must be a boolean"
        );
        assert_eq!(
            ai_failure(500, &json!({})),
            "Paperflow could not update the AI settings (HTTP 500)."
        );
    }
}
