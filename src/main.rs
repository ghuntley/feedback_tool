use anyhow::Context;
use clap::{Parser, Subcommand};
use feedback_tool::agent::{Agent, AgentInit, Control, Mode};
use feedback_tool::api::MessagesClient;
use feedback_tool::api::http::HttpClient;
use feedback_tool::config::Config;
use feedback_tool::prompts::Prompts;
use feedback_tool::record::Recorder;
use feedback_tool::record::db::Db;
use feedback_tool::redact::Redactor;
use feedback_tool::repl::{LineSource, ReadResult, RustylineSource, StdinSource, stdin_is_tty};
use feedback_tool::tools::bash::{BashConfig, BashSession};
use feedback_tool::*;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "feedback_tool",
    version,
    about = "Chat CLI with bash_tool and a self-diagnosing feedback_tool"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    #[command(flatten)]
    chat: ChatArgs,
}

#[derive(clap::Args, Default, Clone)]
struct ChatArgs {
    /// Ask before every bash command (FEEDBACK_TOOL_CONFIRM=ask).
    #[arg(long, global = true)]
    confirm: bool,
    /// Disable exit-code backstops (FEEDBACK_TOOL_BACKSTOP=0).
    #[arg(long, global = true)]
    no_backstop: bool,
    /// Run the diagnosis inline instead of in the background.
    #[arg(long, global = true)]
    feedback_sync: bool,
    /// Wait for whole replies instead of streaming them (FEEDBACK_TOOL_STREAM=0).
    #[arg(long, global = true)]
    no_stream: bool,
    /// Main model (FEEDBACK_TOOL_MODEL).
    #[arg(long, global = true)]
    model: Option<String>,
    /// Echo piped input lines (scripted sessions).
    #[arg(long, global = true)]
    echo: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Interactive chat (default).
    Chat,
    /// Rank problems and propose prompt changes; --by-version prints the metric.
    Analyze {
        #[arg(long)]
        since: Option<String>,
        #[arg(long, default_value_t = 1)]
        min_count: usize,
        #[arg(long, default_value_t = 5)]
        top: usize,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        by_version: bool,
        /// Skip the analyst model call (report only).
        #[arg(long)]
        no_llm: bool,
    },
    /// The failure metric per prompt version (same as analyze --by-version).
    Metrics,
    /// Token usage and estimated cost per model and role (every API call).
    Usage {
        /// Only calls at or after this RFC 3339 time.
        #[arg(long)]
        since: Option<String>,
        /// Only one chat session.
        #[arg(long)]
        session: Option<String>,
    },
    /// Export CSV derived from SQLite.
    Export {
        #[arg(long)]
        csv: bool,
        /// Output path, or - for stdout. Default: $FEEDBACK_TOOL_CSV.
        #[arg(long)]
        out: Option<String>,
        #[arg(long)]
        since: Option<String>,
        /// Export a table as-is instead of the flat event view.
        #[arg(long)]
        table: Option<String>,
    },
    /// Failure fingerprints by count; resolve / ignore / reopen.
    Fingerprints {
        #[arg(long)]
        status: Option<String>,
        #[command(subcommand)]
        action: Option<FpAction>,
    },
    /// Human-curated known pitfalls (injected only with FEEDBACK_TOOL_PITFALLS=1).
    Pitfalls {
        #[command(subcommand)]
        action: PitAction,
    },
    /// Apply transcript retention now.
    Gc,
    /// Replay recorded failures in a bwrap sandbox.
    Replay {
        #[command(subcommand)]
        show: Option<ReplaySub>,
        #[arg(long, default_value = "working-tree")]
        prompt_version: String,
        #[arg(long)]
        prompts_dir: Option<PathBuf>,
        #[arg(long)]
        baseline: Option<String>,
        #[arg(long, default_value_t = 3)]
        reps: u32,
        #[arg(long)]
        event: Option<String>,
        /// desired-outcome (default) or all
        #[arg(long, default_value = "desired-outcome")]
        cases: String,
        #[arg(long)]
        net: bool,
        #[arg(long)]
        no_history: bool,
        #[arg(long)]
        budget_tokens: Option<i64>,
        /// Write a draft eval task for this feedback id.
        #[arg(long)]
        export_case: Option<String>,
        #[arg(long)]
        verbose: bool,
    },
    /// Eval suite: --validate (offline) or a live run.
    Eval {
        #[arg(long)]
        validate: bool,
        #[arg(long, default_value = "working-tree")]
        prompt_version: String,
        #[arg(long)]
        prompts_dir: Option<PathBuf>,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long, default_value_t = 3)]
        reps: u32,
        #[arg(long)]
        budget_tokens: Option<i64>,
        #[arg(long, default_value = "evals/tasks")]
        tasks_dir: PathBuf,
        #[arg(long, default_value = "evals/baseline.json")]
        baseline: PathBuf,
        #[arg(long)]
        write_baseline: bool,
        #[arg(long)]
        verbose: bool,
    },
}

