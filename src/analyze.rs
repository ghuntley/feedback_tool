//! `analyze` (fingerprint and diagnosis grouping, weighted sampling,
//! analyst proposals) and `fingerprints`.

use crate::api::MessagesClient;
use crate::export::unguard;
use crate::prompts::Prompts;
use crate::record::db::Db;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq)]
pub struct FingerprintStat {
    pub fingerprint_id: String,
    pub error_class: String,
    pub command_head: String,
    pub status: String,
    pub count: i64,
    pub sessions: i64,
    pub events: i64,
    pub regression: bool,
}

pub fn fingerprint_stats(db: &Db, status: Option<&str>) -> rusqlite::Result<Vec<FingerprintStat>> {
    let mut st = db.conn.prepare(
        "SELECT f.fingerprint_id, f.error_class, f.command_head, f.status,
                COUNT(b.bash_call_id), COUNT(DISTINCT b.session_id),
                (SELECT COUNT(*) FROM events e WHERE e.primary_fingerprint = f.fingerprint_id),
                CASE WHEN f.status = 'resolved' AND EXISTS (SELECT 1 FROM bash_calls b2
                     WHERE b2.fingerprint_id = f.fingerprint_id AND b2.ts > COALESCE(f.status_changed_at, '')) THEN 1 ELSE 0 END
         FROM fingerprints f LEFT JOIN bash_calls b ON b.fingerprint_id = f.fingerprint_id
         WHERE (?1 IS NULL OR f.status = ?1)
         GROUP BY f.fingerprint_id ORDER BY COUNT(b.bash_call_id) DESC, f.fingerprint_id",
    )?;
    st.query_map([status], |r| {
        Ok(FingerprintStat {
            fingerprint_id: r.get(0)?,
            error_class: r.get(1)?,
            command_head: r.get(2)?,
            status: r.get(3)?,
            count: r.get(4)?,
            sessions: r.get(5)?,
            events: r.get(6)?,
            regression: r.get::<_, i64>(7)? == 1,
        })
    })?
    .collect()
}

pub fn render_fingerprints(fs: &[FingerprintStat]) -> String {
    let mut s = format!(
        "{:<17} {:>6} {:>8} {:>6} {:<9} {:<16} {}\n",
        "fingerprint", "calls", "sessions", "events", "status", "command_head", "error_class"
    );
    for f in fs {
        let _ = writeln!(
            s,
            "{:<17} {:>6} {:>8} {:>6} {:<9} {:<16} {}{}",
            f.fingerprint_id,
            f.count,
            f.sessions,
            f.events,
            f.status,
            f.command_head,
            f.error_class,
            if f.regression { "  [REGRESSION]" } else { "" }
        );
    }
    s
}

/// One event as seen by analyze.
#[derive(Debug, Clone, PartialEq)]
pub struct EventSample {
    pub feedback_id: String,
    pub trigger: String,
    pub category: String,
    pub fix_target: String,
    pub fingerprint: Option<String>,
    pub fingerprint_count: i64,
    pub interview_status: Option<String>,
    pub desired_outcome: Option<String>,
    pub ok: bool,
    pub payload: Value,
}

/// Ranking weight: user-originated with complete interview 3, other
/// interviewed 2, automatic 1; scaled by ln(1 + fingerprint count).
pub fn weight(e: &EventSample) -> f64 {
    let base = match (e.trigger.as_str(), e.interview_status.as_deref()) {
        ("user_bad" | "user_frustration", Some("complete")) => 3.0,
        (_, Some(_)) => 2.0,
        _ => 1.0,
    };
    base * (1.0 + e.fingerprint_count.max(1) as f64).ln()
}

fn samples(db: &Db, since: Option<&str>) -> rusqlite::Result<Vec<EventSample>> {
    let rows = crate::export::event_rows(db, since)?;
    let idx = |name: &str| {
        crate::export::EVENT_COLUMNS
            .iter()
            .position(|c| *c == name)
            .unwrap()
    };
    Ok(rows
        .into_iter()
        .map(|r| {
            let g = |n: &str| unguard(&r[idx(n)]);
            let iv = g("interview_status");
            let payload = json!({
                "feedback_id": g("feedback_id"), "trigger": g("trigger"), "user_prompt": g("user_prompt"),
                "frustration_quote": g("frustration_quote"), "failing_commands": serde_json::from_str::<Value>(&r[idx("failing_commands_json")]).unwrap_or(Value::Null),
                "root_cause_hypothesis": g("root_cause_hypothesis"), "suggested_fix": g("suggested_fix"),
                "category": g("diagnosis_category"), "fix_target": g("fix_target"),
                "interview_problem_user": g("interview_problem_user"),
                "interview_desired_outcome": g("interview_desired_outcome"),
                "env": {"os": g("os"), "in_nix_shell": g("in_nix_shell")},
            });
            EventSample {
                feedback_id: g("feedback_id"),
                trigger: g("trigger"),
                category: g("diagnosis_category"),
                fix_target: g("fix_target"),
                fingerprint: Some(g("fingerprint_id")).filter(|s| !s.is_empty()),
                fingerprint_count: g("fingerprint_count").parse().unwrap_or(0),
                interview_status: Some(iv).filter(|s| s != "no_interview"),
                desired_outcome: Some(g("interview_desired_outcome")).filter(|s| !s.is_empty()),
                ok: g("diagnosis_status") == "ok",
                payload,
            }
        })
        .collect())
}

