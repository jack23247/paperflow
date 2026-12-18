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

/// The timestamp `days` before now, in the same fixed-width format as
/// [`utc_now_iso`]. Retention cutoffs are compared lexicographically against
/// stored timestamps, which this format keeps sound.
pub fn utc_cutoff_iso(days: u64) -> String {
    // Chrono does day arithmetic in i64 milliseconds; the cap keeps an
    // absurd window from overflowing. A century is far past any retention
    // policy anyone would write down.
    let days = i64::try_from(days).unwrap_or(36_500).min(36_500);
    (Utc::now() - chrono::TimeDelta::days(days))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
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

    #[test]
    fn a_cutoff_lies_the_requested_days_before_now() {
        let cutoff = utc_cutoff_iso(7);
        assert_eq!(cutoff.len(), 20, "{cutoff}");
        // The fixed-width format makes lexicographic comparison a time
        // comparison: anything before the cutoff sorts before it, anything
        // after sorts after.
        let before = (Utc::now() - chrono::TimeDelta::days(8))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let after = (Utc::now() + chrono::TimeDelta::seconds(1))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        assert!(before < cutoff, "{before} vs {cutoff}");
        assert!(after > cutoff, "{after} vs {cutoff}");
        // A zero-day cutoff is now, still fixed-width.
        assert_eq!(utc_cutoff_iso(0).len(), 20);
    }
}
