//! Working-directory snapshots for replay. When an event is recorded, the
//! text files under the session's cwd are copied (redacted, size-limited)
//! to `<data>/snapshots/<feedback_id>/`, so a replay starts from the files
//! the user actually had, including uncommitted and untracked ones.

use crate::redact::Redactor;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_files: usize,
    pub max_total_bytes: u64,
    pub max_file_bytes: u64,
    /// Directory entries examined before giving up on a huge tree.
    pub max_visited: usize,
}

pub const LIMITS: Limits = Limits {
    max_files: 200,
    max_total_bytes: 2 * 1024 * 1024,
    max_file_bytes: 256 * 1024,
    max_visited: 5_000,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub files: usize,
    pub bytes: u64,
    pub skipped: usize,
    /// Why nothing was captured, if so.
    pub refused: Option<String>,
}

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "build",
    ".cache",
    ".devenv",
    ".direnv",
    ".hegel",
    ".next",
    ".gradle",
];

/// File names that usually hold credentials; never copied.
pub fn secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n == ".env"
        || n.starts_with(".env.")
        || n.ends_with(".pem")
        || n.ends_with(".key")
        || n.ends_with(".p12")
        || n.ends_with(".pfx")
        || n.ends_with(".kdbx")
        || n.starts_with("id_rsa")
        || n.starts_with("id_ed25519")
        || n.starts_with("id_ecdsa")
        || matches!(
            n.as_str(),
            ".netrc"
                | ".npmrc"
                | ".pypirc"
                | "credentials"
                | "credentials.json"
                | ".git-credentials"
        )
}

/// `$HOME`, `/` and their ancestors are too broad to snapshot.
fn too_broad(cwd: &Path) -> bool {
    if cwd.parent().is_none() {
        return true;
    }
    std::env::var("HOME")
        .ok()
        .map(PathBuf::from)
        .is_some_and(|h| h.starts_with(cwd))
}

/// Copy the text files under `cwd` into `dest` (replaced atomically).
pub fn capture(
    cwd: &Path,
    dest: &Path,
    redactor: &Redactor,
    lim: &Limits,
) -> std::io::Result<Report> {
    let mut rep = Report::default();
    if too_broad(cwd) {
        rep.refused = Some("cwd is $HOME, / or one of their parents".into());
        return Ok(rep);
    }
    let parent = dest.parent().unwrap_or(Path::new("."));
    crate::record::ensure_private_dir(parent)?;
    let tmp = tempfile::Builder::new()
        .prefix(".snap-")
        .tempdir_in(parent)?;
    let mut queue = VecDeque::from([PathBuf::new()]);
    let mut visited = 0;
    'walk: while let Some(rel) = queue.pop_front() {
        let mut entries: Vec<_> = match std::fs::read_dir(cwd.join(&rel)) {
            Ok(rd) => rd.filter_map(Result::ok).collect(),
            Err(_) => continue,
        };
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            visited += 1;
            if visited > lim.max_visited {
                rep.skipped += 1;
                break 'walk;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(ft) = e.file_type() else { continue };
            let rel_path = rel.join(&name);
            if ft.is_dir() {
                if SKIP_DIRS.contains(&name.as_str()) {
                    rep.skipped += 1;
                } else {
                    queue.push_back(rel_path);
                }
                continue;
            }
            if !ft.is_file() || secret_name(&name) {
                rep.skipped += 1; // symlinks, sockets, credentials
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            if meta.len() > lim.max_file_bytes
                || rep.files >= lim.max_files
                || rep.bytes + meta.len() > lim.max_total_bytes
            {
                rep.skipped += 1;
                continue;
            }
            let Ok(bytes) = std::fs::read(e.path()) else {
                continue;
            };
            let text = match String::from_utf8(bytes) {
                Ok(t) if !t.contains('\0') => t,
                _ => {
                    rep.skipped += 1; // binary
                    continue;
                }
            };
            let out = tmp.path().join(&rel_path);
            if let Some(d) = out.parent() {
                std::fs::create_dir_all(d)?;
            }
            let text = redactor.redact_str(&text);
            std::fs::write(&out, &text)?;
            use std::os::unix::fs::PermissionsExt;
            let mode = (meta.permissions().mode() & 0o755) | 0o600;
            std::fs::set_permissions(&out, std::fs::Permissions::from_mode(mode))?;
            rep.files += 1;
            rep.bytes += text.len() as u64;
        }
    }
    if dest.exists() {
        std::fs::remove_dir_all(dest)?;
    }
    std::fs::rename(tmp.keep(), dest)?;
    Ok(rep)
}

