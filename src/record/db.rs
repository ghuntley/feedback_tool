//! SQLite store: schema migrations, row types, inserts and reads.

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const MIGRATIONS: &[&str] = &[
    include_str!("migrations/001_init.sql"),
    include_str!("migrations/002_fingerprint_status_time.sql"),
    include_str!("migrations/003_usage.sql"),
];

/// Retry `f` while SQLite reports the database busy or locked (up to ~30 s).
fn retry_busy<T>(mut f: impl FnMut() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match f() {
            Err(rusqlite::Error::SqliteFailure(e, _))
                if matches!(
                    e.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            r => return r,
        }
    }
}

pub struct Db {
    pub conn: Connection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SessionRow {
    pub session_id: String,
    pub kind: String,
    pub started_at: String,
    pub harness_version: String,
    pub main_model: String,
    pub feedback_model: String,
    pub prompt_version: String,
    pub pitfalls_version: Option<String>,
    pub env_json: String,
    pub transcript_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BashCallRow {
    pub bash_call_id: i64,
    pub session_id: String,
    pub turn_index: i64,
    pub seq: Option<i64>,
    pub tool_use_id: Option<String>,
    pub command_head: String,
    pub command: Option<String>,
    pub outcome: String,
    pub exit_code: Option<i64>,
    pub is_error: bool,
    pub duration_ms: i64,
    pub cwd: String,
    pub stdout_bytes: i64,
    pub stderr_bytes: i64,
    pub stderr_tail: Option<String>,
    pub fingerprint_id: Option<String>,
    pub streak_id: Option<i64>,
    pub ts: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EventRow {
    pub feedback_id: String,
    pub ts: String,
    pub session_id: String,
    pub turn_start: i64,
    pub turn_end: i64,
    pub seq_start: i64,
    pub seq_end: i64,
    pub trigger: String,
    pub frustration_source: Option<String>,
    pub struggle_kind: Option<String>,
    pub user_prompt: String,
    pub frustration_quote: Option<String>,
    pub agent_summary: Option<String>,
    pub agent_attempted_fixes: Option<String>,
    pub agent_suspected_cause: Option<String>,
    pub primary_fingerprint: Option<String>,
    pub live_env_json: String,
    pub diagnosis_status: String,
    pub diagnosis_json: Option<String>,
    pub diag_input_tokens: Option<i64>,
    pub diag_output_tokens: Option<i64>,
    pub diag_latency_ms: Option<i64>,
    pub redactions: i64,
    pub truncated: bool,
    pub unresolved_ids: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct InterviewRow {
    pub feedback_id: String,
    pub status: String,
    pub problem_prefill: String,
    pub problem_user: Option<String>,
    pub desired_outcome: Option<String>,
    pub answered_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FingerprintRow {
    pub fingerprint_id: String,
    pub error_class: String,
    pub command_head: String,
    pub example_command: Option<String>,
    pub example_stderr: Option<String>,
    pub first_seen: String,
    pub status: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiagnosisUpdate {
    pub status: String,
    pub json: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub latency_ms: Option<i64>,
}

impl Db {
    pub fn open(path: &Path) -> rusqlite::Result<Db> {
        let conn = Connection::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Self::init(conn)
    }

    pub fn open_memory() -> rusqlite::Result<Db> {
        Self::init(Connection::open_in_memory()?)
    }

    /// Open an existing connection, migrating it (tests of older versions).
    pub fn from_connection(conn: Connection) -> rusqlite::Result<Db> {
        Self::init(conn)
    }

    /// Apply only the first `n` migrations (tests).
    pub fn migrations_prefix(conn: &Connection, n: usize) -> rusqlite::Result<()> {
        for (i, m) in MIGRATIONS.iter().take(n).enumerate() {
            conn.execute_batch(m)?;
            conn.execute_batch(&format!("PRAGMA user_version = {}", i + 1))?;
        }
        Ok(())
    }

    fn init(conn: Connection) -> rusqlite::Result<Db> {
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        // Switching to WAL and migrating contend with other processes opening
        // the same file; SQLite can report BUSY at once, skipping the busy
        // timeout, so retry those two steps.
        retry_busy(|| conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)))?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        let db = Db { conn };
        retry_busy(|| db.migrate())?;
        Ok(db)
    }

    pub fn user_version(&self) -> rusqlite::Result<i64> {
        self.conn.query_row("PRAGMA user_version", [], |r| r.get(0))
    }

    /// Apply pending migrations. The write lock is taken before the version
    /// is read, so processes opening a fresh database together cannot both
    /// run the same migration.
    pub fn migrate(&self) -> rusqlite::Result<()> {
        if self.user_version()? as usize >= MIGRATIONS.len() {
            return Ok(());
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let done: usize = tx.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? as usize;
        for (v, m) in MIGRATIONS.iter().enumerate().skip(done) {
            tx.execute_batch(m)?;
            tx.execute_batch(&format!("PRAGMA user_version = {}", v + 1))?;
        }
        tx.commit()
    }

    pub fn upsert_prompt_version(
        &self,
        version: &str,
        texts_json: &str,
        ts: &str,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO prompt_versions (prompt_version, created_at, texts_json) VALUES (?1, ?2, ?3)",
            params![version, ts, texts_json],
        )?;
        Ok(())
    }

    pub fn prompt_texts(&self, version: &str) -> rusqlite::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT texts_json FROM prompt_versions WHERE prompt_version = ?1",
                [version],
                |r| r.get(0),
            )
            .optional()
    }

    pub fn insert_session(&self, s: &SessionRow) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO sessions (session_id, kind, started_at, harness_version, main_model, feedback_model, prompt_version, pitfalls_version, env_json, transcript_path)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![s.session_id, s.kind, s.started_at, s.harness_version, s.main_model, s.feedback_model, s.prompt_version, s.pitfalls_version, s.env_json, s.transcript_path],
        )?;
        Ok(())
    }

