//! Transcript retention: which session transcripts to purge.

use time::OffsetDateTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionConfig {
    pub days: i64,
    pub feedback_days: i64,
    pub replay_days: i64,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        RetentionConfig {
            days: 30,
            feedback_days: 365,
            replay_days: 30,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub session_id: String,
    pub kind: String,
    pub started_at: OffsetDateTime,
    pub cited_by_event: bool,
    pub purged: bool,
}

/// Retention window in days for a session.
pub fn window_days(c: &Candidate, cfg: &RetentionConfig) -> i64 {
    if c.kind != "chat" {
        cfg.replay_days
    } else if c.cited_by_event {
        cfg.feedback_days
    } else {
        cfg.days
    }
}

/// Sessions whose transcripts should be purged at `now`.
pub fn select_purge(
    cands: &[Candidate],
    now: OffsetDateTime,
    cfg: &RetentionConfig,
) -> Vec<String> {
    cands
        .iter()
        .filter(|c| !c.purged)
        .filter(|c| (now - c.started_at).whole_days() >= window_days(c, cfg))
        .map(|c| c.session_id.clone())
        .collect()
}

/// Apply retention against the database; deletes JSONL files and sets
/// `transcript_purged_at`. Returns purged session ids.
pub fn gc(
    db: &super::db::Db,
    now: OffsetDateTime,
    cfg: &RetentionConfig,
) -> rusqlite::Result<Vec<String>> {
    let mut st = db.conn.prepare(
        "SELECT s.session_id, s.kind, s.started_at, s.transcript_purged_at IS NOT NULL,
                EXISTS(SELECT 1 FROM events e WHERE e.session_id = s.session_id), s.transcript_path
         FROM sessions s WHERE s.transcript_path IS NOT NULL",
    )?;
    let rows: Vec<(Candidate, String)> = st
        .query_map([], |r| {
            let started: String = r.get(2)?;
            Ok((
                Candidate {
                    session_id: r.get(0)?,
                    kind: r.get(1)?,
                    started_at: crate::util::parse_rfc3339(&started).unwrap_or(now),
                    purged: r.get(3)?,
                    cited_by_event: r.get(4)?,
                },
                r.get::<_, String>(5)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    let cands: Vec<Candidate> = rows.iter().map(|(c, _)| c.clone()).collect();
    let purge = select_purge(&cands, now, cfg);
    let ts = crate::util::now_rfc3339();
    for id in &purge {
        if let Some((_, path)) = rows.iter().find(|(c, _)| &c.session_id == id) {
            let _ = std::fs::remove_file(path);
        }
        db.conn.execute(
            "UPDATE sessions SET transcript_purged_at = ?2 WHERE session_id = ?1",
            rusqlite::params![id, ts],
        )?;
    }
    Ok(purge)
}
