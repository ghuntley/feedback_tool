//! Redactor: replaces known secret literals and secret-shaped patterns.
//!
//! Runs inside the Recorder on every string before it reaches disk, and on
//! every payload sent to the subagent. Best effort, not a guarantee.

use regex::Regex;
use std::sync::OnceLock;

#[derive(Debug, Clone, Default)]
pub struct Redactor {
    /// (env var name, literal value), longest value first.
    literals: Vec<(String, String)>,
    home: Option<String>,
}

fn secret_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(key|token|secret|passw(or)?d|credential|auth|cookie|session|private)")
            .unwrap()
    })
}

struct Pattern {
    re: Regex,
    label: &'static str,
}

fn patterns() -> &'static [Pattern] {
    static P: OnceLock<Vec<Pattern>> = OnceLock::new();
    P.get_or_init(|| {
        let mk = |re: &str, label| Pattern {
            re: Regex::new(re).unwrap(),
            label,
        };
        vec![
            mk(
                r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
                "PRIVATE_KEY",
            ),
            mk(r"sk-ant-[A-Za-z0-9_-]{8,}", "ANTHROPIC_KEY"),
            mk(r"gh[pousr]_[A-Za-z0-9]{36,}", "GITHUB_TOKEN"),
            mk(r"github_pat_[A-Za-z0-9_]{20,}", "GITHUB_TOKEN"),
            mk(r"AKIA[0-9A-Z]{16}", "AWS_KEY_ID"),
            mk(
                r"(?i)authorization:\s*(bearer|basic|token)\s+\S+",
                "AUTH_HEADER",
            ),
            mk(
                r"(?i)\b(api[_-]?key|token|secret|passw(or)?d)\b\s*[=:]\s*\S+",
                "SECRET_ASSIGNMENT",
            ),
            mk(r"://[^/\s:@\[]+:[^/\s@]+@", "URL_USERINFO"),
        ]
    })
}

impl Redactor {
    /// Build from the process environment.
    pub fn from_env() -> Self {
        Self::from_vars(std::env::vars(), std::env::var("HOME").ok())
    }

    /// Build from explicit `(name, value)` pairs (tests, replay).
    pub fn from_vars(
        vars: impl IntoIterator<Item = (String, String)>,
        home: Option<String>,
    ) -> Self {
        let mut literals: Vec<(String, String)> = vars
            .into_iter()
            .filter(|(k, v)| {
                v.len() >= 6 && (k == "ANTHROPIC_API_KEY" || secret_name_re().is_match(k))
            })
            .collect();
        literals.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
        literals.dedup_by(|a, b| a.1 == b.1);
        Redactor {
            literals,
            home: home.filter(|h| h.len() > 1),
        }
    }

    /// Redact `s`, returning the text and the number of replacements.
    pub fn redact(&self, s: &str) -> (String, usize) {
        let mut out = s.to_string();
        let mut n = 0;
        for (name, value) in &self.literals {
            let c = out.matches(value.as_str()).count();
            if c > 0 {
                n += c;
                out = out.replace(value.as_str(), &format!("[REDACTED:{name}]"));
            }
        }
        for p in patterns() {
            let c = p.re.find_iter(&out).count();
            if c > 0 {
                n += c;
                let repl = if p.label == "URL_USERINFO" {
                    "://[REDACTED:URL_USERINFO]@".to_string()
                } else {
                    format!("[REDACTED:{}]", p.label)
                };
                out = p.re.replace_all(&out, regex::NoExpand(&repl)).into_owned();
            }
        }
        (out, n)
    }

    pub fn redact_str(&self, s: &str) -> String {
        self.redact(s).0
    }

    /// `$HOME` -> `~` for paths and command text.
    pub fn tilde(&self, s: &str) -> String {
        match &self.home {
            Some(h) => s.replace(h.as_str(), "~"),
            None => s.to_string(),
        }
    }

    /// Redact every string inside a JSON value in place; returns count.
    pub fn redact_json(&self, v: &mut serde_json::Value) -> usize {
        use serde_json::Value;
        match v {
            Value::String(s) => {
                let (r, n) = self.redact(s);
                if n > 0 {
                    *s = r;
                }
                n
            }
            Value::Array(a) => a.iter_mut().map(|x| self.redact_json(x)).sum(),
            Value::Object(o) => o.values_mut().map(|x| self.redact_json(x)).sum(),
            _ => 0,
        }
    }

    pub fn literal_values(&self) -> impl Iterator<Item = &str> {
        self.literals.iter().map(|(_, v)| v.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r() -> Redactor {
        Redactor::from_vars(
            vec![
                (
                    "ANTHROPIC_API_KEY".into(),
                    "sk-ant-api03-abcdefghijkl".into(),
                ),
                ("MY_TOKEN".into(), "supersecretvalue".into()),
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("SHORT_KEY".into(), "abc".into()),
            ],
            Some("/home/geoff".into()),
        )
    }

    #[test]
    fn literals_and_patterns() {
        let (s, n) = r().redact("key=sk-ant-api03-abcdefghijkl and supersecretvalue");
        assert!(!s.contains("abcdefghijkl"));
        assert!(!s.contains("supersecretvalue"));
        assert!(n >= 2);
        let (s, _) = r().redact("ghp_0123456789012345678901234567890123456789");
        assert_eq!(s, "[REDACTED:GITHUB_TOKEN]");
        let (s, _) = r().redact("curl https://bob:hunter2@example.com/x");
        assert!(!s.contains("hunter2"));
        let (s, _) = r().redact("Authorization: Bearer abc.def");
        assert!(!s.contains("abc.def"));
        let (s, _) = r().redact("run --password=hunter2 now");
        assert!(!s.contains("hunter2"));
        let (s, _) = r().redact("AKIAABCDEFGHIJKLMNOP");
        assert_eq!(s, "[REDACTED:AWS_KEY_ID]");
    }

    #[test]
    fn short_and_non_secret_vars_ignored() {
        let (s, n) = r().redact("abc /usr/bin:/bin");
        assert_eq!(s, "abc /usr/bin:/bin");
        assert_eq!(n, 0);
    }

    #[test]
    fn pem_block() {
        let pem = "x\n-----BEGIN RSA PRIVATE KEY-----\nMIIB\nzzz\n-----END RSA PRIVATE KEY-----\ny";
        let (s, _) = r().redact(pem);
        assert_eq!(s, "x\n[REDACTED:PRIVATE_KEY]\ny");
    }

    #[test]
    fn tilde() {
        assert_eq!(r().tilde("/home/geoff/proj"), "~/proj");
    }
}
