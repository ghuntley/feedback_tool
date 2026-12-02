//! Hegel property-based tests for the core pure logic.

use feedback_tool::detect::*;
use feedback_tool::export::*;
use feedback_tool::fingerprint::*;
use feedback_tool::metrics::VersionMetrics;
use feedback_tool::record::db::*;
use feedback_tool::record::retention::*;
use feedback_tool::record::transcript::*;
use feedback_tool::redact::Redactor;
use feedback_tool::tools::bash::{
    HEAD_CHARS, STREAM_CAP, TAIL_CHARS, truncate_stream, truncate_with,
};
use hegel::TestCase;
use hegel::generators as gs;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

const SECRET_NAMES: &[&str] = &[
    "API_KEY",
    "MY_TOKEN",
    "DB_PASSWORD",
    "GH_SECRET",
    "ANTHROPIC_API_KEY",
    "SESSION_COOKIE",
];

fn secret(tc: &TestCase) -> String {
    tc.draw(gs::from_regex("[a-z0-9]{12,30}"))
}

/// Secret-shaped strings the pattern redactor must catch.
fn shaped_secret(tc: &TestCase) -> String {
    let pick: usize = tc.draw(gs::integers::<usize>().min_value(0).max_value(6));
    match pick {
        0 => tc.draw(gs::from_regex("sk-ant-[A-Za-z0-9_-]{8,24}")),
        1 => tc.draw(gs::from_regex("ghp_[A-Za-z0-9]{36,40}")),
        2 => tc.draw(gs::from_regex("AKIA[0-9A-Z]{16}")),
        3 => tc.draw(gs::from_regex("(password|token|api_key)=[A-Za-z0-9]{4,12}")),
        4 => tc.draw(gs::from_regex(
            "https://[a-z]{2,6}:[a-z0-9]{3,8}@example\\.com/x",
        )),
        5 => tc.draw(gs::from_regex("Authorization: Bearer [A-Za-z0-9.]{6,20}")),
        _ => "-----BEGIN RSA PRIVATE KEY-----\nMIIBOgIBAAJBAK\n-----END RSA PRIVATE KEY-----"
            .to_string(),
    }
}

#[hegel::test]
fn redaction_no_literal_secret_survives(tc: TestCase) {
    let n: usize = tc.draw(gs::integers::<usize>().min_value(1).max_value(4));
    let vars: Vec<(String, String)> = (0..n)
        .map(|i| {
            (
                format!("{}_{i}", SECRET_NAMES[i % SECRET_NAMES.len()]),
                secret(&tc),
            )
        })
        .collect();
    let r = Redactor::from_vars(vars.clone(), None);
    let pieces: Vec<String> = tc.draw(gs::vecs(gs::text().max_size(20)).max_size(6));
    let mut text = String::new();
    for (i, p) in pieces.iter().enumerate() {
        text.push_str(p);
        text.push_str(&vars[i % n].1);
    }
    text.push_str(&vars[0].1);
    let (out, count) = r.redact(&text);
    for (_, v) in &vars {
        assert!(!out.contains(v.as_str()), "secret survived: {out:?}");
    }
    assert!(count >= 1);
}

#[hegel::test]
fn redaction_patterns_removed_and_idempotent(tc: TestCase) {
    let r = Redactor::from_vars(
        vec![("MY_TOKEN".into(), secret(&tc))],
        Some("/home/geoff".into()),
    );
    let mut text = String::new();
    let mut planted = vec![];
    let k: usize = tc.draw(gs::integers::<usize>().min_value(0).max_value(4));
    for _ in 0..k {
        text.push_str(&tc.draw(gs::text().max_size(15)));
        text.push(' ');
        let s = shaped_secret(&tc);
        text.push_str(&s);
        text.push(' ');
        planted.push(s);
    }
    text.push_str(&tc.draw(gs::text().max_size(30)));
    let (once, _) = r.redact(&text);
    let (twice, n2) = r.redact(&once);
    assert_eq!(once, twice, "redaction is not idempotent");
    assert_eq!(n2, 0);
    for s in planted {
        if s.contains("PRIVATE KEY") {
            assert!(!once.contains("MIIBOgIBAAJBAK"));
        } else {
            assert!(!once.contains(&s), "planted {s:?} survived in {once:?}");
        }
    }
}

