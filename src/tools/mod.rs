//! Tool definitions (JSON sent to the API) and shared tool helpers.

pub mod bash;
pub mod feedback;

use crate::prompts::Prompts;
use serde_json::{Value, json};

pub const CONFIRM_SENTENCE: &str =
    "The user may deny a command; the result will say so. Do not retry a denied command unchanged.";

pub fn bash_tool_def(prompts: &Prompts, confirm: bool) -> Value {
    let mut desc = prompts.get("bash_tool.md").to_string();
    if confirm {
        desc.push_str("\n\n");
        desc.push_str(CONFIRM_SENTENCE);
    }
    json!({
        "name": "bash_tool",
        "description": desc,
        "strict": true,
        "input_schema": {
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The bash command to run. May contain pipes, redirects and multiple lines. Required unless `restart` is true."},
                "timeout_secs": {"type": "integer", "description": "Optional timeout in seconds. Default 120, maximum 600."},
                "restart": {"type": "boolean", "description": "Set to true to kill and restart the session. Resets cwd and environment. Do not combine with `command`."}
            },
            "additionalProperties": false
        }
    })
}

pub fn feedback_tool_def(prompts: &Prompts) -> Value {
    json!({
        "name": "feedback_tool",
        "description": prompts.get("feedback_tool.md"),
        "strict": true,
        "input_schema": {
            "type": "object",
            "properties": {
                "summary": {"type": "string", "description": "One to three sentences: the goal you were pursuing and what went wrong. If the user is frustrated, say so here."},
                "failed_tool_use_ids": {"type": "array", "items": {"type": "string"}, "description": "The `id` values (toolu_...) of the bash_tool calls that failed, oldest first. The harness resolves them to the exact commands and outputs. Use an empty array if this report is about user frustration or a wrong result and no bash_tool call failed."},
                "attempted_fixes": {"type": "string", "description": "What you tried after the first failure and why you think it did not work. Empty string if nothing."},
                "suspected_cause": {"type": "string", "description": "Your best guess at the underlying cause, including any belief that the tool description or system prompt misled you. Empty string if unknown."}
            },
            "required": ["summary", "failed_tool_use_ids"],
            "additionalProperties": false
        }
    })
}

pub fn tools(prompts: &Prompts, confirm: bool) -> Value {
    json!([bash_tool_def(prompts, confirm), feedback_tool_def(prompts)])
}
