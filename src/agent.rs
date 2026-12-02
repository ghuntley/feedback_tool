//! The agent loop: REPL lines in, Messages API round trips, tool dispatch,
//! backstops, feedback capture, interviews.

use crate::api::{ApiError, MessagesClient};
use crate::config::{Config, HARNESS_VERSION};
use crate::detect::*;
use crate::fingerprint;
use crate::interview;
use crate::prompts::Prompts;
use crate::record::Recorder;
use crate::record::db::*;
use crate::repl::{HELP, LineSource, ReadResult};
use crate::subagent::{self, FeedbackContext};
use crate::tools::bash::{BashResult, BashSession, Outcome};
use crate::tools::feedback::{FeedbackInput, is_frustration_call};
use crate::util::{now_rfc3339, sha256_hex, tail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Interactive chat: feedback events, interviews, frustration heuristic.
    Chat,
    /// Replay/eval: no feedback writes, no interviews; backstops counted only.
    Replay,
}

#[derive(Debug, Clone)]
struct CallInfo {
    tool_use_id: String,
    command: String,
    outcome: String,
    exit_code: Option<i32>,
    is_error: bool,
    timed_out: bool,
    duration_ms: u64,
    stdout: String,
    stderr: String,
    fingerprint: Option<String>,
    streak: Option<u64>,
}

#[derive(Debug, Clone, Default)]
struct TurnInfo {
    turn: i64,
    user_prompt: String,
    seq_start: i64,
    calls: Vec<i64>,
}

/// Per-run counters (used by replay/eval and tests).
#[derive(Debug, Clone, Default)]
pub struct RunStats {
    pub n_bash: u32,
    pub n_errors: u32,
    pub fingerprints: Vec<String>,
    pub struggles: Vec<String>,
    pub backstop_fires: u32,
    pub completed: bool,
    pub final_text: String,
    pub sandbox_limited: bool,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub commands: Vec<(String, Option<i32>, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Continue,
    Exit,
}

struct Trigger {
    trigger: &'static str,
    frustration_source: Option<&'static str>,
    struggle_kind: Option<&'static str>,
    quote: Option<String>,
    input: Option<FeedbackInput>,
    failing: Vec<i64>,
    preceding: Option<Vec<i64>>,
    unresolved: i64,
}

impl Trigger {
    fn new(trigger: &'static str) -> Self {
        Trigger {
            trigger,
            frustration_source: None,
            struggle_kind: None,
            quote: None,
            input: None,
            failing: vec![],
            preceding: None,
            unresolved: 0,
        }
    }
}

pub struct Agent {
    pub cfg: Config,
    pub prompts: Prompts,
    pub mode: Mode,
    client: Arc<dyn MessagesClient>,
    pub rec: Arc<Recorder>,
    pub bash: BashSession,
    system: String,
    tools: Value,
    pub messages: Vec<Value>,
    sent_main: usize,
    pub turn: i64,
    streak: StreakState,
    struggle: StruggleState,
    frustration: Frustration,
    fstate: FrustrationState,
    calls_by_tool_use: HashMap<String, i64>,
    call_info: HashMap<i64, CallInfo>,
    all_calls: Vec<i64>,
    streak_calls: Vec<i64>,
    reported_streaks: HashSet<u64>,
    /// streak id -> the feedback row that first reported it (dedupe across resets)
    streak_reports: HashMap<u64, String>,
    pending_interview: Option<(String, FeedbackContext)>,
    pending_frustration: Option<String>,
    turn_info: Option<TurnInfo>,
    tasks: Vec<JoinHandle<()>>,
    env_static: Value,
    always_allow: bool,
    allow_prefixes: Vec<String>,
    pub stats: RunStats,
    out: Box<dyn Write + Send>,
    replay_seq: i64,
    /// Prompt size (input + cache tokens) of the last main request.
    last_prompt_tokens: i64,
    /// The next main request starts from a compacted history.
    reset_next: bool,
}

pub struct AgentInit {
    pub cfg: Config,
    pub prompts: Prompts,
    pub mode: Mode,
    pub kind: String,
    pub client: Arc<dyn MessagesClient>,
    pub rec: Arc<Recorder>,
    pub bash: BashSession,
    pub env_static: Value,
    pub pitfalls: Option<(String, String)>,
    pub out: Box<dyn Write + Send>,
}

impl Agent {
    pub fn new(init: AgentInit) -> Agent {
        let AgentInit {
            cfg,
            prompts,
            mode,
            kind,
            client,
            rec,
            bash,
            env_static,
            pitfalls,
            out,
        } = init;
        let mut system = prompts.system().to_string();
        let mut pitfalls_version = None;
        if let Some((text, version)) = &pitfalls {
            system.push_str("\n\nKnown pitfalls in this environment:\n");
            system.push_str(text);
            pitfalls_version = Some(version.clone());
        }
        let tools = crate::tools::tools(&prompts, cfg.confirm);
        let row = SessionRow {
            session_id: rec.session_id.clone(),
            kind: kind.clone(),
            started_at: now_rfc3339(),
            harness_version: HARNESS_VERSION.into(),
            main_model: cfg.model.clone(),
            feedback_model: cfg.subagent_model.clone(),
            prompt_version: prompts.version(),
            pitfalls_version: pitfalls_version.clone(),
            env_json: env_static.to_string(),
            transcript_path: None,
        };
        rec.start_session(&row, &prompts.to_json());
        rec.record(json!({
            "type": "session_start", "session_id": rec.session_id, "kind": kind,
            "harness_version": HARNESS_VERSION, "prompt_version": prompts.version(),
            "pitfalls_version": pitfalls_version, "main_model": cfg.model,
            "feedback_model": cfg.subagent_model,
            "config": {"confirm": cfg.confirm, "max_steps": cfg.max_steps, "backstop_n": cfg.backstop.n,
                        "feedback_sync": cfg.feedback_sync, "pitfalls": pitfalls.is_some()},
            "env": env_static,
        }));
        let frustration = Frustration::from_patterns(prompts.get("frustration_patterns.txt"));
        let allow_prefixes = load_allowlist(&cfg.data_dir.join("allow.toml"));
        Agent {
            streak: StreakState::new(cfg.backstop),
            struggle: StruggleState::new(cfg.struggle),
            frustration,
            fstate: FrustrationState::default(),
            cfg,
            prompts,
            mode,
            client,
            rec,
            bash,
            system,
            tools,
            messages: vec![],
            sent_main: 0,
            turn: 0,
            calls_by_tool_use: HashMap::new(),
            call_info: HashMap::new(),
            all_calls: vec![],
            streak_calls: vec![],
            reported_streaks: HashSet::new(),
            streak_reports: HashMap::new(),
            pending_interview: None,
            pending_frustration: None,
            turn_info: None,
            tasks: vec![],
            env_static,
            always_allow: false,
            allow_prefixes,
            stats: RunStats::default(),
            out,
            replay_seq: 0,
            last_prompt_tokens: 0,
            reset_next: false,
        }
    }