/// Copy a snapshot into `work`. Returns the number of files restored.
pub fn restore(snapshot: &Path, work: &Path) -> std::io::Result<usize> {
    fn walk(from: &Path, to: &Path) -> std::io::Result<usize> {
        std::fs::create_dir_all(to)?;
        let mut n = 0;
        for e in std::fs::read_dir(from)? {
            let e = e?;
            let target = to.join(e.file_name());
            if e.file_type()?.is_dir() {
                n += walk(&e.path(), &target)?;
            } else {
                std::fs::copy(e.path(), &target)?;
                n += 1;
            }
        }
        Ok(n)
    }
    walk(snapshot, work)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn redactor() -> Redactor {
        Redactor::from_vars(
            vec![("MY_TOKEN".into(), "supersecretvalue123".into())],
            None,
        )
    }

    #[test]
    fn captures_text_redacts_and_skips_the_rest() {
        let src = tempfile::tempdir().unwrap();
        let w = src.path();
        fs::write(w.join("a.txt"), "hello world\n").unwrap();
        fs::write(w.join("note.md"), "token is supersecretvalue123 ok").unwrap();
        fs::write(w.join(".env"), "KEY=1").unwrap();
        fs::write(w.join("blob.bin"), [0u8, 1, 2]).unwrap();
        fs::write(w.join("big.txt"), vec![b'x'; 300 * 1024]).unwrap();
        fs::create_dir_all(w.join("src/deep")).unwrap();
        fs::write(w.join("src/deep/run.sh"), "#!/bin/sh\necho hi\n").unwrap();
        fs::create_dir_all(w.join("node_modules/x")).unwrap();
        fs::write(w.join("node_modules/x/i.js"), "x").unwrap();
        fs::create_dir_all(w.join(".git")).unwrap();
        fs::write(w.join(".git/config"), "x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(w.join("src/deep/run.sh"), fs::Permissions::from_mode(0o755))
                .unwrap();
            std::os::unix::fs::symlink("/etc/passwd", w.join("link")).unwrap();
        }
        let out = tempfile::tempdir().unwrap();
        let dest = out.path().join("snap");
        let rep = capture(w, &dest, &redactor(), &LIMITS).unwrap();
        assert_eq!(rep.files, 3, "{rep:?}");
        assert_eq!(rep.refused, None);
        assert!(dest.join("a.txt").exists() && dest.join("src/deep/run.sh").exists());
        for gone in [
            ".env",
            "blob.bin",
            "big.txt",
            "node_modules",
            ".git",
            "link",
        ] {
            assert!(!dest.join(gone).exists(), "{gone} must not be copied");
        }
        let note = fs::read_to_string(dest.join("note.md")).unwrap();
        assert!(!note.contains("supersecretvalue123"), "{note}");
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dest.join("src/deep/run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o100, 0, "exec bit kept");
        // restore into a fresh workdir
        let work = tempfile::tempdir().unwrap();
        assert_eq!(restore(&dest, work.path()).unwrap(), 3);
        assert_eq!(
            fs::read_to_string(work.path().join("a.txt")).unwrap(),
            "hello world\n"
        );
        // capturing again replaces the old snapshot
        fs::remove_file(w.join("a.txt")).unwrap();
        capture(w, &dest, &redactor(), &LIMITS).unwrap();
        assert!(!dest.join("a.txt").exists());
    }

    #[test]
    fn limits_and_broad_dirs() {
        let src = tempfile::tempdir().unwrap();
        for i in 0..10 {
            fs::write(src.path().join(format!("f{i}.txt")), "x").unwrap();
        }
        let out = tempfile::tempdir().unwrap();
        let lim = Limits {
            max_files: 4,
            ..LIMITS
        };
        let rep = capture(src.path(), &out.path().join("s"), &redactor(), &lim).unwrap();
        assert_eq!((rep.files, rep.skipped), (4, 6));
        let rep = capture(Path::new("/"), &out.path().join("r"), &redactor(), &LIMITS).unwrap();
        assert!(rep.refused.is_some() && !out.path().join("r").exists());
        if let Ok(h) = std::env::var("HOME") {
            let rep = capture(Path::new(&h), &out.path().join("h"), &redactor(), &LIMITS).unwrap();
            assert!(rep.refused.is_some());
        }
    }

    #[test]
    fn credential_file_names() {
        for n in [
            ".env",
            ".env.local",
            "server.pem",
            "id_rsa",
            "id_rsa.pub",
            ".netrc",
            "Credentials.json",
        ] {
            assert!(secret_name(n), "{n}");
        }
        for n in ["main.rs", "environment.txt", "README.md", "keyboard.txt"] {
            assert!(!secret_name(n), "{n}");
        }
    }
}
