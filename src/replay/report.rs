//! Replay/eval report rendering.

use super::ResultRow;
use std::collections::BTreeMap;
use std::fmt::Write;

pub const LIMITS: &str = "Limits: replay is a controlled approximation, not production performance. \
The environment is not reproduced (git archive of HEAD or an empty dir), the root is read-only and the \
network is off unless --net, only the failing turn is replayed, seeded history was written under the old \
prompt, k reps is a small sample, and the grader is a model judging a model. Treat deltas as evidence for \
a human decision.";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArmSummary {
    pub runs: usize,
    pub met: usize,
    pub partly: usize,
    pub not_met: usize,
    pub inconclusive: usize,
    pub recurred: usize,
    pub bash_calls: u64,
    pub errors: u64,
    pub struggles: usize,
    pub completed: usize,
    pub check_passed: usize,
    pub checked: usize,
    pub sandbox_limited: usize,
}

impl ArmSummary {
    pub fn errors_per_100(&self) -> f64 {
        if self.bash_calls == 0 {
            0.0
        } else {
            100.0 * self.errors as f64 / self.bash_calls as f64
        }
    }
}

pub fn summarise(rows: &[ResultRow], arm: &str) -> ArmSummary {
    let mut s = ArmSummary::default();
    for r in rows.iter().filter(|r| r.arm == arm) {
        s.runs += 1;
        match r.grader_verdict.as_deref() {
            Some("met") => s.met += 1,
            Some("partly") => s.partly += 1,
            Some("not_met") => s.not_met += 1,
            Some(_) => s.inconclusive += 1,
            None => {}
        }
        s.recurred += r.recurred as usize;
        s.bash_calls += r.n_bash_calls as u64;
        s.errors += r.n_bash_errors as u64;
        s.struggles += r.struggle_kind.is_some() as usize;
        s.completed += r.completed as usize;
        if let Some(p) = r.check_passed {
            s.checked += 1;
            s.check_passed += p as usize;
        }
        s.sandbox_limited += r.sandbox_limited as usize;
    }
    s
}

/// Cases where baseline reached `met` in a majority of reps and candidate did not.
pub fn regressions(rows: &[ResultRow]) -> Vec<String> {
    let mut by: BTreeMap<&str, (usize, usize, usize, usize)> = BTreeMap::new();
    for r in rows {
        let e = by.entry(r.case_ref.as_str()).or_default();
        let met = r.grader_verdict.as_deref() == Some("met") || r.check_passed == Some(true);
        match r.arm.as_str() {
            "baseline" => {
                e.0 += 1;
                e.1 += met as usize;
            }
            "candidate" => {
                e.2 += 1;
                e.3 += met as usize;
            }
            _ => {}
        }
    }
    by.into_iter()
        .filter(|(_, (bn, bm, cn, cm))| *bn > 0 && *bm * 2 > *bn && !(*cn > 0 && *cm * 2 > *cn))
        .map(|(k, _)| k.to_string())
        .collect()
}

pub fn render(
    run_id: &str,
    mode: &str,
    cand: &str,
    base: &str,
    rows: &[ResultRow],
    notes: &[String],
) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "# {mode} {run_id}\n\ncandidate prompt_version: {cand}\nbaseline: {base}\n\n> {LIMITS}\n"
    );
    let _ = writeln!(
        s,
        "| arm | runs | met | partly | not_met | inconclusive | recurred | errors/100 calls | struggles | completed | check pass | sandbox_limited |"
    );
    let _ = writeln!(s, "|---|---|---|---|---|---|---|---|---|---|---|---|");
    let mut sums = vec![];
    for arm in ["control", "candidate", "baseline"] {
        let a = summarise(rows, arm);
        if a.runs == 0 {
            continue;
        }
        let _ = writeln!(
            s,
            "| {arm} | {} | {} | {} | {} | {} | {} | {:.1} | {} | {} | {}/{} | {} |",
            a.runs,
            a.met,
            a.partly,
            a.not_met,
            a.inconclusive,
            a.recurred,
            a.errors_per_100(),
            a.struggles,
            a.completed,
            a.check_passed,
            a.checked,
            a.sandbox_limited
        );
        sums.push((arm, a));
    }
    let get = |n: &str| sums.iter().find(|(a, _)| *a == n).map(|(_, s)| s.clone());
    if let (Some(c), Some(b)) = (get("candidate"), get("baseline")) {
        let rate = |k: usize, n: usize| if n == 0 { 0.0 } else { k as f64 / n as f64 };
        let _ = writeln!(
            s,
            "\ndelta (candidate - baseline): met rate {:+.2}, recurred rate {:+.2}, errors/100 {:+.1}",
            rate(c.met, c.runs) - rate(b.met, b.runs),
            rate(c.recurred, c.runs) - rate(b.recurred, b.runs),
            c.errors_per_100() - b.errors_per_100()
        );
    }
    let reg = regressions(rows);
    let _ = writeln!(
        s,
        "\nregressions: {}",
        if reg.is_empty() {
            "none".into()
        } else {
            reg.join(", ")
        }
    );
    let _ = writeln!(s, "\n## Runs\n");
    for r in rows {
        let _ = writeln!(
            s,
            "- {} [{} rep {}] calls {} errors {} recurred {} completed {} verdict {} check {:?}{}{}",
            r.case_ref,
            r.arm,
            r.rep,
            r.n_bash_calls,
            r.n_bash_errors,
            r.recurred,
            r.completed,
            r.grader_verdict.as_deref().unwrap_or("-"),
            r.check_passed,
            if r.sandbox_limited {
                " (sandbox limited)"
            } else {
                ""
            },
            r.grader_rationale
                .as_deref()
                .map(|x| format!(" — {x}"))
                .unwrap_or_default()
        );
    }
    if !notes.is_empty() {
        let _ = writeln!(s, "\n## Notes\n");
        for n in notes {
            let _ = writeln!(s, "- {n}");
        }
    }
    s
}
