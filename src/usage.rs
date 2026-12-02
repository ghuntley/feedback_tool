//! Per-call token usage: a metering `MessagesClient` wrapper that writes one
//! row per API call (any role: main, diagnosis, prefill, grader, analyst,
//! replay), and the roll-up with estimated list-price cost.

use crate::api::{ApiError, ApiResponse, MessagesClient};
use crate::record::db::Db;
use rusqlite::params;
use serde_json::Value;
use std::fmt::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub struct Metered {
    inner: Arc<dyn MessagesClient>,
    db: Mutex<Db>,
    session_id: Option<String>,
    source: String,
    warned: AtomicBool,
}

impl Metered {
    /// `source` names the command (`chat`, `analyze`, `replay`, `eval`).
    pub fn new(
        inner: Arc<dyn MessagesClient>,
        db_path: &Path,
        session_id: Option<String>,
        source: &str,
    ) -> rusqlite::Result<Self> {
        Ok(Metered {
            inner,
            db: Mutex::new(Db::open(db_path)?),
            session_id,
            source: source.to_string(),
            warned: AtomicBool::new(false),
        })
    }

    fn record(&self, role: &str, request: &Value, res: &Result<ApiResponse, ApiError>) {
        let u = |r: &ApiResponse, k: &str| r.body["usage"][k].as_i64().unwrap_or(0);
        let (model, i, o, cw, cr, latency, status) = match res {
            Ok(r) => (
                r.body["model"].as_str().or(request["model"].as_str()),
                u(r, "input_tokens"),
                u(r, "output_tokens"),
                u(r, "cache_creation_input_tokens"),
                u(r, "cache_read_input_tokens"),
                Some(r.latency_ms as i64),
                "ok".to_string(),
            ),
            Err(e) => (
                request["model"].as_str(),
                0,
                0,
                0,
                0,
                None,
                format!(
                    "error:{}",
                    e.status().map_or("transport".into(), |s| s.to_string())
                ),
            ),
        };
        let r = self.db.lock().unwrap().conn.execute(
            "INSERT INTO usage (ts, session_id, source, role, model, input_tokens, output_tokens,
                                cache_creation_tokens, cache_read_tokens, latency_ms, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                crate::util::now_rfc3339(),
                self.session_id,
                self.source,
                role,
                model.unwrap_or("unknown"),
                i,
                o,
                cw,
                cr,
                latency,
                status
            ],
        );
        if let Err(e) = r
            && !self.warned.swap(true, Ordering::SeqCst)
        {
            eprintln!("[feedback_tool] usage metering failed: {e}");
        }
    }
}

impl MessagesClient for Metered {
    fn create(&self, request: &Value) -> Result<ApiResponse, ApiError> {
        self.call("unknown", request)
    }

    fn call(&self, role: &str, request: &Value) -> Result<ApiResponse, ApiError> {
        let res = self.inner.call(role, request);
        self.record(role, request, &res);
        res
    }

    fn stream(
        &self,
        role: &str,
        request: &Value,
        on_text: &mut dyn FnMut(&str),
    ) -> Result<ApiResponse, ApiError> {
        let res = self.inner.stream(role, request, on_text);
        self.record(role, request, &res);
        res
    }
}

/// USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_read: f64,
}

