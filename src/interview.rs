//! Synchronous two-question interview for user-originated feedback.

use crate::repl::{LineSource, ReadResult};
use std::io::Write;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answers {
    pub problem_user: Option<String>,
    pub desired_outcome: Option<String>,
    pub status: String,
}

enum Q {
    Answer(String),
    Skip,
    Abort,
}

fn ask(src: &mut dyn LineSource) -> Q {
    match src.read_line("> ") {
        ReadResult::Line(l) => {
            let t = l.trim();
            if t.is_empty() || t == "/skip" {
                Q::Skip
            } else if t == "/abort" {
                Q::Abort
            } else {
                Q::Answer(t.to_string())
            }
        }
        ReadResult::Interrupted | ReadResult::Eof => Q::Abort,
    }
}

/// `complete` (both answered), `partial` (one), `skipped` (none),
/// `aborted` (Ctrl-C, `/abort`, EOF).
pub fn status(a1: bool, a2: bool, aborted: bool) -> &'static str {
    if aborted {
        "aborted"
    } else {
        match (a1, a2) {
            (true, true) => "complete",
            (false, false) => "skipped",
            _ => "partial",
        }
    }
}

/// Ask the two questions. The prefill has already been computed.
pub fn ask_questions(src: &mut dyn LineSource, out: &mut dyn Write, prefill: &str) -> Answers {
    let _ = writeln!(
        out,
        "[feedback] I think the problem was:\n{prefill}\nConfirm or correct this, or press Enter / type /skip to skip:"
    );
    let _ = out.flush();
    let (problem_user, aborted) = match ask(src) {
        Q::Answer(a) => (Some(a), false),
        Q::Skip => (None, false),
        Q::Abort => (None, true),
    };
    let mut desired = None;
    let mut aborted = aborted;
    if !aborted {
        let _ = writeln!(
            out,
            "[feedback] What would a great outcome have looked like?\n(Or press Enter / type /skip to skip.)"
        );
        let _ = out.flush();
        match ask(src) {
            Q::Answer(a) => desired = Some(a),
            Q::Skip => {}
            Q::Abort => aborted = true,
        }
    }
    Answers {
        status: status(problem_user.is_some(), desired.is_some(), aborted).to_string(),
        problem_user,
        desired_outcome: desired,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repl::ScriptedSource;
    fn run(lines: &[&str]) -> Answers {
        let mut src = ScriptedSource::new(lines);
        let mut out = vec![];
        ask_questions(&mut src, &mut out, "it broke")
    }
    #[test]
    fn statuses() {
        assert_eq!(run(&["yes", "it builds"]).status, "complete");
        assert_eq!(run(&["", "it builds"]).status, "partial");
        assert_eq!(run(&["/skip", ""]).status, "skipped");
        let a = run(&["right", "/abort"]);
        assert_eq!(a.status, "aborted");
        assert_eq!(a.problem_user.as_deref(), Some("right"));
        assert_eq!(run(&["^C"]).status, "aborted");
    }
}
