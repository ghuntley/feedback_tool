//! Known pitfalls: human-authored, keyed by environment class, injected
//! into the system prompt only when `FEEDBACK_TOOL_PITFALLS=1`.

use crate::record::db::Db;
use rusqlite::params;

pub const MAX_PITFALLS: usize = 5;
pub const MAX_CHARS: usize = 600;

#[derive(Debug, Clone, PartialEq)]
pub struct Pitfall {
    pub pitfall_id: i64,
    pub env_class: String,
    pub fingerprint_id: Option<String>,
    pub text: String,
    pub status: String,
}

pub fn add(
    db: &Db,
    env_class: &str,
    fingerprint: Option<&str>,
    text: &str,
) -> rusqlite::Result<i64> {
    db.conn.execute(
        "INSERT INTO pitfalls (env_class, fingerprint_id, text, status, created_at) VALUES (?1, ?2, ?3, 'active', ?4)",
        params![env_class, fingerprint, text, crate::util::now_rfc3339()],
    )?;
    Ok(db.conn.last_insert_rowid())
}

pub fn retire(db: &Db, id: i64) -> rusqlite::Result<usize> {
    db.conn.execute(
        "UPDATE pitfalls SET status = 'retired', retired_at = ?2 WHERE pitfall_id = ?1",
        params![id, crate::util::now_rfc3339()],
    )
}

pub fn list(db: &Db, all: bool) -> rusqlite::Result<Vec<Pitfall>> {
    let mut st = db.conn.prepare(
        "SELECT pitfall_id, env_class, fingerprint_id, text, status FROM pitfalls
         WHERE (?1 OR status = 'active') ORDER BY pitfall_id",
    )?;
    st.query_map([all], |r| {
        Ok(Pitfall {
            pitfall_id: r.get(0)?,
            env_class: r.get(1)?,
            fingerprint_id: r.get(2)?,
            text: r.get(3)?,
            status: r.get(4)?,
        })
    })?
    .collect()
}

/// Bulleted injection text and its version hash, within the caps.
pub fn injection(pitfalls: &[Pitfall], env_class: &str) -> Option<(String, String)> {
    let mut text = String::new();
    let active = pitfalls
        .iter()
        .filter(|p| p.status == "active" && p.env_class == env_class);
    for p in active.take(MAX_PITFALLS) {
        let line = format!("- {}\n", p.text.trim());
        if text.chars().count() + line.chars().count() > MAX_CHARS {
            break;
        }
        text.push_str(&line);
    }
    if text.is_empty() {
        return None;
    }
    let version = crate::util::sha256_hex(text.as_bytes())[..16].to_string();
    Some((text.trim_end().to_string(), version))
}

/// Active pitfalls whose fingerprint has not recurred for `days` days.
pub fn stale(db: &Db, days: i64) -> rusqlite::Result<Vec<i64>> {
    let mut st = db.conn.prepare(
        "SELECT p.pitfall_id FROM pitfalls p WHERE p.status = 'active' AND p.fingerprint_id IS NOT NULL
         AND NOT EXISTS (SELECT 1 FROM bash_calls b WHERE b.fingerprint_id = p.fingerprint_id
                         AND julianday(b.ts) > julianday('now') - ?1)",
    )?;
    st.query_map([days], |r| r.get(0))?.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn caps_and_class() {
        let mk = |i: i64, c: &str, t: &str| Pitfall {
            pitfall_id: i,
            env_class: c.into(),
            fingerprint_id: None,
            text: t.into(),
            status: "active".into(),
        };
        let ps: Vec<Pitfall> = (0..10)
            .map(|i| mk(i, "linux/nix/no-container", "use devenv shell"))
            .collect();
        let (t, v) = injection(&ps, "linux/nix/no-container").unwrap();
        assert_eq!(t.lines().count(), MAX_PITFALLS);
        assert_eq!(v.len(), 16);
        assert!(injection(&ps, "macos/no-nix/no-container").is_none());
        let long = vec![mk(1, "x", &"a".repeat(700))];
        assert!(injection(&long, "x").is_none());
    }
}
