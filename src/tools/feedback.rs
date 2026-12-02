//! `feedback_tool` input parsing and trigger classification.

use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FeedbackInput {
    pub summary: String,
    pub failed_tool_use_ids: Vec<String>,
    pub attempted_fixes: String,
    pub suspected_cause: String,
}

impl FeedbackInput {
    pub fn parse(v: &Value) -> FeedbackInput {
        FeedbackInput {
            summary: v["summary"].as_str().unwrap_or("").to_string(),
            failed_tool_use_ids: v["failed_tool_use_ids"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            attempted_fixes: v["attempted_fixes"].as_str().unwrap_or("").to_string(),
            suspected_cause: v["suspected_cause"].as_str().unwrap_or("").to_string(),
        }
    }
}

fn frustration_summary_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)frustrat|unhappy|annoyed|upset|dissatisf|user (said|says|reports?|indicated|thinks)|(is|was|result) wrong|not what (the user|they|i) (asked|wanted|meant)")
            .unwrap()
    })
}

/// Is a mid-turn model call about a frustrated user?
pub fn is_frustration_call(
    input: &FeedbackInput,
    heuristic_matched: bool,
    line_is_correction: bool,
) -> bool {
    heuristic_matched
        || frustration_summary_re().is_match(&input.summary)
        || (input.failed_tool_use_ids.is_empty() && line_is_correction)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn classification() {
        let mut i = FeedbackInput {
            summary: "cargo not found twice".into(),
            failed_tool_use_ids: vec!["toolu_1".into()],
            ..Default::default()
        };
        assert!(!is_frustration_call(&i, false, false));
        assert!(is_frustration_call(&i, true, false));
        i.summary = "The user is frustrated that the build still fails".into();
        assert!(is_frustration_call(&i, false, false));
        i.summary = "x".into();
        i.failed_tool_use_ids.clear();
        assert!(is_frustration_call(&i, false, true));
    }
}
