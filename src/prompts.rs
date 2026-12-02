//! Prompt files: embedded at compile time, overridable at runtime with
//! `FEEDBACK_TOOL_PROMPTS_DIR`. `prompt_version` hashes what is actually used.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const FILES: &[(&str, &str)] = &[
    ("system.md", include_str!("../prompts/system.md")),
    ("bash_tool.md", include_str!("../prompts/bash_tool.md")),
    (
        "feedback_tool.md",
        include_str!("../prompts/feedback_tool.md"),
    ),
    (
        "feedback_subagent.md",
        include_str!("../prompts/feedback_subagent.md"),
    ),
    (
        "feedback_prefill.md",
        include_str!("../prompts/feedback_prefill.md"),
    ),
    ("grader.md", include_str!("../prompts/grader.md")),
    ("compaction.md", include_str!("../prompts/compaction.md")),
    ("analyst.md", include_str!("../prompts/analyst.md")),
    (
        "frustration_patterns.txt",
        include_str!("../prompts/frustration_patterns.txt"),
    ),
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompts {
    pub texts: BTreeMap<String, String>,
}

impl Prompts {
    pub fn embedded() -> Self {
        Prompts {
            texts: FILES
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    /// Embedded files, with any file present in `dir` overriding.
    pub fn with_dir(dir: &Path) -> std::io::Result<Self> {
        let mut p = Self::embedded();
        for (name, _) in FILES {
            let path = dir.join(name);
            if path.exists() {
                p.texts
                    .insert(name.to_string(), std::fs::read_to_string(path)?);
            }
        }
        Ok(p)
    }

    pub fn load(dir: Option<&Path>) -> std::io::Result<Self> {
        match dir {
            Some(d) => Self::with_dir(d),
            None => Ok(Self::embedded()),
        }
    }

    pub fn from_json(s: &str) -> serde_json::Result<Self> {
        Ok(Prompts {
            texts: serde_json::from_str(s)?,
        })
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(&self.texts).unwrap()
    }

    pub fn get(&self, name: &str) -> &str {
        self.texts.get(name).map(|s| s.trim_end()).unwrap_or("")
    }

    /// First 16 hex of SHA-256 over all texts (name-ordered).
    pub fn version(&self) -> String {
        let mut buf = Vec::new();
        for (k, v) in &self.texts {
            buf.extend_from_slice(k.as_bytes());
            buf.push(0);
            buf.extend_from_slice(v.as_bytes());
            buf.push(0);
        }
        crate::util::sha256_hex(&buf)[..16].to_string()
    }

    pub fn system(&self) -> &str {
        self.get("system.md")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_changes_with_text() {
        let a = Prompts::embedded();
        let mut b = a.clone();
        b.texts.insert("system.md".into(), "x".into());
        assert_ne!(a.version(), b.version());
        assert_eq!(a.version().len(), 16);
        assert_eq!(Prompts::from_json(&a.to_json()).unwrap(), a);
    }
    #[test]
    fn dir_override() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("system.md"), "custom").unwrap();
        let p = Prompts::with_dir(d.path()).unwrap();
        assert_eq!(p.system(), "custom");
        assert!(!p.get("bash_tool.md").is_empty());
    }
}