#[derive(Debug, Clone)]
pub struct Group {
    pub key: String,
    pub score: f64,
    pub events: Vec<EventSample>,
}

/// Group ok events by fingerprint, then the rest by (fix_target, category).
pub fn group(events: &[EventSample]) -> Vec<Group> {
    let mut by: BTreeMap<String, Vec<EventSample>> = BTreeMap::new();
    for e in events.iter().filter(|e| e.ok) {
        let key = match &e.fingerprint {
            Some(f) => format!("fingerprint {f}"),
            None => format!("{} / {}", e.fix_target, e.category),
        };
        by.entry(key).or_default().push(e.clone());
    }
    let mut groups: Vec<Group> = by
        .into_iter()
        .map(|(key, mut events)| {
            // desired outcome first, then weight
            events.sort_by(|a, b| {
                b.desired_outcome
                    .is_some()
                    .cmp(&a.desired_outcome.is_some())
                    .then(weight(b).total_cmp(&weight(a)))
            });
            Group {
                score: events.iter().map(weight).sum(),
                key,
                events,
            }
        })
        .collect();
    groups.sort_by(|a, b| {
        let da = a.events.iter().any(|e| e.desired_outcome.is_some());
        let db = b.events.iter().any(|e| e.desired_outcome.is_some());
        b.score
            .total_cmp(&a.score)
            .then(db.cmp(&da))
            .then(a.key.cmp(&b.key))
    });
    groups
}

pub struct AnalyzeOpts {
    pub since: Option<String>,
    pub min_count: usize,
    pub top: usize,
    pub out_dir: PathBuf,
    pub llm: bool,
    pub model: String,
}

pub fn proposal_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "group": {"type": "string"},
            "proposed_change": {
                "type": "object",
                "properties": {"file": {"type": "string"}, "unified_diff": {"type": "string"}},
                "required": ["file", "unified_diff"],
                "additionalProperties": false
            },
            "rationale": {"type": "string"},
            "risk": {"type": "string"}
        },
        "required": ["group", "proposed_change", "rationale", "risk"],
        "additionalProperties": false
    })
}

