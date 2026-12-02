//! Eval suite: scripted bash tasks, offline validation, live runs with a
//! regression gate against `evals/baseline.json`.

use crate::api::MessagesClient;
use crate::config::Config;
use crate::prompts::Prompts;
use crate::record::db::Db;
use crate::replay::{self, ArmSpec, ResultRow, sandbox};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct TaskToml {
    pub prompt: String,
    #[serde(default = "default_steps")]
    pub max_steps: u32,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub net: bool,
    #[serde(default)]
    pub flaky: bool,
}

fn default_steps() -> u32 {
    15
}
fn default_timeout() -> u64 {
    120
}

#[derive(Debug, Clone)]
pub struct Task {
    pub name: String,
    pub dir: PathBuf,
    pub spec: TaskToml,
}

pub fn load_tasks(root: &Path) -> anyhow::Result<Vec<Task>> {
    let mut tasks = vec![];
    let root = &std::fs::canonicalize(root)?;
    let mut entries: Vec<_> = std::fs::read_dir(root)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let dir = e.path();
        if !dir.join("task.toml").exists() {
            continue;
        }
        let spec: TaskToml = toml::from_str(&std::fs::read_to_string(dir.join("task.toml"))?)
            .map_err(|err| anyhow::anyhow!("{}: {err}", dir.display()))?;
        for f in ["setup.sh", "check.sh", "solution.sh"] {
            anyhow::ensure!(dir.join(f).exists(), "{}: missing {f}", dir.display());
        }
        tasks.push(Task {
            name: e.file_name().to_string_lossy().into_owned(),
            dir,
            spec,
        });
    }
    Ok(tasks)
}

#[derive(Debug, Clone)]
pub struct Validation {
    pub task: String,
    pub ok: bool,
    pub detail: String,
}

