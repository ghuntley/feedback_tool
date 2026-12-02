//! Anthropic Messages API client: a small trait, an HTTP implementation and
//! a scripted fake for tests.

pub mod http;
pub mod stream;

use serde_json::Value;
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct ApiResponse {
    pub body: Value,
    pub http_status: u16,
    pub latency_ms: u64,
    pub attempts: u32,
}

impl ApiResponse {
    pub fn stop_reason(&self) -> &str {
        self.body["stop_reason"].as_str().unwrap_or("")
    }
    pub fn content(&self) -> Value {
        self.body
            .get("content")
            .cloned()
            .unwrap_or(Value::Array(vec![]))
    }
    pub fn input_tokens(&self) -> Option<i64> {
        self.body["usage"]["input_tokens"].as_i64()
    }
    pub fn output_tokens(&self) -> Option<i64> {
        self.body["usage"]["output_tokens"].as_i64()
    }
    /// Concatenated text blocks.
    pub fn text(&self) -> String {
        self.body["content"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ApiError {
    #[error("HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("transport: {0}")]
    Transport(String),
    #[error("{0}")]
    Other(String),
}

impl ApiError {
    pub fn status(&self) -> Option<u16> {
        match self {
            ApiError::Http { status, .. } => Some(*status),
            _ => None,
        }
    }
}

pub trait MessagesClient: Send + Sync {
    fn create(&self, request: &Value) -> Result<ApiResponse, ApiError>;

    /// `create`, tagged with who is asking (`main`, `diagnosis`, `prefill`,
    /// `grader`, `analyst`, ...) so a metering wrapper can attribute usage.
    fn call(&self, _role: &str, request: &Value) -> Result<ApiResponse, ApiError> {
        self.create(request)
    }

    /// Like `call`, but text deltas are handed to `on_text` as they arrive.
    /// The default delivers the whole text at once.
    fn stream(
        &self,
        role: &str,
        request: &Value,
        on_text: &mut dyn FnMut(&str),
    ) -> Result<ApiResponse, ApiError> {
        let r = self.call(role, request)?;
        let t = r.text();
        if !t.is_empty() {
            on_text(&t);
        }
        Ok(r)
    }
}

/// Scripted fake: returns queued responses in order, records requests.
/// A closure can route by request (e.g. main vs subagent).
pub struct ScriptedClient {
    #[allow(clippy::type_complexity)]
    router: Mutex<Box<dyn FnMut(&Value) -> Result<Value, ApiError> + Send>>,
    pub requests: Mutex<Vec<Value>>,
}

impl ScriptedClient {
    pub fn new(f: impl FnMut(&Value) -> Result<Value, ApiError> + Send + 'static) -> Self {
        ScriptedClient {
            router: Mutex::new(Box::new(f)),
            requests: Mutex::new(vec![]),
        }
    }

    /// Main-conversation responses in order; subagent calls (no `tools`)
    /// answered by `sub`.
    pub fn queue(
        main: Vec<Value>,
        mut sub: impl FnMut(&Value) -> Result<Value, ApiError> + Send + 'static,
    ) -> Self {
        let mut main = std::collections::VecDeque::from(main);
        Self::new(move |req| {
            if req.get("tools").is_some() {
                main.pop_front()
                    .ok_or_else(|| ApiError::Other("script exhausted".into()))
            } else {
                sub(req)
            }
        })
    }

    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

impl MessagesClient for ScriptedClient {
    fn create(&self, request: &Value) -> Result<ApiResponse, ApiError> {
        self.requests.lock().unwrap().push(request.clone());
        let body = (self.router.lock().unwrap())(request)?;
        Ok(ApiResponse {
            body,
            http_status: 200,
            latency_ms: 1,
            attempts: 1,
        })
    }
}

/// Helpers to build fake responses.
pub mod fake {
    use serde_json::{Value, json};

    pub fn text(t: &str) -> Value {
        json!({"id": "msg_fake", "type": "message", "role": "assistant", "stop_reason": "end_turn",
               "content": [{"type": "text", "text": t}], "usage": {"input_tokens": 10, "output_tokens": 5}})
    }

    pub fn tool_use(calls: &[(&str, &str, Value)]) -> Value {
        let content: Vec<Value> = calls
            .iter()
            .map(|(id, name, input)| json!({"type": "tool_use", "id": id, "name": name, "input": input}))
            .collect();
        json!({"id": "msg_fake", "type": "message", "role": "assistant", "stop_reason": "tool_use",
               "content": content, "usage": {"input_tokens": 10, "output_tokens": 5}})
    }

    pub fn bash(id: &str, cmd: &str) -> Value {
        tool_use(&[(id, "bash_tool", json!({"command": cmd}))])
    }

    pub fn json_text(v: &Value) -> Value {
        text(&v.to_string())
    }

    pub fn diagnosis() -> Value {
        json!({"category": "command_not_found", "root_cause_hypothesis": "tool missing from PATH",
               "evidence": "exit 127", "agent_claim_assessment": "consistent",
               "fix_target": "environment_setup", "suggested_fix": "install it", "confidence": "high"})
    }
}