/// Run analyze; returns the report text.
pub fn analyze(
    db: &Db,
    opts: &AnalyzeOpts,
    prompts: &Prompts,
    client: Option<Arc<dyn MessagesClient>>,
) -> anyhow::Result<String> {
    let events = samples(db, opts.since.as_deref())?;
    let not_ok = events.iter().filter(|e| !e.ok).count();
    let groups: Vec<Group> = group(&events)
        .into_iter()
        .filter(|g| g.events.len() >= opts.min_count)
        .collect();
    let mut report = String::new();
    let _ = writeln!(report, "# feedback_tool analyze\n");
    let _ = writeln!(
        report,
        "events: {} total, {} with diagnosis_status != ok (excluded from ranking)\n",
        events.len(),
        not_ok
    );
    let _ = writeln!(
        report,
        "## Fingerprints\n\n```text\n{}```\n",
        render_fingerprints(&fingerprint_stats(db, None)?)
    );
    let _ = writeln!(report, "## Groups (ranked)\n");
    for (i, g) in groups.iter().enumerate() {
        let d = g
            .events
            .iter()
            .filter(|e| e.desired_outcome.is_some())
            .count();
        let _ = writeln!(
            report,
            "{}. {} — {} event(s), score {:.2}, {} with desired outcome",
            i + 1,
            g.key,
            g.events.len(),
            g.score,
            d
        );
        for e in g.events.iter().take(3) {
            let _ = writeln!(
                report,
                "   - {} [{}] {} / {}{}",
                e.feedback_id,
                e.trigger,
                e.fix_target,
                e.category,
                e.desired_outcome
                    .as_ref()
                    .map(|d| format!(" — desired: {d}"))
                    .unwrap_or_default()
            );
        }
    }
    let harness: Vec<&EventSample> = events
        .iter()
        .filter(|e| e.fix_target == "harness_executor")
        .collect();
    if !harness.is_empty() {
        let _ = writeln!(report, "\n## Harness/executor fixes (not auto-diffed)\n");
        for e in harness {
            let _ = writeln!(
                report,
                "- {}: {}",
                e.feedback_id,
                e.payload["suggested_fix"].as_str().unwrap_or("")
            );
        }
    }
    let stale = crate::pitfalls::stale(db, 30)?;
    if !stale.is_empty() {
        let _ = writeln!(
            report,
            "\n## Pitfalls to review for retirement (no recurrence in 30 days)\n\n{stale:?}"
        );
    }
    if opts.llm
        && let Some(client) = client
        && !groups.is_empty()
    {
        let date = time::OffsetDateTime::now_utc().date().to_string();
        let mut proposals = String::new();
        let mut patch = String::new();
        let mut prompt_files = String::new();
        for (name, text) in &prompts.texts {
            let _ = writeln!(
                prompt_files,
                "<data name=\"prompts/{name}\">\n{text}\n</data>"
            );
        }
        let _ = writeln!(report, "\n## Proposals\n");
        for g in groups
            .iter()
            .filter(|g| g.events.iter().any(|e| e.fix_target != "harness_executor"))
            .take(opts.top)
        {
            let sample: Vec<&Value> = g.events.iter().take(10).map(|e| &e.payload).collect();
            let user = format!(
                "{prompt_files}<data name=\"group\">{}</data>\n<data name=\"events\">\n{}\n</data>\n",
                g.key,
                serde_json::to_string_pretty(&sample)?
            );
            let req = crate::subagent::request(
                &opts.model,
                4096,
                prompts.get("analyst.md"),
                &user,
                proposal_schema(),
            );
            match client.call("analyst", &req) {
                Ok(resp) => match crate::subagent::first_json(&resp) {
                    Some(p) => {
                        let file = p["proposed_change"]["file"].as_str().unwrap_or("none");
                        let diff = p["proposed_change"]["unified_diff"].as_str().unwrap_or("");
                        let _ = writeln!(
                            proposals,
                            "## {}\n\nfile: {file}\n\nrationale: {}\n\nrisk: {}\n\n```diff\n{diff}\n```\n",
                            g.key,
                            p["rationale"].as_str().unwrap_or(""),
                            p["risk"].as_str().unwrap_or("")
                        );
                        if file != "none" && !diff.is_empty() {
                            patch.push_str(diff);
                            if !diff.ends_with('\n') {
                                patch.push('\n');
                            }
                        }
                        let _ = writeln!(report, "- {}: change to {file}", g.key);
                    }
                    None => {
                        let _ = writeln!(report, "- {}: analyst returned unparsable output", g.key);
                    }
                },
                Err(e) => {
                    let _ = writeln!(report, "- {}: analyst call failed: {e}", g.key);
                }
            }
        }
        crate::record::ensure_private_dir(&opts.out_dir)?;
        let md = opts.out_dir.join(format!("{date}.md"));
        crate::export::write_atomic(&md, proposals.as_bytes())?;
        let mut written = format!("\nproposals written to {}", md.display());
        if !patch.is_empty() {
            let p = opts.out_dir.join(format!("{date}.patch"));
            crate::export::write_atomic(&p, patch.as_bytes())?;
            written.push_str(&format!(
                "\npatch: {}\njudge it with: git apply {} && feedback_tool replay --prompt-version working-tree --prompts-dir prompts",
                p.display(),
                p.display()
            ));
        }
        report.push_str(&written);
        report.push('\n');
    }
    Ok(report)
}

pub fn default_out_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("proposals")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ev(
        id: &str,
        trig: &str,
        iv: Option<&str>,
        fp: Option<&str>,
        n: i64,
        desired: bool,
    ) -> EventSample {
        EventSample {
            feedback_id: id.into(),
            trigger: trig.into(),
            category: "command_not_found".into(),
            fix_target: "system_prompt".into(),
            fingerprint: fp.map(str::to_string),
            fingerprint_count: n,
            interview_status: iv.map(str::to_string),
            desired_outcome: desired.then(|| "it works".to_string()),
            ok: true,
            payload: Value::Null,
        }
    }
    #[test]
    fn weights() {
        let a = ev("a", "user_bad", Some("complete"), None, 1, true);
        let b = ev("b", "model", Some("partial"), None, 1, false);
        let c = ev("c", "harness_backstop", None, None, 1, false);
        assert!(weight(&a) > weight(&b) && weight(&b) > weight(&c));
        let many = ev("d", "harness_backstop", None, Some("f"), 40, false);
        assert!(weight(&many) > weight(&c));
    }
    #[test]
    fn grouping_and_order() {
        let es = vec![
            ev("1", "model", None, Some("fp1"), 3, false),
            ev("2", "model", None, Some("fp1"), 3, false),
            ev("3", "user_bad", Some("complete"), None, 0, true),
        ];
        let g = group(&es);
        assert_eq!(g.len(), 2);
        assert!(
            g.iter()
                .any(|g| g.key == "fingerprint fp1" && g.events.len() == 2)
        );
    }
}