#[hegel::test]
fn truncation_invariants_small(tc: TestCase) {
    let cap: usize = tc.draw(gs::integers::<usize>().min_value(2).max_value(60));
    let head: usize = tc.draw(gs::integers::<usize>().min_value(0).max_value(cap / 2));
    let tail = cap - head;
    let s: String = tc.draw(gs::text().max_size(200));
    let t = truncate_with(&s, cap, head, tail);
    let n = s.chars().count();
    if n <= cap {
        assert_eq!(t, s);
    } else {
        let h: String = s.chars().take(head).collect();
        let tl: String = s.chars().skip(n - tail).collect();
        let cut_bytes = s.len() - h.len() - tl.len();
        let marker = format!("\n[... {cut_bytes} bytes truncated ...]\n");
        assert_eq!(t, format!("{h}{marker}{tl}"));
        assert_eq!(t.chars().count(), cap + marker.chars().count());
    }
}

#[hegel::test(test_cases = 30)]
fn truncation_invariants_real_cap(tc: TestCase) {
    let unit: String = tc.draw(gs::text().min_size(1).max_size(8));
    let reps: usize = tc.draw(gs::integers::<usize>().min_value(0).max_value(12_000));
    let s = unit.repeat(reps);
    let t = truncate_stream(&s);
    let n = s.chars().count();
    if n <= STREAM_CAP {
        assert_eq!(t, s);
    } else {
        assert!(t.starts_with(&s.chars().take(HEAD_CHARS).collect::<String>()));
        assert!(t.ends_with(&s.chars().skip(n - TAIL_CHARS).collect::<String>()));
        assert!(t.chars().count() <= STREAM_CAP + 64);
    }
}

#[hegel::test]
fn normalise_is_idempotent(tc: TestCase) {
    let s: String = tc.draw(gs::text().max_size(80));
    let once = normalise(&s, Some("/home/geoff"));
    assert_eq!(normalise(&once, Some("/home/geoff")), once);
}

#[hegel::test]
fn error_class_masks_paths_and_numbers(tc: TestCase) {
    let path = "/[a-z]{1,8}(/[a-z0-9_.]{1,8}){0,4}";
    let p1: String = tc.draw(gs::from_regex(path));
    let p2: String = tc.draw(gs::from_regex(path));
    let n1: u32 = tc.draw(gs::integers::<u32>());
    let n2: u32 = tc.draw(gs::integers::<u32>());
    let a = error_class(
        "nonzero",
        Some(1),
        &format!("error: cannot open {p1} at line {n1}"),
        None,
    );
    let b = error_class(
        "nonzero",
        Some(1),
        &format!("error: cannot open {p2} at line {n2}"),
        None,
    );
    assert_eq!(a, b);
    let id = fingerprint_id(&a, "cat");
    assert_eq!(id.len(), 16);
    assert_eq!(id, fingerprint_id(&b, "cat"));
}

#[hegel::test]
fn command_head_skips_prefixes(tc: TestCase) {
    let cmd: String = tc.draw(gs::from_regex("[a-z]{1,6}( [a-z-]{1,6}){0,3}"));
    let var: String = tc.draw(gs::from_regex("[A-Z_]{1,6}=[a-z0-9]{0,4}"));
    let base = command_head(&cmd);
    assert_eq!(command_head(&format!("{var} sudo {cmd}")), base);
    assert_eq!(command_head(&format!("devenv shell -- {cmd}")), base);
}

