//! Server-sent-event streaming for the Messages API: an SSE reader and an
//! accumulator that rebuilds the same message body a non-streaming call
//! returns (text, tool_use input from `partial_json`, thinking + signature).

use super::ApiError;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::BufRead;

/// Read an SSE stream, calling `on_data` with each event's `data` payload.
/// Handles CRLF, `:` comments, multi-line data and an unterminated last event.
pub fn read_sse(
    mut r: impl BufRead,
    mut on_data: impl FnMut(&str) -> Result<(), ApiError>,
) -> Result<(), ApiError> {
    let mut data: Vec<String> = vec![];
    let mut line = String::new();
    loop {
        line.clear();
        let n = r
            .read_line(&mut line)
            .map_err(|e| ApiError::Transport(format!("stream read: {e}")))?;
        let l = line.trim_end_matches(['\n', '\r']);
        if n == 0 || l.is_empty() {
            if !data.is_empty() {
                on_data(&data.join("\n"))?;
                data.clear();
            }
            if n == 0 {
                return Ok(());
            }
        } else if let Some(v) = l.strip_prefix("data:") {
            data.push(v.strip_prefix(' ').unwrap_or(v).to_string());
        }
    }
}

#[derive(Default)]
pub struct StreamAccumulator {
    message: Option<Value>,
    blocks: BTreeMap<usize, Value>,
    partial_json: BTreeMap<usize, String>,
    usage: Map<String, Value>,
    stop: Map<String, Value>,
    done: bool,
}

fn stream_error(e: &Value) -> ApiError {
    ApiError::Other(format!(
        "stream error: {}: {}",
        e["type"].as_str().unwrap_or("unknown"),
        e["message"].as_str().unwrap_or("")
    ))
}

impl StreamAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply one event payload; `on_text` sees each text delta as it arrives.
    pub fn feed(&mut self, data: &str, on_text: &mut dyn FnMut(&str)) -> Result<(), ApiError> {
        let ev: Value = serde_json::from_str(data)
            .map_err(|e| ApiError::Other(format!("bad stream event: {e}")))?;
        let idx = ev["index"].as_u64().unwrap_or(0) as usize;
        match ev["type"].as_str().unwrap_or("") {
            "message_start" => {
                let m = ev["message"].clone();
                if let Some(u) = m["usage"].as_object() {
                    self.usage = u.clone();
                }
                self.message = Some(m);
            }
            "content_block_start" => {
                self.blocks.insert(idx, ev["content_block"].clone());
            }
            "content_block_delta" => self.delta(idx, &ev["delta"], on_text),
            "message_delta" => {
                if let Some(d) = ev["delta"].as_object() {
                    self.stop.extend(d.clone());
                }
                if let Some(u) = ev["usage"].as_object() {
                    self.usage.extend(u.clone());
                }
            }
            "message_stop" => self.done = true,
            "error" => return Err(stream_error(&ev["error"])),
            _ => {} // ping, content_block_stop, future event types
        }
        Ok(())
    }

    fn delta(&mut self, idx: usize, d: &Value, on_text: &mut dyn FnMut(&str)) {
        let Some(block) = self.blocks.get_mut(&idx) else {
            return;
        };
        let append = |block: &mut Value, key: &str, s: &str| {
            let cur = block[key].as_str().unwrap_or("").to_string();
            block[key] = Value::String(cur + s);
        };
        match d["type"].as_str().unwrap_or("") {
            "text_delta" => {
                let t = d["text"].as_str().unwrap_or("");
                append(block, "text", t);
                on_text(t);
            }
            "input_json_delta" => self
                .partial_json
                .entry(idx)
                .or_default()
                .push_str(d["partial_json"].as_str().unwrap_or("")),
            "thinking_delta" => append(block, "thinking", d["thinking"].as_str().unwrap_or("")),
            "signature_delta" => append(block, "signature", d["signature"].as_str().unwrap_or("")),
            "citations_delta" => {
                if !block["citations"].is_array() {
                    block["citations"] = json!([]);
                }
                if let Some(a) = block["citations"].as_array_mut() {
                    a.push(d["citation"].clone());
                }
            }
            _ => {}
        }
    }

    /// The assembled response body. Errors if the stream ended before
    /// `message_stop` (a truncated reply must not be mistaken for a full one).
    pub fn finish(mut self) -> Result<Value, ApiError> {
        let mut msg = self
            .message
            .take()
            .filter(|_| self.done)
            .ok_or_else(|| ApiError::Transport("stream ended before message_stop".into()))?;
        for (idx, json) in std::mem::take(&mut self.partial_json) {
            let input = if json.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&json)
                    .map_err(|e| ApiError::Other(format!("bad tool input JSON in stream: {e}")))?
            };
            if let Some(b) = self.blocks.get_mut(&idx) {
                b["input"] = input;
            }
        }
        msg["content"] = Value::Array(self.blocks.into_values().collect());
        msg["usage"] = Value::Object(self.usage);
        for (k, v) in self.stop {
            msg[k] = v;
        }
        Ok(msg)
    }
}

