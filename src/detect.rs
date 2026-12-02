//! Deterministic detectors: the exit-code streak/backstop state machine, the
//! struggle detectors, and the frustration heuristic.

use crate::fingerprint::{jaccard, normalise, tokens};
use regex::Regex;
use std::collections::{BTreeSet, HashSet};

// ---------------------------------------------------------------- backstop

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackstopConfig {
    pub enabled: bool,
    pub immediate: bool,
    /// Accumulating threshold; 0 disables the accumulating path.
    pub n: u32,
}

impl Default for BackstopConfig {
    fn default() -> Self {
        BackstopConfig {
            enabled: true,
            immediate: true,
            n: 3,
        }
    }
}

/// What a bash result looks like to the backstop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallClass {
    Ok,
    /// Ordinary non-zero exit.
    Accumulating,
    /// Timeout, 126, 127, output limit, session death, spawn error.
    Immediate,
    /// Denied under --confirm: ignored entirely.
    Denied,
}

impl CallClass {
    pub fn of(outcome: &str, exit_code: Option<i32>) -> CallClass {
        match outcome {
            "ok" => CallClass::Ok,
            "denied" => CallClass::Denied,
            "timeout" | "output_limit" | "session_died" | "spawn_error" => CallClass::Immediate,
            _ => match exit_code {
                Some(126) | Some(127) => CallClass::Immediate,
                _ => CallClass::Accumulating,
            },
        }
    }
}

/// Result of feeding one call to the streak machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreakStep {
    /// Streak id stamped on the call (None for ok / denied).
    pub streak_id: Option<u64>,
    /// Whether the backstop fires now.
    pub fire: bool,
}

/// Exit-code streak state. One automatic row per streak.
#[derive(Debug, Clone, Default)]
pub struct StreakState {
    pub cfg: BackstopConfig,
    pub streak: u32,
    pub reported: bool,
    /// Feedback id that reported the current streak.
    pub reported_by: Option<String>,
    current_id: Option<u64>,
    next_id: u64,
}

impl StreakState {
    pub fn new(cfg: BackstopConfig) -> Self {
        StreakState {
            cfg,
            next_id: 1,
            ..Default::default()
        }
    }

    pub fn current_streak_id(&self) -> Option<u64> {
        self.current_id
    }

    pub fn on_call(&mut self, class: CallClass) -> StreakStep {
        match class {
            CallClass::Denied => StreakStep {
                streak_id: None,
                fire: false,
            },
            CallClass::Ok => {
                self.streak = 0;
                self.reported = false;
                self.reported_by = None;
                self.current_id = None;
                StreakStep {
                    streak_id: None,
                    fire: false,
                }
            }
            CallClass::Accumulating | CallClass::Immediate => {
                if self.current_id.is_none() {
                    self.current_id = Some(self.next_id.max(1));
                    self.next_id = self.next_id.max(1) + 1;
                }
                self.streak += 1;
                let fire = self.cfg.enabled
                    && !self.reported
                    && ((class == CallClass::Immediate && self.cfg.immediate)
                        || (self.cfg.n > 0 && self.streak >= self.cfg.n));
                if fire {
                    self.reported = true;
                }
                StreakStep {
                    streak_id: self.current_id,
                    fire,
                }
            }
        }
    }

    /// Model called feedback_tool for a bash failure. Returns the existing
    /// feedback id if this streak was already reported (no second row).
    pub fn model_report(&mut self, feedback_id: &str) -> Result<(), String> {
        if self.current_id.is_some() && self.reported {
            return Err(self.reported_by.clone().unwrap_or_default());
        }
        if self.current_id.is_some() {
            self.reported = true;
            self.reported_by = Some(feedback_id.to_string());
        }
        Ok(())
    }

    /// Record which event reported the streak (backstop fire).
    pub fn set_reported_by(&mut self, feedback_id: &str) {
        self.reported_by = Some(feedback_id.to_string());
    }

    /// `/bad` or frustration: always its own row, suppresses later automatic
    /// triggers on the same streak.
    pub fn user_report(&mut self, feedback_id: &str) {
        if self.current_id.is_some() {
            self.reported = true;
            if self.reported_by.is_none() {
                self.reported_by = Some(feedback_id.to_string());
            }
        }
    }
}

// ---------------------------------------------------------------- struggle

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StruggleConfig {
    pub enabled: bool,
    pub retry_n: usize,
    pub noprogress_n: usize,
    pub undo_n: usize,
}

