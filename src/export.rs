//! CSV export (RFC 4180, CRLF, formula guard), derived from SQLite.

use crate::record::db::Db;
use rusqlite::types::ValueRef;
use serde_json::{Value, json};
use std::path::Path;

pub const SCHEMA_VERSION: &str = "1";
/// Cells are capped well under Excel's 32,767-character limit.
pub const CELL_CAP: usize = 30_000;

pub const EVENT_COLUMNS: &[&str] = &[
    // pointer
    "feedback_id",
    "timestamp_utc",
    "schema_version",
    "session_id",
    "turn_start",
    "turn_end",
    "seq_start",
    "seq_end",
    "transcript_path",
    // trigger
    "trigger",
    "frustration_source",
    "struggle_kind",
    // versions
    "harness_version",
    "main_model",
    "feedback_model",
    "prompt_version",
    "pitfalls_version",
    // claims
    "user_prompt",
    "frustration_quote",
    "agent_summary",
    "agent_attempted_fixes",
    "agent_suspected_cause",
    // failure
    "failure_count",
    "first_failing_command",
    "last_exit_code",
    "timed_out",
    "fingerprint_id",
    "fingerprint_count",
    "failing_commands_json",
    "preceding_commands_json",
    // env
    "os",
    "shell",
    "cwd",
    "in_nix_shell",
    "env_json",
    // interview
    "interview_problem_prefill",
    "interview_problem_user",
    "interview_desired_outcome",
    "interview_status",
    // diagnosis
    "diagnosis_category",
    "root_cause_hypothesis",
    "evidence",
    "agent_claim_assessment",
    "fix_target",
    "suggested_fix",
    "confidence",
    "diagnosis_status",
    "subagent_input_tokens",
    "subagent_output_tokens",
    "subagent_latency_ms",
    // hygiene
    "redactions",
    "truncated",
];

pub const JSON_COLUMNS: &[&str] = &[
    "failing_commands_json",
    "preceding_commands_json",
    "env_json",
];

fn guarded_start(c: Option<char>) -> bool {
    matches!(c, Some('=' | '+' | '-' | '@' | '\t' | '\r' | '\''))
}

/// Formula guard: prefix `'` when a text cell starts with `= + - @ TAB CR`
/// (or `'` itself, so the guard is reversible).
pub fn guard(s: &str) -> String {
    if guarded_start(s.chars().next()) {
        format!("'{s}")
    } else {
        s.to_string()
    }
}

/// Inverse of `guard` for cells that were guarded.
pub fn unguard(s: &str) -> String {
    match s.strip_prefix('\'') {
        Some(rest) if guarded_start(rest.chars().next()) => rest.to_string(),
        _ => s.to_string(),
    }
}

fn cell_cap(s: &str) -> String {
    crate::util::cap(s, CELL_CAP).0
}

/// Write rows as RFC 4180 CSV. Columns named in `json_cols` are exempt
/// from the formula guard.
pub fn write_csv(header: &[&str], rows: &[Vec<String>], json_cols: &[&str]) -> Vec<u8> {
    let mut w = csv::WriterBuilder::new()
        .terminator(csv::Terminator::CRLF)
        .quote_style(csv::QuoteStyle::Necessary)
        .from_writer(vec![]);
    w.write_record(header).unwrap();
    for row in rows {
        let rec: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let c = cell_cap(c);
                if header
                    .get(i)
                    .map(|h| json_cols.contains(h))
                    .unwrap_or(false)
                {
                    c
                } else {
                    guard(&c)
                }
            })
            .collect();
        w.write_record(&rec).unwrap();
    }
    w.into_inner().unwrap()
}

/// Read CSV produced by `write_csv` back into (header, rows), unguarded.
pub fn read_csv(data: &[u8], json_cols: &[&str]) -> csv::Result<(Vec<String>, Vec<Vec<String>>)> {
    let mut r = csv::ReaderBuilder::new()
        .has_headers(true)
        .from_reader(data);
    let header: Vec<String> = r.headers()?.iter().map(str::to_string).collect();
    let mut rows = vec![];
    for rec in r.records() {
        let rec = rec?;
        rows.push(
            rec.iter()
                .enumerate()
                .map(|(i, c)| {
                    if header
                        .get(i)
                        .map(|h| json_cols.contains(&h.as_str()))
                        .unwrap_or(false)
                    {
                        c.to_string()
                    } else {
                        unguard(c)
                    }
                })
                .collect(),
        );
    }
    Ok((header, rows))
}

