//! Recorder: the single write path for transcripts and SQLite. Every string
//! passes through the Redactor before it reaches disk.

pub mod db;
pub mod retention;
pub mod transcript;

use crate::redact::Redactor;
use db::*;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use transcript::TranscriptWriter;

/// Field caps (bytes).
pub const CAP_USER_PROMPT: usize = 4096;
pub const CAP_FIELD: usize = 2048;
pub const CAP_COMMAND: usize = 2048;
pub const CAP_STDERR_TAIL: usize = 1024;

pub struct Recorder {
    pub redactor: Redactor,
    db: Mutex<Db>,
    transcript: Mutex<Option<TranscriptWriter>>,
    pub session_id: String,
    pub data_dir: PathBuf,
    degraded: AtomicBool,
    csv: Option<PathBuf>,
}

impl Recorder {
    /// Open the data dir (0700), database and, if enabled, a transcript.
    pub fn open(
        data_dir: &Path,
        session_id: &str,
        redactor: Redactor,
        transcripts: bool,
        csv: Option<PathBuf>,
    ) -> anyhow::Result<Recorder> {
        ensure_private_dir(data_dir)?;
        let db = Db::open(&data_dir.join("feedback.db"))?;
        let transcript = if transcripts {
            let dir = data_dir.join("sessions");
            ensure_private_dir(&dir)?;
            Some(TranscriptWriter::create(
                &dir.join(format!("{session_id}.jsonl")),
            )?)
        } else {
            None
        };
        Ok(Recorder {
            redactor,
            db: Mutex::new(db),
            transcript: Mutex::new(transcript),
            session_id: session_id.to_string(),
            data_dir: data_dir.to_path_buf(),
            degraded: AtomicBool::new(false),
            csv,
        })
    }

    pub fn transcript_path(&self) -> Option<PathBuf> {
        self.transcript
            .lock()
            .unwrap()
            .as_ref()
            .map(|t| t.path.clone())
    }

    pub fn is_degraded(&self) -> bool {
        self.degraded.load(Ordering::SeqCst)
    }

    fn fail(&self, what: &str, e: impl std::fmt::Display) {
        if !self.degraded.swap(true, Ordering::SeqCst) {
            eprintln!("[feedback_tool] recording degraded ({what}): {e}");
            if let Ok(db) = self.db.lock() {
                let _ = db.mark_degraded(&self.session_id);
            }
        }
    }

    /// Run a closure against the database (reads and custom writes).
    pub fn with_db<T>(&self, f: impl FnOnce(&Db) -> rusqlite::Result<T>) -> Option<T> {
        let db = self.db.lock().unwrap();
        match f(&db) {
            Ok(v) => Some(v),
            Err(e) => {
                drop(db);
                self.fail("sqlite", e);
                None
            }
        }
    }

    /// Redact a string; returns (text, replacements).
    pub fn r(&self, s: &str) -> (String, usize) {
        self.redactor.redact(s)
    }

    /// Append a transcript record (redacted). Returns its seq, or the next
    /// seq when transcripts are off.
    pub fn record(&self, mut rec: Value) -> i64 {
        self.redactor.redact_json(&mut rec);
        let mut t = self.transcript.lock().unwrap();
        match t.as_mut() {
            Some(w) => match w.append(rec, &crate::util::now_rfc3339()) {
                Ok(s) => s,
                Err(e) => {
                    let n = w.next_seq();
                    drop(t);
                    self.fail("transcript", e);
                    n
                }
            },
            None => 0,
        }
    }

    pub fn next_seq(&self) -> i64 {
        self.transcript
            .lock()
            .unwrap()
            .as_ref()
            .map(|w| w.next_seq())
            .unwrap_or(0)
    }

    pub fn start_session(&self, row: &SessionRow, prompts_json: &str) {
        let mut row = row.clone();
        row.env_json = self.redactor.redact_str(&row.env_json);
        row.transcript_path = self.transcript_path().map(|p| p.display().to_string());
        self.with_db(|db| {
            db.upsert_prompt_version(&row.prompt_version, prompts_json, &row.started_at)?;
            db.insert_session(&row)
        });
    }

    pub fn end_session(&self, reason: &str) {
        self.record(serde_json::json!({"type": "session_end", "reason": reason}));
        let ts = crate::util::now_rfc3339();
        self.with_db(|db| db.end_session(&self.session_id, &ts));
    }

