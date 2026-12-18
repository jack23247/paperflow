//! Application configuration loaded from environment variables and `.env`.
//!
//! Port of `backend/config.py`. Every field maps to an environment variable
//! (names unchanged); a `.env` file in the working directory is loaded first
//! but never overrides real environment variables.

use std::path::{Path, PathBuf};

/// One configuration field: an environment variable with a default.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid value for {key}: {value:?} (expected a boolean)")]
    InvalidBool { key: String, value: String },
    #[error("invalid value for {key}: {value:?} (expected an integer)")]
    InvalidInt { key: String, value: String },
}

/// Runtime configuration. Every field maps to an environment variable.
#[derive(Debug, Clone)]
pub struct Settings {
    // --- Instance -------------------------------------------------------------
    /// Instance name shown in the reader site's `<title>` and hub menu bar.
    pub site_title: String,

    // --- Timezone -------------------------------------------------------------
    /// Timezone for log formatting (stored timestamps are always ISO-8601 UTC).
    pub tz: String,

    // --- LLM services -----------------------------------------------------------
    pub openai_base_url: String,
    pub openai_api_key: String,
    pub openai_model: String,
    /// `None` => auto: enabled when a base URL is configured.
    pub enable_summarization: Option<bool>,
    /// `None` => auto: enabled when a base URL is configured.
    pub enable_md_cleanup: Option<bool>,
    /// `None` => auto: enabled when a base URL is configured.
    pub enable_cleanup_summary: Option<bool>,
    /// `None` => auto: enabled when a base URL is configured.
    pub enable_meta_repair: Option<bool>,

    // --- Storage ------------------------------------------------------------------
    pub data_dir: PathBuf,
    pub static_dir: PathBuf,

    // --- HTTP services ------------------------------------------------------------
    /// `0.0.0.0` is required so Docker Compose can route traffic into the
    /// container; the port is only exposed on the internal compose network.
    #[allow(rustdoc::invalid_html_tags)]
    pub api_host: String,
    pub api_port: u16,
    pub max_upload_mb: u64,
    /// How long terminal (done/failed/abandoned) ingest jobs are kept before
    /// pruning. A pruned job's status page answers 404; active jobs are never
    /// candidates.
    pub ingest_job_retention_days: u64,
    /// Base URL of the reader's static site, as reachable from the operator's
    /// browser (builds the absolute 303 redirect target).
    pub reader_url: String,
    /// Base URL of the markitdown converter sidecar (`converter/`), as
    /// reachable from this process. Compose hardcodes the service-to-service
    /// URL; the default is the local-development address from `.env.example`.
    pub converter_url: String,
}

impl Settings {
    /// Scratch area for in-flight site-build staging jobs (wiped on restart).
    pub fn work_dir(&self) -> PathBuf {
        self.data_dir.join("work")
    }

    pub fn summarization_enabled(&self) -> bool {
        self.enable_summarization
            .unwrap_or(!self.openai_base_url.is_empty())
    }

    pub fn md_cleanup_enabled(&self) -> bool {
        self.enable_md_cleanup
            .unwrap_or(!self.openai_base_url.is_empty())
    }

    pub fn cleanup_summary_enabled(&self) -> bool {
        self.enable_cleanup_summary
            .unwrap_or(!self.openai_base_url.is_empty())
    }

    pub fn meta_repair_enabled(&self) -> bool {
        self.enable_meta_repair
            .unwrap_or(!self.openai_base_url.is_empty())
    }
}

/// Load `.env` from the current directory (if present) without overriding
/// existing environment variables, then build [`Settings`].
pub fn load() -> Result<Settings, ConfigError> {
    // A missing .env is fine (containers pass real environment variables);
    // a malformed one is ignored, matching dotenv semantics.
    let _ = dotenvy::dotenv();
    Settings::from_env()
}