    fn say(&mut self, s: &str) {
        let _ = writeln!(self.out, "{s}");
        let _ = self.out.flush();
    }

    pub fn system_prompt(&self) -> &str {
        &self.system
    }

    /// Seed history (replay).
    pub fn seed(&mut self, mut messages: Vec<Value>) {
        crate::record::transcript::strip_thinking(&mut messages);
        self.messages = messages;
        self.sent_main = 0;
    }

    /// Handle one REPL line. Returns `Exit` on `/exit`.
    pub fn handle_line(&mut self, line: &str, src: &mut dyn LineSource) -> Control {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Control::Continue;
        }
        if let Some(rest) = trimmed.strip_prefix('/') {
            let (cmd, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            self.rec.record(
                json!({"type": "slash", "turn": self.turn, "command": cmd, "args": args.trim()}),
            );
            match cmd {
                "bad" => self.cmd_bad(args.trim(), src),
                "help" => {
                    let mut h = HELP.to_string();
                    if self.rec.is_degraded() {
                        h.push_str(
                            "\n(recording degraded: some data for this session was not saved)",
                        );
                    }
                    self.say(&h)
                }
                "compact" => self.compact("manual"),
                "exit" | "quit" => return Control::Exit,
                "skip" | "abort" => self.say("nothing to skip: no interview is running"),
                _ => self.say("unknown command. try /help"),
            }
            return Control::Continue;
        }
        self.user_turn(line, src);
        Control::Continue
    }

    /// Run one user turn to completion.
    pub fn user_turn(&mut self, line: &str, src: &mut dyn LineSource) {
        if self.mode == Mode::Chat && self.last_prompt_tokens > self.cfg.context_tokens {
            self.compact("auto");
        }
        self.turn += 1;
        let turn = self.turn;
        if self.mode == Mode::Chat && self.cfg.frustration_heuristic {
            if self.fstate.evaluate(&self.frustration, line, turn as u32) {
                self.pending_frustration = Some(line.to_string());
            } else {
                self.pending_frustration = None;
            }
        }
        let seq = self.rec.record(
            json!({"type": "user_line", "turn": turn, "text": line, "cwd": self.bash.cwd()}),
        );
        self.turn_info = Some(TurnInfo {
            turn,
            user_prompt: line.to_string(),
            seq_start: seq,
            calls: vec![],
        });
        self.struggle.reset();
        self.push_user_text(line);
        self.run_loop(src);
        self.fstate.completed_turns += 1;
        if self.mode == Mode::Chat {
            self.after_turn_interviews(src);
        }
    }

    /// Replace all but the last few turns with a summary. Runs between turns
    /// only, so no tool call is in flight and every kept turn is complete.
    fn compact(&mut self, reason: &str) {
        let Some(cut) = crate::compact::cut_point(&self.messages, self.cfg.compact_keep_turns)
        else {
            if reason == "manual" {
                self.say("[context] nothing to compact yet");
            }
            return;
        };
        let rendered = crate::compact::render(&self.messages[..cut]);
        let summary = crate::compact::summarize(
            self.client.clone(),
            &self.cfg.subagent_model,
            self.prompts.get("compaction.md"),
            &rendered,
            Duration::from_secs(120),
        );
        let (text, ok) = match summary {
            Ok(t) => (t, true),
            Err(e) => (
                format!(
                    "({cut} earlier messages were dropped because summarizing them failed: {e})"
                ),
                false,
            ),
        };
        let before = self.last_prompt_tokens;
        self.rec.record(json!({
            "type": "compaction", "reason": reason, "turn": self.turn, "dropped_messages": cut,
            "summary_ok": ok, "prompt_tokens_before": before, "summary": text,
        }));
        self.messages = crate::compact::apply(&self.messages, cut, &text);
        self.sent_main = 0;
        self.reset_next = true;
        self.last_prompt_tokens = 0;
        self.say(&format!(
            "[context] {reason} compaction: {cut} earlier messages {} ({before} prompt tokens before)",
            if ok { "summarized" } else { "dropped" }
        ));
    }

