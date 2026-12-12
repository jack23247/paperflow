//! Time helpers (port of `backend/timeutil.py`). All stored timestamps are
//! ISO-8601 UTC.
//!
//! Python's `get_tz` (a zoneinfo wrapper with a UTC fallback) is deliberately
//! not ported: nothing in the backend uses it, and every timestamp this port
//! produces is UTC. Its test therefore has no counterpart here.

use chrono::Utc;

/// Current time as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn utc_now_iso() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_now_iso_has_the_expected_shape() {
        let now = utc_now_iso();
        assert_eq!(now.len(), 20, "{now}");
        assert!(now.ends_with('Z'), "{now}");
        assert_eq!(&now[4..5], "-");
        assert_eq!(&now[10..11], "T");
    }
}
