CREATE TABLE prompt_versions (
    prompt_version TEXT PRIMARY KEY,
    created_at TEXT NOT NULL,
    texts_json TEXT NOT NULL
);
CREATE TABLE sessions (
    session_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    started_at TEXT NOT NULL,
    ended_at TEXT,
    harness_version TEXT NOT NULL,
    main_model TEXT NOT NULL,
    feedback_model TEXT NOT NULL,
    prompt_version TEXT REFERENCES prompt_versions(prompt_version),
    pitfalls_version TEXT,
    env_json TEXT,
    transcript_path TEXT,
    transcript_purged_at TEXT,
    recording_degraded INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE fingerprints (
    fingerprint_id TEXT PRIMARY KEY,
    error_class TEXT NOT NULL,
    command_head TEXT NOT NULL,
    example_command TEXT,
    example_stderr TEXT,
    first_seen TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'open',
    note TEXT
);
CREATE TABLE bash_calls (
    bash_call_id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(session_id),
    turn_index INTEGER NOT NULL,
    seq INTEGER,
    tool_use_id TEXT,
    command_head TEXT,
    command TEXT,
    outcome TEXT NOT NULL,
    exit_code INTEGER,
    is_error INTEGER NOT NULL,
    duration_ms INTEGER,
    cwd TEXT,
    stdout_bytes INTEGER,
    stderr_bytes INTEGER,
    stderr_tail TEXT,
    fingerprint_id TEXT REFERENCES fingerprints(fingerprint_id),
    streak_id INTEGER,
    ts TEXT NOT NULL
);
CREATE INDEX bash_calls_session ON bash_calls(session_id);
CREATE INDEX bash_calls_tool_use ON bash_calls(tool_use_id);
CREATE INDEX bash_calls_fp ON bash_calls(fingerprint_id);
CREATE TABLE events (
    feedback_id TEXT PRIMARY KEY,
    ts TEXT NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions(session_id),
    turn_start INTEGER,
    turn_end INTEGER,
    seq_start INTEGER,
    seq_end INTEGER,
    trigger TEXT NOT NULL,
    frustration_source TEXT,
    struggle_kind TEXT,
    user_prompt TEXT,
    frustration_quote TEXT,
    agent_summary TEXT,
    agent_attempted_fixes TEXT,
    agent_suspected_cause TEXT,
    primary_fingerprint TEXT REFERENCES fingerprints(fingerprint_id),
    live_env_json TEXT,
    diagnosis_status TEXT NOT NULL DEFAULT 'pending',
    diagnosis_json TEXT,
    diag_input_tokens INTEGER,
    diag_output_tokens INTEGER,
    diag_latency_ms INTEGER,
    redactions INTEGER NOT NULL DEFAULT 0,
    truncated INTEGER NOT NULL DEFAULT 0,
    unresolved_ids INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX events_session ON events(session_id);
CREATE TABLE event_bash_calls (
    feedback_id TEXT NOT NULL REFERENCES events(feedback_id),
    bash_call_id INTEGER NOT NULL REFERENCES bash_calls(bash_call_id),
    role TEXT NOT NULL,
    position INTEGER NOT NULL,
    PRIMARY KEY (feedback_id, bash_call_id, role)
);
CREATE TABLE interviews (
    feedback_id TEXT PRIMARY KEY REFERENCES events(feedback_id),
    status TEXT NOT NULL,
    problem_prefill TEXT,
    problem_user TEXT,
    desired_outcome TEXT,
    answered_at TEXT NOT NULL
);
CREATE TABLE pitfalls (
    pitfall_id INTEGER PRIMARY KEY AUTOINCREMENT,
    env_class TEXT NOT NULL,
    fingerprint_id TEXT REFERENCES fingerprints(fingerprint_id),
    text TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'active',
    created_at TEXT NOT NULL,
    retired_at TEXT
);
CREATE TABLE replay_runs (
    run_id TEXT PRIMARY KEY,
    mode TEXT NOT NULL,
    ts TEXT NOT NULL,
    candidate_prompt_version TEXT,
    baseline_prompt_version TEXT,
    sandbox TEXT,
    reps INTEGER,
    main_model TEXT,
    grader_model TEXT,
    params_json TEXT,
    report_path TEXT
);
CREATE TABLE replay_results (
    result_id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES replay_runs(run_id),
    case_ref TEXT NOT NULL,
    arm TEXT NOT NULL,
    rep INTEGER NOT NULL,
    session_id TEXT,
    fixture TEXT,
    n_bash_calls INTEGER,
    n_bash_errors INTEGER,
    recurred INTEGER,
    struggle_kind TEXT,
    completed INTEGER,
    check_passed INTEGER,
    grader_verdict TEXT,
    grader_rationale TEXT,
    sandbox_limited INTEGER
);