impl Default for StruggleConfig {
    fn default() -> Self {
        StruggleConfig {
            enabled: true,
            retry_n: 3,
            noprogress_n: 10,
            undo_n: 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StruggleKind {
    RetryLoop,
    NoProgress,
    UndoEdit,
}

impl StruggleKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            StruggleKind::RetryLoop => "retry_loop",
            StruggleKind::NoProgress => "no_progress",
            StruggleKind::UndoEdit => "undo_edit",
        }
    }
}

/// One bash call as seen by the struggle detectors.
#[derive(Debug, Clone)]
pub struct CallObs {
    pub command: String,
    pub is_error: bool,
    pub exit_code: Option<i32>,
    /// Hash of normalised output (stdout+stderr as sent).
    pub output_hash: String,
    /// Streak id, if the call failed.
    pub streak_id: Option<u64>,
}

/// Per-turn struggle detector state.
#[derive(Debug, Clone, Default)]
pub struct StruggleState {
    pub cfg: StruggleConfig,
    window: Vec<CallObs>,
    fired: HashSet<StruggleKind>,
    seen_ok_outputs: HashSet<String>,
    since_novel: usize,
    undos: usize,
}

const WINDOW: usize = 8;

pub fn is_undo(cmd: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(^|[;&|]\s*|\s)(git\s+checkout\s+--(\s|$)|git\s+restore\b|git\s+stash\b|git\s+reset\s+--hard\b|git\s+revert\b|git\s+clean\b|patch\s+(.*\s)?-R\b)",
        )
        .unwrap()
    })
    .is_match(cmd.trim_start())
}

impl StruggleState {
    pub fn new(cfg: StruggleConfig) -> Self {
        StruggleState {
            cfg,
            ..Default::default()
        }
    }

    /// Start a new turn.
    pub fn reset(&mut self) {
        let cfg = self.cfg;
        *self = StruggleState::new(cfg);
    }

    /// Feed one call; returns kinds that fire now. `is_reported_streak`
    /// says whether a given streak id was already reported (suppression).
    pub fn on_call(
        &mut self,
        obs: CallObs,
        is_reported_streak: impl Fn(u64) -> bool,
    ) -> Vec<StruggleKind> {
        if !self.cfg.enabled {
            return vec![];
        }
        let mut out = vec![];
        if is_undo(&obs.command) {
            self.undos += 1;
        }
        if !obs.is_error && !self.seen_ok_outputs.contains(&obs.output_hash) {
            self.seen_ok_outputs.insert(obs.output_hash.clone());
            self.since_novel = 0;
        } else {
            self.since_novel += 1;
        }
        self.window.push(obs);
        if self.window.len() > WINDOW {
            self.window.remove(0);
        }

        // Suppression: every failing call in the window belongs to a
        // reported streak (and there is at least one failing call).
        let failing: Vec<&CallObs> = self.window.iter().filter(|c| c.is_error).collect();
        let covered = !failing.is_empty()
            && failing
                .iter()
                .all(|c| c.streak_id.map(&is_reported_streak).unwrap_or(false));

        // retry_loop
        if !self.fired.contains(&StruggleKind::RetryLoop) {
            let last = self.window.last().unwrap();
            let lt = tokens(&last.command);
            let similar: Vec<&CallObs> = self
                .window
                .iter()
                .filter(|c| jaccard(&tokens(&c.command), &lt) >= 0.8)
                .collect();
            if similar.len() >= self.cfg.retry_n.max(1) {
                let errs = similar.iter().filter(|c| c.is_error).count();
                let mut seen: BTreeSet<&str> = BTreeSet::new();
                let mut dup = 0;
                for c in &similar {
                    if !seen.insert(c.output_hash.as_str()) {
                        dup += 1;
                    }
                }
                if (errs >= 2 || dup >= 1) && !covered {
                    self.fired.insert(StruggleKind::RetryLoop);
                    out.push(StruggleKind::RetryLoop);
                }
            }
        }
        // no_progress (only if retry_loop has not fired this turn)
        if !self.fired.contains(&StruggleKind::NoProgress)
            && !self.fired.contains(&StruggleKind::RetryLoop)
            && self.cfg.noprogress_n > 0
            && self.since_novel >= self.cfg.noprogress_n
            && !covered
        {
            self.fired.insert(StruggleKind::NoProgress);
            out.push(StruggleKind::NoProgress);
        }
        // undo_edit (independent of streaks)
        if !self.fired.contains(&StruggleKind::UndoEdit)
            && self.cfg.undo_n > 0
            && self.undos >= self.cfg.undo_n
        {
            self.fired.insert(StruggleKind::UndoEdit);
            out.push(StruggleKind::UndoEdit);
        }
        out
    }

