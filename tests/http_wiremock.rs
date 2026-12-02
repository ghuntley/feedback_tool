//! The real HTTP client against a wiremock Messages API: headers, retries,
//! and a full agent turn (tool loop + feedback_tool + subagent) over HTTP.

mod common;
use common::*;
use feedback_tool::api::http::HttpClient;
use feedback_tool::api::{ApiError, MessagesClient, fake};
use feedback_tool::repl::ScriptedSource;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const KEY: &str = "test-key-not-real";

fn server() -> (tokio::runtime::Runtime, MockServer) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let s = rt.block_on(MockServer::start());
    (rt, s)
}

fn client(s: &MockServer) -> HttpClient {
    let mut c = HttpClient::new(&s.uri(), KEY, "2026-10-21").unwrap();
    c.base_backoff = Duration::from_millis(10);
    c
}

fn received(rt: &tokio::runtime::Runtime, s: &MockServer) -> Vec<Request> {
    rt.block_on(s.received_requests()).unwrap()
}

struct Seq(Mutex<VecDeque<ResponseTemplate>>);
impl Respond for Seq {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request")
    }
}

#[test]
fn sends_headers_and_parses_body() {
    let (rt, s) = server();
    rt.block_on(
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", KEY))
            .and(header("anthropic-version", "2026-10-21"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fake::text("hi")))
            .mount(&s),
    );
    let r = client(&s)
        .create(&json!({"model": "m", "max_tokens": 5, "messages": []}))
        .unwrap();
    assert_eq!(r.text(), "hi");
    assert_eq!(r.attempts, 1);
    assert_eq!(r.input_tokens(), Some(10));
}

#[test]
fn retries_overload_and_rate_limit_then_succeeds() {
    let (rt, s) = server();
    let seq = Seq(Mutex::new(VecDeque::from(vec![
        ResponseTemplate::new(529).set_body_string("overloaded"),
        ResponseTemplate::new(429)
            .insert_header("retry-after", "0")
            .set_body_string("slow down"),
        ResponseTemplate::new(200).set_body_json(fake::text("ok")),
    ])));
    rt.block_on(Mock::given(method("POST")).respond_with(seq).mount(&s));
    let r = client(&s).create(&json!({})).unwrap();
    assert_eq!((r.attempts, r.text().as_str()), (3, "ok"));
}

#[test]
fn client_errors_are_not_retried_and_retries_are_bounded() {
    let (rt, s) = server();
    rt.block_on(
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_string("{\"error\":\"bad\"}"))
            .expect(1)
            .mount(&s),
    );
    let e = client(&s).create(&json!({})).unwrap_err();
    assert_eq!(e.status(), Some(400));
    rt.block_on(s.verify());

    let (rt, s) = server();
    rt.block_on(
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&s),
    );
    let e = client(&s).create(&json!({})).unwrap_err();
    assert!(matches!(e, ApiError::Http { status: 503, .. }));
    assert_eq!(received(&rt, &s).len(), 3);
}

#[test]
fn transport_error_when_unreachable() {
    let mut c = HttpClient::new("http://127.0.0.1:9", KEY, "v").unwrap();
    c.base_backoff = Duration::from_millis(1);
    assert!(matches!(c.create(&json!({})), Err(ApiError::Transport(_))));
}

/// Main conversation scripted in order; subagent calls answered by schema.
struct Api {
    main: Mutex<VecDeque<Value>>,
}
impl Respond for Api {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let out = if body.get("tools").is_some() {
            self.main
                .lock()
                .unwrap()
                .pop_front()
                .expect("main script exhausted")
        } else {
            good_sub(&body).unwrap()
        };
        ResponseTemplate::new(200).set_body_json(out)
    }
}

