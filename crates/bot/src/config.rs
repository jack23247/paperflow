//! Bot configuration loaded from environment variables.
//!
//! Port of `bot/config.py`: a plain-`std::env` pattern (the bot image needs
//! no config library). All values are optional: an empty
//! `TELEGRAM_BOT_TOKEN` simply disables the bot.

use std::collections::HashSet;

pub const DEFAULT_TELEGRAM_API_BASE: &str = "https://api.telegram.org";
pub const DEFAULT_PAPERFLOW_API_URL: &str = "http://127.0.0.1:8000";
pub const DEFAULT_READER_URL: &str = "http://localhost:8080";

/// Runtime configuration. Every field maps to an environment variable.
#[derive(Debug, Clone)]
pub struct BotSettings {
    /// Empty token => bot disabled (the process parks instead of crash-looping).
    pub bot_token: String,
    /// Optional allowlist of Telegram user IDs; empty => everyone is allowed.
    pub allowed_user_ids: HashSet<i64>,
    /// Optional allowlist of Telegram usernames (lower-cased, `@` stripped);
    /// checked alongside `allowed_user_ids`. Usernames can be changed by the
    /// user, so IDs remain the stable, preferred key.
    pub allowed_usernames: HashSet<String>,
    /// Base URL of the Paperflow backend, as reachable from the bot process.
    pub paperflow_api_url: String,
    /// Base URL of the reader, as reachable from the user's browser.
    pub reader_url: String,
    /// Bot API base (override point for proxies/tests).
    pub telegram_api_base: String,
}

impl Default for BotSettings {
    fn default() -> Self {
        Self {
            bot_token: String::new(),
            allowed_user_ids: HashSet::new(),
            allowed_usernames: HashSet::new(),
            paperflow_api_url: DEFAULT_PAPERFLOW_API_URL.to_string(),
            reader_url: DEFAULT_READER_URL.to_string(),
            telegram_api_base: DEFAULT_TELEGRAM_API_BASE.to_string(),
        }
    }
}

impl BotSettings {
    /// A non-empty token enables the bot.
    pub fn enabled(&self) -> bool {
        !self.bot_token.is_empty()
    }
}

/// Parse the numeric user-ID entries of the allowlist; everything else is
/// ignored here (`@username` entries live in [`parse_allowed_usernames`]).
pub fn parse_allowed_user_ids(raw: &str) -> HashSet<i64> {
    let mut ids = HashSet::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Ok(id) = part.parse::<i64>() {
            ids.insert(id);
        }
    }
    ids
}

/// Parse the `@username` entries of the allowlist.
///
/// Non-numeric entries are treated as usernames: the leading `@` is optional
/// and matching is case-insensitive, so entries are stored lower-cased.
/// Numeric tokens are user IDs and ignored here.
pub fn parse_allowed_usernames(raw: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        // Numeric => user ID, handled by parse_allowed_user_ids. Python's
        // `str.lstrip("-").isdigit()` accepts any Unicode decimal digit;
        // `is_numeric` is the closest Rust equivalent.
        let unsigned = part.trim_start_matches('-');
        if !unsigned.is_empty() && unsigned.chars().all(|c| c.is_numeric()) {
            continue;
        }
        let part = part.strip_prefix('@').unwrap_or(part);
        if !part.is_empty() {
            names.insert(part.to_lowercase());
        }
    }
    names
}