/// Anthropic list prices effective 2026-11-09 (5-minute cache writes).
/// `long_prompt` is a prompt over 100k tokens, which Haiku 5.5 prices higher.
pub fn price(model: &str, long_prompt: bool) -> Option<Price> {
    let p = |input, output, cache_write, cache_read| {
        Some(Price {
            input,
            output,
            cache_write,
            cache_read,
        })
    };
    match model {
        m if m.starts_with("claude-opus-5-5") => p(4.0, 20.0, 5.0, 0.20),
        m if m.starts_with("claude-haiku-5-5") && long_prompt => p(0.50, 2.50, 0.625, 0.05),
        m if m.starts_with("claude-haiku-5-5") => p(0.10, 0.50, 0.125, 0.01),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageRow {
    pub model: String,
    pub role: String,
    pub calls: i64,
    pub errors: i64,
    pub input: i64,
    pub output: i64,
    pub cache_write: i64,
    pub cache_read: i64,
    /// `None` when the model has no known price.
    pub cost_usd: Option<f64>,
}

pub const LONG_PROMPT_TOKENS: i64 = 100_000;

/// Roll up usage by model and role, optionally from `since` (RFC 3339) and
/// for one session.
pub fn rollup(
    db: &Db,
    since: Option<&str>,
    session: Option<&str>,
) -> rusqlite::Result<Vec<UsageRow>> {
    let mut st = db.conn.prepare(
        "SELECT model, role,
                (input_tokens + cache_creation_tokens + cache_read_tokens) > ?3 AS long_prompt,
                count(*), sum(status != 'ok'),
                sum(input_tokens), sum(output_tokens), sum(cache_creation_tokens), sum(cache_read_tokens)
         FROM usage
         WHERE ts >= coalesce(?1, '') AND session_id IS coalesce(?2, session_id)
         GROUP BY model, role, long_prompt ORDER BY model, role",
    )?;
    let raw = st
        .query_map(params![since, session, LONG_PROMPT_TOKENS], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
                UsageRow {
                    calls: r.get(3)?,
                    errors: r.get(4)?,
                    input: r.get(5)?,
                    output: r.get(6)?,
                    cache_write: r.get(7)?,
                    cache_read: r.get(8)?,
                    ..Default::default()
                },
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut rows: Vec<UsageRow> = vec![];
    for (model, role, long, r) in raw {
        let cost = price(&model, long).map(|p| cost(&p, &r));
        match rows.iter_mut().find(|x| x.model == model && x.role == role) {
            Some(x) => {
                x.calls += r.calls;
                x.errors += r.errors;
                x.input += r.input;
                x.output += r.output;
                x.cache_write += r.cache_write;
                x.cache_read += r.cache_read;
                x.cost_usd = match (x.cost_usd, cost) {
                    (Some(a), Some(b)) => Some(a + b),
                    _ => None,
                };
            }
            None => rows.push(UsageRow {
                model,
                role,
                cost_usd: cost,
                ..r
            }),
        }
    }
    Ok(rows)
}

pub fn cost(p: &Price, r: &UsageRow) -> f64 {
    (r.input as f64 * p.input
        + r.output as f64 * p.output
        + r.cache_write as f64 * p.cache_write
        + r.cache_read as f64 * p.cache_read)
        / 1_000_000.0
}

pub fn render(rows: &[UsageRow]) -> String {
    if rows.is_empty() {
        return "usage: no API calls recorded\n".into();
    }
    let mut s =
        String::from("usage (tokens per model and role; cost is an estimate at list price)\n");
    let _ = writeln!(
        s,
        "{:<17} {:<10} {:>6} {:>5} {:>10} {:>9} {:>9} {:>9} {:>10}",
        "model", "role", "calls", "errs", "input", "output", "cache_w", "cache_r", "est USD"
    );
    let mut total = (0i64, 0i64, 0i64, 0.0f64, true);
    for r in rows {
        let _ = writeln!(
            s,
            "{:<17} {:<10} {:>6} {:>5} {:>10} {:>9} {:>9} {:>9} {:>10}",
            r.model,
            r.role,
            r.calls,
            r.errors,
            r.input,
            r.output,
            r.cache_write,
            r.cache_read,
            r.cost_usd.map_or("?".into(), |c| format!("{c:.4}"))
        );
        total.0 += r.calls;
        total.1 += r.input + r.cache_write + r.cache_read;
        total.2 += r.output;
        match r.cost_usd {
            Some(c) => total.3 += c,
            None => total.4 = false,
        }
    }
    let _ = writeln!(
        s,
        "total: {} calls, {} tokens in, {} out, est USD {}{}",
        total.0,
        total.1,
        total.2,
        format!("{:.4}", total.3),
        if total.4 {
            ""
        } else {
            " (excludes models with no known price)"
        }
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ScriptedClient, fake};
    use serde_json::json;

    fn metered(dir: &Path, session: Option<&str>) -> Metered {
        let inner = Arc::new(ScriptedClient::new(|req| {
            if req["model"] == "claude-bad" {
                return Err(ApiError::Http {
                    status: 400,
                    body: "no".into(),
                });
            }
            let mut m = fake::text("ok");
            m["usage"] = json!({"input_tokens": 1000, "output_tokens": 200,
                                 "cache_read_input_tokens": 500, "cache_creation_input_tokens": 100});
            Ok(m)
        }));
        Metered::new(
            inner,
            &dir.join("feedback.db"),
            session.map(str::to_string),
            "test",
        )
        .unwrap()
    }

    #[test]
    fn records_every_call_and_prices_it() {
        let d = tempfile::tempdir().unwrap();
        let c = metered(d.path(), Some("s1"));
        c.call("main", &json!({"model": "claude-opus-5-5"}))
            .unwrap();
        c.call("main", &json!({"model": "claude-opus-5-5"}))
            .unwrap();
        c.call("diagnosis", &json!({"model": "claude-haiku-5-5"}))
            .unwrap();
        c.call("diagnosis", &json!({"model": "claude-bad"}))
            .unwrap_err();
        let db = Db::open(&d.path().join("feedback.db")).unwrap();
        let rows = rollup(&db, None, None).unwrap();
        assert_eq!(rows.len(), 3);
        let opus = rows.iter().find(|r| r.model == "claude-opus-5-5").unwrap();
        assert_eq!((opus.calls, opus.input, opus.output), (2, 2000, 400));
        // 2000*4 + 400*20 + 200*5 + 1000*0.20 = 17_200 per million
        assert!((opus.cost_usd.unwrap() - 0.0172).abs() < 1e-9, "{opus:?}");
        let bad = rows.iter().find(|r| r.model == "claude-bad").unwrap();
        assert_eq!((bad.calls, bad.errors, bad.cost_usd), (1, 1, None));
        assert!(render(&rows).contains("claude-haiku-5-5"));
        assert_eq!(rollup(&db, None, Some("nope")).unwrap().len(), 0);
        assert_eq!(rollup(&db, Some("9999"), None).unwrap().len(), 0);
    }

    #[test]
    fn haiku_long_prompts_cost_more() {
        let short = price("claude-haiku-5-5", false).unwrap();
        let long = price("claude-haiku-5-5", true).unwrap();
        assert!(long.input > short.input && long.output > short.output);
        assert_eq!(
            price("claude-opus-5-5", true),
            price("claude-opus-5-5", false)
        );
        assert_eq!(price("gpt-whatever", false), None);
    }
}
