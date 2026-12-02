//! End-to-end agent flows over a scripted Messages API: the tool loop,
//! feedback triggers, interviews, redaction and persistence.

mod common;
use common::*;
use feedback_tool::api::{ApiError, ScriptedClient, fake};
use feedback_tool::export::{EVENT_COLUMNS, JSON_COLUMNS, read_csv};
use feedback_tool::repl::ScriptedSource;
use serde_json::{Value, json};
use std::sync::Arc;

fn tool_results(req: &Value) -> Vec<Value> {
    req["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn main_requests(c: &ScriptedClient) -> Vec<Value> {
    c.requests()
        .into_iter()
        .filter(|r| r.get("tools").is_some())
        .collect()
}

#[test]
fn successful_bash_turn() {
    let c = scripted(vec![
        fake::bash("t1", "echo hello > f.txt && cat f.txt"),
        fake::text("Done."),
    ]);
    let mut h = build(c.clone(), |_| {});
    h.agent
        .user_turn("write hello to f.txt", &mut ScriptedSource::new(&[]));
    let reqs = main_requests(&c);
    assert_eq!(reqs.len(), 2);
    let tr = &tool_results(&reqs[1])[0];
    assert_eq!(tr["tool_use_id"], "t1");
    assert!(
        tr.get("is_error").is_none(),
        "successful results omit is_error"
    );
    assert!(tr["content"].as_str().unwrap().contains("hello"));
    assert_eq!(
        std::fs::read_to_string(h.work.join("f.txt")).unwrap(),
        "hello\n"
    );
    assert_eq!(h.count("SELECT count(*) FROM bash_calls"), 1);
    assert!(h.events().is_empty());
    assert!(h.out.text().contains("Done."));
    // tools are strict and both present
    let names: Vec<_> = reqs[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].clone())
        .collect();
    assert_eq!(names, vec![json!("bash_tool"), json!("feedback_tool")]);
}

#[test]
fn model_self_report_runs_diagnosis() {
    let c = scripted(vec![
        fake::bash("t1", "false"),
        feedback_call("t2", "false keeps failing", &["t1"]),
        fake::text("Recorded."),
    ]);
    let mut h = build(c.clone(), |_| {});
    h.agent
        .user_turn("run false", &mut ScriptedSource::new(&[]));
    let reqs = main_requests(&c);
    assert_eq!(tool_results(&reqs[1])[0]["is_error"], true);
    let fb = tool_results(&reqs[2])[0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(fb.starts_with("Feedback recorded (id fb_"), "{fb}");
    let ev = h.events();
    assert_eq!(ev.len(), 1);
    assert_eq!((ev[0].1.as_str(), ev[0].2.as_str()), ("model", "ok"));
    let db = h.db();
    let calls = db.event_calls(&ev[0].0, "failing").unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].exit_code, Some(1));
    let e = db.get_event(&ev[0].0).unwrap().unwrap();
    assert_eq!(e.agent_summary.as_deref(), Some("false keeps failing"));
    assert!(e.diagnosis_json.unwrap().contains("command_not_found"));
    // the subagent saw the failing call
    let sub: Vec<Value> = c
        .requests()
        .into_iter()
        .filter(|r| r.get("tools").is_none())
        .collect();
    assert_eq!(sub.len(), 1);
    assert!(
        sub[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("\"command\":\"false\"")
    );
}

#[test]
fn backstop_fires_once_per_streak_at_n() {
    let c = scripted(vec![
        fake::bash("t1", "false"),
        fake::bash("t2", "(exit 2)"),
        fake::bash("t3", "(exit 3)"),
        fake::bash("t4", "(exit 4)"),
        feedback_call("t5", "it keeps failing", &["t4"]),
        fake::text("Giving up."),
    ]);
    let mut h = build(c.clone(), |cfg| cfg.struggle.enabled = false);
    h.agent.user_turn("do it", &mut ScriptedSource::new(&[]));
    let ev = h.events();
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(ev[0].1, "harness_backstop");
    assert_eq!(h.db().event_calls(&ev[0].0, "failing").unwrap().len(), 3);
    let reqs = main_requests(&c);
    let fb = tool_results(&reqs[5])[0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        fb,
        format!("already recorded for this streak (id {})", ev[0].0)
    );
    assert_eq!(
        h.count("SELECT count(DISTINCT streak_id) FROM bash_calls"),
        1
    );
}

