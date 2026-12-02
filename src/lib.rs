//! feedback_tool: a chat CLI on the Anthropic Messages API with `bash_tool`
//! and `feedback_tool`, recording, diagnosis, metrics, replay and eval.

pub mod agent;
pub mod analyze;
pub mod api;
pub mod compact;
pub mod config;
pub mod detect;
pub mod env;
pub mod eval;
pub mod export;
pub mod fingerprint;
pub mod interview;
pub mod metrics;
pub mod pitfalls;
pub mod prompts;
pub mod record;
pub mod redact;
pub mod repl;
pub mod replay;
pub mod snapshot;
pub mod subagent;
pub mod tools;
pub mod usage;
pub mod util;