    pub fn fired(&self) -> &HashSet<StruggleKind> {
        &self.fired
    }
}

/// Hash used for "identical output" comparisons.
pub fn output_hash(stdout: &str, stderr: &str) -> String {
    crate::util::sha256_hex(normalise(&format!("{stdout}\n--\n{stderr}"), None).as_bytes())[..16]
        .to_string()
}

// ---------------------------------------------------------------- frustration

#[derive(Debug, Clone)]
pub struct Frustration {
    words: Vec<Regex>,
    phrases: Vec<String>,
}

const CORRECTION_PREFIXES: &[&str] = &["no,", "nope,", "i said", "i meant", "again:"];

impl Frustration {
    pub fn from_patterns(text: &str) -> Self {
        let mut words = vec![];
        let mut phrases = vec![];
        for line in text.lines() {
            let p = line.trim();
            if p.is_empty() || p.starts_with('#') {
                continue;
            }
            let p = p.to_lowercase();
            if p.contains(' ') || !p.chars().all(|c| c.is_alphanumeric()) {
                phrases.push(normalise_apostrophes(&p));
            } else {
                words.push(Regex::new(&format!(r"\b{}\b", regex::escape(&p))).unwrap());
            }
        }
        Frustration { words, phrases }
    }

    /// Lexeme / phrase match.
    pub fn matches(&self, line: &str) -> bool {
        let l = normalise_apostrophes(&line.to_lowercase());
        self.words.iter().any(|w| w.is_match(&l))
            || self.phrases.iter().any(|p| phrase_match(&l, p))
    }

    pub fn is_correction(line: &str) -> bool {
        let l = line.trim().to_lowercase();
        l.len() <= 200 && CORRECTION_PREFIXES.iter().any(|p| l.starts_with(p))
    }
}

/// Phrase match on word boundaries at both ends of the phrase.
fn phrase_match(hay: &str, phrase: &str) -> bool {
    let mut start = 0;
    while let Some(i) = hay[start..].find(phrase) {
        let a = start + i;
        let b = a + phrase.len();
        let before_ok = a == 0 || !hay[..a].chars().next_back().unwrap().is_alphanumeric();
        let after_ok = b == hay.len() || {
            let c = hay[b..].chars().next().unwrap();
            !(c.is_alphanumeric() || c == '-')
        };
        if before_ok && after_ok {
            return true;
        }
        start = a + phrase.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
    }
    false
}

fn normalise_apostrophes(s: &str) -> String {
    s.replace(['\u{2019}', '\u{2018}'], "'")
}

/// Per-session state for the frustration heuristic.
#[derive(Debug, Clone, Default)]
pub struct FrustrationState {
    /// Completed agent turns.
    pub completed_turns: u32,
    /// Turn index of the last interview (any kind).
    pub last_interview_turn: Option<u32>,
    /// (turn, was a short correction or match) for recent user lines.
    recent: Vec<(u32, bool)>,
}

impl FrustrationState {
    /// Evaluate a user line that starts turn `turn`. Returns true if the
    /// harness should set `pending_frustration`.
    pub fn evaluate(&mut self, f: &Frustration, line: &str, turn: u32) -> bool {
        let lexical = f.matches(line);
        let correction = Frustration::is_correction(line);
        let prev_flag = self
            .recent
            .iter()
            .rev()
            .any(|(t, flag)| *flag && turn.saturating_sub(*t) <= 2 && *t < turn);
        let repeated = correction && prev_flag;
        self.recent.push((turn, lexical || correction));
        if self.recent.len() > 4 {
            self.recent.remove(0);
        }
        if self.completed_turns == 0 {
            return false;
        }
        if !(lexical || repeated) {
            return false;
        }
        // cooldown: none if an interview ran in the previous turn or this one
        if let Some(t) = self.last_interview_turn
            && turn.saturating_sub(t) <= 1
        {
            return false;
        }
        true
    }