#[test]
fn immediate_failure_fires_backstop() {
    let c = scripted(vec![
        fake::bash("t1", "no-such-command-xyz"),
        fake::text("Not installed."),
    ]);
    let mut h = build(c, |_| {});
    h.agent.user_turn("run it", &mut ScriptedSource::new(&[]));
    let ev = h.events();
    assert_eq!(ev.len(), 1);
    assert_eq!(
        (ev[0].1.as_str(), ev[0].2.as_str()),
        ("harness_backstop", "ok")
    );
    assert_eq!(h.count("SELECT count(*) FROM fingerprints"), 1);
    let fp: String = h
        .db()
        .conn
        .query_row("SELECT error_class FROM fingerprints", [], |r| r.get(0))
        .unwrap();
    assert!(
        fp.starts_with("127|") && fp.ends_with("no-such-command-xyz: command not found"),
        "{fp}"
    );
}

#[test]
fn backstop_disabled_records_nothing() {
    let c = scripted(vec![
        fake::bash("t1", "no-such-command-xyz"),
        fake::text("ok"),
    ]);
    let mut h = build(c, |cfg| {
        cfg.backstop.enabled = false;
        cfg.struggle.enabled = false;
    });
    h.agent.user_turn("run it", &mut ScriptedSource::new(&[]));
    assert!(h.events().is_empty());
}

