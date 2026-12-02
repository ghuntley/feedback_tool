//! Replay: re-run recorded failures against candidate and baseline prompts
//! in a bwrap sandbox, grade against the user's desired outcome.

pub mod case;
pub mod grade;
pub mod report;
pub mod sandbox;

use crate::agent::{Agent, AgentInit, Mode, RunStats};
use crate::api::MessagesClient;
use crate::config::Config;
use crate::prompts::Prompts;
use crate::record::Recorder;
use crate::record::db::Db;
use crate::redact::Redactor;
use crate::repl::ScriptedSource;
use crate::tools::bash::{BashConfig, BashSession, Launcher};
use rusqlite::params;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct ArmSpec<'a> {
    pub cfg: &'a Config,
    pub prompts: &'a Prompts,
    pub client: Arc<dyn MessagesClient>,
    pub history: Vec<Value>,
    pub prompt: &'a str,
    pub work: &'a Path,
    pub start_dir: PathBuf,
    pub net: bool,
    pub kind: &'a str,
    pub default_timeout_secs: Option<u64>,
    pub max_steps: Option<u32>,
    pub verbose: bool,
}

pub struct ArmResult {
    pub session_id: String,
    pub stats: RunStats,
}

/// One sandboxed single-turn agent run (no feedback writes, no interview).
pub fn run_arm(spec: ArmSpec) -> anyhow::Result<ArmResult> {
    let session_id = crate::util::new_id(spec.kind);
    let rec = Arc::new(Recorder::open(
        &spec.cfg.data_dir,
        &session_id,
        Redactor::from_env(),
        spec.cfg.transcripts,
        None,
    )?);
    let mut bc = BashConfig::new(spec.start_dir.clone(), sandbox::sandbox_env(spec.work));
    bc.launcher = Launcher::Bwrap {
        work: spec.work.to_path_buf(),
        net: spec.net,
    };
    if let Some(t) = spec.default_timeout_secs {
        bc.default_timeout_secs = t;
    }
    bc.max_timeout_secs = spec.cfg.bash_max_timeout_secs;
    let bash = BashSession::new(bc)?;
    let mut cfg = spec.cfg.clone();
    cfg.confirm = false;
    if let Some(m) = spec.max_steps {
        cfg.max_steps = m;
    }
    let out: Box<dyn Write + Send> = if spec.verbose {
        Box::new(std::io::stderr())
    } else {
        Box::new(std::io::sink())
    };
    let mut agent = Agent::new(AgentInit {
        cfg,
        prompts: spec.prompts.clone(),
        mode: Mode::Replay,
        kind: spec.kind.to_string(),
        client: spec.client,
        rec,
        bash,
        env_static: json!({"sandbox": "bwrap", "net": spec.net}),
        pitfalls: None,
        out,
    });
    agent.seed(spec.history);
    let mut src = ScriptedSource::new(&[]);
    agent.user_turn(spec.prompt, &mut src);
    agent.shutdown("replay_done");
    Ok(ArmResult {
        session_id,
        stats: agent.stats.clone(),
    })
}

/// Resolve `--prompt-version`: a recorded hash, or `working-tree`.
pub fn resolve_prompts(
    db: &Db,
    version: &str,
    prompts_dir: Option<&Path>,
) -> anyhow::Result<Prompts> {
    if version == "working-tree" {
        let dir = prompts_dir
            .map(Path::to_path_buf)
            .or_else(|| Some(PathBuf::from("prompts")).filter(|p| p.is_dir()));
        return Ok(Prompts::load(dir.as_deref())?);
    }
    match db.prompt_texts(version)? {
        Some(j) => Ok(Prompts::from_json(&j)?),
        None => anyhow::bail!("unknown prompt version {version} (not in prompt_versions)"),
    }
}

