//! Environment snapshots built from an allowlist. The process environment is
//! never serialised wholesale.

use serde_json::{Value, json};
use std::process::{Command, Stdio};
use std::time::Duration;

fn run_first_line(cmd: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|s| s.trim().to_string())
}

fn os_release_pretty() -> Option<String> {
    let t = std::fs::read_to_string("/etc/os-release").ok()?;
    t.lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map(|s| s.trim_matches('"').to_string())
}

const TOOLS: &[&str] = &[
    "nix", "devenv", "git", "cargo", "rustc", "gh", "docker", "bwrap",
];

/// Static facts, collected once per session.
pub fn static_snapshot() -> Value {
    let mut tools = serde_json::Map::new();
    for t in TOOLS {
        let v = run_first_line(t, &["--version"]);
        tools.insert(t.to_string(), v.map(Value::String).unwrap_or(Value::Null));
    }
    json!({
        "uname": run_first_line("uname", &["-srm"]),
        "os_release": os_release_pretty(),
        "arch": std::env::consts::ARCH,
        "os_family": std::env::consts::OS,
        "bash_version": run_first_line("bash", &["--version"]),
        "shell": std::env::var("SHELL").ok(),
        "tools": tools,
        "container": std::path::Path::new("/.dockerenv").exists(),
        "ci": std::env::var("CI").ok(),
        "term": std::env::var("TERM").ok(),
        "lang": std::env::var("LANG").ok(),
    })
}

/// Environment class for pitfalls: `{os_family}/{nix|no-nix}/{container|no-container}`.
pub fn env_class(snapshot: &Value) -> String {
    let os = snapshot["os_family"].as_str().unwrap_or("unknown");
    let nix = if snapshot["tools"]["nix"].is_string() {
        "nix"
    } else {
        "no-nix"
    };
    let c = if snapshot["container"].as_bool().unwrap_or(false) {
        "container"
    } else {
        "no-container"
    };
    format!("{os}/{nix}/{c}")
}

/// Names passed through to the bash session (besides PATH/HOME/...).
pub fn passthrough_name(name: &str) -> bool {
    const EXACT: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TERM",
        "LANG",
        "LC_ALL",
        "TMPDIR",
        "TZ",
        "IN_NIX_SHELL",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "EDITOR",
    ];
    let secretish = regex::Regex::new(
        r"(?i)(key|token|secret|passw(or)?d|credential|auth|cookie|session|private)",
    )
    .unwrap();
    if secretish.is_match(name) {
        return false;
    }
    EXACT.contains(&name)
        || name.starts_with("DEVENV_")
        || name.starts_with("NIX_")
        || name.starts_with("XDG_")
        || name.starts_with("LC_")
}