    /// Insert a bash call (redacting text fields); registers its fingerprint.
    pub fn bash_call(&self, mut row: BashCallRow, fp: Option<FingerprintRow>) -> Option<i64> {
        let red = |s: &str| self.redactor.tilde(&self.redactor.redact_str(s));
        row.command = row
            .command
            .map(|c| crate::util::cap(&red(&c), CAP_COMMAND).0);
        row.stderr_tail = row
            .stderr_tail
            .map(|c| crate::util::cap(&red(&c), CAP_STDERR_TAIL).0);
        row.cwd = red(&row.cwd);
        row.command_head = red(&row.command_head);
        self.with_db(|db| {
            if let Some(mut f) = fp {
                f.example_command = f
                    .example_command
                    .map(|c| crate::util::cap(&red(&c), CAP_COMMAND).0);
                f.example_stderr = f
                    .example_stderr
                    .map(|c| crate::util::cap(&red(&c), CAP_STDERR_TAIL).0);
                f.error_class = red(&f.error_class);
                db.ensure_fingerprint(&f)?;
            }
            db.insert_bash_call(&row)
        })
    }

    /// Insert an event; text fields are redacted and capped here.
    pub fn insert_event(&self, mut e: EventRow) -> EventRow {
        let mut red = 0;
        let mut trunc = false;
        let mut fix = |s: &str, cap: usize| {
            let (r, n) = self.redactor.redact(s);
            red += n;
            let (c, t) = crate::util::cap(&r, cap);
            trunc |= t;
            c
        };
        e.user_prompt = fix(&e.user_prompt, CAP_USER_PROMPT);
        for f in [
            &mut e.frustration_quote,
            &mut e.agent_summary,
            &mut e.agent_attempted_fixes,
            &mut e.agent_suspected_cause,
        ] {
            if let Some(s) = f.as_ref() {
                *f = Some(fix(s, CAP_FIELD));
            }
        }
        e.live_env_json = self.redactor.tilde(&fix(&e.live_env_json, 8192));
        e.redactions += red as i64;
        e.truncated |= trunc;
        self.with_db(|db| db.insert_event(&e));
        e
    }

    pub fn link(&self, fid: &str, calls: &[i64], role: &str) {
        self.with_db(|db| {
            for (i, c) in calls.iter().enumerate() {
                db.link_event_call(fid, *c, role, i as i64)?;
            }
            Ok(())
        });
    }

    pub fn interview(&self, mut i: InterviewRow) -> InterviewRow {
        i.problem_prefill = self.fix_field(&i.problem_prefill);
        i.problem_user = i.problem_user.as_deref().map(|s| self.fix_field(s));
        i.desired_outcome = i.desired_outcome.as_deref().map(|s| self.fix_field(s));
        self.with_db(|db| db.insert_interview(&i));
        self.record(serde_json::json!({
            "type": "interview", "feedback_id": i.feedback_id, "status": i.status,
            "problem_prefill": i.problem_prefill, "problem_user": i.problem_user,
            "desired_outcome": i.desired_outcome,
        }));
        i
    }

    fn fix_field(&self, s: &str) -> String {
        crate::util::cap(&self.redactor.redact_str(s), CAP_FIELD).0
    }

    pub fn finish_diagnosis(&self, fid: &str, mut d: DiagnosisUpdate) {
        if let Some(j) = &d.json
            && let Ok(mut v) = serde_json::from_str::<Value>(j)
        {
            self.redactor.redact_json(&mut v);
            if let Value::Object(o) = &mut v {
                for (_, x) in o.iter_mut() {
                    if let Value::String(s) = x {
                        *s = crate::util::cap(s, CAP_FIELD).0;
                    }
                }
            }
            d.json = Some(v.to_string());
        }
        self.with_db(|db| db.finish_diagnosis(fid, &d));
        self.record(serde_json::json!({
            "type": "diagnosis", "feedback_id": fid, "status": d.status,
            "diagnosis": d.json.as_deref().and_then(|j| serde_json::from_str::<Value>(j).ok()),
        }));
        self.autoexport();
    }

    /// Regenerate the CSV from SQLite (atomic replace), if enabled.
    pub fn autoexport(&self) {
        if let Some(path) = &self.csv {
            let r = self.with_db(|db| {
                crate::export::write_events_csv_atomic(db, path)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))
            });
            if r.is_none() {
                eprintln!("[feedback_tool] csv export failed");
            }
        }
    }
}

pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}
