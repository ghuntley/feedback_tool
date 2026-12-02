//! Shared harness for integration tests: builds an Agent over a temp data
//! dir with a planted fake secret, any MessagesClient and captured output.
#![allow(dead_code)]

use feedback_tool::agent::{Agent, AgentInit, Mode};
use feedback_tool::api::{ApiError, MessagesClient, ScriptedClient, fake};
use feedback_tool::config::Config;
use feedback_tool::prompts::Prompts;
use feedback_tool::record::Recorder;
use feedback_tool::record::db::Db;
use feedback_tool::redact::Redactor;
use feedback_tool::tools::bash::{BashConfig, BashSession};
use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Fake keys shaped like real ones; they must never reach disk. Split with
/// `concat!` so secret scanners do not flag this file.
pub const PLANTED_KEY: &str = concat!("sk-ant-", "api03-", "PLANTEDtestKEY0123456789abcdefXYZ");
pub const PLANTED_GH: &str = concat!("gh", "p_", "PLANTEDghTOKEN0123456789abcdefghijABCD");

#[derive(Clone, Default)]
pub struct Out(pub Arc<Mutex<Vec<u8>>>);

impl Write for Out {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Out {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

pub struct H {
    pub dir: tempfile::TempDir,
    pub work: PathBuf,
    pub agent: Agent,
    pub out: Out,
    pub rec: Arc<Recorder>,
}

impl H {
    pub fn db(&self) -> Db {
        Db::open(&self.dir.path().join("data/feedback.db")).unwrap()
    }
    pub fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }
    pub fn count(&self, sql: &str) -> i64 {
        self.db().conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }
    pub fn events(&self) -> Vec<(String, String, String)> {
        let db = self.db();
        let mut st = db
            .conn
            .prepare("SELECT feedback_id, trigger, diagnosis_status FROM events ORDER BY ts, rowid")
            .unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

pub fn build(client: Arc<dyn MessagesClient>, tweak: impl FnOnce(&mut Config)) -> H {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut cfg = Config::for_tests(&data);
    cfg.drain_secs = 5;
    tweak(&mut cfg);
    let redactor = Redactor::from_vars(
        vec![("ANTHROPIC_API_KEY".to_string(), PLANTED_KEY.to_string())],
        Some(dir.path().display().to_string()),
    );
    let rec = Arc::new(
        Recorder::open(&data, "s_test", redactor, true, Some(cfg.csv_path.clone())).unwrap(),
    );
    let bash = BashSession::new(BashConfig::new(
        work.clone(),
        vec![("PATH".into(), std::env::var("PATH").unwrap())],
    ))
    .unwrap();
    let out = Out::default();
    let agent = Agent::new(AgentInit {
        cfg,
        prompts: Prompts::load(None).unwrap(),
        mode: Mode::Chat,
        kind: "chat".into(),
        client,
        rec: rec.clone(),
        bash,
        env_static: json!({"os": "linux"}),
        pitfalls: None,
        out: Box::new(out.clone()),
    });
    H {
        dir,
        work,
        agent,
        out,
        rec,
    }
}

/// Subagent router: prefill (max_tokens 512) and diagnosis requests.
pub fn good_sub(req: &Value) -> Result<Value, ApiError> {
    assert!(
        req.get("tools").is_none(),
        "subagent requests carry no tools"
    );
    assert_eq!(req["output_config"]["format"]["type"], "json_schema");
    if req["max_tokens"] == 512 {
        Ok(fake::json_text(
            &json!({"problem_prefill": "The build kept failing because cargo was missing."}),
        ))
    } else {
        Ok(fake::json_text(&fake::diagnosis()))
    }
}

pub fn scripted(main: Vec<Value>) -> Arc<ScriptedClient> {
    Arc::new(ScriptedClient::queue(main, good_sub))
}

pub fn feedback_call(id: &str, summary: &str, failed: &[&str]) -> Value {
    fake::tool_use(&[(
        id,
        "feedback_tool",
        json!({"summary": summary, "failed_tool_use_ids": failed,
               "attempted_fixes": "retried", "suspected_cause": "missing tool"}),
    )])
}

/// Every byte the harness persisted under the data dir.
pub fn persisted_bytes(dir: &std::path::Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((p.clone(), std::fs::read(&p).unwrap()));
            }
        }
    }
    out
}

pub fn assert_no_secret(dir: &std::path::Path, needles: &[&str]) {
    let files = persisted_bytes(dir);
    assert!(!files.is_empty());
    for (p, bytes) in files {
        let hay = String::from_utf8_lossy(&bytes);
        for n in needles {
            assert!(
                !hay.contains(n),
                "{} contains a planted secret",
                p.display()
            );
        }
    }
}
