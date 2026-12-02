//! Context compaction: replace the oldest turns with a model-written
//! summary once the prompt grows past a limit. Cuts only at user-turn
//! boundaries, so every retained `tool_use` still has its `tool_result`.

use crate::api::MessagesClient;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// Indices of messages that start a user turn: a user message carrying
/// text (a typed line), not one that only returns tool results.
pub fn turn_starts(messages: &[Value]) -> Vec<usize> {
    messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m["role"] == "user")
        .filter(|(_, m)| match &m["content"] {
            Value::String(_) => true,
            Value::Array(a) => a.iter().any(|b| b["type"] == "text"),
            _ => false,
        })
        .map(|(i, _)| i)
        .collect()
}

/// Where to cut so the last `keep` turns stay verbatim; `None` when there
/// is not at least one older turn to summarize.
pub fn cut_point(messages: &[Value], keep: usize) -> Option<usize> {
    let starts = turn_starts(messages);
    let keep = keep.max(1);
    (starts.len() > keep).then(|| starts[starts.len() - keep])
}

const RESULT_CAP: usize = 800;
const TOTAL_CAP: usize = 300_000;

/// Plain-text rendering of `messages` for the summarizer. Tool results are
/// shortened; the total keeps the most recent part.
pub fn render(messages: &[Value]) -> String {
    let mut out = String::new();
    let cap = |s: &str, n: usize| crate::util::cap(s, n).0;
    for m in messages {
        let who = if m["role"] == "user" {
            "USER"
        } else {
            "ASSISTANT"
        };
        match &m["content"] {
            Value::String(s) => out += &format!("{who}: {s}\n"),
            Value::Array(blocks) => {
                for b in blocks {
                    match b["type"].as_str().unwrap_or("") {
                        "text" => out += &format!("{who}: {}\n", b["text"].as_str().unwrap_or("")),
                        "tool_use" => {
                            out += &format!(
                                "ASSISTANT called {}: {}\n",
                                b["name"].as_str().unwrap_or("?"),
                                cap(&b["input"].to_string(), RESULT_CAP)
                            )
                        }
                        "tool_result" => {
                            let text = match &b["content"] {
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            };
                            let err = if b["is_error"] == true {
                                " (error)"
                            } else {
                                ""
                            };
                            out += &format!("TOOL RESULT{err}: {}\n", cap(&text, RESULT_CAP));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    crate::util::tail(&out, TOTAL_CAP).to_string()
}

/// The new history: `messages[cut..]` with the summary prepended to its
/// first (user) message, thinking blocks dropped (their signatures belong to
/// the conversation that is being replaced).
pub fn apply(messages: &[Value], cut: usize, summary: &str) -> Vec<Value> {
    let mut kept = messages[cut..].to_vec();
    crate::record::transcript::strip_thinking(&mut kept);
    let note = json!({"type": "text", "text": format!(
        "[Summary of the earlier conversation, written by the harness to save context]\n{summary}\n[End of summary. The conversation continues below.]")});
    if let Some(first) = kept.first_mut() {
        let mut blocks = match first["content"].take() {
            Value::String(s) => vec![json!({"type": "text", "text": s})],
            Value::Array(a) => a,
            _ => vec![],
        };
        blocks.insert(0, note);
        first["content"] = Value::Array(blocks);
    }
    kept
}

/// Ask the summarizer model; the `<data>` wrapper marks the transcript as data.
pub fn summarize(
    client: Arc<dyn MessagesClient>,
    model: &str,
    system: &str,
    rendered: &str,
    deadline: Duration,
) -> Result<String, String> {
    let req = json!({
        "model": model, "max_tokens": 1500, "system": system,
        "messages": [{"role": "user", "content": format!("<data name=\"conversation\">\n{rendered}\n</data>")}],
    });
    let resp = crate::subagent::call_with_deadline(client, "compaction", req, deadline)
        .map_err(|e| e.to_string())?;
    let t = resp.text();
    if t.trim().is_empty() {
        Err("empty summary".into())
    } else {
        Ok(t.trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convo() -> Vec<Value> {
        vec![
            json!({"role": "user", "content": "one"}),
            json!({"role": "assistant", "content": [{"type": "tool_use", "id": "a", "name": "bash_tool", "input": {"command": "ls"}}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a", "content": "x"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "done"}]}),
            json!({"role": "user", "content": "two"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "ok"}]}),
            json!({"role": "user", "content": "three"}),
        ]
    }

    #[test]
    fn turn_starts_skip_tool_results() {
        assert_eq!(turn_starts(&convo()), vec![0, 4, 6]);
        assert_eq!(cut_point(&convo(), 2), Some(4));
        assert_eq!(cut_point(&convo(), 3), None);
    }

    #[test]
    fn apply_prepends_summary_to_first_kept_user_message() {
        let out = apply(&convo(), 4, "S");
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["role"], "user");
        let blocks = out[0]["content"].as_array().unwrap();
        assert!(blocks[0]["text"].as_str().unwrap().contains("\nS\n"));
        assert_eq!(blocks[1]["text"], "two");
    }

    #[test]
    fn render_shortens_tool_results() {
        let mut c = convo();
        c[2]["content"][0]["content"] = json!("y".repeat(5000));
        let r = render(&c);
        assert!(r.contains("USER: one") && r.contains("called bash_tool"));
        assert!(r.len() < 2000, "{}", r.len());
    }
}
