//! Several processes recording into one data dir (SQLite + CSV): no lost
//! rows, no corruption, no degraded recorder, and the CSV ends complete.
//! The workers are this same test binary re-executed with `FT_MP_WORKER`.

use feedback_tool::export::{JSON_COLUMNS, read_csv};
use feedback_tool::record::Recorder;
use feedback_tool::record::db::*;
use feedback_tool::redact::Redactor;
use std::path::{Path, PathBuf};
use std::process::Command;

const PER_WORKER: usize = 30;

fn worker(dir: &Path, idx: usize) {
    // line up at the start so first-open migrations really race
    let go = dir.join("go");
    while !go.exists() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let data = dir.join("data");
    let session = format!("s_w{idx}");
    let rec = Recorder::open(
        &data,
        &session,
        Redactor::from_vars(vec![], None),
        true,
        Some(dir.join("feedback.csv")),
    )
    .expect("open recorder");
    rec.start_session(
        &SessionRow {
            session_id: session.clone(),
            kind: "chat".into(),
            started_at: format!("2026-12-02T08:00:00.{idx:03}Z"),
            harness_version: "t".into(),
            main_model: "m".into(),
            feedback_model: "f".into(),
            prompt_version: "pv".into(),
            env_json: "{}".into(),
            ..Default::default()
        },
        "{}",
    );
    for i in 0..PER_WORKER {
        let call = rec
            .bash_call(
                BashCallRow {
                    session_id: session.clone(),
                    turn_index: 1,
                    outcome: "exit".into(),
                    exit_code: Some(1),
                    is_error: true,
                    command: Some(format!("cmd {idx} {i}")),
                    ts: format!("2026-12-02T08:00:01.{i:03}Z"),
                    ..Default::default()
                },
                None,
            )
            .expect("bash_call row");
        let fid = format!("fb_w{idx}_{i:03}");
        rec.insert_event(EventRow {
            feedback_id: fid.clone(),
            ts: format!("2026-12-02T08:00:02.{i:03}Z"),
            session_id: session.clone(),
            trigger: "model".into(),
            user_prompt: format!("prompt {idx} {i}"),
            live_env_json: "{}".into(),
            diagnosis_status: "pending".into(),
            ..Default::default()
        });
        rec.link(&fid, &[call], "failing");
        rec.finish_diagnosis(
            &fid,
            DiagnosisUpdate {
                status: "ok".into(),
                json: Some(r#"{"category":"other"}"#.into()),
                ..Default::default()
            },
        );
    }
    rec.end_session("exit");
    assert!(!rec.is_degraded(), "worker {idx}: recording degraded");
}

#[test]
fn mp_worker() {
    // a no-op unless re-executed as a worker
    if let (Ok(idx), Ok(dir)) = (std::env::var("FT_MP_WORKER"), std::env::var("FT_MP_DIR")) {
        worker(&PathBuf::from(dir), idx.parse().unwrap());
    }
}

#[test]
fn concurrent_processes_lose_no_rows() {
    for round in 0..2 {
        let dir = tempfile::tempdir().unwrap();
        let n = 6;
        let exe = std::env::current_exe().unwrap();
        let kids: Vec<_> = (0..n)
            .map(|i| {
                Command::new(&exe)
                    .args(["--exact", "mp_worker", "--nocapture", "--test-threads=1"])
                    .env("FT_MP_WORKER", i.to_string())
                    .env("FT_MP_DIR", dir.path())
                    .output_child()
            })
            .collect();
        std::thread::sleep(std::time::Duration::from_millis(300));
        std::fs::write(dir.path().join("go"), "").unwrap();
        for (i, k) in kids.into_iter().enumerate() {
            let out = k.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "round {round} worker {i} failed:\n{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let db = Db::open(&dir.path().join("data/feedback.db")).unwrap();
        let one = |sql: &str| -> i64 { db.conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        let check: String = db
            .conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");
        assert_eq!(one("SELECT count(*) FROM sessions"), n as i64);
        assert_eq!(one("SELECT count(*) FROM events"), (n * PER_WORKER) as i64);
        assert_eq!(
            one("SELECT count(*) FROM bash_calls"),
            (n * PER_WORKER) as i64
        );
        assert_eq!(
            one("SELECT count(*) FROM events WHERE diagnosis_status = 'ok'"),
            (n * PER_WORKER) as i64
        );
        // the CSV, written by whichever process exported last, has every row once
        let (header, rows) = read_csv(
            &std::fs::read(dir.path().join("feedback.csv")).unwrap(),
            JSON_COLUMNS,
        )
        .unwrap();
        let col = header.iter().position(|h| h == "feedback_id").unwrap();
        let mut ids: Vec<&String> = rows.iter().map(|r| &r[col]).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(
            ids.len(),
            n * PER_WORKER,
            "round {round}: CSV lost or duplicated rows"
        );
        // every transcript is intact JSONL
        for e in std::fs::read_dir(dir.path().join("data/sessions")).unwrap() {
            let text = std::fs::read_to_string(e.unwrap().path()).unwrap();
            assert!(
                text.lines()
                    .all(|l| serde_json::from_str::<serde_json::Value>(l).is_ok())
            );
        }
    }
}

trait SpawnPiped {
    fn output_child(&mut self) -> std::process::Child;
}
impl SpawnPiped for Command {
    fn output_child(&mut self) -> std::process::Child {
        self.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }
}
