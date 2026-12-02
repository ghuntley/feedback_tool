//! `bash_tool` executor: one persistent bash process per session, own process
//! group, sentinel-delimited commands, separate stdout/stderr files.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

/// Max characters per stream the model sees.
pub const STREAM_CAP: usize = 30_000;
pub const HEAD_CHARS: usize = 10_000;
pub const TAIL_CHARS: usize = 20_000;

/// Head + tail truncation by characters. Returns the text unchanged when it
/// has at most `STREAM_CAP` characters.
pub fn truncate_stream(s: &str) -> String {
    truncate_with(s, STREAM_CAP, HEAD_CHARS, TAIL_CHARS)
}

pub fn truncate_with(s: &str, cap: usize, head: usize, tail: usize) -> String {
    let n = s.chars().count();
    if n <= cap {
        return s.to_string();
    }
    let head_end = s
        .char_indices()
        .nth(head)
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    let tail_start = s
        .char_indices()
        .nth(n - tail)
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    let cut = tail_start - head_end;
    format!(
        "{}\n[... {} bytes truncated ...]\n{}",
        &s[..head_end],
        cut,
        &s[tail_start..]
    )
}

/// How the shell is launched.
#[derive(Debug, Clone)]
pub enum Launcher {
    /// `bash --noprofile --norc` on the host (chat).
    Bash,
    /// `bwrap … bash` for replay and eval: read-only root, writable `work`,
    /// tmpfs /tmp, cleared env, no network unless `net`.
    Bwrap { work: PathBuf, net: bool },
}

impl Launcher {
    pub fn is_sandboxed(&self) -> bool {
        matches!(self, Launcher::Bwrap { .. })
    }
}

