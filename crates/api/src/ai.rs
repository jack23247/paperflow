//! Runtime configuration of the optional LLM passes.
//!
//! Two questions the ingestion pipeline has to answer before it calls a model:
//! is this pass switched on, and is the configured endpoint actually answering?
//!
//! The switches live in the `ai_settings` table so the management page can turn
//! them on and off without a restart. A pass with no stored row falls back to
//! the environment default, so an instance that never opens the page behaves
//! exactly as it did before the switches existed.
//!
//! Reachability is probed rather than assumed. Every LLM failure is fail-soft by
//! design (see [`crate::llm`]), which means an endpoint that cannot be reached
//! looks identical to a paper that simply got no summary — the failure is
//! invisible at ingestion time. Probing lets the management page say so instead
//! of offering switches that would quietly do nothing.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use paperflow_core::config::Settings;
use paperflow_core::db::Database;
use paperflow_core::models::AiPass;

use crate::llm::{LlmClient, DEFAULT_MODEL};

/// How long a reachability probe may take. Deliberately short: the probe runs
/// while a site is being built, and an endpoint that is not answering must not
/// be able to stall a build.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a probe result is reused. Builds happen on every ingestion, rename
/// and delete, so re-probing each time would add a round trip to all of them;
/// this bounds it to one probe a minute while keeping the page honest.
const PROBE_TTL: Duration = Duration::from_secs(60);

/// The seam for the reachability probe (mirrors [`crate::llm::ChatTransport`]):
/// tests inject a fixed answer, production uses [`ReqwestProbe`].
pub trait ReachabilityProbe: Send + Sync {
    /// Whether `models_url` is serving. Implemented as "did we get any HTTP
    /// answer at all", so an auth or routing error still counts as reachable —
    /// the endpoint exists, which is all the page needs to know before offering
    /// switches. Only a transport failure means unreachable.
    fn reachable(&self, models_url: &str) -> bool;
}

/// Production probe: a blocking GET with [`PROBE_TIMEOUT`].
///
/// Deliberately holds no client. A `reqwest::blocking` client owns a background
/// runtime, and dropping that runtime from an async context panics — which is
/// exactly what happens when a test drops the pipeline it built. The probe runs
/// at most once per [`PROBE_TTL`], so building one per call costs nothing.
pub struct ReqwestProbe;

impl ReqwestProbe {
    pub fn new() -> Self {
        Self
    }
}

impl Default for ReqwestProbe {
    fn default() -> Self {
        Self
    }
}

impl ReachabilityProbe for ReqwestProbe {
    fn reachable(&self, models_url: &str) -> bool {
        reqwest::blocking::Client::builder()
            .timeout(PROBE_TIMEOUT)
            .build()
            .is_ok_and(|client| client.get(models_url).send().is_ok())
    }
}

/// A probe that always answers, used where reachability is forced on and no
/// request should ever be made.
struct AlwaysReachable;

impl ReachabilityProbe for AlwaysReachable {
    fn reachable(&self, _models_url: &str) -> bool {
        true
    }
}

/// One pass as the management page and `GET /api/system/ai` see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiPassState {
    pub pass: AiPass,
    /// Whether the pass would run on the next ingestion.
    pub enabled: bool,
    /// Whether the operator chose this from the page. `false` means the
    /// environment default is still in force, which the page shows so a
    /// surprising tick can be traced back to `.env`.
    pub chosen: bool,
}

/// The AI section of the management page, and the `GET /api/system/ai` body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiPanel {
    /// Whether an endpoint is configured at all.
    pub configured: bool,
    /// Whether the configured endpoint answered a recent probe.
    pub reachable: bool,
    /// The model that would actually be called, including the fallback.
    pub model: String,
    /// Every pass, in [`AiPass::ALL`] order.
    pub passes: Vec<AiPassState>,
}

