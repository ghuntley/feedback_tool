//! BashSession executor tests: persistence, exit codes, timeouts that kill
//! the whole process group, sentinel robustness, restart.

use feedback_tool::tools::bash::{BashConfig, BashSession, Launcher, Outcome, bwrap_available};
use hegel::TestCase;
use hegel::generators as gs;
use serde_json::json;
use std::time::{Duration, Instant};

fn env() -> Vec<(String, String)> {
    vec![
        ("PATH".into(), std::env::var("PATH").unwrap()),
        (
            "HOME".into(),
            std::env::var("HOME").unwrap_or("/tmp".into()),
        ),
    ]
}

fn session(dir: &std::path::Path) -> BashSession {
    BashSession::new(BashConfig::new(dir.to_path_buf(), env())).unwrap()
}

const T: Duration = Duration::from_secs(20);

fn alive(pid: i32) -> bool {
    // a zombie counts as dead
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => !s.split_whitespace().nth(2).is_some_and(|st| st == "Z"),
        Err(_) => false,
    }
}

#[test]
fn cwd_and_env_persist_between_calls() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("sub")).unwrap();
    let mut s = session(d.path());
    let r = s.run("cd sub && export FOO=bar", T);
    assert_eq!(r.outcome, Outcome::Ok);
    assert!(r.cwd.ends_with("/sub"), "{}", r.cwd);
    let r = s.run("pwd; echo $FOO", T);
    assert!(r.stdout.ends_with("/sub\nbar"), "{:?}", r.stdout);
    assert_eq!(s.cwd(), r.cwd);
}

#[test]
fn separate_streams_and_exit_codes() {
    let d = tempfile::tempdir().unwrap();
    let mut s = session(d.path());
    let r = s.run("echo out; echo err >&2; false", T);
    assert_eq!(r.outcome, Outcome::Nonzero);
    assert_eq!(r.exit_code, Some(1));
    assert_eq!(r.stdout, "out");
    assert_eq!(r.stderr, "err");
    assert!(r.is_error());
    let r = s.run("definitely-not-a-command-xyz", T);
    assert_eq!(r.exit_code, Some(127));
    let r = s.run("(exit 42)", T);
    assert_eq!(r.exit_code, Some(42));
    let r = s.run("true", T);
    assert_eq!((r.outcome, r.exit_code), (Outcome::Ok, Some(0)));
    assert!(r.text().contains("exit_code: 0\n"));
}

#[test]
fn stdin_is_dev_null() {
    let d = tempfile::tempdir().unwrap();
    let mut s = session(d.path());
    let started = Instant::now();
    let r = s.run("read -r x; echo \"got:$x:$?\"; cat", T);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(r.stdout, "got::1");
}

#[test]
fn timeout_kills_process_group_and_resets_session() {
    let d = tempfile::tempdir().unwrap();
    let mut s = session(d.path());
    s.run("mkdir -p x && cd x && export KEEP=1", T);
    let pidfile = d.path().join("pid");
    let started = Instant::now();
    let r = s.run(
        &format!("sleep 300 & echo $! > {}; sleep 300", pidfile.display()),
        Duration::from_secs(1),
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(r.outcome, Outcome::Timeout);
    assert!(r.note.as_deref().unwrap().contains("timed out after 1s"));
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !alive(pid),
        "background grandchild {pid} survived the timeout"
    );
    // fresh session: cwd and env are reset
    let r = s.run("pwd; echo \"[${KEEP-}]\"", T);
    assert_eq!(r.outcome, Outcome::Ok);
    assert_eq!(r.stdout, format!("{}\n[]", d.path().display()));
}

#[test]
fn exit_in_command_is_session_death_and_restarts() {
    let d = tempfile::tempdir().unwrap();
    let mut s = session(d.path());
    let r = s.run("exit 3", T);
    assert_eq!(r.outcome, Outcome::SessionDied);
    assert_eq!(r.exit_code, Some(3));
    let r = s.run("echo alive", T);
    assert_eq!((r.outcome, r.stdout.as_str()), (Outcome::Ok, "alive"));
}

#[test]
fn restart_input_resets_state() {
    let d = tempfile::tempdir().unwrap();
    let mut s = session(d.path());
    s.run("cd / && export A=1", T);
    let r = s.run_input(&json!({"restart": true}));
    assert_eq!(r.outcome, Outcome::Ok);
    assert_eq!(r.cwd, d.path().display().to_string());
    let r = s.run("echo \"[${A-}]\"", T);
    assert_eq!(r.stdout, "[]");
    let r = s.run_input(&json!({}));
    assert_eq!(r.outcome, Outcome::InvalidInput);
}