#[test]
fn retry_loop_struggle_detected() {
    let c = scripted(vec![
        fake::bash("t1", "grep -q needle hay.txt"),
        fake::bash("t2", "grep -q needle hay.txt"),
        fake::bash("t3", "grep -q needle hay.txt"),
        fake::text("Not found."),
    ]);
    let mut h = build(c, |cfg| cfg.backstop.enabled = false);
    h.agent
        .user_turn("find needle", &mut ScriptedSource::new(&[]));
    let ev = h.events();
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(ev[0].1, "harness_struggle");
    let kind: String = h
        .db()
        .conn
        .query_row("SELECT struggle_kind FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kind, "retry_loop");
}

#[test]
fn step_cap_and_max_tokens_stop_the_turn() {
    let c = scripted(vec![
        fake::bash("t1", "true"),
        fake::bash("t2", "true"),
        fake::bash("t3", "true"),
    ]);
    let mut h = build(c.clone(), |cfg| cfg.max_steps = 2);
    h.agent.user_turn("loop", &mut ScriptedSource::new(&[]));
    assert!(h.out.text().contains("step cap (2) reached"));
    assert_eq!(h.count("SELECT count(*) FROM bash_calls"), 1);
    // the unexecuted call still got a tool_result so the history stays valid
    let last = h.agent.messages.last().unwrap();
    assert_eq!(last["content"][0]["is_error"], true);

    let mut trunc = fake::text("partial ans");
    trunc["stop_reason"] = json!("max_tokens");
    let c = scripted(vec![trunc]);
    let mut h = build(c, |_| {});
    h.agent
        .user_turn("long answer", &mut ScriptedSource::new(&[]));
    assert!(h.out.text().contains("truncated by max_tokens"));
}

#[test]
fn api_error_keeps_history_valid() {
    let c = Arc::new(ScriptedClient::new(|_| {
        Err(ApiError::Http {
            status: 400,
            body: "bad".into(),
        })
    }));
    let mut h = build(c, |_| {});
    h.agent.user_turn("hello", &mut ScriptedSource::new(&[]));
    assert!(h.out.text().contains("API request failed"));
    assert!(h.agent.messages.is_empty());
}

#[test]
fn subagent_failure_records_api_error_and_fallback_prefill() {
    let c = Arc::new(ScriptedClient::queue(
        vec![fake::bash("t1", "no-such-command-xyz"), fake::text("Hmm.")],
        |_| {
            Err(ApiError::Http {
                status: 500,
                body: "overloaded".into(),
            })
        },
    ));
    let mut h = build(c, |_| {});
    let mut src = ScriptedSource::new(&["yes", "it should install the tool"]);
    h.agent.user_turn("run it", &mut src);
    h.agent.handle_line("/bad wrong", &mut src);
    let ev = h.events();
    assert_eq!(ev.len(), 2);
    assert!(ev.iter().all(|e| e.2 == "api_error"), "{ev:?}");
    let iv = h.db().get_interview(&ev[1].0).unwrap().unwrap();
    assert!(
        iv.problem_prefill
            .starts_with("The command `no-such-command-xyz` failed (exit 127)"),
        "{}",
        iv.problem_prefill
    );
    assert_eq!(iv.status, "complete");
}

#[test]
fn bad_command_runs_interview() {
    let c = scripted(vec![fake::text("Here is the answer: 41.")]);
    let mut h = build(c.clone(), |_| {});
    let mut src = ScriptedSource::new(&["the sum is wrong", "it should be 42"]);
    // nothing to report before the first turn
    h.agent.handle_line("/bad", &mut src);
    assert!(h.out.text().contains("nothing to report yet"));
    assert!(h.events().is_empty());
    h.agent.handle_line("add the numbers", &mut src);
    h.agent.handle_line("/bad off by one", &mut src);
    let ev = h.events();
    assert_eq!(ev.len(), 1);
    assert_eq!((ev[0].1.as_str(), ev[0].2.as_str()), ("user_bad", "ok"));
    let db = h.db();
    let iv = db.get_interview(&ev[0].0).unwrap().unwrap();
    assert_eq!(iv.status, "complete");
    assert_eq!(
        iv.problem_prefill,
        "The build kept failing because cargo was missing."
    );
    assert_eq!(iv.problem_user.as_deref(), Some("the sum is wrong"));
    assert_eq!(iv.desired_outcome.as_deref(), Some("it should be 42"));
    let e = db.get_event(&ev[0].0).unwrap().unwrap();
    assert_eq!(e.frustration_quote.as_deref(), Some("off by one"));
    assert_eq!(e.agent_summary, None);
    // the prefill (and diagnosis) see the reason as the user's quote
    let quoted = "<data name=\"frustration_quote\">\noff by one\n</data>";
    let sub: Vec<_> = c
        .requests()
        .into_iter()
        .filter(|r| r.get("tools").is_none())
        .collect();
    assert!(!sub.is_empty());
    assert!(
        sub.iter().all(|r| r["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains(quoted)),
        "every subagent request carries the /bad reason as the quote"
    );
    assert!(h.out.text().contains("I think the problem was:"));
}

#[test]
fn frustration_heuristic_interviews_after_turn() {
    let c = scripted(vec![fake::text("Done: 41."), fake::text("Sorry, fixing.")]);
    let mut h = build(c, |_| {});
    let mut src = ScriptedSource::new(&["/skip", "^C"]);
    h.agent.handle_line("add the numbers", &mut src);
    // first turn never triggers, even if it matches
    assert!(h.events().is_empty());
    h.agent.handle_line("wtf, that's wrong again", &mut src);
    let ev = h.events();
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].1, "user_frustration");
    let db = h.db();
    let e = db.get_event(&ev[0].0).unwrap().unwrap();
    assert_eq!(e.frustration_source.as_deref(), Some("harness_heuristic"));
    assert_eq!(
        e.frustration_quote.as_deref(),
        Some("wtf, that's wrong again")
    );
    assert_eq!(
        db.get_interview(&ev[0].0).unwrap().unwrap().status,
        "aborted"
    );
}

#[test]
fn model_classified_frustration_defers_interview() {
    let c = scripted(vec![
        fake::text("Done."),
        feedback_call(
            "t1",
            "The user is frustrated that the output format is not what they wanted",
            &[],
        ),
        fake::text("Let me redo it."),
    ]);
    let mut h = build(c.clone(), |_| {});
    let mut src = ScriptedSource::new(&["", "a csv file"]);
    h.agent.handle_line("export the data", &mut src);
    h.agent.handle_line("no, as csv please", &mut src);
    let ev = h.events();
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].1, "user_frustration");
    let db = h.db();
    assert_eq!(
        db.get_event(&ev[0].0)
            .unwrap()
            .unwrap()
            .frustration_source
            .as_deref(),
        Some("model")
    );
    let iv = db.get_interview(&ev[0].0).unwrap().unwrap();
    assert_eq!(
        (iv.status.as_str(), iv.desired_outcome.as_deref()),
        ("partial", Some("a csv file"))
    );
    let reqs = main_requests(&c);
    assert!(
        tool_results(&reqs[2])[0]["content"]
            .as_str()
            .unwrap()
            .contains("interview will run after this turn")
    );
}

