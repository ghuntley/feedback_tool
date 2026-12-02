//! Small shared helpers: timestamps, ids, text caps, hashing.

use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// RFC 3339 UTC timestamp, always `YYYY-MM-DDTHH:MM:SS.mmmZ`. The fixed
/// width matters: timestamps are compared and sorted as strings in SQLite,
/// and the well-known RFC 3339 formatter drops trailing zeros (`...:00Z`
/// would sort after `...:00.1Z`).
pub fn now_rfc3339() -> String {
    format_ts(OffsetDateTime::now_utc())
}

fn format_ts(t: OffsetDateTime) -> String {
    const FMT: &[time::format_description::BorrowedFormatItem<'static>] = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    t.format(FMT).unwrap_or_default()
}

/// Parse an RFC 3339 timestamp; `None` when malformed.
pub fn parse_rfc3339(s: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(s, &Rfc3339).ok()
}

/// Time-ordered id with a prefix, e.g. `fb_0193...`.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::now_v7().simple())
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// Cap a string at `max` bytes (on a char boundary), appending a marker that
/// says how many bytes were cut. Returns the text and whether it was cut.
pub fn cap(s: &str, max: usize) -> (String, bool) {
    if s.len() <= max {
        return (s.to_string(), false);
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    (
        format!("{}…[truncated {} bytes]", &s[..end], s.len() - end),
        true,
    )
}

/// Keep the last `max` bytes of `s` (on a char boundary).
pub fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timestamps_are_fixed_width_and_sort_as_strings() {
        let base = parse_rfc3339("2026-12-02T08:00:00Z").unwrap();
        let ms = |n: i64| format_ts(base + time::Duration::milliseconds(n));
        assert_eq!(ms(0), "2026-12-02T08:00:00.000Z");
        assert_eq!(ms(500), "2026-12-02T08:00:00.500Z");
        assert!(ms(0) < ms(1) && ms(999) < ms(1000));
        assert!(parse_rfc3339(&ms(45)).is_some());
        assert_eq!(now_rfc3339().len(), 24);
    }
    #[test]
    fn cap_marks_truncation() {
        let (s, t) = cap("héllo world", 3);
        assert!(t);
        assert!(s.starts_with('h'));
        assert!(s.contains("truncated"));
        assert_eq!(cap("abc", 3), ("abc".to_string(), false));
    }
    #[test]
    fn tail_respects_boundaries() {
        assert_eq!(tail("ééé", 3), "é");
        assert_eq!(tail("abc", 10), "abc");
    }
    #[test]
    fn ids_are_prefixed_and_unique() {
        let a = new_id("fb");
        let b = new_id("fb");
        assert!(a.starts_with("fb_"));
        assert_ne!(a, b);
    }
}
