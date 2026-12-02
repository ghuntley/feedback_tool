//! Small shared helpers: timestamps, ids, text caps, hashing.

use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// RFC 3339 UTC timestamp with millisecond precision.
pub fn now_rfc3339() -> String {
    let now = OffsetDateTime::now_utc();
    let now = now
        .replace_nanosecond(now.millisecond() as u32 * 1_000_000)
        .unwrap_or(now);
    now.format(&Rfc3339).unwrap_or_default()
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