impl AiPanel {
    /// Whether the tickboxes can be offered. Switches are only meaningful when
    /// there is an endpoint and it is answering; otherwise the page explains
    /// instead of showing controls that would do nothing.
    pub fn switchable(&self) -> bool {
        self.configured && self.reachable
    }

    /// The state recorded for `pass`.
    pub fn state(&self, pass: AiPass) -> Option<&AiPassState> {
        self.passes.iter().find(|state| state.pass == pass)
    }

    /// Whether `pass` is on.
    pub fn enabled(&self, pass: AiPass) -> bool {
        self.state(pass).is_some_and(|state| state.enabled)
    }
}

/// Resolves the effective state of the LLM passes for one pipeline.
///
/// Holds the probe cache, which is why it is a struct rather than a function:
/// the answer is reused for [`PROBE_TTL`] so a build never pays for a probe.
pub struct AiState {
    settings: Settings,
    db: Arc<Database>,
    probe: Arc<dyn ReachabilityProbe>,
    cache: Mutex<Option<(Instant, bool)>>,
    /// When set, every pass reads as enabled and the endpoint as reachable
    /// without probing. See [`AiState::for_injected_components`].
    forced: bool,
}

impl AiState {
    /// Resolves against the real endpoint.
    pub fn new(settings: Settings, db: Arc<Database>) -> Self {
        Self::with_probe(settings, db, Arc::new(ReqwestProbe::new()))
    }

    /// A state in which every pass is on and the endpoint counts as reachable.
    ///
    /// [`crate::orchestrator::Pipeline::with_components`] uses this. A test that
    /// injects the LLM components has already decided they run; gating them on
    /// the environment flags — which the test settings turn off — would silently
    /// disable the very passes under test. Nothing is probed, so no test reaches
    /// the network through this.
    pub fn for_injected_components(settings: Settings, db: Arc<Database>) -> Self {
        Self {
            settings,
            db,
            probe: Arc::new(AlwaysReachable),
            cache: Mutex::new(None),
            forced: true,
        }
    }

    /// Test seam: build over an injected probe.
    pub fn with_probe(
        settings: Settings,
        db: Arc<Database>,
        probe: Arc<dyn ReachabilityProbe>,
    ) -> Self {
        Self {
            settings,
            db,
            probe,
            cache: Mutex::new(None),
            forced: false,
        }
    }

    /// Whether an endpoint is configured.
    pub fn configured(&self) -> bool {
        self.forced || !self.settings.openai_base_url.trim().is_empty()
    }

    /// The model that would be called, including the fallback for an unset
    /// `OPENAI_MODEL`.
    pub fn model(&self) -> String {
        if self.settings.openai_model.trim().is_empty() {
            DEFAULT_MODEL.to_string()
        } else {
            self.settings.openai_model.clone()
        }
    }

