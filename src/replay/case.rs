//! Replay cases: recorded events with a transcript.

use crate::record::db::Db;
use crate::record::transcript::TranscriptView;
use serde_json::Value;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct Case {
    pub feedback_id: String,
    pub session_id: String,
    pub turn: i64,
    pub user_prompt: String,
    pub cwd: String,
    pub history: Vec<Value>,
    pub desired_outcome: Option<String>,
    pub problem: String,
    pub fingerprints: Vec<String>,
    pub recorded_version: String,
    pub original_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    DesiredOutcome,
    All,
    Event(String),
}

pub fn build_cases(
    db: &Db,
    sel: &Selector,
    with_history: bool,
) -> anyhow::Result<(Vec<Case>, Vec<String>)> {
    let mut cases = vec![];
    let mut skipped = vec![];
    for fid in db.event_ids()? {
        if let Selector::Event(want) = sel
            && &fid != want
        {
            continue;
        }
        let Some(e) = db.get_event(&fid)? else {
            continue;
        };
        let Some(sess) = db.get_session(&e.session_id)? else {
            continue;
        };
        if sess.kind != "chat" {
            continue;
        }
        let iv = db.get_interview(&fid)?;
        let desired = iv
            .as_ref()
            .and_then(|i| i.desired_outcome.clone())
            .filter(|d| !d.is_empty());
        if *sel == Selector::DesiredOutcome && desired.is_none() {
            continue;
        }
        let Some(path) = sess
            .transcript_path
            .clone()
            .filter(|p| Path::new(p).exists())
        else {
            skipped.push(format!("{fid}: transcript missing or purged"));
            continue;
        };
        let view = TranscriptView::load(Path::new(&path))?;
        let Some(ul) = view.user_line(e.turn_start) else {
            skipped.push(format!("{fid}: turn {} not in transcript", e.turn_start));
            continue;
        };
        let cwd = ul["cwd"].as_str().unwrap_or("").to_string();
        let problem = iv
            .as_ref()
            .and_then(|i| i.problem_user.clone())
            .unwrap_or_else(|| {
                iv.as_ref()
                    .map(|i| i.problem_prefill.clone())
                    .unwrap_or_default()
            });
        let mut fps: Vec<String> = db
            .event_calls(&fid, "failing")?
            .into_iter()
            .filter_map(|c| c.fingerprint_id)
            .collect();
        fps.dedup();
        cases.push(Case {
            feedback_id: fid.clone(),
            session_id: e.session_id.clone(),
            turn: e.turn_start,
            user_prompt: ul["text"].as_str().unwrap_or(&e.user_prompt).to_string(),
            cwd,
            history: if with_history {
                view.history_before_turn(e.turn_start)
            } else {
                vec![]
            },
            desired_outcome: desired,
            problem,
            fingerprints: fps,
            recorded_version: sess.prompt_version.clone(),
            original_digest: super::grade::digest_transcript(&view, e.turn_start),
        });
    }
    Ok((cases, skipped))
}