    fn push_user_text(&mut self, text: &str) {
        if let Some(last) = self.messages.last_mut()
            && last["role"] == "user"
        {
            let mut content = match last["content"].take() {
                Value::String(s) => vec![json!({"type": "text", "text": s})],
                Value::Array(a) => a,
                _ => vec![],
            };
            content.push(json!({"type": "text", "text": text}));
            last["content"] = Value::Array(content);
            return;
        }
        self.messages.push(json!({"role": "user", "content": text}));
    }

    fn request(&self) -> Value {
        json!({
            "model": self.cfg.model,
            "max_tokens": self.cfg.max_tokens,
            "system": self.system,
            "tools": self.tools,
            "messages": self.messages,
        })
    }

    /// One main-conversation round trip. Returns the response and whether
    /// its text was already printed while streaming.
    fn call_main(&mut self) -> Result<(crate::api::ApiResponse, bool), ApiError> {
        let req = self.request();
        let new = crate::record::transcript::delta(&self.messages, self.sent_main);
        let req_seq = self.rec.record(json!({
            "type": "api_request", "conv": "main", "role": "main", "model": self.cfg.model,
            "max_tokens": self.cfg.max_tokens, "system_sha": &sha256_hex(self.system.as_bytes())[..16],
            "tools_sha": &sha256_hex(self.tools.to_string().as_bytes())[..16], "attempt": 1,
            "new_messages": new, "reset": std::mem::take(&mut self.reset_next),
        }));
        self.sent_main = self.messages.len();
        let client = self.client.clone();
        let role = if self.mode == Mode::Chat {
            "main"
        } else {
            "replay"
        };
        let mut streamed = false;
        let res = if self.cfg.stream && self.mode == Mode::Chat {
            let out = &mut self.out;
            client.stream(role, &req, &mut |t| {
                streamed = true;
                let _ = write!(out, "{t}");
                let _ = out.flush();
            })
        } else {
            client.call(role, &req)
        };
        if streamed {
            self.say("");
        }
        match &res {
            Ok(r) => {
                self.stats.input_tokens += r.input_tokens().unwrap_or(0);
                self.stats.output_tokens += r.output_tokens().unwrap_or(0);
                let u = &r.body["usage"];
                self.last_prompt_tokens = [
                    "input_tokens",
                    "cache_creation_input_tokens",
                    "cache_read_input_tokens",
                ]
                .iter()
                .map(|k| u[k].as_i64().unwrap_or(0))
                .sum();
                self.rec.record(json!({
                    "type": "api_response", "conv": "main", "req_seq": req_seq, "latency_ms": r.latency_ms,
                    "http_status": r.http_status, "stop_reason": r.stop_reason(), "usage": r.body["usage"],
                    "message_id": r.body["id"], "content": r.body["content"],
                }));
            }
            Err(e) => {
                self.rec.record(json!({
                    "type": "api_response", "conv": "main", "req_seq": req_seq,
                    "http_status": e.status(), "error": e.to_string(),
                }));
            }
        }
        res.map(|r| (r, streamed))
    }

    fn run_loop(&mut self, src: &mut dyn LineSource) {
        let mut steps = 0;
        self.stats.completed = false;
        loop {
            steps += 1;
            let (resp, streamed) = match self.call_main() {
                Ok(r) => r,
                Err(e) => {
                    self.say(&format!("[error] API request failed: {e}"));
                    if e.to_string().contains("too long") {
                        self.say("[hint] the conversation may be too long; try /compact");
                    }
                    // keep roles alternating: roll back a bare user line, or
                    // close a tool_result message with a placeholder reply
                    let last_is_text = self
                        .messages
                        .last()
                        .map(|m| m["role"] == "user" && m["content"].is_string())
                        .unwrap_or(false);
                    if last_is_text {
                        self.messages.pop();
                    } else {
                        self.messages.push(json!({"role": "assistant", "content": [{"type": "text", "text": "(request failed)"}]}));
                    }
                    self.sent_main = self.sent_main.min(self.messages.len());
                    return;
                }
            };
            let content = resp.content();
            self.messages
                .push(json!({"role": "assistant", "content": content.clone()}));
            let text = resp.text();
            if !text.trim().is_empty() {
                if !streamed {
                    self.say(&text);
                }
                self.stats.final_text = text.clone();
            }
            let tool_uses: Vec<Value> = content
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter(|b| b["type"] == "tool_use")
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            match resp.stop_reason() {
                "tool_use" => {
                    if steps >= self.cfg.max_steps {
                        let results = tool_uses
                            .iter()
                            .map(|b| {
                                tool_result(
                                    b["id"].as_str().unwrap_or(""),
                                    "step cap reached; the call was not executed",
                                    true,
                                )
                            })
                            .collect();
                        self.messages
                            .push(json!({"role": "user", "content": Value::Array(results)}));
                        self.say(&format!(
                            "[notice] step cap ({}) reached; stopping this turn",
                            self.cfg.max_steps
                        ));
                        return;
                    }
                    let mut results = vec![];
                    for b in &tool_uses {
                        results.push(self.dispatch(b, src));
                    }
                    self.messages
                        .push(json!({"role": "user", "content": Value::Array(results)}));
                }
                "max_tokens" => {
                    self.say("[notice] response truncated by max_tokens");
                    if tool_uses.is_empty() {
                        return;
                    }
                    let results = tool_uses
                        .iter()
                        .map(|b| {
                            tool_result(
                                b["id"].as_str().unwrap_or(""),
                                "response truncated by max_tokens before the call completed",
                                true,
                            )
                        })
                        .collect();
                    self.messages
                        .push(json!({"role": "user", "content": Value::Array(results)}));
                    if steps >= self.cfg.max_steps {
                        return;
                    }
                }
                "end_turn" => {
                    self.stats.completed = true;
                    return;
                }
                "refusal" => {
                    self.say(&format!(
                        "[refusal] {}",
                        resp.body
                            .get("stop_details")
                            .cloned()
                            .unwrap_or(Value::Null)
                    ));
                    return;
                }
                other => {
                    self.say(&format!("[notice] unexpected stop_reason: {other}"));
                    return;
                }
            }
        }
    }