#[test]
fn full_turn_over_http_with_feedback_and_diagnosis() {
    let (rt, s) = server();
    let api = Api {
        main: Mutex::new(VecDeque::from(vec![
            fake::bash("toolu_1", "cargo-missing-xyz build"),
            feedback_call(
                "toolu_2",
                "cargo-missing-xyz is not installed",
                &["toolu_1"],
            ),
            fake::text("cargo-missing-xyz is not available here."),
        ])),
    };
    rt.block_on(
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(api)
            .mount(&s),
    );
    let mut h = build(Arc::new(client(&s)), |_| {});
    h.agent
        .user_turn("build the project", &mut ScriptedSource::new(&[]));
    h.agent.shutdown("exit");

    let reqs: Vec<Value> = received(&rt, &s)
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    let main: Vec<&Value> = reqs.iter().filter(|r| r.get("tools").is_some()).collect();
    let sub: Vec<&Value> = reqs.iter().filter(|r| r.get("tools").is_none()).collect();
    assert_eq!(main.len(), 3);
    // backstop (exit 127) + the model's own report on the same streak
    // collapse into one row; the model is told it was already recorded
    assert_eq!(sub.len(), 1);
    assert_eq!(sub[0]["model"], "claude-haiku-5-5");
    let tr = &main[1]["messages"].as_array().unwrap().last().unwrap()["content"][0];
    assert_eq!(tr["is_error"], true);
    assert!(tr["content"].as_str().unwrap().contains("exit_code: 127"));
    let fb = main[2]["messages"].as_array().unwrap().last().unwrap()["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        fb.starts_with("already recorded for this streak (id fb_"),
        "{fb}"
    );
    let ev = h.events();
    assert_eq!(ev.len(), 1);
    assert_eq!(
        (ev[0].1.as_str(), ev[0].2.as_str()),
        ("harness_backstop", "ok")
    );
    let csv = std::fs::read_to_string(h.data().join("feedback.csv")).unwrap();
    assert!(csv.contains("command_not_found"));
    assert!(csv.contains(&ev[0].0));
}

#[test]
fn diagnosis_server_error_is_recorded_as_api_error() {
    let (rt, s) = server();
    let main = Mutex::new(VecDeque::from(vec![
        fake::bash("t1", "no-such-command-xyz"),
        fake::text("missing"),
    ]));
    struct Flaky(Mutex<VecDeque<Value>>);
    impl Respond for Flaky {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            if body.get("tools").is_some() {
                ResponseTemplate::new(200)
                    .set_body_json(self.0.lock().unwrap().pop_front().unwrap())
            } else {
                ResponseTemplate::new(500).set_body_string("boom")
            }
        }
    }
    rt.block_on(
        Mock::given(method("POST"))
            .respond_with(Flaky(main))
            .mount(&s),
    );
    let mut h = build(Arc::new(client(&s)), |_| {});
    h.agent.user_turn("run", &mut ScriptedSource::new(&[]));
    let ev = h.events();
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].2, "api_error");
}

fn sse_template(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

#[test]
fn streaming_sends_stream_true_and_rebuilds_the_message() {
    use feedback_tool::api::stream::encode_sse;
    let (rt, s) = server();
    let mut msg = fake::tool_use(&[("t1", "bash_tool", json!({"command": "echo hi"}))]);
    msg["content"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"type": "text", "text": "Running it now."}));
    rt.block_on(
        Mock::given(method("POST"))
            .respond_with(sse_template(encode_sse(&msg, 4)))
            .mount(&s),
    );
    let mut seen = String::new();
    let r = client(&s)
        .stream("main", &json!({"model": "m", "messages": []}), &mut |t| {
            seen.push_str(t)
        })
        .unwrap();
    assert_eq!(seen, "Running it now.");
    assert_eq!(r.body["content"], msg["content"]);
    assert_eq!(r.stop_reason(), "tool_use");
    let sent: Value = serde_json::from_slice(&received(&rt, &s)[0].body).unwrap();
    assert_eq!(sent["stream"], true);
}

#[test]
fn streaming_error_event_and_early_close_are_errors_not_partial_replies() {
    use feedback_tool::api::stream::encode_sse;
    let (rt, s) = server();
    let full = encode_sse(&fake::text("complete reply"), 3);
    let cut = full[..full.rfind("event: message_delta").unwrap()].to_string();
    let overloaded = format!(
        "{}event: error\ndata: {}\n\n",
        &full[..full.find("event: content_block_delta").unwrap()],
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}})
    );
    let seq = Seq(Mutex::new(VecDeque::from(vec![
        sse_template(cut),
        sse_template(overloaded),
    ])));
    rt.block_on(Mock::given(method("POST")).respond_with(seq).mount(&s));
    let c = client(&s);
    let e = c.stream("main", &json!({}), &mut |_| {}).unwrap_err();
    assert!(matches!(e, ApiError::Transport(_)), "{e}");
    let e = c.stream("main", &json!({}), &mut |_| {}).unwrap_err();
    assert!(e.to_string().contains("overloaded_error"), "{e}");
}

/// A whole chat turn over real SSE: text streams to the terminal once, the
/// streamed tool_use runs bash, and its result goes back in the next request.
#[test]
fn streamed_agent_turn_runs_tools_and_prints_text_once() {
    use feedback_tool::api::stream::encode_sse;
    let (rt, s) = server();
    let mut first = fake::bash("toolu_1", "echo streamed-ok");
    first["content"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"type": "text", "text": "Let me check."}));
    let seq = Seq(Mutex::new(VecDeque::from(vec![
        sse_template(encode_sse(&first, 5)),
        sse_template(encode_sse(&fake::text("All good: streamed-ok."), 5)),
    ])));
    rt.block_on(Mock::given(method("POST")).respond_with(seq).mount(&s));
    let mut h = build(Arc::new(client(&s)), |c| c.stream = true);
    h.agent
        .user_turn("say streamed-ok", &mut ScriptedSource::new(&[]));
    let out = h.out.text();
    assert_eq!(out.matches("Let me check.").count(), 1, "{out}");
    assert_eq!(out.matches("All good: streamed-ok.").count(), 1, "{out}");
    let reqs: Vec<Value> = received(&rt, &s)
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert!(reqs.iter().all(|r| r["stream"] == true));
    let tr = &reqs[1]["messages"].as_array().unwrap().last().unwrap()["content"][0];
    assert_eq!(tr["tool_use_id"], "toolu_1");
    assert!(tr["content"].as_str().unwrap().contains("streamed-ok"));
}