    /// Whether the configured endpoint is answering, reusing a recent probe.
    ///
    /// An unconfigured endpoint is never reachable and never probed, so an
    /// instance without an LLM pays nothing here.
    pub fn reachable(&self) -> bool {
        if self.forced {
            return true;
        }
        if !self.configured() {
            return false;
        }
        let cached = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.is_some_and(|(at, value)| at.elapsed() < PROBE_TTL && value)
        };
        if cached {
            return true;
        }
        let value = self
            .probe
            .reachable(&LlmClient::new(&self.settings, PROBE_TIMEOUT).models_url());
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), value));
        value
    }

    /// Forget the cached probe so the next call measures again.
    pub fn invalidate_probe(&self) {
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The environment default for `pass`, used when the operator has not
    /// chosen. Each flag auto-enables once an endpoint is configured.
    fn default_enabled(&self, pass: AiPass) -> bool {
        match pass {
            AiPass::Summarization => self.settings.summarization_enabled(),
            AiPass::MarkdownCleanup => self.settings.md_cleanup_enabled(),
            AiPass::CleanupSummary => self.settings.cleanup_summary_enabled(),
            AiPass::MetadataRepair => self.settings.meta_repair_enabled(),
        }
    }

    /// Whether `pass` would run on the next ingestion.
    ///
    /// Reads no probe: a pass can be enabled while the endpoint is down, and
    /// the ingestion stays fail-soft. Only the page's tickboxes are gated on
    /// reachability.
    pub fn enabled(&self, pass: AiPass) -> bool {
        if self.forced {
            return true;
        }
        if !self.configured() {
            return false;
        }
        self.db
            .ai_pass_enabled(pass.as_str())
            .ok()
            .flatten()
            .unwrap_or_else(|| self.default_enabled(pass))
    }

    /// Record the operator's choice for `pass`.
    pub fn set(&self, pass: AiPass, enabled: bool) -> Result<(), paperflow_core::db::DbError> {
        self.db.set_ai_pass(pass.as_str(), enabled)
    }

    /// Snapshot every pass for rendering and the API.
    pub fn panel(&self) -> AiPanel {
        let configured = self.configured();
        let reachable = self.reachable();
        let passes = AiPass::ALL
            .into_iter()
            .map(|pass| {
                let chosen = self.db.ai_pass_enabled(pass.as_str()).ok().flatten();
                AiPassState {
                    pass,
                    enabled: configured && chosen.unwrap_or_else(|| self.default_enabled(pass)),
                    chosen: chosen.is_some(),
                }
            })
            .collect();
        AiPanel {
            configured,
            reachable,
            model: self.model(),
            passes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedProbe(bool);

    impl ReachabilityProbe for FixedProbe {
        fn reachable(&self, _models_url: &str) -> bool {
            self.0
        }
    }

    /// A probe that records the URL it was asked about, so the normalization is
    /// covered without a server.
    struct RecordingProbe {
        seen: Mutex<Vec<String>>,
    }

    impl ReachabilityProbe for RecordingProbe {
        fn reachable(&self, models_url: &str) -> bool {
            self.seen.lock().unwrap().push(models_url.to_string());
            true
        }
    }

    fn settings() -> Settings {
        let mut settings = Settings::from_env().unwrap();
        settings.openai_base_url = "http://llm.example:1234".to_string();
        settings.openai_model = String::new();
        // Hermetic: the ambient environment may carry the instance's own flags,
        // and these tests are about the stored-preference precedence.
        settings.enable_summarization = None;
        settings.enable_md_cleanup = None;
        settings.enable_cleanup_summary = None;
        settings.enable_meta_repair = None;
        settings
    }

    /// A database plus the directory that has to outlive it.
    fn db() -> (tempfile::TempDir, Arc<Database>) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("paperflow.db")).unwrap());
        (dir, db)
    }

    #[test]
    fn unconfigured_is_never_reachable_and_never_probed() {
        let mut settings = settings();
        settings.openai_base_url = "   ".to_string();
        let (_dir, db) = db();
        let probe = Arc::new(RecordingProbe {
            seen: Mutex::new(Vec::new()),
        });
        let state = AiState::with_probe(
            settings,
            db,
            Arc::clone(&probe) as Arc<dyn ReachabilityProbe>,
        );
        assert!(!state.configured());
        assert!(!state.reachable());
        assert!(probe.seen.lock().unwrap().is_empty());
        assert!(!state.enabled(AiPass::Summarization));
    }

    #[test]
    fn probe_url_targets_the_model_list() {
        let (_dir, db) = db();
        let probe = Arc::new(RecordingProbe {
            seen: Mutex::new(Vec::new()),
        });
        let state = AiState::with_probe(
            settings(),
            db,
            Arc::clone(&probe) as Arc<dyn ReachabilityProbe>,
        );
        assert!(state.reachable());
        assert_eq!(
            probe.seen.lock().unwrap().as_slice(),
            ["http://llm.example:1234/v1/models"]
        );
    }

    #[test]
    fn a_negative_probe_is_not_cached_so_recovery_shows_up() {
        // Caching "unreachable" would hide a recovered endpoint for a whole TTL.
        let (_dir, db) = db();
        let state = AiState::with_probe(settings(), db, Arc::new(FixedProbe(false)));
        assert!(!state.reachable());
        assert!(!state.reachable());
    }

    #[test]
    fn defaults_follow_the_environment_until_the_operator_chooses() {
        let (_dir, db) = db();
        let state = AiState::with_probe(settings(), db, Arc::new(FixedProbe(true)));
        // Auto-enabled: an endpoint is configured and no flag was set.
        assert!(state.enabled(AiPass::Summarization));
        assert!(state.enabled(AiPass::MarkdownCleanup));
        assert!(state.enabled(AiPass::CleanupSummary));

        state.set(AiPass::Summarization, false).unwrap();
        assert!(!state.enabled(AiPass::Summarization));
        // The other passes keep their environment default.
        assert!(state.enabled(AiPass::MetadataRepair));

        let panel = state.panel();
        assert!(panel.switchable());
        assert_eq!(panel.model, DEFAULT_MODEL);
        assert!(!panel.enabled(AiPass::Summarization));
        assert!(panel.state(AiPass::Summarization).unwrap().chosen);
        assert!(!panel.state(AiPass::MarkdownCleanup).unwrap().chosen);
    }

    #[test]
    fn choosing_overrides_an_environment_default_of_on() {
        let (_dir, db) = db();
        let state = AiState::with_probe(settings(), db, Arc::new(FixedProbe(true)));
        state.set(AiPass::MarkdownCleanup, false).unwrap();
        state.set(AiPass::MarkdownCleanup, true).unwrap();
        assert!(state.enabled(AiPass::MarkdownCleanup));
        assert!(state.panel().state(AiPass::MarkdownCleanup).unwrap().chosen);
    }

    #[test]
    fn an_environment_default_of_off_is_respected() {
        let (_dir, db) = db();
        let mut settings = settings();
        settings.enable_md_cleanup = Some(false);
        let state = AiState::with_probe(settings, db, Arc::new(FixedProbe(true)));
        assert!(!state.enabled(AiPass::MarkdownCleanup));
        // And the page can still switch it on.
        state.set(AiPass::MarkdownCleanup, true).unwrap();
        assert!(state.enabled(AiPass::MarkdownCleanup));
    }

    #[test]
    fn a_panel_is_not_switchable_while_the_endpoint_is_down() {
        let (_dir, db) = db();
        let state = AiState::with_probe(settings(), db, Arc::new(FixedProbe(false)));
        let panel = state.panel();
        assert!(panel.configured);
        assert!(!panel.reachable);
        assert!(!panel.switchable());
        // The pass stays enabled: ingestion is fail-soft, only the page hides.
        assert!(panel.enabled(AiPass::Summarization));
    }

    #[test]
    fn every_pass_has_a_distinct_key_label_and_help() {
        let mut keys: Vec<&str> = Vec::new();
        let mut labels: Vec<&str> = Vec::new();
        let mut help: Vec<&str> = Vec::new();
        for pass in AiPass::ALL {
            keys.push(pass.as_str());
            labels.push(pass.label());
            help.push(pass.help());
            assert_eq!(AiPass::from_key(pass.as_str()), Some(pass));
        }
        keys.sort();
        labels.sort();
        help.sort();
        assert!(keys.windows(2).all(|w| w[0] != w[1]), "duplicate key");
        assert!(labels.windows(2).all(|w| w[0] != w[1]), "duplicate label");
        assert!(help.windows(2).all(|w| w[0] != w[1]), "duplicate help");
    }

    #[test]
    fn an_unknown_key_is_not_a_pass() {
        assert_eq!(AiPass::from_key("nope"), None);
        assert_eq!(AiPass::from_key(""), None);
    }
}