#[hegel::test]
fn one_automatic_row_per_streak(tc: TestCase) {
    let cfg = BackstopConfig {
        enabled: tc.draw(gs::booleans()),
        immediate: tc.draw(gs::booleans()),
        n: tc.draw(gs::integers::<u32>().min_value(0).max_value(5)),
    };
    let mut s = StreakState::new(cfg);
    let steps: usize = tc.draw(gs::integers::<usize>().min_value(0).max_value(40));
    let mut rows: HashMap<u64, u32> = HashMap::new();
    let mut last_id = 0u64;
    let mut run_len = 0u32;
    for i in 0..steps {
        if tc.draw(gs::integers::<u8>().min_value(0).max_value(9)) == 0 {
            // the model calls feedback_tool for the current failure
            if s.model_report(&format!("fb_{i}")).is_ok()
                && let Some(id) = s.current_streak_id()
            {
                *rows.entry(id).or_default() += 1;
            }
            continue;
        }
        let class = tc.draw(gs::sampled_from(vec![
            CallClass::Ok,
            CallClass::Accumulating,
            CallClass::Accumulating,
            CallClass::Immediate,
            CallClass::Denied,
        ]));
        let step = s.on_call(class);
        match class {
            CallClass::Ok | CallClass::Denied => {
                assert_eq!(step.streak_id, None);
                assert!(!step.fire);
                if class == CallClass::Ok {
                    run_len = 0;
                }
            }
            _ => {
                let id = step.streak_id.expect("failing calls carry a streak id");
                if run_len == 0 {
                    assert!(id > last_id, "streak ids increase");
                    last_id = id;
                } else {
                    assert_eq!(id, last_id);
                }
                run_len += 1;
                if step.fire {
                    *rows.entry(id).or_default() += 1;
                    assert!(cfg.enabled);
                    assert!(
                        (cfg.immediate && class == CallClass::Immediate)
                            || (cfg.n > 0 && run_len >= cfg.n)
                    );
                }
            }
        }
    }
    for (id, n) in rows {
        assert!(n <= 1, "streak {id} produced {n} rows");
    }
}

#[hegel::test]
fn accumulating_fires_exactly_at_n(tc: TestCase) {
    let n: u32 = tc.draw(gs::integers::<u32>().min_value(1).max_value(6));
    let len: u32 = tc.draw(gs::integers::<u32>().min_value(0).max_value(10));
    let mut s = StreakState::new(BackstopConfig {
        enabled: true,
        immediate: true,
        n,
    });
    let fires: Vec<u32> = (1..=len)
        .filter(|_| s.on_call(CallClass::Accumulating).fire)
        .collect();
    if len >= n {
        assert_eq!(fires, vec![n]);
    } else {
        assert!(fires.is_empty());
    }
}

#[hegel::test]
fn struggle_detectors_fire_at_most_once_per_turn(tc: TestCase) {
    let cfg = StruggleConfig {
        enabled: tc.draw(gs::booleans()),
        retry_n: tc.draw(gs::integers::<usize>().min_value(2).max_value(4)),
        noprogress_n: tc.draw(gs::integers::<usize>().min_value(1).max_value(12)),
        undo_n: tc.draw(gs::integers::<usize>().min_value(1).max_value(3)),
    };
    let covered = tc.draw(gs::booleans());
    let mut s = StruggleState::new(cfg);
    let cmds = vec![
        "make build",
        "cargo test",
        "git checkout -- a.rs",
        "git restore b",
        "ls -la",
        "cat x.txt",
        "make build --verbose",
    ];
    let n: usize = tc.draw(gs::integers::<usize>().min_value(0).max_value(30));
    let mut fired = vec![];
    let mut undos = 0;
    let mut all_errors = true;
    for _ in 0..n {
        let cmd: &str = tc.draw(gs::sampled_from(cmds.clone()));
        let err = tc.draw(gs::booleans());
        all_errors &= err;
        let out = tc.draw(gs::sampled_from(vec![
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
        ]));
        if is_undo(cmd) {
            undos += 1;
        }
        fired.extend(s.on_call(
            CallObs {
                command: cmd.into(),
                is_error: err,
                exit_code: Some(err as i32),
                output_hash: out,
                streak_id: err.then_some(1),
            },
            |_| covered,
        ));
    }
    let set: HashSet<_> = fired.iter().collect();
    assert_eq!(set.len(), fired.len(), "a kind fired twice: {fired:?}");
    if !cfg.enabled {
        assert!(fired.is_empty());
    } else {
        assert_eq!(fired.contains(&StruggleKind::UndoEdit), undos >= cfg.undo_n);
    }
    if let Some(r) = fired.iter().position(|k| *k == StruggleKind::RetryLoop)
        && let Some(np) = fired.iter().position(|k| *k == StruggleKind::NoProgress)
    {
        assert!(np < r, "no_progress fired after retry_loop");
    }
    if covered && all_errors {
        assert!(!fired.contains(&StruggleKind::RetryLoop));
        assert!(!fired.contains(&StruggleKind::NoProgress));
    }
}

