//! Time helpers. All stored timestamps are ISO-8601 UTC.

use chrono::Utc;

/// Current time as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn utc_now_iso() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// The timestamp `days` before now, in the same fixed-width format as
/// [`utc_now_iso`], so cutoffs compare lexicographically against stored
/// timestamps.
pub fn utc_cutoff_iso(days: u64) -> String {
    // Chrono does day arithmetic in i64 milliseconds; the cap keeps an
    // absurd window from overflowing.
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
        // Fixed-width format: lexicographic order is time order.
        let before = (Utc::now() - chrono::TimeDelta::days(8))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let after = (Utc::now() + chrono::TimeDelta::seconds(1))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        assert!(before < cutoff, "{before} vs {cutoff}");
        assert!(after > cutoff, "{after} vs {cutoff}");
        assert_eq!(utc_cutoff_iso(0).len(), 20);
    }
}
