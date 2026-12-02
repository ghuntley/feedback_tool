//! Feedback subagent: prefill and diagnosis requests (fresh context, no
//! tools, structured output), plus parsing and validation.

use crate::api::{ApiError, ApiResponse, MessagesClient};
use crate::record::db::InterviewRow;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

pub const CATEGORIES: &[&str] = &[
    "command_not_found",
    "missing_dependency",
    "permission_denied",
    "wrong_cwd_or_path",
    "quoting_or_syntax",
    "bad_flags_or_usage",
    "interactive_hang",
    "timeout",
    "network_failure",
    "environment_mismatch",
    "session_state_lost",
    "output_truncated_or_misread",
    "tool_description_gap",
    "model_misreasoning",
    "wrong_result_user_reported",
    "harness_bug",
    "other",
];
pub const CLAIMS: &[&str] = &["consistent", "partly_wrong", "wrong", "no_claim"];
pub const FIX_TARGETS: &[&str] = &[
    "system_prompt",
    "bash_tool_description",
    "feedback_tool_description",
    "harness_executor",
    "environment_setup",
    "none",
];
pub const CONFIDENCE: &[&str] = &["low", "medium", "high"];

pub fn diagnosis_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "category": {"type": "string", "enum": CATEGORIES},
            "root_cause_hypothesis": {"type": "string"},
            "evidence": {"type": "string"},
            "agent_claim_assessment": {"type": "string", "enum": CLAIMS},
            "fix_target": {"type": "string", "enum": FIX_TARGETS},
            "suggested_fix": {"type": "string"},
            "confidence": {"type": "string", "enum": CONFIDENCE}
        },
        "required": ["category", "root_cause_hypothesis", "evidence", "agent_claim_assessment",
                     "fix_target", "suggested_fix", "confidence"],
        "additionalProperties": false
    })
}

pub fn prefill_schema() -> Value {
    json!({
        "type": "object",
        "properties": {"problem_prefill": {"type": "string"}},
        "required": ["problem_prefill"],
        "additionalProperties": false
    })
}

/// Immutable snapshot handed to the subagent (already redacted).
#[derive(Debug, Clone, Default)]
pub struct FeedbackContext {
    pub feedback_id: String,
    /// e.g. `harness_struggle (kind=retry_loop)`.
    pub trigger_label: String,
    pub user_prompt: String,
    pub frustration_quote: String,
    pub agent_report: String,
    pub failing: Vec<Value>,
    pub preceding: Vec<Value>,
    pub environment: Value,
    pub active_prompts: Value,
    pub interview: Option<InterviewRow>,
}

fn data(name: &str, body: &str) -> String {
    format!("<data name=\"{name}\">\n{body}\n</data>\n")
}

/// The user message for the diagnosis (or, without interview, prefill).
pub fn build_user_message(ctx: &FeedbackContext, include_interview: bool) -> String {
    let mut m = format!("<trigger>{}</trigger>\n", ctx.trigger_label);
    m += &data("user_prompt", &ctx.user_prompt);
    m += &data("frustration_quote", &ctx.frustration_quote);
    m += &data("agent_report", &ctx.agent_report);
    if include_interview {
        let iv = match &ctx.interview {
            Some(i) => json!({
                "problem_prefill": i.problem_prefill, "problem_user": i.problem_user,
                "desired_outcome": i.desired_outcome, "interview_status": i.status
            })
            .to_string(),
            None => "no interview".into(),
        };
        m += &data("interview", &iv);
    }
    m += &data(
        "failing_commands",
        &Value::Array(ctx.failing.clone()).to_string(),
    );
    m += &data(
        "preceding_commands",
        &Value::Array(ctx.preceding.clone()).to_string(),
    );
    m += &data("environment", &ctx.environment.to_string());
    m += &data("active_prompts", &ctx.active_prompts.to_string());
    m
}

pub fn request(model: &str, max_tokens: u32, system: &str, user: &str, schema: Value) -> Value {
    json!({
        "model": model,
        "max_tokens": max_tokens,
        "system": system,
        "messages": [{"role": "user", "content": user}],
        "output_config": {"format": {"type": "json_schema", "schema": schema}}
    })
}

/// Call with a hard deadline (the call runs on a helper thread).
pub fn call_with_deadline(
    client: Arc<dyn MessagesClient>,
    role: &'static str,
    req: Value,
    deadline: Duration,
) -> Result<ApiResponse, ApiError> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(client.call(role, &req));
    });
    rx.recv_timeout(deadline).unwrap_or_else(|_| {
        Err(ApiError::Other(format!(
            "deadline of {}s exceeded",
            deadline.as_secs()
        )))
    })
}

/// Parse the first text block as JSON.
pub fn first_json(resp: &ApiResponse) -> Option<Value> {
    let blocks = resp.body["content"].as_array()?;
    let t = blocks.iter().find(|b| b["type"] == "text")?["text"].as_str()?;
    serde_json::from_str(t.trim()).ok()
}