/// setup.sh, then solution.sh, then check.sh, all in the sandbox. Also
/// checks that check.sh fails before the solution (the task is not trivial).
pub fn validate_task(t: &Task) -> anyhow::Result<Validation> {
    let work = sandbox::new_workdir()?;
    let w = work.path();
    let (ok, out) = sandbox::run_script(w, &t.dir.join("setup.sh"), t.spec.net)?;
    if !ok {
        return Ok(Validation {
            task: t.name.clone(),
            ok: false,
            detail: format!("setup.sh failed: {out}"),
        });
    }
    let (pre, _) = sandbox::run_script(w, &t.dir.join("check.sh"), t.spec.net)?;
    if pre {
        return Ok(Validation {
            task: t.name.clone(),
            ok: false,
            detail: "check.sh passes before the solution ran".into(),
        });
    }
    let (ok, out) = sandbox::run_script(w, &t.dir.join("solution.sh"), t.spec.net)?;
    if !ok {
        return Ok(Validation {
            task: t.name.clone(),
            ok: false,
            detail: format!("solution.sh failed: {out}"),
        });
    }
    let (ok, out) = sandbox::run_script(w, &t.dir.join("check.sh"), t.spec.net)?;
    Ok(Validation {
        task: t.name.clone(),
        ok,
        detail: if ok {
            "ok".into()
        } else {
            format!("check.sh failed after solution: {out}")
        },
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Baseline {
    pub prompt_version: String,
    pub tasks: BTreeMap<String, BaselineTask>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BaselineTask {
    pub passed: u32,
    pub total: u32,
}

/// Pass rate over non-flaky tasks.
pub fn pass_rate(results: &BTreeMap<String, BaselineTask>, flaky: &[String]) -> f64 {
    let (p, t) = results
        .iter()
        .filter(|(k, _)| !flaky.contains(k))
        .fold((0u32, 0u32), |(p, t), (_, v)| (p + v.passed, t + v.total));
    if t == 0 { 0.0 } else { p as f64 / t as f64 }
}

/// Gate: candidate rate >= baseline rate - 1/N (N = non-flaky tasks).
pub fn gate(candidate: f64, baseline: f64, n_tasks: usize) -> bool {
    let tol = if n_tasks == 0 {
        0.0
    } else {
        1.0 / n_tasks as f64
    };
    candidate + 1e-9 >= baseline - tol
}

pub struct EvalOpts {
    pub tasks_dir: PathBuf,
    pub prompt_version: String,
    pub prompts_dir: Option<PathBuf>,
    pub tag: Option<String>,
    pub reps: u32,
    pub budget_tokens: Option<i64>,
    pub baseline_path: PathBuf,
    pub write_baseline: bool,
    pub verbose: bool,
}

/// Live eval. Returns (report, gate passed).
pub fn run_eval(
    cfg: &Config,
    client: Arc<dyn MessagesClient>,
    opts: &EvalOpts,
) -> anyhow::Result<(String, bool)> {
    crate::tools::bash::bwrap_available()
        .map_err(|e| anyhow::anyhow!("eval refuses to run unsandboxed: {e}"))?;
    let db = Db::open(&cfg.data_dir.join("feedback.db"))?;
    let prompts: Prompts =
        replay::resolve_prompts(&db, &opts.prompt_version, opts.prompts_dir.as_deref())?;
    let tasks: Vec<Task> = load_tasks(&opts.tasks_dir)?
        .into_iter()
        .filter(|t| {
            opts.tag
                .as_ref()
                .map(|g| t.spec.tags.contains(g))
                .unwrap_or(true)
        })
        .collect();
    let run_id = crate::util::new_id("eval");
    replay::insert_run(
        &db,
        &run_id,
        "eval",
        &prompts.version(),
        "baseline.json",
        opts.reps,
        cfg,
        &serde_json::json!({"tasks": tasks.len(), "tag": opts.tag}),
    )?;
    let mut rows = vec![];
    let mut results: BTreeMap<String, BaselineTask> = BTreeMap::new();
    let mut spent = 0i64;
    let mut notes = vec![];
    'outer: for t in &tasks {
        for rep in 0..opts.reps {
            if let Some(b) = opts.budget_tokens
                && spent >= b
            {
                notes.push(format!("token budget {b} spent; stopping"));
                break 'outer;
            }
            let work = sandbox::new_workdir()?;
            let w = work.path();
            let (ok, out) = sandbox::run_script(w, &t.dir.join("setup.sh"), t.spec.net)?;
            anyhow::ensure!(ok, "{}: setup.sh failed: {out}", t.name);
            let res = replay::run_arm(ArmSpec {
                cfg,
                prompts: &prompts,
                client: client.clone(),
                history: vec![],
                prompt: &t.spec.prompt,
                work: w,
                start_dir: w.to_path_buf(),
                net: t.spec.net,
                kind: "eval",
                default_timeout_secs: Some(t.spec.timeout_secs),
                max_steps: Some(t.spec.max_steps),
                verbose: opts.verbose,
            })?;
            spent += res.stats.input_tokens + res.stats.output_tokens;
            let (passed, _) = sandbox::run_script(w, &t.dir.join("check.sh"), t.spec.net)?;
            let e = results.entry(t.name.clone()).or_default();
            e.total += 1;
            e.passed += passed as u32;
            let row = ResultRow {
                case_ref: t.name.clone(),
                arm: "candidate".into(),
                rep,
                session_id: Some(res.session_id),
                fixture: "task".into(),
                n_bash_calls: res.stats.n_bash,
                n_bash_errors: res.stats.n_errors,
                recurred: false,
                struggle_kind: res.stats.struggles.first().cloned(),
                completed: res.stats.completed,
                check_passed: Some(passed),
                grader_verdict: None,
                grader_rationale: None,
                sandbox_limited: res.stats.sandbox_limited,
            };
            replay::insert_result(&db, &run_id, &row)?;
            rows.push(row);
        }
    }
    let flaky: Vec<String> = tasks
        .iter()
        .filter(|t| t.spec.flaky)
        .map(|t| t.name.clone())
        .collect();
    let rate = pass_rate(&results, &flaky);
    let baseline: Option<Baseline> = std::fs::read_to_string(&opts.baseline_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());
    let n = tasks.len() - flaky.len();
    let (gate_ok, gate_text) = match &baseline {
        Some(b) if !b.tasks.is_empty() => {
            let br = pass_rate(&b.tasks, &flaky);
            let ok = gate(rate, br, n);
            (
                ok,
                format!(
                    "gate: candidate {rate:.2} vs baseline {br:.2} (tolerance 1/{n}): {}",
                    if ok { "PASS" } else { "FAIL" }
                ),
            )
        }
        _ => (
            true,
            format!("gate: no baseline recorded; candidate pass rate {rate:.2}"),
        ),
    };
    let mut text = replay::report::render(
        &run_id,
        "eval",
        &prompts.version(),
        "evals/baseline.json",
        &rows,
        &notes,
    );
    text.push_str(&format!("\n{gate_text}\n"));
    for (k, v) in &results {
        text.push_str(&format!(
            "- {k}: {}/{}{}\n",
            v.passed,
            v.total,
            if flaky.contains(k) {
                " (flaky, excluded)"
            } else {
                ""
            }
        ));
    }
    if opts.write_baseline {
        let b = Baseline {
            prompt_version: prompts.version(),
            tasks: results.clone(),
        };
        std::fs::write(
            &opts.baseline_path,
            serde_json::to_string_pretty(&b)? + "\n",
        )?;
        text.push_str(&format!(
            "baseline written to {}\n",
            opts.baseline_path.display()
        ));
    }
    let path = cfg.data_dir.join("replays").join(format!("{run_id}.md"));
    crate::record::ensure_private_dir(path.parent().unwrap())?;
    crate::export::write_atomic(&path, text.as_bytes())?;
    replay::set_report_path(&db, &run_id, &path)?;
    Ok((text, gate_ok))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gate_tolerance() {
        assert!(gate(0.75, 0.8, 12));
        assert!(!gate(0.5, 0.8, 12));
        assert!(gate(1.0, 1.0, 0));
    }
    #[test]
    fn pass_rate_excludes_flaky() {
        let mut m = BTreeMap::new();
        m.insert(
            "a".to_string(),
            BaselineTask {
                passed: 3,
                total: 3,
            },
        );
        m.insert(
            "b".to_string(),
            BaselineTask {
                passed: 0,
                total: 3,
            },
        );
        assert_eq!(pass_rate(&m, &[]), 0.5);
        assert_eq!(pass_rate(&m, &["b".to_string()]), 1.0);
    }
}