/// Check that bwrap exists and user namespaces work.
pub fn bwrap_available() -> Result<(), String> {
    let out = Command::new("bwrap")
        .args([
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--unshare-net",
            "--die-with-parent",
            "true",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("bwrap not runnable: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "bwrap failed (user namespaces unavailable?): {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

#[derive(Debug, Clone)]
pub struct BashConfig {
    pub start_dir: PathBuf,
    pub default_timeout_secs: u64,
    pub max_timeout_secs: u64,
    pub output_limit_bytes: u64,
    /// Environment for the shell (allowlisted by the caller).
    pub env: Vec<(String, String)>,
    pub launcher: Launcher,
}

impl BashConfig {
    pub fn new(start_dir: PathBuf, env: Vec<(String, String)>) -> Self {
        BashConfig {
            start_dir,
            default_timeout_secs: 120,
            max_timeout_secs: 600,
            output_limit_bytes: 64 * 1024 * 1024,
            env,
            launcher: Launcher::Bash,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Nonzero,
    Timeout,
    OutputLimit,
    SessionDied,
    SpawnError,
    InvalidInput,
    Denied,
    Interrupted,
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Nonzero => "nonzero",
            Outcome::Timeout => "timeout",
            Outcome::OutputLimit => "output_limit",
            Outcome::SessionDied => "session_died",
            Outcome::SpawnError => "spawn_error",
            Outcome::InvalidInput => "invalid_input",
            Outcome::Denied => "denied",
            Outcome::Interrupted => "interrupted",
        }
    }
}

/// One executed bash_tool call.
#[derive(Debug, Clone)]
pub struct BashResult {
    pub command: String,
    pub outcome: Outcome,
    pub exit_code: Option<i32>,
    pub cwd: String,
    pub duration_ms: u64,
    /// As sent to the model (truncated).
    pub stdout: String,
    pub stderr: String,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    /// Harness note (timeout message etc.), included in the text.
    pub note: Option<String>,
}

impl BashResult {
    pub fn is_error(&self) -> bool {
        self.outcome != Outcome::Ok
    }

    /// The `tool_result` text.
    pub fn text(&self) -> String {
        let mut t = String::new();
        if let Some(n) = &self.note {
            t.push_str(n);
            t.push('\n');
        }
        match self.exit_code {
            Some(c) => t.push_str(&format!("exit_code: {c}\n")),
            None => t.push_str("exit_code: none\n"),
        }
        t.push_str(&format!(
            "cwd: {}\nduration_ms: {}\n",
            self.cwd, self.duration_ms
        ));
        t.push_str("--- stdout ---\n");
        t.push_str(if self.stdout.is_empty() {
            "(empty)"
        } else {
            &self.stdout
        });
        t.push_str("\n--- stderr ---\n");
        t.push_str(if self.stderr.is_empty() {
            "(empty)"
        } else {
            &self.stderr
        });
        t
    }

    pub fn harness(command: &str, outcome: Outcome, note: &str, cwd: &str) -> Self {
        BashResult {
            command: command.to_string(),
            outcome,
            exit_code: None,
            cwd: cwd.to_string(),
            duration_ms: 0,
            stdout: String::new(),
            stderr: String::new(),
            stdout_bytes: 0,
            stderr_bytes: 0,
            note: Some(note.to_string()),
        }
    }
}

struct Proc {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

pub struct BashSession {
    cfg: BashConfig,
    proc: Option<Proc>,
    ctl_dir: PathBuf,
    _tmp: Option<tempfile::TempDir>,
    nonce: String,
    n: u64,
    cwd: String,
    pub interrupt: Arc<AtomicBool>,
}

impl BashSession {
    pub fn new(cfg: BashConfig) -> std::io::Result<Self> {
        let (ctl_dir, tmp) = match &cfg.launcher {
            Launcher::Bash => {
                let t = tempfile::Builder::new().prefix("ft-bash-").tempdir()?;
                (t.path().to_path_buf(), Some(t))
            }
            Launcher::Bwrap { work, .. } => {
                let d = work.join(".ft-ctl");
                std::fs::create_dir_all(&d)?;
                (d, None)
            }
        };
        let cwd = cfg.start_dir.display().to_string();
        let mut s = BashSession {
            cfg,
            proc: None,
            ctl_dir,
            _tmp: tmp,
            nonce: crate::util::new_id("n").replace('_', ""),
            n: 0,
            cwd,
            interrupt: Arc::new(AtomicBool::new(false)),
        };
        let _ = s.spawn();
        Ok(s)
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    pub fn config(&self) -> &BashConfig {
        &self.cfg
    }

    fn command(&self) -> Command {
        match &self.cfg.launcher {
            Launcher::Bash => {
                let mut c = Command::new("bash");
                c.args(["--noprofile", "--norc"]);
                c.env_clear();
                c.envs(self.cfg.env.iter().cloned());
                c.current_dir(&self.cfg.start_dir);
                c
            }
            Launcher::Bwrap { work, net } => {
                let mut c = Command::new("bwrap");
                let w = work.display().to_string();
                c.args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"]);
                c.args(["--tmpfs", "/tmp", "--bind", &w, &w, "--chdir"]);
                c.arg(&self.cfg.start_dir);
                c.arg("--clearenv");
                for (k, v) in &self.cfg.env {
                    c.args(["--setenv", k, v]);
                }
                if !net {
                    c.arg("--unshare-net");
                }
                c.args(["--die-with-parent", "bash", "--noprofile", "--norc"]);
                c.env_clear();
                if let Some((_, p)) = self.cfg.env.iter().find(|(k, _)| k == "PATH") {
                    c.env("PATH", p);
                } else if let Ok(p) = std::env::var("PATH") {
                    c.env("PATH", p);
                }
                c
            }
        }
    }

    fn spawn(&mut self) -> std::io::Result<()> {
        let mut cmd = self.command();
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let r = BufReader::new(stdout);
            for line in r.split(b'\n') {
                match line {
                    Ok(l) => {
                        if tx.send(String::from_utf8_lossy(&l).into_owned()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        self.cwd = self.cfg.start_dir.display().to_string();
        self.proc = Some(Proc {
            child,
            stdin,
            lines: rx,
        });
        Ok(())
    }

    fn kill(&mut self) {
        if let Some(mut p) = self.proc.take() {
            let pid = p.child.id() as i32;
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
            let _ = p.child.kill();
            let _ = p.child.wait();
        }
    }

    /// Kill and respawn. Resets cwd and env.
    pub fn restart(&mut self) -> std::io::Result<()> {
        self.kill();
        self.spawn()
    }

    /// Run a bash_tool input (`command`, `timeout_secs`, `restart`).
    pub fn run_input(&mut self, input: &serde_json::Value) -> BashResult {
        let restart = input
            .get("restart")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let command = input.get("command").and_then(|v| v.as_str());
        if restart {
            let cwd = self.cwd.clone();
            return match self.restart() {
                Ok(()) => {
                    let mut r =
                        BashResult::harness("", Outcome::Ok, "Bash session restarted", &cwd);
                    r.exit_code = Some(0);
                    r.cwd = self.cwd.clone();
                    r
                }
                Err(e) => BashResult::harness(
                    "",
                    Outcome::SpawnError,
                    &format!("failed to restart bash: {e}"),
                    &cwd,
                ),
            };
        }
        let Some(command) = command.filter(|c| !c.trim().is_empty()) else {
            return BashResult::harness(
                "",
                Outcome::InvalidInput,
                "bash_tool needs either command or restart: true",
                &self.cwd,
            );
        };
        let timeout = input
            .get("timeout_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(self.cfg.default_timeout_secs)
            .clamp(1, self.cfg.max_timeout_secs);
        self.run(command, Duration::from_secs(timeout))
    }

    /// Run one command with a timeout.
    pub fn run(&mut self, command: &str, timeout: Duration) -> BashResult {
        let started = Instant::now();
        if self.proc.is_none()
            && let Err(e) = self.spawn()
        {
            return BashResult::harness(
                command,
                Outcome::SpawnError,
                &format!("failed to start bash: {e}"),
                &self.cwd,
            );
        }
        self.n += 1;
        let n = self.n;
        let cmd_path = self.ctl_dir.join(format!("cmd.{n}"));
        let out_path = self.ctl_dir.join(format!("out.{n}"));
        let err_path = self.ctl_dir.join(format!("err.{n}"));
        if let Err(e) = std::fs::write(&cmd_path, command) {
            return BashResult::harness(
                command,
                Outcome::SpawnError,
                &format!("failed to write command file: {e}"),
                &self.cwd,
            );
        }
        let marker = format!("__FT_{}_", self.nonce);
        let line = format!(
            "builtin source {} </dev/null >{} 2>{}; builtin printf '\\n{}%d_%s\\n' \"$?\" \"$PWD\"\n",
            shq(&cmd_path),
            shq(&out_path),
            shq(&err_path),
            marker
        );
        let p = self.proc.as_mut().unwrap();
        if p.stdin
            .write_all(line.as_bytes())
            .and_then(|_| p.stdin.flush())
            .is_err()
        {
            return self.died(command, started, &out_path, &err_path);
        }
        self.interrupt.store(false, Ordering::SeqCst);
        loop {
            let p = self.proc.as_mut().unwrap();
            match p.lines.recv_timeout(Duration::from_millis(250)) {
                Ok(l) => {
                    if let Some(rest) = l.strip_prefix(&marker)
                        && let Some((code, cwd)) = rest.split_once('_')
                        && let Ok(code) = code.parse::<i32>()
                    {
                        self.cwd = cwd.to_string();
                        let mut r = self.collect(command, started, &out_path, &err_path);
                        r.exit_code = Some(code);
                        r.outcome = if code == 0 {
                            Outcome::Ok
                        } else {
                            Outcome::Nonzero
                        };
                        cleanup(&[&cmd_path, &out_path, &err_path]);
                        return r;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let r = self.died(command, started, &out_path, &err_path);
                    cleanup(&[&cmd_path, &out_path, &err_path]);
                    return r;
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            let fault = if started.elapsed() >= timeout {
                Some((
                    Outcome::Timeout,
                    format!(
                        "command timed out after {}s; the shell session was restarted (cwd and env reset to start dir)",
                        timeout.as_secs()
                    ),
                ))
            } else if file_len(&out_path) > self.cfg.output_limit_bytes
                || file_len(&err_path) > self.cfg.output_limit_bytes
            {
                Some((
                    Outcome::OutputLimit,
                    "output limit exceeded; the command was killed and the shell session was restarted (cwd and env reset to start dir)".to_string(),
                ))
            } else if self.interrupt.swap(false, Ordering::SeqCst) {
                Some((
                    Outcome::Interrupted,
                    "command interrupted by the user (Ctrl-C); the shell session was restarted (cwd and env reset to start dir)".to_string(),
                ))
            } else {
                None
            };
            if let Some((outcome, note)) = fault {
                self.kill();
                let mut r = self.collect(command, started, &out_path, &err_path);
                r.outcome = outcome;
                r.note = Some(note);
                let _ = self.spawn();
                cleanup(&[&cmd_path, &out_path, &err_path]);
                return r;
            }
        }
    }

    fn died(&mut self, command: &str, started: Instant, out: &Path, err: &Path) -> BashResult {
        let status = self
            .proc
            .as_mut()
            .and_then(|p| p.child.wait().ok())
            .and_then(|s| s.code());
        self.kill();
        let mut r = self.collect(command, started, out, err);
        r.outcome = Outcome::SessionDied;
        r.exit_code = status;
        r.note = Some(format!(
            "shell session exited (status {}) and was restarted",
            status
                .map(|s| s.to_string())
                .unwrap_or_else(|| "signal".into())
        ));
        let _ = self.spawn();
        r
    }

    fn collect(&self, command: &str, started: Instant, out: &Path, err: &Path) -> BashResult {
        let o = std::fs::read(out).unwrap_or_default();
        let e = std::fs::read(err).unwrap_or_default();
        let os = String::from_utf8_lossy(&o);
        let es = String::from_utf8_lossy(&e);
        BashResult {
            command: command.to_string(),
            outcome: Outcome::Ok,
            exit_code: None,
            cwd: self.cwd.clone(),
            duration_ms: started.elapsed().as_millis() as u64,
            stdout: truncate_stream(os.trim_end_matches('\n')),
            stderr: truncate_stream(es.trim_end_matches('\n')),
            stdout_bytes: o.len() as u64,
            stderr_bytes: e.len() as u64,
            note: None,
        }
    }

    /// Live environment of the session (cwd, PATH, nix/devenv state),
    /// collected with a hidden command that is not recorded as a bash call.
    pub fn live_env(&mut self) -> serde_json::Value {
        let r = self.run(
            "builtin printf '%s\\n%s\\n%s\\n%s\\n' \"$PATH\" \"${IN_NIX_SHELL-}\" \"${DEVENV_ROOT-}\" \"${DEVENV_PROFILE-}\"",
            Duration::from_secs(5),
        );
        let mut l = r.stdout.lines().map(str::to_string);
        serde_json::json!({
            "cwd": self.cwd,
            "PATH": l.next().unwrap_or_default(),
            "IN_NIX_SHELL": l.next().unwrap_or_default(),
            "DEVENV_ROOT": l.next().unwrap_or_default(),
            "DEVENV_PROFILE_set": !l.next().unwrap_or_default().is_empty(),
        })
    }
}

impl Drop for BashSession {
    fn drop(&mut self) {
        self.kill();
    }
}

fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn cleanup(ps: &[&Path]) {
    for p in ps {
        let _ = std::fs::remove_file(p);
    }
}

/// Single-quote for bash.
pub fn shq(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn truncation_keeps_head_and_tail() {
        let s: String = (0..40_000)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let t = truncate_stream(&s);
        assert!(t.starts_with(&s[..10_000]));
        assert!(t.ends_with(&s[20_000..]));
        assert!(t.contains("[... 10000 bytes truncated ...]"));
        assert_eq!(truncate_stream("short"), "short");
    }
}