/// Validate a diagnosis object against the schema (required keys, enums,
/// no extra keys).
pub fn validate_diagnosis(v: &Value) -> bool {
    let Some(o) = v.as_object() else { return false };
    let enums: &[(&str, &[&str])] = &[
        ("category", CATEGORIES),
        ("agent_claim_assessment", CLAIMS),
        ("fix_target", FIX_TARGETS),
        ("confidence", CONFIDENCE),
    ];
    let strings = ["root_cause_hypothesis", "evidence", "suggested_fix"];
    if o.len() != enums.len() + strings.len() {
        return false;
    }
    enums.iter().all(|(k, allowed)| {
        o.get(*k)
            .and_then(|x| x.as_str())
            .is_some_and(|s| allowed.contains(&s))
    }) && strings
        .iter()
        .all(|k| o.get(*k).is_some_and(|x| x.is_string()))
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiagnosisOutcome {
    pub status: String,
    pub diagnosis: Option<Value>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub latency_ms: Option<i64>,
    pub error: Option<String>,
}

pub fn diagnose(
    client: Arc<dyn MessagesClient>,
    model: &str,
    system: &str,
    ctx: &FeedbackContext,
    deadline: Duration,
) -> DiagnosisOutcome {
    let req = request(
        model,
        2048,
        system,
        &build_user_message(ctx, true),
        diagnosis_schema(),
    );
    match call_with_deadline(client, "diagnosis", req, deadline) {
        Err(e) => DiagnosisOutcome {
            status: "api_error".into(),
            diagnosis: None,
            input_tokens: None,
            output_tokens: None,
            latency_ms: None,
            error: Some(e.to_string()),
        },
        Ok(resp) => {
            let base = DiagnosisOutcome {
                status: String::new(),
                diagnosis: None,
                input_tokens: resp.input_tokens(),
                output_tokens: resp.output_tokens(),
                latency_ms: Some(resp.latency_ms as i64),
                error: None,
            };
            if resp.stop_reason() != "end_turn" {
                return DiagnosisOutcome {
                    status: "incomplete".into(),
                    error: Some(format!("stop_reason {}", resp.stop_reason())),
                    ..base
                };
            }
            match first_json(&resp) {
                Some(v) if validate_diagnosis(&v) => DiagnosisOutcome {
                    status: "ok".into(),
                    diagnosis: Some(v),
                    ..base
                },
                _ => DiagnosisOutcome {
                    status: "schema_invalid".into(),
                    error: Some(resp.text()),
                    ..base
                },
            }
        }
    }
}

/// Prefill: one short sentence or three. Falls back on any failure.
pub fn prefill(
    client: Arc<dyn MessagesClient>,
    model: &str,
    system: &str,
    ctx: &FeedbackContext,
    deadline: Duration,
) -> Result<String, String> {
    let req = request(
        model,
        512,
        system,
        &build_user_message(ctx, false),
        prefill_schema(),
    );
    let resp = call_with_deadline(client, "prefill", req, deadline).map_err(|e| e.to_string())?;
    first_json(&resp)
        .and_then(|v| v["problem_prefill"].as_str().map(str::to_string))
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "unparsable prefill".to_string())
}

/// Harness fallback for the prefill: last failing command + exit/stderr
/// tail, or the user's words, capped at 2 KiB.
pub fn fallback_prefill(ctx: &FeedbackContext) -> String {
    let s = if let Some(f) = ctx.failing.last() {
        format!(
            "The command `{}` failed (exit {}): {}",
            f["command"].as_str().unwrap_or("?"),
            f["exit_code"],
            crate::util::tail(f["stderr_tail"].as_str().unwrap_or(""), 600).trim()
        )
    } else if !ctx.frustration_quote.is_empty() {
        format!("You said: \"{}\"", ctx.frustration_quote)
    } else if !ctx.agent_report.is_empty() && ctx.agent_report != "none" {
        format!("You reported: {}", ctx.agent_report)
    } else {
        format!("Something went wrong with: {}", ctx.user_prompt)
    };
    crate::util::cap(&s, 2048).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::fake;
    #[test]
    fn valid_diagnosis() {
        assert!(validate_diagnosis(&fake::diagnosis()));
        let mut bad = fake::diagnosis();
        bad["category"] = json!("nope");
        assert!(!validate_diagnosis(&bad));
        let mut extra = fake::diagnosis();
        extra["x"] = json!("y");
        assert!(!validate_diagnosis(&extra));
    }
    #[test]
    fn message_fences_data() {
        let ctx = FeedbackContext {
            trigger_label: "model".into(),
            user_prompt: "do x".into(),
            ..Default::default()
        };
        let m = build_user_message(&ctx, true);
        assert!(m.contains("<data name=\"user_prompt\">\ndo x\n</data>"));
        assert!(m.contains("no interview"));
        assert!(!build_user_message(&ctx, false).contains("name=\"interview\""));
    }
}