#[hegel::test]
fn frustration_never_on_first_turn_and_case_insensitive(tc: TestCase) {
    let f = Frustration::from_patterns(include_str!("../prompts/frustration_patterns.txt"));
    let line: String = tc.draw(gs::text().max_size(60));
    let mut st = FrustrationState::default();
    assert!(!st.evaluate(&f, &line, 1));
    let ascii: String = tc.draw(gs::from_regex("[ -~]{0,40}"));
    assert_eq!(f.matches(&ascii), f.matches(&ascii.to_uppercase()));
}

#[hegel::test]
fn retention_selection(tc: TestCase) {
    let cfg = RetentionConfig {
        days: tc.draw(gs::integers::<i64>().min_value(1).max_value(60)),
        feedback_days: tc.draw(gs::integers::<i64>().min_value(60).max_value(400)),
        replay_days: tc.draw(gs::integers::<i64>().min_value(1).max_value(60)),
    };
    let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    let n: usize = tc.draw(gs::integers::<usize>().min_value(0).max_value(12));
    let cands: Vec<Candidate> = (0..n)
        .map(|i| {
            let age: i64 = tc.draw(gs::integers::<i64>().min_value(0).max_value(500));
            Candidate {
                session_id: format!("s{i}"),
                kind: tc.draw(gs::sampled_from(vec![
                    "chat".to_string(),
                    "replay".to_string(),
                    "eval".to_string(),
                ])),
                started_at: now - time::Duration::days(age),
                cited_by_event: tc.draw(gs::booleans()),
                purged: tc.draw(gs::booleans()),
            }
        })
        .collect();
    let purge = select_purge(&cands, now, &cfg);
    let later = select_purge(&cands, now + time::Duration::days(30), &cfg);
    for c in &cands {
        let age = (now - c.started_at).whole_days();
        let expect = !c.purged && age >= window_days(c, &cfg);
        assert_eq!(purge.contains(&c.session_id), expect, "{c:?}");
        if c.kind == "chat" && c.cited_by_event && age < cfg.feedback_days {
            assert!(!purge.contains(&c.session_id), "cited chat purged early");
        }
        if purge.contains(&c.session_id) {
            assert!(
                later.contains(&c.session_id),
                "retention is monotonic in time"
            );
        }
    }
}

#[hegel::test(test_cases = 50)]
fn transcript_deltas_rebuild_requests(tc: TestCase) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.jsonl");
    let mut w = TranscriptWriter::create(&path).unwrap();
    let convs = vec!["main", "fb:1:prefill", "fb:2:diagnosis"];
    let mut full: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    let mut sent: BTreeMap<&str, usize> = BTreeMap::new();
    let mut checkpoints: Vec<(i64, &str, Vec<Value>)> = vec![];
    let steps: usize = tc.draw(gs::integers::<usize>().min_value(0).max_value(15));
    for _ in 0..steps {
        let conv: &str = tc.draw(gs::sampled_from(convs.clone()));
        let k: usize = tc.draw(gs::integers::<usize>().min_value(0).max_value(3));
        let msgs = full.entry(conv).or_default();
        for _ in 0..k {
            let text: String = tc.draw(gs::text().max_size(20));
            msgs.push(json!({"role": "user", "content": text}));
        }
        let already = *sent.get(conv).unwrap_or(&0);
        let rec =
            json!({"type": "api_request", "conv": conv, "new_messages": delta(msgs, already)});
        sent.insert(conv, msgs.len());
        let seq = w.append(rec, "2026-12-02T00:00:00Z").unwrap();
        checkpoints.push((seq, conv, msgs.clone()));
        if tc.draw(gs::booleans()) {
            let out: String = tc.draw(gs::text().max_size(10));
            w.append(json!({"type": "tool_exec", "stdout": out}), "t")
                .unwrap();
        }
    }
    drop(w);
    // a torn final line (crash mid-write) is ignored
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"type\":\"api_req")
        .unwrap();
    let view = TranscriptView::load(&path).unwrap();
    for (seq, conv, expect) in checkpoints {
        assert_eq!(view.messages(conv, seq), expect);
    }
}