#[test]
fn secrets_never_reach_disk_and_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let cmd = format!(
        "echo {PLANTED_KEY}; echo token={PLANTED_GH} >&2; no-such-command-xyz {PLANTED_GH}"
    );
    let c = scripted(vec![
        fake::bash("t1", &cmd),
        fake::text(&format!("I saw {PLANTED_KEY}")),
    ]);
    let mut h = build(c, |_| {});
    let mut src = ScriptedSource::new(&[&format!("my key is {PLANTED_KEY}"), "fine"]);
    h.agent
        .handle_line(&format!("run this; key {PLANTED_GH}"), &mut src);
    h.agent.handle_line("/bad leaked", &mut src);
    h.agent.shutdown("exit");
    assert_eq!(h.events().len(), 2);
    assert_no_secret(
        &h.data(),
        &[PLANTED_KEY, PLANTED_GH, "PLANTEDtestKEY", "PLANTEDghTOKEN"],
    );
    let red: i64 = h
        .db()
        .conn
        .query_row("SELECT sum(redactions) FROM events", [], |r| r.get(0))
        .unwrap();
    assert!(red > 0);
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&h.data()), 0o700);
    assert_eq!(mode(&h.data().join("sessions")), 0o700);
    assert_eq!(mode(&h.data().join("sessions/s_test.jsonl")), 0o600);
    assert_eq!(mode(&h.data().join("feedback.csv")), 0o600);
}