    pub fn interview_ran(&mut self, turn: u32) {
        self.last_interview_turn = Some(turn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f() -> Frustration {
        Frustration::from_patterns(include_str!("../prompts/frustration_patterns.txt"))
    }

    #[test]
    fn every_pattern_matches_itself() {
        let text = include_str!("../prompts/frustration_patterns.txt");
        let f = f();
        for l in text
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        {
            assert!(f.matches(&format!("well {l} now")), "{l}");
        }
    }

    #[test]
    fn innocuous_text_does_not_match() {
        let f = f();
        for s in [
            "this is a wrong-way street",
            "please list the files",
            "shitake mushrooms",
            "the damnation of faust",
            "seriousness matters",
            "it works now, thanks",
        ] {
            assert!(!f.matches(s), "{s}");
        }
        assert!(f.matches("Ugh, still broken"));
        assert!(f.matches("That’s wrong"));
    }

    #[test]
    fn heuristic_needs_a_completed_turn_and_respects_cooldown() {
        let f = f();
        let mut st = FrustrationState::default();
        assert!(!st.evaluate(&f, "this is wrong", 0));
        st.completed_turns = 1;
        assert!(st.evaluate(&f, "this is wrong", 1));
        st.interview_ran(1);
        st.completed_turns = 2;
        assert!(!st.evaluate(&f, "ugh", 2));
        st.completed_turns = 3;
        assert!(st.evaluate(&f, "ugh", 3));
    }

    #[test]
    fn repeated_correction() {
        let f = f();
        let mut st = FrustrationState {
            completed_turns: 1,
            ..Default::default()
        };
        assert!(!st.evaluate(&f, "no, the other directory", 1));
        st.completed_turns = 2;
        assert!(st.evaluate(&f, "I said the other directory", 2));
    }

    #[test]
    fn streak_rules() {
        let mut s = StreakState::new(BackstopConfig::default());
        assert!(!s.on_call(CallClass::Accumulating).fire);
        assert!(!s.on_call(CallClass::Accumulating).fire);
        assert!(s.on_call(CallClass::Accumulating).fire);
        assert!(!s.on_call(CallClass::Immediate).fire);
        s.on_call(CallClass::Ok);
        assert!(s.on_call(CallClass::Immediate).fire);
        s.on_call(CallClass::Ok);
        s.on_call(CallClass::Accumulating);
        assert!(s.model_report("fb_1").is_ok());
        assert!(!s.on_call(CallClass::Immediate).fire);
        assert_eq!(s.model_report("fb_2"), Err("fb_1".into()));
    }

    fn obs(cmd: &str, err: bool, out: &str, sid: Option<u64>) -> CallObs {
        CallObs {
            command: cmd.into(),
            is_error: err,
            exit_code: Some(if err { 1 } else { 0 }),
            output_hash: out.into(),
            streak_id: sid,
        }
    }

    #[test]
    fn retry_loop_fires_and_edit_test_loop_does_not() {
        let mut s = StruggleState::new(StruggleConfig::default());
        assert!(
            s.on_call(obs("make x", true, "a", Some(1)), |_| false)
                .is_empty()
        );
        assert!(
            s.on_call(obs("make x", true, "a", Some(1)), |_| false)
                .is_empty()
        );
        assert_eq!(
            s.on_call(obs("make x", true, "a", Some(1)), |_| false),
            vec![StruggleKind::RetryLoop]
        );
        let mut s = StruggleState::new(StruggleConfig::default());
        for i in 0..6 {
            let fired = s.on_call(obs("cargo test", false, &format!("out{i}"), None), |_| {
                false
            });
            assert!(fired.is_empty());
        }
    }

    #[test]
    fn retry_loop_suppressed_when_covered() {
        let mut s = StruggleState::new(StruggleConfig::default());
        for _ in 0..3 {
            assert!(
                s.on_call(obs("make x", true, "a", Some(1)), |_| true)
                    .is_empty()
            );
        }
    }

    #[test]
    fn undo_edit() {
        let mut s = StruggleState::new(StruggleConfig::default());
        assert!(
            s.on_call(obs("git checkout -- a.rs", false, "1", None), |_| false)
                .is_empty()
        );
        assert_eq!(
            s.on_call(obs("git restore b.rs", false, "2", None), |_| false),
            vec![StruggleKind::UndoEdit]
        );
        assert!(!is_undo("git checkout main"));
        assert!(is_undo("cd x && git reset --hard HEAD"));
    }

    #[test]
    fn no_progress() {
        let mut s = StruggleState::new(StruggleConfig::default());
        let mut fired = vec![];
        let cmds = [
            "ls", "pwd", "id", "date", "uname", "df", "du", "env", "who", "uptime", "hostname",
        ];
        for c in cmds {
            fired.extend(s.on_call(obs(c, false, "same", None), |_| false));
        }
        assert_eq!(fired, vec![StruggleKind::NoProgress]);
    }
}