#[hegel::test]
fn csv_roundtrip_and_formula_guard(tc: TestCase) {
    let cols: usize = tc.draw(gs::integers::<usize>().min_value(1).max_value(5));
    let header: Vec<String> = (0..cols)
        .map(|i| {
            if i == 0 {
                "env_json".to_string()
            } else {
                format!("c{i}")
            }
        })
        .collect();
    let h: Vec<&str> = header.iter().map(String::as_str).collect();
    let nrows: usize = tc.draw(gs::integers::<usize>().min_value(0).max_value(6));
    let rows: Vec<Vec<String>> = (0..nrows)
        .map(|_| {
            (0..cols)
                .map(|_| {
                    if tc.draw(gs::booleans()) {
                        tc.draw(gs::text().max_size(30))
                    } else {
                        tc.draw(gs::from_regex("[=+@\t\r'\",\n-]{0,3}[a-z ,\"\r\n]{0,10}"))
                    }
                })
                .collect()
        })
        .collect();
    let bytes = write_csv(&h, &rows, JSON_COLUMNS);
    let (back_h, back) = read_csv(&bytes, JSON_COLUMNS).unwrap();
    assert_eq!(back_h, header);
    assert_eq!(back, rows);
    // raw cells outside JSON columns never start with a formula trigger
    let mut raw = csv::ReaderBuilder::new().from_reader(bytes.as_slice());
    for rec in raw.records() {
        for (i, cell) in rec.unwrap().iter().enumerate() {
            if i != 0 {
                assert!(
                    !matches!(
                        cell.chars().next(),
                        Some('=' | '+' | '-' | '@' | '\t' | '\r')
                    ),
                    "{cell:?}"
                );
            }
        }
    }
    assert!(String::from_utf8(bytes).unwrap().ends_with("\r\n"));
}

#[hegel::test]
fn guard_unguard_inverse(tc: TestCase) {
    let s: String = tc.draw(gs::text().max_size(20));
    assert_eq!(unguard(&guard(&s)), s);
}

fn opt_text(tc: &TestCase) -> Option<String> {
    tc.draw(gs::optional(gs::text().max_size(40)))
}