#[test]
fn every_call_has_row_and_transcript_record_and_csv_matches() {
    let c = scripted(vec![
        fake::tool_use(&[
            ("t1", "bash_tool", json!({"command": "true"})),
            ("t2", "bash_tool", json!({"command": "false"})),
        ]),
        fake::bash("t3", "no-such-command-xyz"),
        fake::text("ok"),
    ]);
    let mut h = build(c, |_| {});
    h.agent.user_turn("go", &mut ScriptedSource::new(&[]));
    h.agent.shutdown("exit");
    assert_eq!(h.count("SELECT count(*) FROM bash_calls"), 3);
    let view = feedback_tool::record::transcript::TranscriptView::load(
        &h.data().join("sessions/s_test.jsonl"),
    )
    .unwrap();
    let execs: Vec<_> = view
        .of_type("tool_exec")
        .filter(|r| r["tool"] == "bash_tool")
        .collect();
    assert_eq!(execs.len(), 3);
    let seqs: Vec<Option<i64>> = h
        .db()
        .bash_calls_for_session("s_test")
        .unwrap()
        .iter()
        .map(|b| b.seq)
        .collect();
    assert!(seqs.iter().all(|s| s.is_some()));
    assert!(view.of_type("session_end").next().is_some());
    let csv = std::fs::read(h.data().join("feedback.csv")).unwrap();
    let (hdr, rows) = read_csv(&csv, JSON_COLUMNS).unwrap();
    assert_eq!(hdr.len(), 52);
    assert_eq!(
        hdr,
        EVENT_COLUMNS
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(rows.len(), 1);
}

#[test]
fn migrations_upgrade_from_version_one() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("f.db");
    let conn = rusqlite::Connection::open(&p).unwrap();
    feedback_tool::record::db::Db::migrations_prefix(&conn, 1).unwrap();
    drop(conn);
    let db = feedback_tool::record::db::Db::open(&p).unwrap();
    assert_eq!(
        db.user_version().unwrap(),
        feedback_tool::record::db::MIGRATIONS.len() as i64
    );
    let _: Option<String> = db
        .conn
        .query_row(
            "SELECT status_changed_at FROM fingerprints LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap_or(None);
}

#[test]
fn model_report_after_streak_reset_is_still_deduped() {
    // Live finding: backstop fired on exit 127, the model investigated with a
    // command that succeeded (resetting the live streak), then reported the
    // earlier failure. That must not create a second row.
    let c = scripted(vec![
        fake::bash("t1", "no-such-command-xyz"),
        fake::bash("t2", "echo investigating"),
        feedback_call("t3", "no-such-command-xyz is not installed", &["t1"]),
        fake::text("Not installed."),
    ]);
    let mut h = build(c.clone(), |_| {});
    h.agent.user_turn("run it", &mut ScriptedSource::new(&[]));
    let ev = h.events();
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(ev[0].1, "harness_backstop");
    let reqs = main_requests(&c);
    let fb = tool_results(&reqs[3])[0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        fb,
        format!("already recorded for this streak (id {})", ev[0].0)
    );
}

#[test]
fn long_session_compacts_older_turns_and_keeps_tool_pairs_valid() {
    let c = Arc::new(ScriptedClient::queue(
        vec![
            fake::bash("t1", "echo one"),
            fake::text("first done"),
            fake::text("second done"),
            fake::text("third done"),
        ],
        |req| {
            // the only tool-less, non-schema call here is the summarizer
            assert!(req.get("output_config").is_none());
            Ok(fake::text("SUMMARY-XYZ: user ran echo one"))
        },
    ));
    let mut h = build(c.clone(), |cfg| {
        cfg.context_tokens = 5; // the fake usage reports 10 prompt tokens
        cfg.compact_keep_turns = 1;
    });
    let mut src = ScriptedSource::new(&[]);
    h.agent.user_turn("turn one", &mut src);
    h.agent.user_turn("turn two", &mut src);
    assert!(
        !h.out.text().contains("compaction"),
        "one turn is kept as is"
    );
    h.agent.user_turn("turn three", &mut src);
    assert!(h.out.text().contains("auto compaction"), "{}", h.out.text());
    let reqs = main_requests(&c);
    // turn three's request: the summary folded into turn two, then the rest
    let msgs = reqs[3]["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3, "{msgs:?}");
    assert_eq!(msgs[2]["content"], "turn three");
    let first = msgs[0]["content"].as_array().unwrap();
    assert!(first[0]["text"].as_str().unwrap().contains("SUMMARY-XYZ"));
    assert_eq!(first[1]["text"], "turn two");
    // the summarizer saw the old turn, including the tool call
    let sub: Vec<_> = c
        .requests()
        .into_iter()
        .filter(|r| r.get("tools").is_none())
        .collect();
    let seen = sub[0]["messages"][0]["content"].as_str().unwrap();
    assert!(
        seen.contains("USER: turn one") && seen.contains("echo one"),
        "{seen}"
    );
    // the recorded api_request after compaction is marked as a reset
    let t =
        feedback_tool::record::transcript::TranscriptView::load(&h.rec.transcript_path().unwrap())
            .unwrap();
    assert_eq!(t.of_type("compaction").count(), 1);
    assert!(t.of_type("api_request").any(|r| r["reset"] == true));
    // rebuilding the history from the transcript matches what was sent
    let rebuilt = t.messages("main", i64::MAX);
    assert_eq!(
        rebuilt.first().unwrap()["content"][0]["text"],
        first[0]["text"]
    );
}

#[test]
fn compact_command_with_nothing_to_compact_says_so() {
    let c = scripted(vec![fake::text("hi")]);
    let mut h = build(c, |_| {});
    let mut src = ScriptedSource::new(&[]);
    h.agent.handle_line("hello", &mut src);
    h.agent.handle_line("/compact", &mut src);
    assert!(h.out.text().contains("nothing to compact yet"));
}

#[test]
fn recorded_event_snapshots_the_cwd_without_secrets_and_gc_follows_retention() {
    let c = scripted(vec![
        fake::bash("t1", "no-such-command-xyz"),
        fake::text("Hmm."),
    ]);
    let mut h = build(c, |_| {});
    std::fs::write(h.work.join("data.txt"), "one two three\n").unwrap();
    std::fs::write(h.work.join(".env"), "TOKEN=abc").unwrap();
    std::fs::write(h.work.join("note.txt"), format!("key {PLANTED_KEY} end")).unwrap();
    h.agent.user_turn("run it", &mut ScriptedSource::new(&[]));
    let ev = h.events();
    assert_eq!(ev.len(), 1);
    let snap = h.data().join("snapshots").join(&ev[0].0);
    assert_eq!(
        std::fs::read_to_string(snap.join("data.txt")).unwrap(),
        "one two three\n"
    );
    assert!(!snap.join(".env").exists());
    assert!(
        !std::fs::read_to_string(snap.join("note.txt"))
            .unwrap()
            .contains(PLANTED_KEY)
    );
    // every persisted byte is still free of the planted secret
    for (p, bytes) in persisted_bytes(&h.data()) {
        assert!(
            !String::from_utf8_lossy(&bytes).contains(PLANTED_KEY),
            "{} leaks the planted key",
            p.display()
        );
    }
    // a replay fixture built from it carries the files
    let work = tempfile::tempdir().unwrap();
    let (kind, start) = feedback_tool::replay::sandbox::fixture(work.path(), "/nonexistent", &snap);
    assert_eq!(kind, "snapshot");
    assert_eq!(
        std::fs::read_to_string(start.join("data.txt")).unwrap(),
        "one two three\n"
    );
    // snapshots follow transcript retention
    assert_eq!(
        feedback_tool::record::retention::gc_snapshots(&h.db(), &h.data()).unwrap(),
        0
    );
    h.db()
        .conn
        .execute(
            "UPDATE sessions SET transcript_purged_at = '2026-01-01T00:00:00.000Z'",
            [],
        )
        .unwrap();
    assert_eq!(
        feedback_tool::record::retention::gc_snapshots(&h.db(), &h.data()).unwrap(),
        1
    );
    assert!(!snap.exists());
}

#[test]
fn model_report_without_ids_after_a_reset_is_still_deduped() {
    // seen live: the model could not cite tool_use ids and sent an empty list
    let c = scripted(vec![
        fake::bash("t1", "no-such-command-xyz"),
        fake::bash("t2", "echo recovered"),
        feedback_call("t3", "the first command was not found", &[]),
        fake::text("Done."),
    ]);
    let mut h = build(c.clone(), |_| {});
    h.agent.user_turn("go", &mut ScriptedSource::new(&[]));
    let reqs = main_requests(&c);
    let fb = tool_results(&reqs[3])[0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(fb.starts_with("already recorded for this streak"), "{fb}");
    assert_eq!(h.events().len(), 1);
}
