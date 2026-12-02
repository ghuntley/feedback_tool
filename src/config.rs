//! Configuration from environment variables (flags override in main.rs).

use crate::detect::{BackstopConfig, StruggleConfig};
use crate::record::retention::RetentionConfig;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    pub base_url: String,
    pub api_version: String,
    pub model: String,
    pub subagent_model: String,
    pub grader_model: String,
    pub analyst_model: String,
    pub max_tokens: u32,
    pub data_dir: PathBuf,
    pub csv_path: PathBuf,
    pub csv_autoexport: bool,
    pub transcripts: bool,
    pub retention: RetentionConfig,
    pub prompts_dir: Option<PathBuf>,
    pub pitfalls: bool,
    pub confirm: bool,
    pub backstop: BackstopConfig,
    pub struggle: StruggleConfig,
    pub frustration_heuristic: bool,
    pub bash_timeout_secs: u64,
    pub bash_max_timeout_secs: u64,
    pub max_steps: u32,
    pub feedback_sync: bool,
    pub stream: bool,
    /// Copy the cwd's text files with each recorded event, for replay.
    pub snapshot: bool,
    /// Compact the conversation before a turn once the last request's prompt exceeds this many tokens.
    pub context_tokens: i64,
    /// Recent user turns kept verbatim when compacting.
    pub compact_keep_turns: usize,
    pub replay_sandbox: String,
    pub diagnosis_deadline_secs: u64,
    pub prefill_deadline_secs: u64,
    pub drain_secs: u64,
    pub max_pending_feedback: usize,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn flag(name: &str, default: bool) -> bool {
    match var(name).as_deref() {
        Some("0") | Some("false") | Some("no") | Some("off") => false,
        Some(_) => true,
        None => default,
    }
}

fn num<T: std::str::FromStr>(name: &str, default: T) -> T {
    var(name).and_then(|v| v.parse().ok()).unwrap_or(default)
}

pub const HARNESS_VERSION: &str = env!("CARGO_PKG_VERSION");

impl Config {
    pub fn from_env() -> Config {
        let data_dir = var("FEEDBACK_TOOL_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let base = var("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| {
                    PathBuf::from(var("HOME").unwrap_or_else(|| ".".into())).join(".local/share")
                });
                base.join("feedback_tool")
            });
        let csv_path = var("FEEDBACK_TOOL_CSV")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("feedback.csv"));
        Config {
            base_url: var("ANTHROPIC_BASE_URL")
                .unwrap_or_else(|| "https://api.anthropic.com".into()),
            api_version: var("ANTHROPIC_VERSION").unwrap_or_else(|| "2026-10-21".into()),
            model: var("FEEDBACK_TOOL_MODEL").unwrap_or_else(|| "claude-opus-5-5".into()),
            subagent_model: var("FEEDBACK_TOOL_SUBAGENT_MODEL")
                .unwrap_or_else(|| "claude-haiku-5-5".into()),
            grader_model: var("FEEDBACK_TOOL_GRADER_MODEL")
                .unwrap_or_else(|| "claude-haiku-5-5".into()),
            analyst_model: var("FEEDBACK_TOOL_ANALYST_MODEL")
                .unwrap_or_else(|| "claude-opus-5-5".into()),
            max_tokens: num("FEEDBACK_TOOL_MAX_TOKENS", 8192),
            csv_path,
            csv_autoexport: flag("FEEDBACK_TOOL_CSV_AUTOEXPORT", true),
            transcripts: flag("FEEDBACK_TOOL_TRANSCRIPT", true),
            retention: RetentionConfig {
                days: num("FEEDBACK_TOOL_RETENTION_DAYS", 30),
                feedback_days: num("FEEDBACK_TOOL_RETENTION_FEEDBACK_DAYS", 365),
                replay_days: 30,
            },
            prompts_dir: var("FEEDBACK_TOOL_PROMPTS_DIR").map(PathBuf::from),
            pitfalls: flag("FEEDBACK_TOOL_PITFALLS", false),
            confirm: var("FEEDBACK_TOOL_CONFIRM").as_deref() == Some("ask"),
            backstop: BackstopConfig {
                enabled: flag("FEEDBACK_TOOL_BACKSTOP", true),
                immediate: flag("FEEDBACK_TOOL_BACKSTOP_IMMEDIATE", true),
                n: num("FEEDBACK_TOOL_BACKSTOP_N", 3),
            },
            struggle: StruggleConfig {
                enabled: flag("FEEDBACK_TOOL_STRUGGLE", true),
                retry_n: num("FEEDBACK_TOOL_RETRY_N", 3),
                noprogress_n: num("FEEDBACK_TOOL_NOPROGRESS_N", 10),
                undo_n: num("FEEDBACK_TOOL_UNDO_N", 2),
            },
            frustration_heuristic: flag("FEEDBACK_TOOL_FRUSTRATION_HEURISTIC", true),
            bash_timeout_secs: num("FEEDBACK_TOOL_BASH_TIMEOUT_SECS", 120),
            bash_max_timeout_secs: num("FEEDBACK_TOOL_BASH_MAX_TIMEOUT_SECS", 600),
            max_steps: num("FEEDBACK_TOOL_MAX_STEPS", 25),
            feedback_sync: flag("FEEDBACK_TOOL_FEEDBACK_SYNC", false),
            stream: flag("FEEDBACK_TOOL_STREAM", true),
            snapshot: flag("FEEDBACK_TOOL_SNAPSHOT", true),
            context_tokens: num("FEEDBACK_TOOL_CONTEXT_TOKENS", 700_000),
            compact_keep_turns: num("FEEDBACK_TOOL_COMPACT_KEEP_TURNS", 2),
            replay_sandbox: var("FEEDBACK_TOOL_REPLAY_SANDBOX").unwrap_or_else(|| "bwrap".into()),
            diagnosis_deadline_secs: 60,
            prefill_deadline_secs: 15,
            drain_secs: 20,
            max_pending_feedback: 10,
            data_dir,
        }
    }

    /// A config for tests: everything under `dir`, no network defaults.
    pub fn for_tests(dir: &std::path::Path) -> Config {
        let mut c = Config::from_env();
        c.data_dir = dir.to_path_buf();
        c.csv_path = dir.join("feedback.csv");
        c.prompts_dir = None;
        c.pitfalls = false;
        c.confirm = false;
        c.feedback_sync = true;
        c.stream = false;
        c.model = "claude-opus-5-5".into();
        c.subagent_model = "claude-haiku-5-5".into();
        c.backstop = BackstopConfig::default();
        c.struggle = StruggleConfig::default();
        c.frustration_heuristic = true;
        c.max_steps = 25;
        c.bash_timeout_secs = 120;
        c
    }
}