#[hegel::test(test_cases = 60)]
fn sqlite_rows_roundtrip(tc: TestCase) {
    let db = Db::open_memory().unwrap();
    let sess = SessionRow {
        session_id: tc.draw(gs::from_regex("s_[a-z0-9]{4,10}")),
        kind: "chat".into(),
        started_at: "2026-12-02T00:00:00Z".into(),
        harness_version: "0.1.0".into(),
        main_model: tc.draw(gs::text().max_size(20)),
        feedback_model: "claude-haiku-5-5".into(),
        prompt_version: "abcd".into(),
        pitfalls_version: opt_text(&tc),
        env_json: tc.draw(gs::text().max_size(40)),
        transcript_path: opt_text(&tc),
    };
    db.upsert_prompt_version("abcd", "{}", "t").unwrap();
    db.insert_session(&sess).unwrap();
    assert_eq!(db.get_session(&sess.session_id).unwrap().unwrap(), sess);
    let fp = FingerprintRow {
        fingerprint_id: "fp".into(),
        error_class: tc.draw(gs::text().max_size(30)),
        command_head: tc.draw(gs::text().max_size(10)),
        example_command: opt_text(&tc),
        example_stderr: opt_text(&tc),
        first_seen: "t".into(),
        status: "open".into(),
        note: opt_text(&tc),
    };
    db.ensure_fingerprint(&fp).unwrap();
    assert_eq!(db.get_fingerprint("fp").unwrap().unwrap(), fp);
    let mut b = BashCallRow {
        bash_call_id: 0,
        session_id: sess.session_id.clone(),
        turn_index: tc.draw(gs::integers::<i64>()),
        seq: tc.draw(gs::optional(gs::integers::<i64>())),
        tool_use_id: opt_text(&tc),
        command_head: tc.draw(gs::text().max_size(20)),
        command: opt_text(&tc),
        outcome: tc.draw(gs::sampled_from(vec![
            "ok".to_string(),
            "nonzero".to_string(),
            "timeout".to_string(),
        ])),
        exit_code: tc.draw(gs::optional(gs::integers::<i64>())),
        is_error: tc.draw(gs::booleans()),
        duration_ms: tc.draw(gs::integers::<i64>()),
        cwd: tc.draw(gs::text().max_size(30)),
        stdout_bytes: tc.draw(gs::integers::<i64>()),
        stderr_bytes: tc.draw(gs::integers::<i64>()),
        stderr_tail: opt_text(&tc),
        fingerprint_id: if tc.draw(gs::booleans()) {
            Some("fp".into())
        } else {
            None
        },
        streak_id: tc.draw(gs::optional(gs::integers::<i64>())),
        ts: tc.draw(gs::text().max_size(30)),
    };
    b.bash_call_id = db.insert_bash_call(&b).unwrap();
    assert_eq!(db.get_bash_call(b.bash_call_id).unwrap().unwrap(), b);
    let e = EventRow {
        feedback_id: tc.draw(gs::from_regex("fb_[a-z0-9]{4,10}")),
        ts: tc.draw(gs::text().max_size(30)),
        session_id: sess.session_id.clone(),
        turn_start: tc.draw(gs::integers::<i64>()),
        turn_end: tc.draw(gs::integers::<i64>()),
        seq_start: tc.draw(gs::integers::<i64>()),
        seq_end: tc.draw(gs::integers::<i64>()),
        trigger: tc.draw(gs::sampled_from(vec![
            "model".to_string(),
            "user_bad".to_string(),
            "harness_backstop".to_string(),
        ])),
        frustration_source: opt_text(&tc),
        struggle_kind: opt_text(&tc),
        user_prompt: tc.draw(gs::text().max_size(60)),
        frustration_quote: opt_text(&tc),
        agent_summary: opt_text(&tc),
        agent_attempted_fixes: opt_text(&tc),
        agent_suspected_cause: opt_text(&tc),
        primary_fingerprint: b.fingerprint_id.clone(),
        live_env_json: tc.draw(gs::text().max_size(40)),
        diagnosis_status: "pending".into(),
        diagnosis_json: opt_text(&tc),
        diag_input_tokens: tc.draw(gs::optional(gs::integers::<i64>())),
        diag_output_tokens: tc.draw(gs::optional(gs::integers::<i64>())),
        diag_latency_ms: tc.draw(gs::optional(gs::integers::<i64>())),
        redactions: tc.draw(gs::integers::<i64>()),
        truncated: tc.draw(gs::booleans()),
        unresolved_ids: tc.draw(gs::integers::<i64>()),
    };
    db.insert_event(&e).unwrap();
    assert_eq!(db.get_event(&e.feedback_id).unwrap().unwrap(), e);
    db.link_event_call(&e.feedback_id, b.bash_call_id, "failing", 0)
        .unwrap();
    assert_eq!(
        db.event_calls(&e.feedback_id, "failing").unwrap(),
        vec![b.clone()]
    );
    let iv = InterviewRow {
        feedback_id: e.feedback_id.clone(),
        status: tc.draw(gs::sampled_from(vec![
            "complete".to_string(),
            "partial".to_string(),
            "skipped".to_string(),
            "aborted".to_string(),
        ])),
        problem_prefill: tc.draw(gs::text().max_size(40)),
        problem_user: opt_text(&tc),
        desired_outcome: opt_text(&tc),
        answered_at: "t".into(),
    };
    db.insert_interview(&iv).unwrap();
    assert_eq!(db.get_interview(&e.feedback_id).unwrap().unwrap(), iv);
    // the flat export has one 52-column row that survives a CSV round trip
    let rows = event_rows(&db, None).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].len(), EVENT_COLUMNS.len());
    let (_, back) = read_csv(&events_csv(&db, None).unwrap(), JSON_COLUMNS).unwrap();
    assert_eq!(back, rows);
}