fn s(v: &Option<String>) -> String {
    v.clone().unwrap_or_default()
}

fn calls_json(calls: &[crate::record::db::BashCallRow], full: bool) -> String {
    Value::Array(
        calls
            .iter()
            .map(|c| {
                if full {
                    json!({"tool_use_id": c.tool_use_id, "command": c.command, "exit_code": c.exit_code,
                           "outcome": c.outcome, "duration_ms": c.duration_ms, "stderr_tail": c.stderr_tail})
                } else {
                    json!({"command_head": c.command_head, "command": c.command, "exit_code": c.exit_code})
                }
            })
            .collect(),
    )
    .to_string()
}

/// One flat row per event (52 columns).
pub fn event_rows(db: &Db, since: Option<&str>) -> rusqlite::Result<Vec<Vec<String>>> {
    let mut out = vec![];
    for fid in db.event_ids()? {
        let Some(e) = db.get_event(&fid)? else {
            continue;
        };
        if let Some(since) = since
            && e.ts.as_str() < since
        {
            continue;
        }
        let sess = db.get_session(&e.session_id)?.unwrap_or_default();
        let failing = db.event_calls(&fid, "failing")?;
        let preceding = db.event_calls(&fid, "preceding")?;
        let iv = db.get_interview(&fid)?;
        let diag: Value = e
            .diagnosis_json
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok())
            .unwrap_or(Value::Null);
        let d = |k: &str| diag[k].as_str().unwrap_or("").to_string();
        let env: Value = serde_json::from_str(&sess.env_json).unwrap_or(Value::Null);
        let live: Value = serde_json::from_str(&e.live_env_json).unwrap_or(Value::Null);
        let fp_count: i64 = match &e.primary_fingerprint {
            Some(fp) => db.conn.query_row(
                "SELECT COUNT(*) FROM bash_calls WHERE fingerprint_id = ?1",
                [fp],
                |r| r.get(0),
            )?,
            None => 0,
        };
        let last = failing.last();
        let row = vec![
            e.feedback_id.clone(),
            e.ts.clone(),
            SCHEMA_VERSION.into(),
            e.session_id.clone(),
            e.turn_start.to_string(),
            e.turn_end.to_string(),
            e.seq_start.to_string(),
            e.seq_end.to_string(),
            s(&sess.transcript_path),
            e.trigger.clone(),
            s(&e.frustration_source),
            s(&e.struggle_kind),
            sess.harness_version.clone(),
            sess.main_model.clone(),
            sess.feedback_model.clone(),
            sess.prompt_version.clone(),
            s(&sess.pitfalls_version),
            e.user_prompt.clone(),
            s(&e.frustration_quote),
            s(&e.agent_summary),
            s(&e.agent_attempted_fixes),
            s(&e.agent_suspected_cause),
            failing.len().to_string(),
            failing
                .first()
                .and_then(|c| c.command.clone())
                .unwrap_or_default(),
            last.and_then(|c| c.exit_code)
                .map(|c| c.to_string())
                .unwrap_or_default(),
            failing.iter().any(|c| c.outcome == "timeout").to_string(),
            s(&e.primary_fingerprint),
            fp_count.to_string(),
            calls_json(&failing, true),
            calls_json(&preceding, false),
            env["os_release"]
                .as_str()
                .or(env["uname"].as_str())
                .unwrap_or("")
                .to_string(),
            env["shell"].as_str().unwrap_or("").to_string(),
            live["cwd"].as_str().unwrap_or("").to_string(),
            live["IN_NIX_SHELL"].as_str().unwrap_or("").to_string(),
            json!({"static": env, "live": live}).to_string(),
            iv.as_ref()
                .map(|i| i.problem_prefill.clone())
                .unwrap_or_default(),
            iv.as_ref()
                .and_then(|i| i.problem_user.clone())
                .unwrap_or_default(),
            iv.as_ref()
                .and_then(|i| i.desired_outcome.clone())
                .unwrap_or_default(),
            iv.as_ref()
                .map(|i| i.status.clone())
                .unwrap_or_else(|| "no_interview".into()),
            d("category"),
            d("root_cause_hypothesis"),
            d("evidence"),
            d("agent_claim_assessment"),
            d("fix_target"),
            d("suggested_fix"),
            d("confidence"),
            e.diagnosis_status.clone(),
            e.diag_input_tokens
                .map(|v| v.to_string())
                .unwrap_or_default(),
            e.diag_output_tokens
                .map(|v| v.to_string())
                .unwrap_or_default(),
            e.diag_latency_ms.map(|v| v.to_string()).unwrap_or_default(),
            e.redactions.to_string(),
            e.truncated.to_string(),
        ];
        debug_assert_eq!(row.len(), EVENT_COLUMNS.len());
        out.push(row);
    }
    Ok(out)
}