impl Settings {
    /// Build settings from the current environment.
    pub fn from_env() -> Result<Settings, ConfigError> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let defaults = Settings {
            site_title: env_string("SITE_TITLE", "Paperflow"),
            tz: env_string("TZ", "UTC"),
            openai_base_url: env_string("OPENAI_BASE_URL", ""),
            openai_api_key: env_string("OPENAI_API_KEY", ""),
            openai_model: env_string("OPENAI_MODEL", ""),
            enable_summarization: env_option_bool("ENABLE_SUMMARIZATION")?,
            enable_md_cleanup: env_option_bool("ENABLE_MD_CLEANUP")?,
            enable_cleanup_summary: env_option_bool("ENABLE_CLEANUP_SUMMARY")?,
            enable_meta_repair: env_option_bool("ENABLE_META_REPAIR")?,
            data_dir: env_path("DATA_DIR", &cwd.join("data")),
            static_dir: env_path("STATIC_DIR", &cwd.join("reader").join("static")),
            api_host: env_string("API_HOST", "0.0.0.0"),
            api_port: env_u16("API_PORT", 8000)?,
            max_upload_mb: env_int("MAX_UPLOAD_MB", 50)?,
            ingest_job_retention_days: env_int("INGEST_JOB_RETENTION_DAYS", 7)?,
            reader_url: env_string("READER_URL", "http://localhost:8080"),
            converter_url: env_string("CONVERTER_URL", "http://127.0.0.1:8001"),
        };
        Ok(defaults)
    }
}

/// An environment string: the variable's value when set (even to ""), else
/// the default — mirroring pydantic-settings semantics.
fn env_string(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn env_path(key: &str, default: &Path) -> PathBuf {
    match std::env::var(key) {
        Ok(value) if !value.trim().is_empty() => PathBuf::from(value),
        _ => default.to_path_buf(),
    }
}

/// An optional boolean: unset or blank => `None` (auto); otherwise parsed
/// with pydantic's truthy/falsy tokens.
fn env_option_bool(key: &str) -> Result<Option<bool>, ConfigError> {
    let Ok(raw) = std::env::var(key) else {
        return Ok(None);
    };
    let value = raw.trim();
    if value.is_empty() {
        return Ok(None);
    }
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" | "t" | "y" => Ok(Some(true)),
        "0" | "false" | "no" | "off" | "f" | "n" => Ok(Some(false)),
        _ => Err(ConfigError::InvalidBool {
            key: key.to_string(),
            value: raw,
        }),
    }
}

fn env_int(key: &str, default: u64) -> Result<u64, ConfigError> {
    let Ok(raw) = std::env::var(key) else {
        return Ok(default);
    };
    let value = raw.trim();
    if value.is_empty() {
        return Ok(default);
    }
    value.parse::<u64>().map_err(|_| ConfigError::InvalidInt {
        key: key.to_string(),
        value: raw,
    })
}

