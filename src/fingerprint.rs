//! Failure fingerprints: deterministic normalisation, command heads and
//! error classes. The same `normalise` is used by the struggle detectors.

use regex::Regex;
use std::sync::OnceLock;

fn masks() -> &'static [(Regex, &'static str)] {
    static M: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    M.get_or_init(|| {
        vec![
            (Regex::new(r#""[^"\n]*"|'[^'\n]*'"#).unwrap(), "<str>"),
            (
                Regex::new(r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
                    .unwrap(),
                "<uuid>",
            ),
            (Regex::new(r"(~|/)[^\s:,;)'\x22]*").unwrap(), "<path>"),
            (Regex::new(r"\b[0-9a-f]{7,}\b").unwrap(), "<hex>"),
            (Regex::new(r"\d+").unwrap(), "<n>"),
            (Regex::new(r"[ \t]+").unwrap(), " "),
        ]
    })
}

/// Lowercase, mask quoted strings, UUIDs, paths, hex, numbers; collapse
/// whitespace; trim. Idempotent.
pub fn normalise(s: &str, home: Option<&str>) -> String {
    let mut out = s.to_lowercase();
    if let Some(h) = home.filter(|h| h.len() > 1) {
        out = out.replace(&h.to_lowercase(), "~");
    }
    for (re, rep) in masks() {
        out = if *rep == "<hex>" {
            // all-digit runs are numbers, not hashes: keep them stable as <n>
            re.replace_all(&out, |c: &regex::Captures| {
                if c[0].bytes().all(|b| b.is_ascii_digit()) {
                    "<n>".to_string()
                } else {
                    "<hex>".to_string()
                }
            })
            .into_owned()
        } else {
            re.replace_all(&out, *rep).into_owned()
        };
    }
    out.trim().to_string()
}

const WRAPPERS: &[&[&str]] = &[
    &["devenv", "shell", "--"],
    &["nix", "develop", "-c"],
    &["nix", "develop", "--command"],
    &["nix-shell", "--run"],
];
const SKIP: &[&str] = &["sudo", "env", "time", "command", "exec", "nohup"];
const WITH_SUB: &[&str] = &["git", "cargo", "nix", "docker", "npm", "gh"];

/// First token of the first simple command, skipping assignments, common
/// prefixes and wrappers, plus the subcommand for multiplexing tools.
pub fn command_head(cmd: &str) -> String {
    let first_line = cmd.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut toks: Vec<String> = first_line
        .split_whitespace()
        .map(|t| t.trim_matches(|c| c == '"' || c == '\'').to_string())
        .collect();
    loop {
        let before = toks.len();
        // `cd dir &&` prefix
        if toks.len() >= 3 && toks[0] == "cd" && toks[2] == "&&" {
            toks.drain(..3);
        }
        while let Some(t) = toks.first() {
            if SKIP.contains(&t.as_str()) || is_assignment(t) {
                toks.remove(0);
            } else {
                break;
            }
        }
        for w in WRAPPERS {
            if toks.len() > w.len() && toks.iter().zip(w.iter()).all(|(a, b)| a == b) {
                toks.drain(..w.len());
            }
        }
        if toks.len() == before {
            break;
        }
    }
    let Some(first) = toks.first() else {
        return String::new();
    };
    let first = first
        .split(['|', ';', '&', '(', ')'])
        .next()
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string();
    if WITH_SUB.contains(&first.as_str())
        && let Some(sub) = toks.iter().skip(1).find(|t| !t.starts_with('-'))
        && sub
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return format!("{first} {sub}");
    }
    first
}

fn is_assignment(t: &str) -> bool {
    match t.split_once('=') {
        Some((k, _)) => {
            !k.is_empty()
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !k.starts_with(|c: char| c.is_ascii_digit())
        }
        None => false,
    }
}

/// Exit class of a failing call.
pub fn exit_class(outcome: &str, exit_code: Option<i32>) -> String {
    match outcome {
        "timeout" | "output_limit" | "session_died" | "spawn_error" | "invalid_input" => {
            outcome.to_string()
        }
        _ => match exit_code {
            Some(127) => "127".into(),
            Some(126) => "126".into(),
            _ => "other".into(),
        },
    }
}

fn key_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)error|failed|not found|denied|no such|cannot|unable").unwrap()
    })
}

/// `exit class|normalised key stderr line` (key part max 120 chars).
pub fn error_class(
    outcome: &str,
    exit_code: Option<i32>,
    stderr: &str,
    home: Option<&str>,
) -> String {
    let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    let key = lines
        .iter()
        .find(|l| key_line_re().is_match(l))
        .or(lines.last())
        .copied()
        .unwrap_or("");
    let mut norm = normalise(key, home);
    if norm.len() > 120 {
        let mut end = 120;
        while !norm.is_char_boundary(end) {
            end -= 1;
        }
        norm.truncate(end);
    }
    format!("{}|{}", exit_class(outcome, exit_code), norm)
}

pub fn fingerprint_id(error_class: &str, command_head: &str) -> String {
    crate::util::sha256_hex(format!("{error_class}|{command_head}").as_bytes())[..16].to_string()
}

/// Token set for Jaccard comparisons (struggle detectors).
pub fn tokens(cmd: &str) -> std::collections::BTreeSet<String> {
    normalise(cmd, None)
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

pub fn jaccard(
    a: &std::collections::BTreeSet<String>,
    b: &std::collections::BTreeSet<String>,
) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    inter / union
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heads() {
        assert_eq!(command_head("cargo build --release"), "cargo build");
        assert_eq!(command_head("FOO=1 sudo env cargo test"), "cargo test");
        assert_eq!(command_head("cd /x && git push origin main"), "git push");
        assert_eq!(command_head("devenv shell -- cargo build"), "cargo build");
        assert_eq!(command_head("nix develop -c make all"), "make");
        assert_eq!(command_head("/usr/bin/ls -la"), "ls");
        assert_eq!(command_head("git -C x status"), "git x");
        assert_eq!(command_head(""), "");
    }

    #[test]
    fn same_problem_same_fingerprint() {
        let a = error_class(
            "nonzero",
            Some(127),
            "bash: line 1: cargo: command not found",
            None,
        );
        let b = error_class(
            "nonzero",
            Some(127),
            "bash: line 7: cargo: command not found",
            None,
        );
        assert_eq!(a, b);
        let p1 = error_class("nonzero", Some(1), "permission denied: /home/x/a.sh", None);
        let p2 = error_class("nonzero", Some(1), "permission denied: /home/x/b.sh", None);
        assert_eq!(p1, p2);
        assert_ne!(
            fingerprint_id(&a, "cargo build"),
            fingerprint_id(&a, "cargo test")
        );
        let t = error_class("timeout", None, "", None);
        assert!(t.starts_with("timeout|"));
    }

    #[test]
    fn normalise_masks() {
        let n = normalise(
            "Error at 2026-12-02 in \"foo bar\" 0xdeadbeef1 /tmp/x.rs:12",
            None,
        );
        assert!(!n.contains("foo bar"));
        assert!(!n.contains("12"));
        assert!(n.contains("<path>"));
    }

    #[test]
    fn jaccard_works() {
        let a = tokens("cargo build --release");
        let b = tokens("cargo build --release");
        assert_eq!(jaccard(&a, &b), 1.0);
        let c = tokens("ls");
        assert!(jaccard(&a, &c) < 0.8);
    }
}