pub fn events_csv(db: &Db, since: Option<&str>) -> rusqlite::Result<Vec<u8>> {
    Ok(write_csv(
        EVENT_COLUMNS,
        &event_rows(db, since)?,
        JSON_COLUMNS,
    ))
}

/// Any table as-is.
pub fn table_csv(db: &Db, table: &str) -> anyhow::Result<Vec<u8>> {
    const OK: &[&str] = &[
        "bash_calls",
        "fingerprints",
        "sessions",
        "replay_results",
        "events",
        "interviews",
        "replay_runs",
        "pitfalls",
        "usage",
    ];
    anyhow::ensure!(
        OK.contains(&table),
        "unknown table {table}; one of {}",
        OK.join(", ")
    );
    let mut st = db.conn.prepare(&format!("SELECT * FROM {table}"))?;
    let header: Vec<String> = st.column_names().map(|s| s.to_string()).collect();
    let n = header.len();
    let rows: Vec<Vec<String>> = st
        .query_map([], |r| {
            (0..n)
                .map(|i| {
                    Ok(match r.get_ref(i)? {
                        ValueRef::Null => String::new(),
                        ValueRef::Integer(v) => v.to_string(),
                        ValueRef::Real(v) => v.to_string(),
                        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                        ValueRef::Blob(b) => hex::encode(b),
                    })
                })
                .collect()
        })?
        .collect::<Result<_, _>>()?;
    let h: Vec<&str> = header.iter().map(String::as_str).collect();
    Ok(write_csv(
        &h,
        &rows,
        &[
            "env_json",
            "live_env_json",
            "diagnosis_json",
            "texts_json",
            "params_json",
        ],
    ))
}

/// Write bytes atomically (temp file in the same dir, fsync, rename), 0600.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Snapshot the events and replace the CSV. An exclusive lock covers both
/// steps: otherwise two processes can snapshot at t1 < t2 but replace the
/// file in the opposite order, leaving the older snapshot (missing rows).
pub fn write_events_csv_atomic(db: &Db, path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&lock_path)?;
    let _ = lock.set_permissions(std::fs::Permissions::from_mode(0o600));
    // SAFETY: flock on a file descriptor we own; released when `lock` drops.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    write_atomic(path, &events_csv(db, None)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn has_52_columns() {
        assert_eq!(EVENT_COLUMNS.len(), 52);
    }
    #[test]
    fn guard_and_roundtrip() {
        let rows = vec![vec![
            "=SUM(A1)".to_string(),
            "a,b\"c\r\nd".to_string(),
            "-rf".to_string(),
            "[\"json\"]".to_string(),
        ]];
        let bytes = write_csv(&["a", "b", "c", "env_json"], &rows, JSON_COLUMNS);
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains("'=SUM(A1)"));
        assert!(text.ends_with("\r\n"));
        let (_, back) = read_csv(&bytes, JSON_COLUMNS).unwrap();
        assert_eq!(back, rows);
    }
}