/// Build the SSE bytes for a message (tests): text and tool input are cut
/// into `chunk`-sized deltas.
pub fn encode_sse(msg: &Value, chunk: usize) -> String {
    let chunk = chunk.max(1);
    let mut out = String::new();
    let mut ev = |name: &str, v: Value| out.push_str(&format!("event: {name}\ndata: {v}\n\n"));
    let mut start = msg.clone();
    start["content"] = json!([]);
    start["stop_reason"] = Value::Null;
    start["usage"] = json!({"input_tokens": msg["usage"]["input_tokens"], "output_tokens": 1});
    ev(
        "message_start",
        json!({"type": "message_start", "message": start}),
    );
    let pieces = |s: &str| -> Vec<String> {
        let cs: Vec<char> = s.chars().collect();
        cs.chunks(chunk).map(|c| c.iter().collect()).collect()
    };
    for (i, b) in msg["content"].as_array().into_iter().flatten().enumerate() {
        let mut empty = b.clone();
        let deltas: Vec<Value> = match b["type"].as_str().unwrap_or("") {
            "text" => {
                empty["text"] = json!("");
                pieces(b["text"].as_str().unwrap_or(""))
                    .into_iter()
                    .map(|t| json!({"type": "text_delta", "text": t}))
                    .collect()
            }
            "tool_use" => {
                empty["input"] = json!({});
                pieces(&b["input"].to_string())
                    .into_iter()
                    .map(|t| json!({"type": "input_json_delta", "partial_json": t}))
                    .collect()
            }
            _ => vec![],
        };
        ev(
            "content_block_start",
            json!({"type": "content_block_start", "index": i, "content_block": empty}),
        );
        ev("ping", json!({"type": "ping"}));
        for d in deltas {
            ev(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": i, "delta": d}),
            );
        }
        ev(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": i}),
        );
    }
    ev(
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": msg["stop_reason"], "stop_sequence": null},
               "usage": {"output_tokens": msg["usage"]["output_tokens"]}}),
    );
    ev("message_stop", json!({"type": "message_stop"}));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::fake;

    fn run(sse: &str) -> Result<(Value, String), ApiError> {
        let mut acc = StreamAccumulator::new();
        let mut seen = String::new();
        read_sse(sse.as_bytes(), |d| acc.feed(d, &mut |t| seen.push_str(t)))?;
        Ok((acc.finish()?, seen))
    }

    #[test]
    fn text_and_tool_use_roundtrip() {
        let mut m = fake::tool_use(&[("t1", "bash_tool", json!({"command": "ls -la"}))]);
        m["content"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!({"type": "text", "text": "héllo wörld"}));
        let (got, seen) = run(&encode_sse(&m, 3)).unwrap();
        assert_eq!(got["content"], m["content"]);
        assert_eq!(got["stop_reason"], "tool_use");
        assert_eq!(got["usage"]["output_tokens"], 5);
        assert_eq!(seen, "héllo wörld");
    }

    #[test]
    fn truncated_stream_is_an_error() {
        let full = encode_sse(&fake::text("hi"), 1);
        let cut = &full[..full.rfind("event: message_stop").unwrap()];
        assert!(matches!(run(cut), Err(ApiError::Transport(_))));
    }

    #[test]
    fn error_event_surfaces() {
        let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        let e = run(sse).unwrap_err().to_string();
        assert!(e.contains("overloaded_error"), "{e}");
    }

    #[test]
    fn thinking_signature_and_empty_tool_input() {
        let sse = [
            r#"{"type":"message_start","message":{"id":"m","role":"assistant","content":[],"usage":{"input_tokens":4}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hm"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig=="}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t","name":"bash_tool","input":{}}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}"#,
            r#"{"type":"message_stop"}"#,
        ]
        .iter()
        .map(|d| format!("data: {d}\r\n\r\n"))
        .collect::<String>();
        let (got, seen) = run(&sse).unwrap();
        assert_eq!(
            got["content"][0],
            json!({"type": "thinking", "thinking": "hm", "signature": "sig=="})
        );
        assert_eq!(got["content"][1]["input"], json!({}));
        assert_eq!(got["usage"], json!({"input_tokens": 4, "output_tokens": 9}));
        assert_eq!(seen, "");
    }
}