    fn dispatch(&mut self, block: &Value, src: &mut dyn LineSource) -> Value {
        let id = block["id"].as_str().unwrap_or("").to_string();
        let input = block.get("input").cloned().unwrap_or(json!({}));
        match block["name"].as_str().unwrap_or("") {
            "bash_tool" => self.run_bash(&id, &input, src),
            "feedback_tool" => {
                let text = self.model_feedback(&input);
                self.rec.record(json!({
                    "type": "tool_exec", "turn": self.turn, "tool_use_id": id, "tool": "feedback_tool",
                    "input": input, "outcome": "ok", "stdout": text,
                }));
                tool_result(&id, &text, false)
            }
            other => tool_result(&id, &format!("unknown tool {other}"), true),
        }
    }

    fn confirm(&mut self, cmd: &str, src: &mut dyn LineSource) -> bool {
        if !self.cfg.confirm || self.always_allow || allowlisted(cmd, &self.allow_prefixes) {
            return true;
        }
        self.say(&format!("[confirm] run: {cmd}"));
        match src.read_line("[y]es / [n]o / [a]lways this session: ") {
            ReadResult::Line(l) => match l.trim().to_lowercase().as_str() {
                "y" | "yes" => true,
                "a" | "always" => {
                    self.always_allow = true;
                    true
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn run_bash(&mut self, id: &str, input: &Value, src: &mut dyn LineSource) -> Value {
        let started_ts = now_rfc3339();
        let cmd = input["command"].as_str().unwrap_or("").to_string();
        if !cmd.is_empty() {
            self.say(&format!("[bash] $ {}", first_line(&cmd)));
        }
        let res = if !cmd.is_empty()
            && !input["restart"].as_bool().unwrap_or(false)
            && !self.confirm(&cmd, src)
        {
            let mut r = BashResult::harness(
                &cmd,
                Outcome::Denied,
                "User denied this command. Do not retry it unchanged.",
                self.bash.cwd(),
            );
            r.exit_code = None;
            r
        } else {
            self.bash.run_input(input)
        };
        let text = res.text();
        self.say(&format!(
            "[bash] {} exit {} ({} ms)",
            res.outcome.as_str(),
            res.exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "-".into()),
            res.duration_ms
        ));
        let seq = self.rec.record(json!({
            "type": "tool_exec", "turn": self.turn, "tool_use_id": id, "tool": "bash_tool", "input": input,
            "outcome": res.outcome.as_str(), "exit_code": res.exit_code, "cwd": res.cwd,
            "started_ts": started_ts, "duration_ms": res.duration_ms, "stdout": res.stdout,
            "stderr": res.stderr, "stdout_bytes": res.stdout_bytes, "stderr_bytes": res.stderr_bytes,
        }));
        self.after_bash(id, seq, &res);
        tool_result(id, &text, res.is_error())
    }

    /// Record, fingerprint, update streak and struggle state; fire backstops.
    fn after_bash(&mut self, tool_use_id: &str, seq: i64, res: &BashResult) {
        let outcome = res.outcome.as_str();
        let is_error = res.is_error();
        let home = std::env::var("HOME").ok();
        let head = fingerprint::command_head(&res.command);
        let class = CallClass::of(outcome, res.exit_code);
        let step = self.streak.on_call(class);
        let fp = if is_error && outcome != "denied" {
            let ec = fingerprint::error_class(outcome, res.exit_code, &res.stderr, home.as_deref());
            let id = fingerprint::fingerprint_id(&ec, &head);
            Some(FingerprintRow {
                fingerprint_id: id,
                error_class: ec,
                command_head: head.clone(),
                example_command: Some(res.command.clone()),
                example_stderr: Some(tail(&res.stderr, 1024)),
                first_seen: now_rfc3339(),
                status: "open".into(),
                note: None,
            })
        } else {
            None
        };
        let row = BashCallRow {
            bash_call_id: 0,
            session_id: self.rec.session_id.clone(),
            turn_index: self.turn,
            seq: Some(seq),
            tool_use_id: Some(tool_use_id.to_string()),
            command_head: head,
            command: is_error.then(|| res.command.clone()),
            outcome: outcome.into(),
            exit_code: res.exit_code.map(|c| c as i64),
            is_error,
            duration_ms: res.duration_ms as i64,
            cwd: res.cwd.clone(),
            stdout_bytes: res.stdout_bytes as i64,
            stderr_bytes: res.stderr_bytes as i64,
            stderr_tail: is_error.then(|| tail(&res.stderr, 1024)),
            fingerprint_id: fp.as_ref().map(|f| f.fingerprint_id.clone()),
            streak_id: step.streak_id.map(|s| s as i64),
            ts: now_rfc3339(),
        };
        let fp_id = row.fingerprint_id.clone();
        let call_id = self
            .rec
            .bash_call(row, fp)
            .unwrap_or_else(|| -(self.all_calls.len() as i64) - 1);
        self.stats.n_bash += 1;
        if is_error {
            self.stats.n_errors += 1;
        }
        if let Some(f) = &fp_id {
            self.stats.fingerprints.push(f.clone());
        }
        self.stats
            .commands
            .push((res.command.clone(), res.exit_code, outcome.to_string()));
        if self.mode == Mode::Replay && is_error && sandbox_limited(&res.stderr) {
            self.stats.sandbox_limited = true;
        }
        self.call_info.insert(
            call_id,
            CallInfo {
                tool_use_id: tool_use_id.to_string(),
                command: res.command.clone(),
                outcome: outcome.into(),
                exit_code: res.exit_code,
                is_error,
                timed_out: res.outcome == Outcome::Timeout,
                duration_ms: res.duration_ms,
                stdout: res.stdout.clone(),
                stderr: res.stderr.clone(),
                fingerprint: fp_id,
                streak: step.streak_id,
            },
        );
        self.calls_by_tool_use
            .insert(tool_use_id.to_string(), call_id);
        self.all_calls.push(call_id);
        if let Some(t) = self.turn_info.as_mut() {
            t.calls.push(call_id);
        }
        match class {
            CallClass::Ok => self.streak_calls.clear(),
            CallClass::Accumulating | CallClass::Immediate => self.streak_calls.push(call_id),
            CallClass::Denied => {}
        }
        if step.fire {
            self.stats.backstop_fires += 1;
            if let Some(s) = step.streak_id {
                self.reported_streaks.insert(s);
            }
            if self.mode == Mode::Chat {
                let mut t = Trigger::new("harness_backstop");
                t.failing = self.streak_calls.clone();
                let (fid, ctx) = self.capture(t);
                self.streak.set_reported_by(&fid);
                if let Some(sid) = step.streak_id {
                    self.streak_reports
                        .entry(sid)
                        .or_insert_with(|| fid.clone());
                }
                self.say(&format!("[feedback] backstop recorded {fid}"));
                self.spawn_diagnosis(ctx);
            }
        }
        // struggle detectors
        let obs = CallObs {
            command: res.command.clone(),
            is_error,
            exit_code: res.exit_code,
            output_hash: output_hash(&res.stdout, &res.stderr),
            streak_id: step.streak_id,
        };
        let reported = self.reported_streaks.clone();
        let fired = self.struggle.on_call(obs, |s| reported.contains(&s));
        for kind in fired {
            self.stats.struggles.push(kind.as_str().into());
            if self.mode == Mode::Chat {
                let mut t = Trigger::new("harness_struggle");
                t.struggle_kind = Some(kind.as_str());
                let turn_calls = self
                    .turn_info
                    .as_ref()
                    .map(|t| t.calls.clone())
                    .unwrap_or_default();
                t.failing = turn_calls
                    .iter()
                    .filter(|c| self.call_info.get(c).map(|i| i.is_error).unwrap_or(false))
                    .copied()
                    .collect();
                if t.failing.is_empty() {
                    t.preceding = Some(turn_calls);
                }
                let (fid, ctx) = self.capture(t);
                self.say(&format!(
                    "[feedback] struggle ({}) recorded {fid}",
                    kind.as_str()
                ));
                self.spawn_diagnosis(ctx);
            }
        }
    }

    /// The model called feedback_tool.
    fn model_feedback(&mut self, input: &Value) -> String {
        let inp = FeedbackInput::parse(input);
        if self.mode == Mode::Replay {
            self.replay_seq += 1;
            return format!(
                "Feedback recorded (id fb_replay_{}). Continue with the user's task.",
                self.replay_seq
            );
        }
        let line = self
            .turn_info
            .as_ref()
            .map(|t| t.user_prompt.clone())
            .unwrap_or_default();
        let frustrated = is_frustration_call(
            &inp,
            self.pending_frustration.is_some(),
            Frustration::is_correction(&line),
        );
        let mut failing = vec![];
        let mut unresolved = 0;
        for id in &inp.failed_tool_use_ids {
            match self.calls_by_tool_use.get(id) {
                Some(c) => failing.push(*c),
                None => unresolved += 1,
            }
        }
        if frustrated {
            let mut t = Trigger::new("user_frustration");
            t.frustration_source = Some("model");
            t.quote = Some(line.clone());
            t.input = Some(inp);
            t.unresolved = unresolved;
            t.failing = failing;
            let (fid, ctx) = self.capture(t);
            self.streak.user_report(&fid);
            if let Some(s) = self.streak.current_streak_id() {
                self.reported_streaks.insert(s);
                self.streak_reports.entry(s).or_insert_with(|| fid.clone());
            }
            self.pending_frustration = None;
            self.pending_interview = Some((fid.clone(), ctx));
            return format!(
                "Feedback recorded (id {fid}). A short interview will run after this turn."
            );
        }
        // bash self-report: one automatic row per streak. The model may report
        // after a later success reset the live streak, and it often cannot
        // cite ids at all, so name the failures first (the live streak, else
        // the latest failed calls) and dedupe on their streak ids.
        if failing.is_empty() {
            failing = if !self.streak_calls.is_empty() {
                self.streak_calls.clone()
            } else {
                let failed: Vec<i64> = self
                    .all_calls
                    .iter()
                    .filter(|c| self.call_info.get(c).map(|i| i.is_error).unwrap_or(false))
                    .copied()
                    .collect();
                failed[failed.len().saturating_sub(3)..].to_vec()
            };
        }
        let fid_new = crate::util::new_id("fb");
        if let Some(existing) = failing
            .iter()
            .filter_map(|c| self.call_info.get(c).and_then(|i| i.streak))
            .find_map(|sid| self.streak_reports.get(&sid).cloned())
        {
            return format!("already recorded for this streak (id {existing})");
        }
        if let Err(existing) = self.streak.model_report(&fid_new) {
            return format!("already recorded for this streak (id {existing})");
        }
        if let Some(sid) = self.streak.current_streak_id() {
            self.streak_reports.insert(sid, fid_new.clone());
        }
        for sid in failing
            .iter()
            .filter_map(|c| self.call_info.get(c).and_then(|i| i.streak))
        {
            self.streak_reports
                .entry(sid)
                .or_insert_with(|| fid_new.clone());
        }
        if let Some(s) = self.streak.current_streak_id() {
            self.reported_streaks.insert(s);
        }
        let mut t = Trigger::new("model");
        t.input = Some(inp);
        t.failing = failing;
        t.unresolved = unresolved;
        let (fid, ctx) = self.capture_with_id(fid_new, t);
        self.spawn_diagnosis(ctx);
        format!("Feedback recorded (id {fid}). Continue with the user's task.")
    }

    fn capture(&mut self, t: Trigger) -> (String, FeedbackContext) {
        self.capture_with_id(crate::util::new_id("fb"), t)
    }

    /// Capture: insert the event row (pending) and build the immutable
    /// context for the subagent.
    fn capture_with_id(&mut self, fid: String, t: Trigger) -> (String, FeedbackContext) {
        let ti = self.turn_info.clone().unwrap_or_default();
        let mut failing = t.failing.clone();
        if failing.len() > 5 {
            failing = failing[failing.len() - 5..].to_vec();
        }
        let preceding: Vec<i64> = match &t.preceding {
            Some(p) => p[p.len().saturating_sub(5)..].to_vec(),
            None => {
                let first = failing.first().copied();
                let pos = first
                    .and_then(|f| self.all_calls.iter().position(|c| *c == f))
                    .unwrap_or(self.all_calls.len());
                self.all_calls[pos.saturating_sub(5)..pos].to_vec()
            }
        };
        let live = self.bash.live_env();
        let primary = failing
            .last()
            .and_then(|c| self.call_info.get(c))
            .and_then(|i| i.fingerprint.clone());
        let (summary, fixes, cause) = match &t.input {
            Some(i) => (
                Some(i.summary.clone()),
                Some(i.attempted_fixes.clone()),
                Some(i.suspected_cause.clone()),
            ),
            None => (None, None, None),
        };
        let fe_seq = self.rec.record(json!({
            "type": "feedback_event", "feedback_id": fid, "trigger": t.trigger,
            "seq_start": ti.seq_start, "turn_start": ti.turn, "turn_end": self.turn,
        }));
        let ev = EventRow {
            feedback_id: fid.clone(),
            ts: now_rfc3339(),
            session_id: self.rec.session_id.clone(),
            turn_start: ti.turn,
            turn_end: self.turn,
            seq_start: ti.seq_start,
            seq_end: fe_seq,
            trigger: t.trigger.into(),
            frustration_source: t.frustration_source.map(str::to_string),
            struggle_kind: t.struggle_kind.map(str::to_string),
            user_prompt: ti.user_prompt.clone(),
            frustration_quote: t.quote.clone(),
            agent_summary: summary.clone(),
            agent_attempted_fixes: fixes.clone(),
            agent_suspected_cause: cause.clone(),
            primary_fingerprint: primary,
            live_env_json: live.to_string(),
            diagnosis_status: "pending".into(),
            unresolved_ids: t.unresolved,
            ..Default::default()
        };
        let ev = self.rec.insert_event(ev);
        self.snapshot_cwd(&fid);
        let failing_ok: Vec<i64> = failing.iter().copied().filter(|c| *c > 0).collect();
        let preceding_ok: Vec<i64> = preceding.iter().copied().filter(|c| *c > 0).collect();
        self.rec.link(&fid, &failing_ok, "failing");
        self.rec.link(&fid, &preceding_ok, "preceding");

        let red = |s: &str| self.rec.redactor.tilde(&self.rec.redactor.redact_str(s));
        let failing_json: Vec<Value> = failing
            .iter()
            .filter_map(|c| self.call_info.get(c))
            .map(|i| {
                json!({"tool_use_id": i.tool_use_id, "command": red(&i.command), "exit_code": i.exit_code,
                       "outcome": i.outcome, "timed_out": i.timed_out, "duration_ms": i.duration_ms,
                       "stdout_tail": red(&tail(&i.stdout, 2048)), "stderr_tail": red(&tail(&i.stderr, 2048))})
            })
            .collect();
        let preceding_json: Vec<Value> = preceding
            .iter()
            .filter_map(|c| self.call_info.get(c))
            .map(|i| json!({"command": red(&i.command), "exit_code": i.exit_code}))
            .collect();
        let agent_report = match (&t.input, t.trigger) {
            (Some(i), _) => format!(
                "summary: {}\nattempted_fixes: {}\nsuspected_cause: {}",
                i.summary, i.attempted_fixes, i.suspected_cause
            ),
            (None, "user_bad") => {
                "none (user ran /bad; their words are in frustration_quote)".into()
            }
            (None, _) => "none (harness backstop)".into(),
        };
        let mut trigger_label = t.trigger.to_string();
        if let Some(k) = t.struggle_kind {
            trigger_label = format!("{trigger_label} (kind={k})");
        }
        if let Some(s) = t.frustration_source {
            trigger_label = format!("{trigger_label} (source={s})");
        }
        let mut env = json!({"static": self.env_static, "live": live});
        self.rec.redactor.redact_json(&mut env);
        let env = serde_json::from_str(&self.rec.redactor.tilde(&env.to_string())).unwrap_or(env);
        let ctx = FeedbackContext {
            feedback_id: fid.clone(),
            trigger_label,
            user_prompt: ev.user_prompt.clone(),
            frustration_quote: ev.frustration_quote.clone().unwrap_or_default(),
            agent_report: self.rec.redactor.redact_str(&agent_report),
            failing: failing_json,
            preceding: preceding_json,
            environment: env,
            active_prompts: json!({
                "system": self.system,
                "bash_tool": self.tools[0]["description"],
                "feedback_tool": self.tools[1]["description"],
                "prompt_version": self.prompts.version(),
            }),
            interview: None,
        };
        (fid, ctx)
    }

    /// Copy the cwd's text files for later replay (chat sessions only).
    fn snapshot_cwd(&mut self, fid: &str) {
        if self.mode != Mode::Chat || !self.cfg.snapshot {
            return;
        }
        let dest = self.rec.data_dir.join("snapshots").join(fid);
        let cwd = std::path::PathBuf::from(self.bash.cwd());
        let rec = match crate::snapshot::capture(
            &cwd,
            &dest,
            &self.rec.redactor,
            &crate::snapshot::LIMITS,
        ) {
            Ok(r) => {
                json!({"files": r.files, "bytes": r.bytes, "skipped": r.skipped, "refused": r.refused})
            }
            Err(e) => json!({"error": e.to_string()}),
        };
        self.rec
            .record(json!({"type": "snapshot", "feedback_id": fid, "result": rec}));
    }

    fn spawn_diagnosis(&mut self, ctx: FeedbackContext) {
        let client = self.client.clone();
        let rec = self.rec.clone();
        let model = self.cfg.subagent_model.clone();
        let system = self.prompts.get("feedback_subagent.md").to_string();
        let deadline = Duration::from_secs(self.cfg.diagnosis_deadline_secs);
        let fid = ctx.feedback_id.clone();
        let job = move || run_diagnosis(client, rec, &model, &system, &ctx, deadline);
        if self.cfg.feedback_sync {
            job();
            return;
        }
        self.tasks.retain(|h| !h.is_finished());
        if self.tasks.len() >= self.cfg.max_pending_feedback {
            self.rec.finish_diagnosis(
                &fid,
                DiagnosisUpdate {
                    status: "aborted".into(),
                    ..Default::default()
                },
            );
            return;
        }
        self.tasks.push(std::thread::spawn(job));
    }

    /// User-originated: prefill, two questions, durable answers, then the
    /// async diagnosis.
    fn run_interview(&mut self, fid: &str, mut ctx: FeedbackContext, src: &mut dyn LineSource) {
        self.say(&format!("recording feedback (id {fid}), one moment…"));
        let system = self.prompts.get("feedback_prefill.md").to_string();
        let conv = format!("fb:{fid}:prefill");
        let user = subagent::build_user_message(&ctx, false);
        let req_seq = self.rec.record(json!({
            "type": "api_request", "conv": conv, "role": "prefill", "model": self.cfg.subagent_model,
            "max_tokens": 512, "attempt": 1, "new_messages": [{"role": "user", "content": user}],
        }));
        let prefill = match subagent::prefill(
            self.client.clone(),
            &self.cfg.subagent_model,
            &system,
            &ctx,
            Duration::from_secs(self.cfg.prefill_deadline_secs),
        ) {
            Ok(p) => {
                self.rec.record(json!({"type": "api_response", "conv": conv, "req_seq": req_seq, "content": [{"type": "text", "text": p}]}));
                p
            }
            Err(e) => {
                self.rec.record(
                    json!({"type": "api_response", "conv": conv, "req_seq": req_seq, "error": e}),
                );
                subagent::fallback_prefill(&ctx)
            }
        };
        let answers = interview::ask_questions(src, &mut self.out, &prefill);
        let row = self.rec.interview(InterviewRow {
            feedback_id: fid.to_string(),
            status: answers.status.clone(),
            problem_prefill: prefill,
            problem_user: answers.problem_user,
            desired_outcome: answers.desired_outcome,
            answered_at: now_rfc3339(),
        });
        self.say(&format!("Thanks. Feedback recorded (id {fid})."));
        self.fstate.interview_ran(self.turn as u32);
        ctx.interview = Some(row);
        self.spawn_diagnosis(ctx);
    }

    fn after_turn_interviews(&mut self, src: &mut dyn LineSource) {
        if let Some((fid, ctx)) = self.pending_interview.take() {
            self.pending_frustration = None;
            self.run_interview(&fid, ctx, src);
            return;
        }
        if let Some(quote) = self.pending_frustration.take() {
            let mut t = Trigger::new("user_frustration");
            t.frustration_source = Some("harness_heuristic");
            t.quote = Some(quote);
            let (failing, all) = self.turn_calls();
            t.failing = failing;
            t.preceding = Some(all);
            let (fid, ctx) = self.capture(t);
            self.streak.user_report(&fid);
            if let Some(s) = self.streak.current_streak_id() {
                self.reported_streaks.insert(s);
                self.streak_reports.entry(s).or_insert_with(|| fid.clone());
            }
            self.run_interview(&fid, ctx, src);
        }
    }

    fn turn_calls(&self) -> (Vec<i64>, Vec<i64>) {
        let all = self
            .turn_info
            .as_ref()
            .map(|t| t.calls.clone())
            .unwrap_or_default();
        let failing = all
            .iter()
            .filter(|c| self.call_info.get(c).map(|i| i.is_error).unwrap_or(false))
            .copied()
            .collect();
        (failing, all)
    }

    fn cmd_bad(&mut self, reason: &str, src: &mut dyn LineSource) {
        if self.mode != Mode::Chat {
            return;
        }
        if self.turn_info.is_none() {
            self.say("nothing to report yet");
            return;
        }
        let mut t = Trigger::new("user_bad");
        t.quote = Some(reason.to_string()).filter(|r| !r.is_empty());
        let (failing, all) = self.turn_calls();
        t.failing = failing;
        t.preceding = Some(all);
        let (fid, ctx) = self.capture(t);
        self.streak.user_report(&fid);
        if let Some(s) = self.streak.current_streak_id() {
            self.reported_streaks.insert(s);
            self.streak_reports.entry(s).or_insert_with(|| fid.clone());
        }
        self.run_interview(&fid, ctx, src);
    }

    /// Wait for pending diagnoses (bounded), then close the session.
    pub fn shutdown(&mut self, reason: &str) {
        let deadline = Instant::now() + Duration::from_secs(self.cfg.drain_secs);
        while self.tasks.iter().any(|h| !h.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let pending = self.tasks.iter().filter(|h| !h.is_finished()).count();
        if pending > 0 {
            self.say(&format!(
                "[feedback] {pending} diagnosis task(s) still running; marking aborted"
            ));
        }
        for h in std::mem::take(&mut self.tasks) {
            if h.is_finished() {
                let _ = h.join();
            }
        }
        let sid = self.rec.session_id.clone();
        self.rec.with_db(|db| db.abort_pending(&sid));
        self.rec.end_session(reason);
        self.rec.autoexport();
    }

    /// Wait for all diagnosis threads (tests).
    pub fn join_tasks(&mut self) {
        for h in std::mem::take(&mut self.tasks) {
            let _ = h.join();
        }
    }
}

/// Run one diagnosis and persist it (used on a thread or inline).
pub fn run_diagnosis(
    client: Arc<dyn MessagesClient>,
    rec: Arc<Recorder>,
    model: &str,
    system: &str,
    ctx: &FeedbackContext,
    deadline: Duration,
) {
    let conv = format!("fb:{}:diagnosis", ctx.feedback_id);
    let user = subagent::build_user_message(ctx, true);
    let req_seq = rec.record(json!({
        "type": "api_request", "conv": conv, "role": "diagnosis", "model": model, "max_tokens": 2048,
        "attempt": 1, "new_messages": [{"role": "user", "content": user}],
    }));
    let out = subagent::diagnose(client, model, system, ctx, deadline);
    rec.record(json!({
        "type": "api_response", "conv": conv, "req_seq": req_seq, "latency_ms": out.latency_ms,
        "status": out.status, "content": out.diagnosis, "error": out.error,
    }));
    rec.finish_diagnosis(
        &ctx.feedback_id,
        DiagnosisUpdate {
            status: out.status,
            json: out.diagnosis.map(|d| d.to_string()),
            input_tokens: out.input_tokens,
            output_tokens: out.output_tokens,
            latency_ms: out.latency_ms,
        },
    );
}

pub fn tool_result(id: &str, text: &str, is_error: bool) -> Value {
    let mut v = json!({"type": "tool_result", "tool_use_id": id, "content": text});
    if is_error {
        v["is_error"] = json!(true);
    }
    v
}

fn first_line(s: &str) -> String {
    let l = s.lines().next().unwrap_or("");
    if s.lines().count() > 1 {
        format!("{l} …")
    } else {
        l.to_string()
    }
}

pub fn sandbox_limited(stderr: &str) -> bool {
    let s = stderr.to_lowercase();
    [
        "read-only file system",
        "could not resolve host",
        "network is unreachable",
        "temporary failure in name resolution",
    ]
    .iter()
    .any(|p| s.contains(p))
}

fn load_allowlist(path: &std::path::Path) -> Vec<String> {
    #[derive(serde::Deserialize)]
    struct Allow {
        #[serde(default)]
        prefixes: Vec<String>,
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| toml::from_str::<Allow>(&t).ok())
        .map(|a| a.prefixes)
        .unwrap_or_default()
}

/// Auto-approve only plain commands (no metacharacters) matching a prefix.
pub fn allowlisted(cmd: &str, prefixes: &[String]) -> bool {
    const META: &[&str] = &[";", "&&", "||", "|", "&", ">", "<", "`", "$(", "\n"];
    if META.iter().any(|m| cmd.contains(m)) {
        return false;
    }
    let words: Vec<&str> = cmd.split_whitespace().collect();
    prefixes.iter().any(|p| {
        let pw: Vec<&str> = p.split_whitespace().collect();
        !pw.is_empty() && words.len() >= pw.len() && words[..pw.len()] == pw[..]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn allowlist_rules() {
        let p = vec!["git status".to_string(), "ls".to_string()];
        assert!(allowlisted("git status -s", &p));
        assert!(allowlisted("ls -la", &p));
        assert!(!allowlisted("ls; rm -rf x", &p));
        assert!(!allowlisted("git push", &p));
        assert!(!allowlisted("ls $(whoami)", &p));
    }
}