/// Build [`BotSettings`] from the current environment.
pub fn load_bot_settings() -> BotSettings {
    let get = |key: &str, default: &str| std::env::var(key).unwrap_or_else(|_| default.to_string());
    BotSettings {
        bot_token: get("TELEGRAM_BOT_TOKEN", "").trim().to_string(),
        allowed_user_ids: parse_allowed_user_ids(&get("TELEGRAM_ALLOWED_USER_IDS", "")),
        allowed_usernames: parse_allowed_usernames(&get("TELEGRAM_ALLOWED_USER_IDS", "")),
        paperflow_api_url: get("PAPERFLOW_API_URL", DEFAULT_PAPERFLOW_API_URL)
            .trim()
            .trim_end_matches('/')
            .to_string(),
        reader_url: get("READER_URL", DEFAULT_READER_URL)
            .trim()
            .trim_end_matches('/')
            .to_string(),
        telegram_api_base: get("TELEGRAM_API_BASE", DEFAULT_TELEGRAM_API_BASE)
            .trim()
            .trim_end_matches('/')
            .to_string(),
    }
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

    const PINNED: &[&str] = &[
        "TELEGRAM_BOT_TOKEN",
        "TELEGRAM_ALLOWED_USER_IDS",
        "PAPERFLOW_API_URL",
        "READER_URL",
        "TELEGRAM_API_BASE",
    ];

    /// Load settings with a clean, controlled environment: every pinned bot
    /// variable starts deleted (so unset means "use the default", like the
    /// Python `monkeypatch.delenv` baseline), then `values` are applied.
    fn with_vars(values: &[(&str, &str)]) -> BotSettings {
        for key in PINNED {
            // SAFETY: the env lock serializes all env-touching tests.
            unsafe { std::env::remove_var(key) };
        }
        for (key, value) in values {
            // SAFETY: the env lock serializes all env-touching tests.
            unsafe { std::env::set_var(key, value) };
        }
        let settings = load_bot_settings();
        for key in PINNED {
            // SAFETY: the env lock serializes all env-touching tests.
            unsafe { std::env::remove_var(key) };
        }
        settings
    }

    #[test]
    fn defaults_when_env_unset() {
        let _guard = env_lock();
        let s = with_vars(&[]);
        assert_eq!(s.bot_token, "");
        assert!(!s.enabled());
        assert!(s.allowed_user_ids.is_empty());
        assert!(s.allowed_usernames.is_empty());
        assert_eq!(s.paperflow_api_url, DEFAULT_PAPERFLOW_API_URL);
        assert_eq!(s.reader_url, DEFAULT_READER_URL);
        assert_eq!(s.telegram_api_base, DEFAULT_TELEGRAM_API_BASE);
    }

    #[test]
    fn blank_token_disables_bot() {
        let _guard = env_lock();
        for token in ["", "   "] {
            let s = with_vars(&[("TELEGRAM_BOT_TOKEN", token)]);
            assert_eq!(s.bot_token, "");
            assert!(!s.enabled());
        }
    }

    #[test]
    fn token_is_stripped_and_enables() {
        let _guard = env_lock();
        let s = with_vars(&[("TELEGRAM_BOT_TOKEN", "  abc123  ")]);
        assert_eq!(s.bot_token, "abc123");
        assert!(s.enabled());
    }

    #[test]
    fn urls_strip_whitespace_and_trailing_slash() {
        let _guard = env_lock();
        let s = with_vars(&[
            ("PAPERFLOW_API_URL", " http://pf.example:8000/ "),
            ("READER_URL", "http://reader.local/"),
            ("TELEGRAM_API_BASE", " https://tg.example/"),
        ]);
        assert_eq!(s.paperflow_api_url, "http://pf.example:8000");
        assert_eq!(s.reader_url, "http://reader.local");
        assert_eq!(s.telegram_api_base, "https://tg.example");
    }

    #[test]
    fn parse_allowed_user_ids_matrix() {
        let cases: &[(&str, &[i64])] = &[
            ("", &[]),
            ("   ", &[]),
            (",,,", &[]),
            ("1,2", &[1, 2]),
            ("a,b,3", &[3]),
            ("123, 456", &[123, 456]),
            ("1,1,2", &[1, 2]),
        ];
        for (raw, expected) in cases {
            let ids = parse_allowed_user_ids(raw);
            let expected: HashSet<i64> = expected.iter().copied().collect();
            assert_eq!(ids, expected, "raw={raw:?}");
        }
    }

    #[test]
    fn parse_allowed_usernames_matrix() {
        let cases: &[(&str, &[&str])] = &[
            ("", &[]),
            ("   ", &[]),
            (",,,", &[]),
            ("1,2", &[]),
            ("a,b,3", &["a", "b"]),
            ("123, 456", &[]),
            ("@jack23247, @matt_i_aa", &["jack23247", "matt_i_aa"]),
            ("jack23247, MATT_I_AA", &["jack23247", "matt_i_aa"]),
            ("@Jack23247", &["jack23247"]),
            ("under_score9", &["under_score9"]),
            ("1, @jack23247, 2, @matt_i_aa", &["jack23247", "matt_i_aa"]),
        ];
        for (raw, expected) in cases {
            let names = parse_allowed_usernames(raw);
            let expected: HashSet<String> = expected.iter().map(|s| s.to_string()).collect();
            assert_eq!(names, expected, "raw={raw:?}");
        }
    }

    #[test]
    fn allowlist_env_splits_ids_and_usernames() {
        let _guard = env_lock();
        let s = with_vars(&[("TELEGRAM_ALLOWED_USER_IDS", "1, x, 2")]);
        assert_eq!(s.allowed_user_ids, HashSet::from([1, 2]));
        assert_eq!(s.allowed_usernames, HashSet::from(["x".to_string()]));

        let s = with_vars(&[("TELEGRAM_ALLOWED_USER_IDS", "123, @jack23247, @matt_i_aa")]);
        assert_eq!(s.allowed_user_ids, HashSet::from([123]));
        assert_eq!(
            s.allowed_usernames,
            HashSet::from(["jack23247".to_string(), "matt_i_aa".to_string()])
        );
    }
}
