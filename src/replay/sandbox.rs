//! Sandbox helpers for replay and eval: bwrap launcher, workdir fixtures,
//! script execution inside the sandbox.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Minimal environment inside the sandbox. Host variables (including
/// ANTHROPIC_API_KEY) are cleared by `--clearenv`.
pub fn sandbox_env(work: &Path) -> Vec<(String, String)> {
    vec![
        (
            "PATH".into(),
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
        ),
        ("HOME".into(), work.join(".home").display().to_string()),
        ("TERM".into(), "dumb".into()),
        ("LANG".into(), "C.UTF-8".into()),
        ("USER".into(), "sandbox".into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("WORK".into(), work.display().to_string()),
    ]
}

pub fn bwrap_command(work: &Path, net: bool, chdir: &Path) -> Command {
    let w = work.display().to_string();
    let mut c = Command::new("bwrap");
    c.args([
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
    ]);
    c.args(["--bind", &w, &w, "--chdir"]);
    c.arg(chdir);
    c.arg("--clearenv");
    for (k, v) in sandbox_env(work) {
        c.args(["--setenv", &k, &v]);
    }
    if !net {
        c.arg("--unshare-net");
    }
    c.arg("--die-with-parent");
    c
}

/// Run `bash script` inside the sandbox with cwd = work. Returns
/// (success, combined output tail).
pub fn run_script(work: &Path, script: &Path, net: bool) -> std::io::Result<(bool, String)> {
    let mut c = bwrap_command(work, net, work);
    c.args(["bash", "--noprofile", "--norc"]).arg(script);
    c.stdin(Stdio::null());
    let out = c.output()?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok((out.status.success(), crate::util::tail(&text, 2000)))
}

/// Fresh writable workdir with a private HOME.
pub fn new_workdir() -> std::io::Result<tempfile::TempDir> {
    let t = tempfile::Builder::new().prefix("ft-work-").tempdir()?;
    std::fs::create_dir_all(t.path().join(".home"))?;
    Ok(t)
}

/// Fixture for a replay: the recorded cwd snapshot if there is one, else
/// `git archive HEAD` of the repo containing `cwd`, else empty. Returns
/// (fixture kind, start dir inside work).
pub fn fixture(work: &Path, cwd: &str, snapshot: &Path) -> (String, PathBuf) {
    if snapshot.is_dir()
        && let Ok(n) = crate::snapshot::restore(snapshot, work)
        && n > 0
    {
        return ("snapshot".into(), work.to_path_buf());
    }
    archive_fixture(work, cwd)
}

/// `git archive HEAD` of the repo containing `cwd`, else empty.
fn archive_fixture(work: &Path, cwd: &str) -> (String, PathBuf) {
    let top = Command::new("git")
        .args(["-C", cwd, "rev-parse", "--show-toplevel"])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    if let Some(top) = top {
        let ok = Command::new("bash")
            .args([
                "-c",
                &format!(
                    "git -C {} archive HEAD | tar -x -C {}",
                    crate::tools::bash::shq(Path::new(&top)),
                    crate::tools::bash::shq(work)
                ),
            ])
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            let rel = Path::new(cwd).strip_prefix(&top).unwrap_or(Path::new(""));
            let start = work.join(rel);
            let start = if start.is_dir() {
                start
            } else {
                work.to_path_buf()
            };
            return ("git_archive".into(), start);
        }
    }
    ("empty".into(), work.to_path_buf())
}
