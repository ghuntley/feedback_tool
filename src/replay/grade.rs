//! Haiku grader: judges one run against the user's desired outcome.

use crate::agent::RunStats;
use crate::api::MessagesClient;
use crate::record::transcript::TranscriptView;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

pub const VERDICTS: &[&str] = &["met", "partly", "not_met", "inconclusive"];

pub fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "verdict": {"type": "string", "enum": VERDICTS},
            "failure_recurred": {"type": "boolean"},
            "rationale": {"type": "string"}
        },
        "required": ["verdict", "failure_recurred", "rationale"],
        "additionalProperties": false
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub verdict: String,
    pub failure_recurred: bool,
    pub rationale: String,
}

pub struct GradeInput<'a> {
    pub user_prompt: &'a str,
    pub problem: &'a str,
    pub desired_outcome: &'a str,
    pub digest: &'a str,
    pub sandbox_limited: bool,
}

pub fn grade(
    client: Arc<dyn MessagesClient>,
    model: &str,
    system: &str,
    g: &GradeInput,
) -> Result<Verdict, String> {
    let user = format!(
        "<data name=\"user_prompt\">\n{}\n</data>\n<data name=\"problem\">\n{}\n</data>\n<data name=\"desired_outcome\">\n{}\n</data>\n<data name=\"run\">\nsandbox_limited: {}\n{}\n</data>\n",
        g.user_prompt, g.problem, g.desired_outcome, g.sandbox_limited, g.digest
    );
    let req = crate::subagent::request(model, 512, system, &user, schema());
    let resp = crate::subagent::call_with_deadline(client, "grader", req, Duration::from_secs(60))
        .map_err(|e| e.to_string())?;
    let v = crate::subagent::first_json(&resp).ok_or("unparsable grader output")?;
    let verdict = v["verdict"]
        .as_str()
        .filter(|s| VERDICTS.contains(s))
        .ok_or("bad verdict")?;
    Ok(Verdict {
        verdict: verdict.into(),
        failure_recurred: v["failure_recurred"].as_bool().unwrap_or(false),
        rationale: v["rationale"].as_str().unwrap_or("").into(),
    })
}

/// Digest of a live run.
pub fn digest_stats(s: &RunStats) -> String {
    let mut d = String::from("commands:\n");
    for (c, code, outcome) in &s.commands {
        d.push_str(&format!(
            "- `{}` -> {} ({outcome})\n",
            crate::util::cap(c, 300).0,
            code.map(|c| c.to_string()).unwrap_or_else(|| "-".into())
        ));
    }
    d.push_str(&format!(
        "completed: {}\nfinal assistant text:\n{}\n",
        s.completed,
        crate::util::cap(&s.final_text, 2000).0
    ));
    d
}

/// Digest of the original recorded turn (for the control).
pub fn digest_transcript(view: &TranscriptView, turn: i64) -> String {
    let mut d = String::from("commands:\n");
    let mut final_text = String::new();
    let start = view
        .user_line(turn)
        .and_then(|r| r["seq"].as_i64())
        .unwrap_or(0);
    let end = view
        .user_line(turn + 1)
        .and_then(|r| r["seq"].as_i64())
        .unwrap_or(i64::MAX);
    for r in view.range(start, end - 1) {
        if r["type"] == "tool_exec" && r["tool"] == "bash_tool" {
            d.push_str(&format!(
                "- `{}` -> {} ({}) stderr: {}\n",
                crate::util::cap(r["input"]["command"].as_str().unwrap_or(""), 300).0,
                r["exit_code"],
                r["outcome"].as_str().unwrap_or(""),
                crate::util::tail(r["stderr"].as_str().unwrap_or(""), 300)
            ));
        }
        if r["type"] == "api_response"
            && r["conv"] == "main"
            && let Some(a) = r["content"].as_array()
        {
            let t: Vec<&str> = a
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect();
            if !t.is_empty() {
                final_text = t.join("\n");
            }
        }
    }
    d.push_str(&format!(
        "final assistant text:\n{}\n",
        crate::util::cap(&final_text, 2000).0
    ));
    d
}