pub struct ReplayOpts {
    pub prompt_version: String,
    pub prompts_dir: Option<PathBuf>,
    pub baseline: Option<String>,
    pub reps: u32,
    pub selector: case::Selector,
    pub net: bool,
    pub history: bool,
    pub budget_tokens: Option<i64>,
    pub verbose: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ResultRow {
    pub case_ref: String,
    pub arm: String,
    pub rep: u32,
    pub session_id: Option<String>,
    pub fixture: String,
    pub n_bash_calls: u32,
    pub n_bash_errors: u32,
    pub recurred: bool,
    pub struggle_kind: Option<String>,
    pub completed: bool,
    pub check_passed: Option<bool>,
    pub grader_verdict: Option<String>,
    pub grader_rationale: Option<String>,
    pub sandbox_limited: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn insert_run(
    db: &Db,
    run_id: &str,
    mode: &str,
    cand: &str,
    base: &str,
    reps: u32,
    cfg: &Config,
    params_json: &Value,
) -> rusqlite::Result<()> {
    db.conn.execute(
        "INSERT INTO replay_runs (run_id, mode, ts, candidate_prompt_version, baseline_prompt_version, sandbox, reps, main_model, grader_model, params_json)
         VALUES (?1, ?2, ?3, ?4, ?5, 'bwrap', ?6, ?7, ?8, ?9)",
        params![run_id, mode, crate::util::now_rfc3339(), cand, base, reps, cfg.model, cfg.grader_model, params_json.to_string()],
    )?;
    Ok(())
}

pub fn insert_result(db: &Db, run_id: &str, r: &ResultRow) -> rusqlite::Result<()> {
    db.conn.execute(
        "INSERT INTO replay_results (run_id, case_ref, arm, rep, session_id, fixture, n_bash_calls, n_bash_errors, recurred, struggle_kind, completed, check_passed, grader_verdict, grader_rationale, sandbox_limited)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![run_id, r.case_ref, r.arm, r.rep, r.session_id, r.fixture, r.n_bash_calls, r.n_bash_errors, r.recurred, r.struggle_kind, r.completed, r.check_passed, r.grader_verdict, r.grader_rationale, r.sandbox_limited],
    )?;
    Ok(())
}

pub fn set_report_path(db: &Db, run_id: &str, path: &Path) -> rusqlite::Result<()> {
    db.conn.execute(
        "UPDATE replay_runs SET report_path = ?2 WHERE run_id = ?1",
        params![run_id, path.display().to_string()],
    )?;
    Ok(())
}

/// Run a replay. Returns (run_id, report text).
pub fn run_replay(
    cfg: &Config,
    client: Arc<dyn MessagesClient>,
    opts: &ReplayOpts,
) -> anyhow::Result<(String, String)> {
    crate::tools::bash::bwrap_available()
        .map_err(|e| anyhow::anyhow!("replay refuses to run unsandboxed: {e}"))?;
    let db = Db::open(&cfg.data_dir.join("feedback.db"))?;
    let candidate = resolve_prompts(&db, &opts.prompt_version, opts.prompts_dir.as_deref())?;
    let (cases, skipped) = case::build_cases(&db, &opts.selector, opts.history)?;
    let run_id = crate::util::new_id("run");
    let baseline_label = opts.baseline.clone().unwrap_or_else(|| "recorded".into());
    insert_run(
        &db,
        &run_id,
        "replay",
        &candidate.version(),
        &baseline_label,
        opts.reps,
        cfg,
        &json!({"cases": cases.len(), "net": opts.net, "history": opts.history, "selector": format!("{:?}", opts.selector)}),
    )?;
    let grader_system = candidate.get("grader.md").to_string();
    let mut rows: Vec<ResultRow> = vec![];
    let mut notes: Vec<String> = skipped;
    let mut spent: i64 = 0;
    'cases: for c in &cases {
        // control: grade the original recorded failing turn
        if let Some(d) = &c.desired_outcome {
            match grade::grade(
                client.clone(),
                &cfg.grader_model,
                &grader_system,
                &grade::GradeInput {
                    user_prompt: &c.user_prompt,
                    problem: &c.problem,
                    desired_outcome: d,
                    digest: &c.original_digest,
                    sandbox_limited: false,
                },
            ) {
                Ok(v) => {
                    let row = ResultRow {
                        case_ref: c.feedback_id.clone(),
                        arm: "control".into(),
                        grader_verdict: Some(v.verdict.clone()),
                        grader_rationale: Some(v.rationale.clone()),
                        fixture: "recorded".into(),
                        ..Default::default()
                    };
                    insert_result(&db, &run_id, &row)?;
                    rows.push(row);
                    if v.verdict == "met" {
                        notes.push(format!(
                            "{}: control graded the original failure as met; case dropped",
                            c.feedback_id
                        ));
                        continue 'cases;
                    }
                }
                Err(e) => notes.push(format!("{}: control grading failed: {e}", c.feedback_id)),
            }
        }
        let baseline_version = opts
            .baseline
            .clone()
            .unwrap_or_else(|| c.recorded_version.clone());
        let baseline = match resolve_prompts(&db, &baseline_version, None) {
            Ok(p) => p,
            Err(e) => {
                notes.push(format!(
                    "{}: baseline unavailable ({e}); candidate only",
                    c.feedback_id
                ));
                candidate.clone()
            }
        };
        let arms: Vec<(&str, &Prompts)> = if baseline.version() == candidate.version() {
            notes.push(format!(
                "{}: baseline equals candidate ({}); one arm",
                c.feedback_id,
                candidate.version()
            ));
            vec![("candidate", &candidate)]
        } else {
            vec![("candidate", &candidate), ("baseline", &baseline)]
        };
        for (arm, prompts) in arms {
            for rep in 0..opts.reps {
                if let Some(b) = opts.budget_tokens
                    && spent >= b
                {
                    notes.push(format!("token budget {b} spent; stopping"));
                    break 'cases;
                }
                let work = sandbox::new_workdir()?;
                let (fixture, start) = sandbox::fixture(
                    work.path(),
                    &c.cwd,
                    &cfg.data_dir.join("snapshots").join(&c.feedback_id),
                );
                let res = run_arm(ArmSpec {
                    cfg,
                    prompts,
                    client: client.clone(),
                    history: c.history.clone(),
                    prompt: &c.user_prompt,
                    work: work.path(),
                    start_dir: start,
                    net: opts.net,
                    kind: "replay",
                    default_timeout_secs: None,
                    max_steps: None,
                    verbose: opts.verbose,
                })?;
                spent += res.stats.input_tokens + res.stats.output_tokens;
                let verdict = c.desired_outcome.as_ref().map(|d| {
                    grade::grade(
                        client.clone(),
                        &cfg.grader_model,
                        &grader_system,
                        &grade::GradeInput {
                            user_prompt: &c.user_prompt,
                            problem: &c.problem,
                            desired_outcome: d,
                            digest: &grade::digest_stats(&res.stats),
                            sandbox_limited: res.stats.sandbox_limited,
                        },
                    )
                });
                let recurred = res
                    .stats
                    .fingerprints
                    .iter()
                    .any(|f| c.fingerprints.contains(f));
                let row = ResultRow {
                    case_ref: c.feedback_id.clone(),
                    arm: arm.into(),
                    rep,
                    session_id: Some(res.session_id.clone()),
                    fixture,
                    n_bash_calls: res.stats.n_bash,
                    n_bash_errors: res.stats.n_errors,
                    recurred,
                    struggle_kind: res.stats.struggles.first().cloned(),
                    completed: res.stats.completed,
                    check_passed: None,
                    grader_verdict: verdict.as_ref().map(|v| match v {
                        Ok(v) => v.verdict.clone(),
                        Err(_) => "inconclusive".into(),
                    }),
                    grader_rationale: verdict.as_ref().map(|v| match v {
                        Ok(v) => v.rationale.clone(),
                        Err(e) => format!("grader error: {e}"),
                    }),
                    sandbox_limited: res.stats.sandbox_limited,
                };
                insert_result(&db, &run_id, &row)?;
                rows.push(row);
            }
        }
    }
    let text = report::render(
        &run_id,
        "replay",
        &candidate.version(),
        &baseline_label,
        &rows,
        &notes,
    );
    let path = cfg.data_dir.join("replays").join(format!("{run_id}.md"));
    crate::record::ensure_private_dir(path.parent().unwrap())?;
    crate::export::write_atomic(&path, text.as_bytes())?;
    set_report_path(&db, &run_id, &path)?;
    Ok((run_id, text))
}

/// `replay show RUN_ID [--case ID]`.
pub fn show(cfg: &Config, run_id: &str, case_ref: Option<&str>) -> anyhow::Result<String> {
    let db = Db::open(&cfg.data_dir.join("feedback.db"))?;
    let mut st = db.conn.prepare(
        "SELECT case_ref, arm, rep, session_id, n_bash_calls, n_bash_errors, recurred, completed, check_passed, grader_verdict, grader_rationale, sandbox_limited
         FROM replay_results WHERE run_id = ?1 AND (?2 IS NULL OR case_ref = ?2) ORDER BY result_id",
    )?;
    let rows: Vec<(String, String, i64, Option<String>, Value)> = st
        .query_map(params![run_id, case_ref], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                json!({"bash_calls": r.get::<_, Option<i64>>(4)?, "errors": r.get::<_, Option<i64>>(5)?,
                       "recurred": r.get::<_, Option<bool>>(6)?, "completed": r.get::<_, Option<bool>>(7)?,
                       "check_passed": r.get::<_, Option<bool>>(8)?, "verdict": r.get::<_, Option<String>>(9)?,
                       "rationale": r.get::<_, Option<String>>(10)?, "sandbox_limited": r.get::<_, Option<bool>>(11)?}),
            ))
        })?
        .collect::<Result<_, _>>()?;
    let mut out = String::new();
    for (case_ref, arm, rep, sid, info) in rows {
        out.push_str(&format!("== {case_ref} [{arm} rep {rep}] {info}\n"));
        if let Some(sid) = sid
            && let Some(s) = db.get_session(&sid)?
            && let Some(p) = s.transcript_path
            && let Ok(view) = crate::record::transcript::TranscriptView::load(Path::new(&p))
        {
            out.push_str(&grade::digest_transcript(&view, 1));
        }
    }
    Ok(out)
}