#[derive(Subcommand)]
enum FpAction {
    Resolve {
        id: String,
        #[arg(long)]
        note: Option<String>,
    },
    Ignore {
        id: String,
        #[arg(long)]
        note: Option<String>,
    },
    Reopen {
        id: String,
    },
}

#[derive(Subcommand)]
enum PitAction {
    List {
        #[arg(long)]
        all: bool,
    },
    Add {
        #[arg(long)]
        fingerprint: Option<String>,
        #[arg(long)]
        text: String,
        /// Default: this machine's class.
        #[arg(long)]
        env_class: Option<String>,
    },
    Retire {
        id: i64,
    },
}

#[derive(Subcommand)]
enum ReplaySub {
    /// Transcript-level inspection of a run.
    Show {
        run_id: String,
        #[arg(long)]
        case: Option<String>,
    },
}

/// The HTTP client wrapped in usage metering (one `usage` row per call).
fn client(
    cfg: &Config,
    session: Option<String>,
    source: &str,
) -> anyhow::Result<Arc<dyn MessagesClient>> {
    let key = std::env::var("ANTHROPIC_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
        .context("ANTHROPIC_API_KEY is not set")?;
    let http = Arc::new(HttpClient::new(&cfg.base_url, &key, &cfg.api_version)?);
    record::ensure_private_dir(&cfg.data_dir)?;
    Ok(Arc::new(usage::Metered::new(
        http,
        &cfg.data_dir.join("feedback.db"),
        session,
        source,
    )?))
}

fn open_db(cfg: &Config) -> anyhow::Result<Db> {
    record::ensure_private_dir(&cfg.data_dir)?;
    Ok(Db::open(&cfg.data_dir.join("feedback.db"))?)
}

fn main() -> anyhow::Result<()> {
    unsafe {
        libc::umask(0o077);
    }
    let cli = Cli::parse();
    let mut cfg = Config::from_env();
    let a = &cli.chat;
    if a.confirm {
        cfg.confirm = true;
    }
    if a.no_backstop {
        cfg.backstop.enabled = false;
    }
    if a.feedback_sync {
        cfg.feedback_sync = true;
    }
    if a.no_stream {
        cfg.stream = false;
    }
    if let Some(m) = &a.model {
        cfg.model = m.clone();
    }
    match cli.cmd.unwrap_or(Cmd::Chat) {
        Cmd::Chat => chat(cfg, a.echo),
        Cmd::Analyze {
            since,
            min_count,
            top,
            out,
            by_version,
            no_llm,
        } => {
            let db = open_db(&cfg)?;
            if by_version {
                print!("{}", metrics::render(&metrics::by_version(&db)?));
                return Ok(());
            }
            let prompts = Prompts::load(cfg.prompts_dir.as_deref())?;
            let c = if no_llm {
                None
            } else {
                Some(client(&cfg, None, "analyze")?)
            };
            let opts = analyze::AnalyzeOpts {
                since,
                min_count,
                top,
                out_dir: out.unwrap_or_else(|| analyze::default_out_dir(&cfg.data_dir)),
                llm: !no_llm,
                model: cfg.analyst_model.clone(),
            };
            print!("{}", analyze::analyze(&db, &opts, &prompts, c)?);
            println!("\n{}", metrics::render(&metrics::by_version(&db)?));
            print!("\n{}", usage::render(&usage::rollup(&db, None, None)?));
            Ok(())
        }
        Cmd::Metrics => {
            let db = open_db(&cfg)?;
            print!("{}", metrics::render(&metrics::by_version(&db)?));
            print!("\n{}", usage::render(&usage::rollup(&db, None, None)?));
            Ok(())
        }
        Cmd::Usage { since, session } => {
            let db = open_db(&cfg)?;
            print!(
                "{}",
                usage::render(&usage::rollup(&db, since.as_deref(), session.as_deref())?)
            );
            Ok(())
        }
        Cmd::Export {
            csv,
            out,
            since,
            table,
        } => {
            anyhow::ensure!(csv, "only --csv is supported");
            let db = open_db(&cfg)?;
            let bytes = match table {
                Some(t) => export::table_csv(&db, &t)?,
                None => export::events_csv(&db, since.as_deref())?,
            };
            match out.as_deref() {
                Some("-") => {
                    use std::io::Write;
                    std::io::stdout().write_all(&bytes)?;
                }
                Some(p) => {
                    export::write_atomic(&PathBuf::from(p), &bytes)?;
                    eprintln!("wrote {p}");
                }
                None => {
                    export::write_atomic(&cfg.csv_path, &bytes)?;
                    eprintln!("wrote {}", cfg.csv_path.display());
                }
            }
            Ok(())
        }
        Cmd::Fingerprints { status, action } => {
            let db = open_db(&cfg)?;
            match action {
                None => print!(
                    "{}",
                    analyze::render_fingerprints(&analyze::fingerprint_stats(
                        &db,
                        status.as_deref()
                    )?)
                ),
                Some(FpAction::Resolve { id, note }) => {
                    set_fp(&db, &id, "resolved", note.as_deref())?
                }
                Some(FpAction::Ignore { id, note }) => {
                    set_fp(&db, &id, "ignored", note.as_deref())?
                }
                Some(FpAction::Reopen { id }) => set_fp(&db, &id, "open", None)?,
            }
            Ok(())
        }
        Cmd::Pitfalls { action } => {
            let db = open_db(&cfg)?;
            match action {
                PitAction::List { all } => {
                    for p in pitfalls::list(&db, all)? {
                        println!(
                            "{}\t{}\t{}\t{}\t{}",
                            p.pitfall_id,
                            p.status,
                            p.env_class,
                            p.fingerprint_id.unwrap_or_default(),
                            p.text
                        );
                    }
                }
                PitAction::Add {
                    fingerprint,
                    text,
                    env_class,
                } => {
                    let class =
                        env_class.unwrap_or_else(|| env::env_class(&env::static_snapshot()));
                    let id = pitfalls::add(&db, &class, fingerprint.as_deref(), &text)?;
                    println!("added pitfall {id} for {class}");
                }
                PitAction::Retire { id } => {
                    anyhow::ensure!(pitfalls::retire(&db, id)? == 1, "no pitfall {id}");
                    println!("retired {id}");
                }
            }
            Ok(())
        }
        Cmd::Gc => {
            let db = open_db(&cfg)?;
            let purged =
                record::retention::gc(&db, time::OffsetDateTime::now_utc(), &cfg.retention)?;
            let snaps = record::retention::gc_snapshots(&db, &cfg.data_dir)?;
            println!("purged {} transcript(s), {snaps} snapshot(s)", purged.len());
            Ok(())
        }
        Cmd::Replay {
            show,
            prompt_version,
            prompts_dir,
            baseline,
            reps,
            event,
            cases,
            net,
            no_history,
            budget_tokens,
            export_case,
            verbose,
        } => {
            if let Some(ReplaySub::Show { run_id, case }) = show {
                print!("{}", replay::show(&cfg, &run_id, case.as_deref())?);
                return Ok(());
            }
            if let Some(fid) = export_case {
                let dir = replay::export_case(&cfg, &fid, &PathBuf::from("evals/tasks"))?;
                println!("draft task written to {}", dir.display());
                return Ok(());
            }
            let selector = match (event, cases.as_str()) {
                (Some(e), _) => replay::case::Selector::Event(e),
                (None, "all") => replay::case::Selector::All,
                _ => replay::case::Selector::DesiredOutcome,
            };
            let opts = replay::ReplayOpts {
                prompt_version,
                prompts_dir,
                baseline,
                reps,
                selector,
                net,
                history: !no_history,
                budget_tokens,
                verbose,
            };
            let (_, text) = replay::run_replay(&cfg, client(&cfg, None, "replay")?, &opts)?;
            print!("{text}");
            Ok(())
        }
        Cmd::Eval {
            validate,
            prompt_version,
            prompts_dir,
            tag,
            reps,
            budget_tokens,
            tasks_dir,
            baseline,
            write_baseline,
            verbose,
        } => {
            if validate {
                return eval_validate(&tasks_dir);
            }
            let opts = eval::EvalOpts {
                tasks_dir,
                prompt_version,
                prompts_dir,
                tag,
                reps,
                budget_tokens,
                baseline_path: baseline,
                write_baseline,
                verbose,
            };
            let (text, ok) = eval::run_eval(&cfg, client(&cfg, None, "eval")?, &opts)?;
            print!("{text}");
            anyhow::ensure!(ok, "eval regression gate failed");
            Ok(())
        }
    }
}

fn set_fp(db: &Db, id: &str, status: &str, note: Option<&str>) -> anyhow::Result<()> {
    anyhow::ensure!(
        db.set_fingerprint_status(id, status, note)? == 1,
        "no fingerprint {id}"
    );
    println!("{id} -> {status}");
    Ok(())
}

fn eval_validate(dir: &std::path::Path) -> anyhow::Result<()> {
    let tasks = eval::load_tasks(dir)?;
    if let Err(e) = tools::bash::bwrap_available() {
        eprintln!(
            "!!! eval --validate SKIPPED: bwrap is unavailable ({e}). {} task(s) not validated. !!!",
            tasks.len()
        );
        return Ok(());
    }
    let mut failed = 0;
    for t in &tasks {
        let v = eval::validate_task(t)?;
        println!(
            "{:<28} {}",
            v.task,
            if v.ok {
                "ok".to_string()
            } else {
                format!("FAIL: {}", v.detail)
            }
        );
        failed += (!v.ok) as usize;
    }
    println!("{} task(s), {} failed", tasks.len(), failed);
    anyhow::ensure!(failed == 0, "eval --validate failed");
    Ok(())
}

fn chat(cfg: Config, echo: bool) -> anyhow::Result<()> {
    let session_id = util::new_id("s");
    let client = client(&cfg, Some(session_id.clone()), "chat")?;
    let redactor = Redactor::from_env();
    let rec = Arc::new(Recorder::open(
        &cfg.data_dir,
        &session_id,
        redactor,
        cfg.transcripts,
        cfg.csv_autoexport.then(|| cfg.csv_path.clone()),
    )?);
    rec.with_db(|db| record::retention::gc(db, time::OffsetDateTime::now_utc(), &cfg.retention));
    rec.with_db(|db| record::retention::gc_snapshots(db, &cfg.data_dir));
    let prompts = Prompts::load(cfg.prompts_dir.as_deref())?;
    let env_static = env::static_snapshot();
    let pitfalls = if cfg.pitfalls {
        let class = env::env_class(&env_static);
        rec.with_db(|db| pitfalls::list(db, false))
            .and_then(|ps| pitfalls::injection(&ps, &class))
    } else {
        None
    };
    let bash_env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| env::passthrough_name(k))
        .collect();
    let mut bc = BashConfig::new(std::env::current_dir()?, bash_env);
    bc.default_timeout_secs = cfg.bash_timeout_secs;
    bc.max_timeout_secs = cfg.bash_max_timeout_secs;
    let bash = BashSession::new(bc)?;
    let interrupt = bash.interrupt.clone();
    let _ = ctrlc::set_handler(move || interrupt.store(true, std::sync::atomic::Ordering::SeqCst));
    let mut agent = Agent::new(AgentInit {
        cfg: cfg.clone(),
        prompts,
        mode: Mode::Chat,
        kind: "chat".into(),
        client,
        rec: rec.clone(),
        bash,
        env_static,
        pitfalls,
        out: Box::new(std::io::stdout()),
    });
    println!(
        "feedback_tool {} — model {}, session {}. /help for commands, Ctrl-D to exit.",
        config::HARNESS_VERSION,
        cfg.model,
        session_id
    );
    let mut src: Box<dyn LineSource> = if stdin_is_tty() {
        Box::new(RustylineSource::new()?)
    } else {
        Box::new(StdinSource::new(echo))
    };
    loop {
        match src.read_line("> ") {
            ReadResult::Line(l) => {
                if agent.handle_line(&l, src.as_mut()) == Control::Exit {
                    break;
                }
            }
            ReadResult::Interrupted => continue,
            ReadResult::Eof => break,
        }
    }
    println!("draining feedback…");
    agent.shutdown("exit");
    Ok(())
}