#[hegel::test]
fn wilson_bounds(tc: TestCase) {
    let n: u64 = tc.draw(gs::integers::<u64>().min_value(1).max_value(100_000));
    let k: u64 = tc.draw(gs::integers::<u64>().min_value(0).max_value(n));
    let (lo, hi) = feedback_tool::metrics::wilson(k, n);
    let p = k as f64 / n as f64;
    assert!(
        (0.0..=p + 1e-12).contains(&lo) && p <= hi + 1e-12 && hi <= 1.0 + 1e-12,
        "{lo} {p} {hi}"
    );
}

#[hegel::test]
fn metric_rate_bounds(tc: TestCase) {
    let bash_calls: u64 = tc.draw(gs::integers::<u64>().min_value(0).max_value(100_000));
    let streaks: u64 = tc.draw(gs::integers::<u64>().min_value(0).max_value(bash_calls));
    let errors: u64 = tc.draw(gs::integers::<u64>().min_value(0).max_value(bash_calls));
    let hard: u64 = tc.draw(gs::integers::<u64>().min_value(0).max_value(bash_calls));
    let struggle: u64 = tc.draw(gs::integers::<u64>().min_value(0).max_value(10_000));
    let frustration: u64 = tc.draw(gs::integers::<u64>().min_value(0).max_value(10_000));
    let m = VersionMetrics {
        sessions: tc.draw(gs::integers::<u64>().min_value(0).max_value(10_000)),
        bash_calls,
        streaks,
        errors,
        hard_failures: hard,
        struggle_events: struggle,
        frustration_events: frustration,
        ..Default::default()
    };
    for (name, r) in [
        ("streak", m.streak_rate()),
        ("error", m.error_rate()),
        ("hard", m.hard_failure_rate()),
    ] {
        assert!((0.0..=100.0).contains(&r), "{name}={r}");
    }
    assert!(m.struggle_rate() >= 0.0 && m.frustration_rate() >= 0.0);
    if bash_calls == 0 {
        assert_eq!(m.frustration_rate(), 0.0);
        assert_eq!(m.struggle_rate(), 0.0);
        assert_eq!(m.streak_rate(), 0.0);
    } else {
        assert!(
            (m.frustration_rate() - 100.0 * frustration as f64 / bash_calls as f64).abs() < 1e-9
        );
        assert!((m.struggle_rate() - 100.0 * struggle as f64 / bash_calls as f64).abs() < 1e-9);
        // not events-per-session (the old 2.00-for-3-calls bug)
        if m.sessions > 0 && frustration != m.sessions && frustration != 0 {
            assert!((m.frustration_rate() - frustration as f64 / m.sessions as f64).abs() > 1e-9);
        }
    }
}