/// `replay --export-case FEEDBACK_ID`: draft an eval task directory.
pub fn export_case(cfg: &Config, fid: &str, out_dir: &Path) -> anyhow::Result<PathBuf> {
    let db = Db::open(&cfg.data_dir.join("feedback.db"))?;
    let e = db
        .get_event(fid)?
        .ok_or_else(|| anyhow::anyhow!("no event {fid}"))?;
    let iv = db.get_interview(fid)?;
    let name = format!("incident_{}", &fid[fid.len().saturating_sub(8)..]);
    let dir = out_dir.join(&name);
    std::fs::create_dir_all(&dir)?;
    let toml_text = format!(
        "# Draft promoted from {fid}. A human must write setup.sh, check.sh and solution.sh.\n# desired outcome: {}\n# problem: {}\nprompt = {}\nmax_steps = 15\ntimeout_secs = 60\ntags = [\"incident\"]\nnet = false\nflaky = false\n",
        iv.as_ref()
            .and_then(|i| i.desired_outcome.clone())
            .unwrap_or_default()
            .replace('\n', " "),
        iv.as_ref()
            .and_then(|i| i.problem_user.clone())
            .unwrap_or_default()
            .replace('\n', " "),
        toml::Value::String(e.user_prompt.clone())
    );
    std::fs::write(dir.join("task.toml"), toml_text)?;
    for (f, body) in [
        (
            "setup.sh",
            "#!/usr/bin/env bash\nset -euo pipefail\n# TODO: build the fixture in $WORK\nexit 1\n",
        ),
        (
            "check.sh",
            "#!/usr/bin/env bash\nset -euo pipefail\n# TODO: exit 0 when the task is done\nexit 1\n",
        ),
        (
            "solution.sh",
            "#!/usr/bin/env bash\nset -euo pipefail\n# TODO: reference solution\nexit 1\n",
        ),
    ] {
        std::fs::write(dir.join(f), body)?;
    }
    Ok(dir)
}
