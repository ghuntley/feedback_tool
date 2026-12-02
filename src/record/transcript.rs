//! JSONL transcripts: writer and `TranscriptView` reader.

use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

pub struct TranscriptWriter {
    file: File,
    pub path: PathBuf,
    seq: i64,
}

impl TranscriptWriter {
    pub fn create(path: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        Ok(TranscriptWriter {
            file,
            path: path.to_path_buf(),
            seq: 0,
        })
    }

    pub fn next_seq(&self) -> i64 {
        self.seq + 1
    }

    /// Append a record (already redacted). Adds `seq` and `ts`.
    pub fn append(&mut self, mut rec: Value, ts: &str) -> std::io::Result<i64> {
        self.seq += 1;
        if let Value::Object(o) = &mut rec {
            o.insert("seq".into(), json!(self.seq));
            o.insert("ts".into(), json!(ts));
        }
        let ty = rec["type"].as_str().unwrap_or("").to_string();
        let mut line = serde_json::to_string(&rec).unwrap();
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        self.file.flush()?;
        if matches!(ty.as_str(), "tool_exec" | "feedback_event" | "session_end") {
            self.file.sync_data()?;
        }
        Ok(self.seq)
    }
}

/// Read-only view over a transcript.
#[derive(Debug, Clone, Default)]
pub struct TranscriptView {
    pub records: Vec<Value>,
}

impl TranscriptView {
    /// Load; a truncated or unparsable line is ignored.
    pub fn load(path: &Path) -> std::io::Result<Self> {
        let f = File::open(path)?;
        let mut records = vec![];
        for line in BufReader::new(f).split(b'\n') {
            let line = line?;
            if let Ok(v) = serde_json::from_slice::<Value>(&line) {
                records.push(v);
            }
        }
        Ok(TranscriptView { records })
    }

    pub fn from_records(records: Vec<Value>) -> Self {
        TranscriptView { records }
    }

    pub fn range(&self, seq_start: i64, seq_end: i64) -> impl Iterator<Item = &Value> {
        self.records.iter().filter(move |r| {
            let s = r["seq"].as_i64().unwrap_or(0);
            s >= seq_start && s <= seq_end
        })
    }

    pub fn of_type<'a>(&'a self, ty: &'a str) -> impl Iterator<Item = &'a Value> + 'a {
        self.records.iter().filter(move |r| r["type"] == ty)
    }

    /// Rebuild the `messages` array of conversation `conv` as it was sent
    /// in the last `api_request` with `seq <= upto` (concatenated deltas).
    pub fn messages(&self, conv: &str, upto: i64) -> Vec<Value> {
        let mut out = vec![];
        for r in self.records.iter() {
            if r["seq"].as_i64().unwrap_or(0) > upto {
                break;
            }
            if r["type"] == "api_request"
                && r["conv"] == conv
                && let Some(a) = r["new_messages"].as_array()
            {
                // a compaction replaces the whole history
                if r["reset"] == true {
                    out.clear();
                }
                out.extend(a.iter().cloned());
            }
        }
        out
    }

    /// Messages of the main conversation before the user line of `turn`.
    pub fn history_before_turn(&self, turn: i64) -> Vec<Value> {
        let start = self
            .of_type("user_line")
            .find(|r| r["turn"].as_i64() == Some(turn))
            .and_then(|r| r["seq"].as_i64())
            .unwrap_or(i64::MAX);
        let mut msgs = self.messages("main", start);
        // the main conv's last delta may lack the final assistant reply of the
        // previous turn; add it from the last main response before `start`.
        if let Some(resp) = self.records.iter().rfind(|r| {
            r["type"] == "api_response"
                && r["conv"] == "main"
                && r["seq"].as_i64().unwrap_or(0) < start
        }) && let Some(c) = resp.get("content")
            && msgs
                .last()
                .map(|m| m["role"] != "assistant")
                .unwrap_or(false)
        {
            msgs.push(json!({"role": "assistant", "content": c}));
        }
        // a dangling tool_use without results cannot be replayed
        while msgs
            .last()
            .map(|m| {
                m["role"] == "assistant"
                    && m["content"]
                        .as_array()
                        .map(|a| a.iter().any(|b| b["type"] == "tool_use"))
                        .unwrap_or(false)
            })
            .unwrap_or(false)
        {
            msgs.pop();
        }
        msgs
    }

    pub fn user_line(&self, turn: i64) -> Option<&Value> {
        self.of_type("user_line")
            .find(|r| r["turn"].as_i64() == Some(turn))
    }
}

/// Drop `thinking` / `redacted_thinking` blocks from assistant messages.
///
/// Their signatures are bound to the conversation (system prompt and prior
/// turns) they were produced in, so replaying them under a different prompt is
/// rejected with HTTP 400. Replay therefore seeds history without them, for
/// every arm. A message left with no blocks gets a placeholder text block so
/// roles still alternate.
pub fn strip_thinking(messages: &mut [Value]) {
    for m in messages.iter_mut() {
        let Some(blocks) = m.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let before = blocks.len();
        blocks.retain(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")));
        if blocks.is_empty() && before > 0 {
            blocks.push(json!({"type": "text", "text": "(no visible content)"}));
        }
    }
}

/// Compute deltas: given the full message list and how many were already
/// recorded, return the new ones.
pub fn delta(messages: &[Value], already: usize) -> Vec<Value> {
    messages[already.min(messages.len())..].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_request_replaces_earlier_history() {
        let rec = |seq: i64, reset: bool, msgs: Vec<Value>| json!({"seq": seq, "type": "api_request", "conv": "main", "reset": reset, "new_messages": msgs});
        let v = TranscriptView::from_records(vec![
            rec(1, false, vec![json!({"role": "user", "content": "a"})]),
            rec(2, false, vec![json!({"role": "assistant", "content": "b"})]),
            rec(
                3,
                true,
                vec![json!({"role": "user", "content": "summary+c"})],
            ),
            rec(4, false, vec![json!({"role": "assistant", "content": "d"})]),
        ]);
        assert_eq!(v.messages("main", 2).len(), 2);
        let after: Vec<_> = v
            .messages("main", 10)
            .iter()
            .map(|m| m["content"].clone())
            .collect();
        assert_eq!(after, vec![json!("summary+c"), json!("d")]);
    }

    #[test]
    fn strip_thinking_removes_only_thinking_blocks() {
        let mut m = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "x", "signature": "sig"},
                {"type": "redacted_thinking", "data": "d"},
                {"type": "text", "text": "answer"},
                {"type": "tool_use", "id": "t", "name": "bash_tool", "input": {}}
            ]}),
            json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "only", "signature": "s"}]}),
        ];
        strip_thinking(&mut m);
        assert_eq!(m[0]["content"], "hi");
        let kinds: Vec<_> = m[1]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].clone())
            .collect();
        assert_eq!(kinds, vec![json!("text"), json!("tool_use")]);
        assert_eq!(m[2]["content"][0]["text"], "(no visible content)");
    }
}