#[hegel::test]
fn stream_accumulator_rebuilds_the_message(tc: TestCase) {
    use feedback_tool::api::stream::{StreamAccumulator, encode_sse, read_sse};
    let n: usize = tc.draw(gs::integers::<usize>().min_value(0).max_value(4));
    let mut content = vec![];
    for i in 0..n {
        if tc.draw(gs::booleans()) {
            let t: String = tc.draw(gs::text().min_size(1).max_size(60));
            content.push(json!({"type": "text", "text": t}));
        } else {
            let k: String = tc.draw(gs::text().min_size(1).max_size(8));
            let v: String = tc.draw(gs::text().max_size(40));
            let num: i64 = tc.draw(gs::integers::<i64>());
            content.push(
                json!({"type": "tool_use", "id": format!("t{i}"), "name": "bash_tool",
                                "input": {k: v, "n": num, "nested": {"flag": true}}}),
            );
        }
    }
    let stop = if content.iter().any(|b| b["type"] == "tool_use") {
        "tool_use"
    } else {
        "end_turn"
    };
    let msg = json!({"id": "m", "type": "message", "role": "assistant", "stop_reason": stop,
                     "content": content, "usage": {"input_tokens": 7, "output_tokens": 3}});
    let chunk: usize = tc.draw(gs::integers::<usize>().min_value(1).max_value(12));
    let cap: usize = tc.draw(gs::integers::<usize>().min_value(1).max_value(64));
    let sse = encode_sse(&msg, chunk);
    let mut acc = StreamAccumulator::new();
    let mut seen = String::new();
    let reader = std::io::BufReader::with_capacity(cap, sse.as_bytes());
    read_sse(reader, |d| acc.feed(d, &mut |t| seen.push_str(t))).unwrap();
    let got = acc.finish().unwrap();
    assert_eq!(got["content"], msg["content"]);
    assert_eq!(got["stop_reason"], msg["stop_reason"]);
    assert_eq!(got["usage"], msg["usage"]);
    let want: String = msg["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "text")
        .map(|b| b["text"].as_str().unwrap())
        .collect();
    assert_eq!(seen, want, "every text delta reaches the caller, in order");
    // cutting the stream anywhere before message_stop is never accepted
    let cut = sse.rfind("event: message_stop").unwrap();
    let at: usize = tc.draw(gs::integers::<usize>().min_value(0).max_value(cut));
    let at = (0..=at).rev().find(|i| sse.is_char_boundary(*i)).unwrap();
    let mut acc = StreamAccumulator::new();
    let r = read_sse(sse[..at].as_bytes(), |d| acc.feed(d, &mut |_| {}));
    assert!(r.is_err() || acc.finish().is_err());
}

/// Random conversations: cutting at any `cut_point` keeps every retained
/// `tool_use` paired with its `tool_result`, starts on a user message, and
/// carries the summary.
#[hegel::test]
fn compaction_keeps_tool_pairs_and_starts_on_a_user_turn(tc: TestCase) {
    use feedback_tool::compact::{apply, cut_point, turn_starts};
    let turns: usize = tc.draw(gs::integers::<usize>().min_value(1).max_value(8));
    let mut msgs: Vec<Value> = vec![];
    let mut id = 0;
    for t in 0..turns {
        msgs.push(json!({"role": "user", "content": format!("line {t}")}));
        for _ in 0..tc.draw(gs::integers::<usize>().min_value(0).max_value(3)) {
            id += 1;
            msgs.push(json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t", "signature": "s"},
                {"type": "tool_use", "id": format!("u{id}"), "name": "bash_tool", "input": {}}]}));
            msgs.push(json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": format!("u{id}"), "content": "r"}]}));
        }
        msgs.push(json!({"role": "assistant", "content": [{"type": "text", "text": "ok"}]}));
    }
    assert_eq!(turn_starts(&msgs).len(), turns);
    let keep: usize = tc.draw(gs::integers::<usize>().min_value(0).max_value(9));
    match cut_point(&msgs, keep) {
        None => assert!(turns <= keep.max(1)),
        Some(cut) => {
            let out = apply(&msgs, cut, "SUM");
            assert_eq!(out.len(), msgs.len() - cut);
            assert_eq!(out[0]["role"], "user");
            assert!(
                out[0]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("SUM")
            );
            assert_eq!(turn_starts(&out).len(), turns.min(keep.max(1)));
            let uses: Vec<String> = out
                .iter()
                .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
                .filter(|b| b["type"] == "tool_use")
                .map(|b| b["id"].as_str().unwrap().to_string())
                .collect();
            let results: Vec<String> = out
                .iter()
                .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
                .filter(|b| b["type"] == "tool_result")
                .map(|b| b["tool_use_id"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(uses, results);
            assert!(
                !out.iter()
                    .any(|m| m["content"].to_string().contains("\"thinking\""))
            );
        }
    }
}
