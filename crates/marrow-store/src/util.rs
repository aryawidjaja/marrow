//! Time, duration, and decay helpers.

use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// Current UTC time as an RFC3339 string.
pub fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

/// An RFC3339 timestamp `secs` seconds from now (used for claim leases / TTLs).
pub fn rfc3339_after(secs: i64) -> String {
    (OffsetDateTime::now_utc() + time::Duration::seconds(secs))
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

/// Re-format an RFC3339 timestamp in UTC with a fixed nine-digit fraction
/// (`2024-03-15T12:00:00.000000000Z`), so any two such times compare correctly as strings
/// (plain RFC3339 drops a zero fraction and sorts `12:00:00Z` after `12:00:00.1Z`). `None` if it
/// does not parse.
pub fn normalize_rfc3339(ts: &str) -> Option<String> {
    OffsetDateTime::parse(ts.trim(), &Rfc3339)
        .ok()?
        .to_offset(time::UtcOffset::UTC)
        .format(time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:9]Z"
        ))
        .ok()
}

/// Parse an RFC3339 timestamp to a unix second count.
pub fn to_unix(ts: &str) -> Option<i64> {
    OffsetDateTime::parse(ts, &Rfc3339)
        .ok()
        .map(|t| t.unix_timestamp())
}

/// Parse a duration string like `"30d"`, `"12h"`, `"45m"`, `"10s"`, `"2w"` to seconds.
pub fn parse_duration_secs(s: &str) -> Option<i64> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| c.is_alphabetic())?);
    let n: i64 = num.trim().parse().ok()?;
    let mult = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        "w" => 604_800,
        _ => return None,
    };
    Some(n * mult)
}

/// Whole days between `ts` (RFC3339) and `now_unix`, or `None` if `ts` does not parse. Recall
/// results carry this so an agent can discount an old memory.
pub fn age_days(ts: &str, now_unix: i64) -> Option<i64> {
    to_unix(ts).map(|t| (now_unix - t).max(0) / 86_400)
}

/// How a recalled memory should be read: `active`, `superseded`, `deprecated`, or `expired`
/// (its `expires_at` or `valid_to` has passed). Code-anchor staleness is reported separately.
pub fn status_label(memory: &marrow_memdocs::Memory, now_unix: i64) -> &'static str {
    use marrow_memdocs::Status;
    let fm = &memory.frontmatter;
    match fm.status {
        Status::Superseded => "superseded",
        Status::Deprecated => "deprecated",
        Status::Active => {
            let expiry = fm.decay.as_ref().and_then(|d| d.expires_at.as_deref());
            if [expiry, fm.valid_to.as_deref()]
                .into_iter()
                .flatten()
                .any(|t| is_expired(t, now_unix))
            {
                "expired"
            } else {
                "active"
            }
        }
    }
}

/// True if `expires_at` (RFC3339) is in the past relative to `now_unix`.
pub fn is_expired(expires_at: &str, now_unix: i64) -> bool {
    to_unix(expires_at).is_some_and(|e| e < now_unix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration_secs("30d"), Some(2_592_000));
        assert_eq!(parse_duration_secs("12h"), Some(43_200));
        assert_eq!(parse_duration_secs("2w"), Some(1_209_600));
        assert_eq!(parse_duration_secs("nope"), None);
    }

    #[test]
    fn age_and_status_label() {
        let now = to_unix("2026-06-06T00:00:00Z").unwrap();
        assert_eq!(age_days("2026-06-01T00:00:00Z", now), Some(5));
        let mut m = marrow_memdocs::Memory::default();
        assert_eq!(status_label(&m, now), "active");
        m.frontmatter.valid_to = Some("2026-01-01T00:00:00Z".into());
        assert_eq!(status_label(&m, now), "expired");
        m.frontmatter.status = marrow_memdocs::Status::Superseded;
        assert_eq!(status_label(&m, now), "superseded");
    }

    #[test]
    fn detects_expiry() {
        // 2000-01-01 is well before 2026.
        let now = to_unix("2026-06-06T00:00:00Z").unwrap();
        assert!(is_expired("2000-01-01T00:00:00Z", now));
        assert!(!is_expired("2099-01-01T00:00:00Z", now));
    }
}