#[test]
fn output_is_truncated_head_and_tail() {
    let d = tempfile::tempdir().unwrap();
    let mut s = session(d.path());
    let r = s.run("seq 1 20000", T);
    assert_eq!(r.outcome, Outcome::Ok);
    assert!(r.stdout_bytes > 30_000);
    assert!(r.stdout.starts_with("1\n2\n3\n"));
    assert!(r.stdout.ends_with("19999\n20000"));
    assert!(r.stdout.contains("bytes truncated ...]"));
}

#[test]
fn output_limit_kills_command() {
    let d = tempfile::tempdir().unwrap();
    let mut cfg = BashConfig::new(d.path().to_path_buf(), env());
    cfg.output_limit_bytes = 100_000;
    let mut s = BashSession::new(cfg).unwrap();
    let r = s.run("yes", T);
    assert_eq!(r.outcome, Outcome::OutputLimit);
    assert_eq!(s.run("echo ok", T).stdout, "ok");
}

#[test]
fn forged_sentinels_do_not_end_the_command() {
    let d = tempfile::tempdir().unwrap();
    let mut s = session(d.path());
    let r = s.run(
        "printf '__FT_fake_0_/\\n'; printf '\\n__FT_x_0_/tmp\\n' >&2; echo done; exit_code=7; (exit 5)",
        T,
    );
    assert_eq!(r.exit_code, Some(5));
    assert!(r.stdout.ends_with("done"));
    assert_eq!(s.cwd(), d.path().display().to_string());
}

#[hegel::test(test_cases = 40)]
fn arbitrary_output_round_trips(tc: TestCase) {
    let d = tempfile::tempdir().unwrap();
    let mut s = session(d.path());
    let text: String = tc.draw(gs::text().max_size(200));
    tc.assume(!text.contains('\0'));
    let code: i32 = tc.draw(gs::integers::<i32>().min_value(0).max_value(255));
    std::fs::write(d.path().join("payload"), &text).unwrap();
    let r = s.run(&format!("cat payload; cat payload >&2; (exit {code})"), T);
    assert_eq!(r.exit_code, Some(code));
    assert_eq!(r.stdout, text.trim_end_matches('\n'));
    assert_eq!(r.stderr, text.trim_end_matches('\n'));
    assert_eq!(r.stdout_bytes as usize, text.len());
}

#[test]
fn bwrap_sandbox_confines_writes_env_and_network() {
    if let Err(e) = bwrap_available() {
        panic!("bwrap must be available for replay/eval tests: {e}");
    }
    let work = tempfile::tempdir().unwrap();
    let mut cfg = BashConfig::new(
        work.path().to_path_buf(),
        vec![
            ("PATH".into(), std::env::var("PATH").unwrap()),
            ("HOME".into(), work.path().display().to_string()),
        ],
    );
    cfg.launcher = Launcher::Bwrap {
        work: work.path().to_path_buf(),
        net: false,
    };
    let mut s = BashSession::new(cfg).unwrap();
    let r = s.run("echo hi > inside && cat inside", T);
    assert_eq!((r.outcome, r.stdout.as_str()), (Outcome::Ok, "hi"));
    let outside = std::env::temp_dir().join(format!("ft-escape-{}", std::process::id()));
    let target = std::env::current_dir().unwrap().join("ft-escape-test");
    let r = s.run(&format!("touch {}", target.display()), T);
    assert_eq!(r.outcome, Outcome::Nonzero);
    assert!(!target.exists());
    // /tmp is a private tmpfs
    s.run(&format!("touch {}", outside.display()), T);
    assert!(!outside.exists());
    let r = s.run("echo \"[${ANTHROPIC_API_KEY-}]\"; env | wc -l", T);
    assert!(r.stdout.starts_with("[]\n"), "{:?}", r.stdout);
    let r = s.run("exec 3<>/dev/tcp/1.1.1.1/80", Duration::from_secs(10));
    assert_eq!(
        r.outcome,
        Outcome::Nonzero,
        "network reachable inside sandbox: {r:?}"
    );
    assert!(r.stderr.contains("unreachable"), "{:?}", r.stderr);
}