fn env_u16(key: &str, default: u16) -> Result<u16, ConfigError> {
    let Ok(raw) = std::env::var(key) else {
        return Ok(default);
    };
    let value = raw.trim();
    if value.is_empty() {
        return Ok(default);
    }
    value.parse::<u16>().map_err(|_| ConfigError::InvalidInt {
        key: key.to_string(),
        value: raw,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// Env mutation is process-global: serialize every env-touching test.
    fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Run `f` with a clean, controlled environment.
    fn with_env(vars: &[(&str, &str)], f: impl FnOnce()) {
        for (key, value) in vars {
            // SAFETY: the env lock serializes all env-touching tests.
            unsafe { std::env::set_var(key, value) };
        }
        f();
        for (key, _) in vars {
            // SAFETY: see above.
            unsafe { std::env::remove_var(key) };
        }
    }

    const CLEAN: &[&str] = &[
        "SITE_TITLE",
        "TZ",
        "OPENAI_BASE_URL",
        "OPENAI_API_KEY",
        "OPENAI_MODEL",
        "ENABLE_SUMMARIZATION",
        "ENABLE_MD_CLEANUP",
        "ENABLE_CLEANUP_SUMMARY",
        "ENABLE_META_REPAIR",
        "DATA_DIR",
        "STATIC_DIR",
        "API_HOST",
        "API_PORT",
        "MAX_UPLOAD_MB",
        "INGEST_JOB_RETENTION_DAYS",
        "READER_URL",
        "CONVERTER_URL",
    ];

    fn clear_all() {
        for key in CLEAN {
            // SAFETY: single-threaded test env manipulation (see with_env).
            unsafe { std::env::remove_var(key) };
        }
    }

    #[test]
    fn defaults_match_the_python_settings() {
        let _guard = env_lock();
        clear_all();
        let s = Settings::from_env().unwrap();
        assert_eq!(s.site_title, "Paperflow");
        assert_eq!(s.tz, "UTC");
        assert_eq!(s.api_host, "0.0.0.0");
        assert_eq!(s.api_port, 8000);
        assert_eq!(s.max_upload_mb, 50);
        assert_eq!(s.ingest_job_retention_days, 7);
        assert_eq!(s.reader_url, "http://localhost:8080");
        assert_eq!(s.converter_url, "http://127.0.0.1:8001");
        assert_eq!(s.data_dir, std::env::current_dir().unwrap().join("data"));
        assert!(s.enable_summarization.is_none());
        // Auto: no base URL configured => disabled.
        assert!(!s.summarization_enabled());
        assert!(!s.md_cleanup_enabled());
        assert!(!s.cleanup_summary_enabled());
        assert!(!s.meta_repair_enabled());
    }

    #[test]
    fn env_vars_override_defaults() {
        let _guard = env_lock();
        clear_all();
        with_env(
            &[
                ("SITE_TITLE", "My Library"),
                ("API_PORT", "9000"),
                ("MAX_UPLOAD_MB", "10"),
                ("INGEST_JOB_RETENTION_DAYS", "30"),
                ("OPENAI_BASE_URL", "http://llm:1234"),
                ("ENABLE_SUMMARIZATION", "false"),
                ("CONVERTER_URL", "http://converter:8000"),
            ],
            || {
                let s = Settings::from_env().unwrap();
                assert_eq!(s.site_title, "My Library");
                assert_eq!(s.api_port, 9000);
                assert_eq!(s.max_upload_mb, 10);
                assert_eq!(s.ingest_job_retention_days, 30);
                assert_eq!(s.converter_url, "http://converter:8000");
                // An explicit flag wins over the auto rule (base URL set)...
                assert_eq!(s.enable_summarization, Some(false));
                assert!(!s.summarization_enabled());
                // ...and the other flags auto-enable with a base URL configured.
                assert!(s.md_cleanup_enabled());
                assert!(s.cleanup_summary_enabled());
                assert!(s.meta_repair_enabled());
            },
        );
        clear_all();
    }

    #[test]
    fn empty_flag_env_value_is_auto() {
        let _guard = env_lock();
        clear_all();
        with_env(
            &[
                ("ENABLE_MD_CLEANUP", ""),
                ("OPENAI_BASE_URL", "http://llm:1234"),
            ],
            || {
                let s = Settings::from_env().unwrap();
                assert!(s.enable_md_cleanup.is_none());
                assert!(s.md_cleanup_enabled());
            },
        );
        clear_all();
    }

    #[test]
    fn invalid_int_and_bool_are_errors() {
        let _guard = env_lock();
        clear_all();
        with_env(&[("API_PORT", "not-a-port")], || {
            assert!(Settings::from_env().is_err());
        });
        with_env(&[("ENABLE_SUMMARIZATION", "maybe")], || {
            let err = Settings::from_env().unwrap_err();
            assert!(err.to_string().contains("ENABLE_SUMMARIZATION"));
        });
        clear_all();
    }

    #[test]
    fn work_dir_lives_under_data_dir() {
        let _guard = env_lock();
        clear_all();
        with_env(&[("DATA_DIR", "/tmp/pf-data")], || {
            let s = Settings::from_env().unwrap();
            assert_eq!(
                s.work_dir(),
                std::path::Path::new("/tmp/pf-data").join("work")
            );
        });
        clear_all();
    }

    // The three ENABLE_* flags carry the same auto semantics, and
    // backend/tests/test_config.py pins them per flag.

    #[test]
    fn summarization_flag_env_semantics() {
        let _guard = env_lock();
        clear_all();
        // Empty or blank value => auto (None), disabled without a base URL.
        for raw in ["", "   "] {
            with_env(&[("ENABLE_SUMMARIZATION", raw)], || {
                let s = Settings::from_env().unwrap();
                assert!(s.enable_summarization.is_none());
                assert!(!s.summarization_enabled());
            });
        }
        // Unset => auto.
        let s = Settings::from_env().unwrap();
        assert!(s.enable_summarization.is_none());
        // Explicit values.
        with_env(&[("ENABLE_SUMMARIZATION", "false")], || {
            assert_eq!(
                Settings::from_env().unwrap().enable_summarization,
                Some(false)
            );
        });
        with_env(&[("ENABLE_SUMMARIZATION", "true")], || {
            let s = Settings::from_env().unwrap();
            assert_eq!(s.enable_summarization, Some(true));
            assert!(s.summarization_enabled());
        });
        // Unset + base URL => auto-enables.
        clear_all();
        with_env(&[("OPENAI_BASE_URL", "http://llm.example/v1")], || {
            let s = Settings::from_env().unwrap();
            assert!(s.enable_summarization.is_none());
            assert!(s.summarization_enabled());
        });
        clear_all();
    }

    #[test]
    fn md_cleanup_flag_env_semantics() {
        let _guard = env_lock();
        clear_all();
        for raw in ["", "   "] {
            with_env(&[("ENABLE_MD_CLEANUP", raw)], || {
                let s = Settings::from_env().unwrap();
                assert!(s.enable_md_cleanup.is_none());
                assert!(!s.md_cleanup_enabled());
            });
        }
        let s = Settings::from_env().unwrap();
        assert!(s.enable_md_cleanup.is_none());
        with_env(&[("ENABLE_MD_CLEANUP", "false")], || {
            assert_eq!(Settings::from_env().unwrap().enable_md_cleanup, Some(false));
        });
        with_env(&[("ENABLE_MD_CLEANUP", "true")], || {
            let s = Settings::from_env().unwrap();
            assert_eq!(s.enable_md_cleanup, Some(true));
            assert!(s.md_cleanup_enabled());
        });
        clear_all();
        with_env(&[("OPENAI_BASE_URL", "http://llm.example/v1")], || {
            let s = Settings::from_env().unwrap();
            assert!(s.enable_md_cleanup.is_none());
            assert!(s.md_cleanup_enabled());
        });
        clear_all();
    }

    #[test]
    fn meta_repair_flag_env_semantics() {
        let _guard = env_lock();
        clear_all();
        for raw in ["", "   "] {
            with_env(&[("ENABLE_META_REPAIR", raw)], || {
                let s = Settings::from_env().unwrap();
                assert!(s.enable_meta_repair.is_none());
                assert!(!s.meta_repair_enabled());
            });
        }
        let s = Settings::from_env().unwrap();
        assert!(s.enable_meta_repair.is_none());
        with_env(&[("ENABLE_META_REPAIR", "false")], || {
            assert_eq!(
                Settings::from_env().unwrap().enable_meta_repair,
                Some(false)
            );
        });
        with_env(&[("ENABLE_META_REPAIR", "true")], || {
            let s = Settings::from_env().unwrap();
            assert_eq!(s.enable_meta_repair, Some(true));
            assert!(s.meta_repair_enabled());
        });
        clear_all();
        with_env(&[("OPENAI_BASE_URL", "http://llm.example/v1")], || {
            let s = Settings::from_env().unwrap();
            assert!(s.enable_meta_repair.is_none());
            assert!(s.meta_repair_enabled());
        });
        clear_all();
    }
}