    pub fn get_session(&self, id: &str) -> rusqlite::Result<Option<SessionRow>> {
        self.conn
            .query_row(
                "SELECT session_id, kind, started_at, harness_version, main_model, feedback_model, prompt_version, pitfalls_version, env_json, transcript_path FROM sessions WHERE session_id = ?1",
                [id],
                |r| {
                    Ok(SessionRow {
                        session_id: r.get(0)?,
                        kind: r.get(1)?,
                        started_at: r.get(2)?,
                        harness_version: r.get(3)?,
                        main_model: r.get(4)?,
                        feedback_model: r.get(5)?,
                        prompt_version: r.get(6)?,
                        pitfalls_version: r.get(7)?,
                        env_json: r.get(8)?,
                        transcript_path: r.get(9)?,
                    })
                },
            )
            .optional()
    }

    pub fn end_session(&self, id: &str, ts: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE sessions SET ended_at = ?2 WHERE session_id = ?1",
            params![id, ts],
        )?;
        Ok(())
    }

    pub fn mark_degraded(&self, id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE sessions SET recording_degraded = 1 WHERE session_id = ?1",
            [id],
        )?;
        Ok(())
    }

    pub fn ensure_fingerprint(&self, f: &FingerprintRow) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO fingerprints (fingerprint_id, error_class, command_head, example_command, example_stderr, first_seen, status, note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![f.fingerprint_id, f.error_class, f.command_head, f.example_command, f.example_stderr, f.first_seen, f.status, f.note],
        )?;
        Ok(())
    }

    pub fn get_fingerprint(&self, id: &str) -> rusqlite::Result<Option<FingerprintRow>> {
        self.conn
            .query_row(
                "SELECT fingerprint_id, error_class, command_head, example_command, example_stderr, first_seen, status, note FROM fingerprints WHERE fingerprint_id = ?1",
                [id],
                |r| {
                    Ok(FingerprintRow {
                        fingerprint_id: r.get(0)?,
                        error_class: r.get(1)?,
                        command_head: r.get(2)?,
                        example_command: r.get(3)?,
                        example_stderr: r.get(4)?,
                        first_seen: r.get(5)?,
                        status: r.get(6)?,
                        note: r.get(7)?,
                    })
                },
            )
            .optional()
    }

    pub fn set_fingerprint_status(
        &self,
        id: &str,
        status: &str,
        note: Option<&str>,
    ) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE fingerprints SET status = ?2, note = COALESCE(?3, note), status_changed_at = ?4 WHERE fingerprint_id = ?1",
            params![id, status, note, crate::util::now_rfc3339()],
        )
    }

    pub fn insert_bash_call(&self, b: &BashCallRow) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO bash_calls (session_id, turn_index, seq, tool_use_id, command_head, command, outcome, exit_code, is_error, duration_ms, cwd, stdout_bytes, stderr_bytes, stderr_tail, fingerprint_id, streak_id, ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![b.session_id, b.turn_index, b.seq, b.tool_use_id, b.command_head, b.command, b.outcome, b.exit_code, b.is_error, b.duration_ms, b.cwd, b.stdout_bytes, b.stderr_bytes, b.stderr_tail, b.fingerprint_id, b.streak_id, b.ts],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    fn bash_from_row(r: &rusqlite::Row) -> rusqlite::Result<BashCallRow> {
        Ok(BashCallRow {
            bash_call_id: r.get(0)?,
            session_id: r.get(1)?,
            turn_index: r.get(2)?,
            seq: r.get(3)?,
            tool_use_id: r.get(4)?,
            command_head: r.get(5)?,
            command: r.get(6)?,
            outcome: r.get(7)?,
            exit_code: r.get(8)?,
            is_error: r.get(9)?,
            duration_ms: r.get(10)?,
            cwd: r.get(11)?,
            stdout_bytes: r.get(12)?,
            stderr_bytes: r.get(13)?,
            stderr_tail: r.get(14)?,
            fingerprint_id: r.get(15)?,
            streak_id: r.get(16)?,
            ts: r.get(17)?,
        })
    }

    const BASH_COLS: &'static str = "bash_call_id, session_id, turn_index, seq, tool_use_id, command_head, command, outcome, exit_code, is_error, duration_ms, cwd, stdout_bytes, stderr_bytes, stderr_tail, fingerprint_id, streak_id, ts";

    pub fn get_bash_call(&self, id: i64) -> rusqlite::Result<Option<BashCallRow>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {} FROM bash_calls WHERE bash_call_id = ?1",
                    Self::BASH_COLS
                ),
                [id],
                Self::bash_from_row,
            )
            .optional()
    }

    pub fn bash_calls_for_session(&self, session: &str) -> rusqlite::Result<Vec<BashCallRow>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {} FROM bash_calls WHERE session_id = ?1 ORDER BY bash_call_id",
            Self::BASH_COLS
        ))?;
        st.query_map([session], Self::bash_from_row)?.collect()
    }

    pub fn insert_event(&self, e: &EventRow) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO events (feedback_id, ts, session_id, turn_start, turn_end, seq_start, seq_end, trigger, frustration_source, struggle_kind, user_prompt, frustration_quote, agent_summary, agent_attempted_fixes, agent_suspected_cause, primary_fingerprint, live_env_json, diagnosis_status, diagnosis_json, diag_input_tokens, diag_output_tokens, diag_latency_ms, redactions, truncated, unresolved_ids)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)",
            params![e.feedback_id, e.ts, e.session_id, e.turn_start, e.turn_end, e.seq_start, e.seq_end, e.trigger, e.frustration_source, e.struggle_kind, e.user_prompt, e.frustration_quote, e.agent_summary, e.agent_attempted_fixes, e.agent_suspected_cause, e.primary_fingerprint, e.live_env_json, e.diagnosis_status, e.diagnosis_json, e.diag_input_tokens, e.diag_output_tokens, e.diag_latency_ms, e.redactions, e.truncated, e.unresolved_ids],
        )?;
        Ok(())
    }

    pub fn get_event(&self, id: &str) -> rusqlite::Result<Option<EventRow>> {
        let mut st = self.conn.prepare(
            "SELECT feedback_id, ts, session_id, turn_start, turn_end, seq_start, seq_end, trigger, frustration_source, struggle_kind, user_prompt, frustration_quote, agent_summary, agent_attempted_fixes, agent_suspected_cause, primary_fingerprint, live_env_json, diagnosis_status, diagnosis_json, diag_input_tokens, diag_output_tokens, diag_latency_ms, redactions, truncated, unresolved_ids FROM events WHERE feedback_id = ?1",
        )?;
        st.query_row([id], |r| {
            Ok(EventRow {
                feedback_id: r.get(0)?,
                ts: r.get(1)?,
                session_id: r.get(2)?,
                turn_start: r.get(3)?,
                turn_end: r.get(4)?,
                seq_start: r.get(5)?,
                seq_end: r.get(6)?,
                trigger: r.get(7)?,
                frustration_source: r.get(8)?,
                struggle_kind: r.get(9)?,
                user_prompt: r.get(10)?,
                frustration_quote: r.get(11)?,
                agent_summary: r.get(12)?,
                agent_attempted_fixes: r.get(13)?,
                agent_suspected_cause: r.get(14)?,
                primary_fingerprint: r.get(15)?,
                live_env_json: r.get(16)?,
                diagnosis_status: r.get(17)?,
                diagnosis_json: r.get(18)?,
                diag_input_tokens: r.get(19)?,
                diag_output_tokens: r.get(20)?,
                diag_latency_ms: r.get(21)?,
                redactions: r.get(22)?,
                truncated: r.get(23)?,
                unresolved_ids: r.get(24)?,
            })
        })
        .optional()
    }

    pub fn event_ids(&self) -> rusqlite::Result<Vec<String>> {
        let mut st = self
            .conn
            .prepare("SELECT feedback_id FROM events ORDER BY ts, feedback_id")?;
        st.query_map([], |r| r.get(0))?.collect()
    }

    pub fn link_event_call(
        &self,
        fid: &str,
        call: i64,
        role: &str,
        pos: i64,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO event_bash_calls (feedback_id, bash_call_id, role, position) VALUES (?1, ?2, ?3, ?4)",
            params![fid, call, role, pos],
        )?;
        Ok(())
    }

    pub fn event_calls(&self, fid: &str, role: &str) -> rusqlite::Result<Vec<BashCallRow>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {} FROM bash_calls b JOIN event_bash_calls e ON e.bash_call_id = b.bash_call_id
             WHERE e.feedback_id = ?1 AND e.role = ?2 ORDER BY e.position",
            Self::BASH_COLS
                .split(", ")
                .map(|c| format!("b.{c}"))
                .collect::<Vec<_>>()
                .join(", ")
        ))?;
        st.query_map(params![fid, role], Self::bash_from_row)?
            .collect()
    }

    pub fn finish_diagnosis(&self, fid: &str, d: &DiagnosisUpdate) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE events SET diagnosis_status = ?2, diagnosis_json = ?3, diag_input_tokens = ?4, diag_output_tokens = ?5, diag_latency_ms = ?6 WHERE feedback_id = ?1",
            params![fid, d.status, d.json, d.input_tokens, d.output_tokens, d.latency_ms],
        )?;
        Ok(())
    }

    pub fn insert_interview(&self, i: &InterviewRow) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO interviews (feedback_id, status, problem_prefill, problem_user, desired_outcome, answered_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![i.feedback_id, i.status, i.problem_prefill, i.problem_user, i.desired_outcome, i.answered_at],
        )?;
        Ok(())
    }

    pub fn get_interview(&self, fid: &str) -> rusqlite::Result<Option<InterviewRow>> {
        self.conn
            .query_row(
                "SELECT feedback_id, status, problem_prefill, problem_user, desired_outcome, answered_at FROM interviews WHERE feedback_id = ?1",
                [fid],
                |r| {
                    Ok(InterviewRow {
                        feedback_id: r.get(0)?,
                        status: r.get(1)?,
                        problem_prefill: r.get(2)?,
                        problem_user: r.get(3)?,
                        desired_outcome: r.get(4)?,
                        answered_at: r.get(5)?,
                    })
                },
            )
            .optional()
    }

    /// Mark pending diagnoses of a session as aborted (exit without drain).
    pub fn abort_pending(&self, session: &str) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE events SET diagnosis_status = 'aborted' WHERE session_id = ?1 AND diagnosis_status = 'pending'",
            [session],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migrates_from_empty() {
        let db = Db::open_memory().unwrap();
        assert_eq!(db.user_version().unwrap(), MIGRATIONS.len() as i64);
        // re-running is a no-op
        db.migrate().unwrap();
    }
}
