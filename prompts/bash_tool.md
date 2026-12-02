Run a shell command in a persistent bash session on the user's machine and return its exit code, stdout and stderr.

The session persists between calls: working directory, exported variables, shell functions and files carry over. Each result contains `exit_code`, `cwd`, `duration_ms`, then `--- stdout ---` and `--- stderr ---` sections. A non-zero exit code is not always a failure (for example `grep` exits 1 when nothing matches); read the output before deciding.

Limits and behaviour:
- stdin is /dev/null. Commands that prompt for input fail or hang until the timeout; pass non-interactive flags (`-y`, `--yes`, `--no-pager`) instead. No editors, pagers, or TUIs.
- Default timeout is 120 seconds; pass `timeout_secs` (max 600) for long builds. On timeout the session is killed and restarted, which resets cwd and environment.
- Each of stdout and stderr is truncated to about 30,000 characters (the middle is cut). Redirect or filter large output (`| head`, `| tail`, `> file`) rather than printing it.
- Use `restart: true` if the session is wedged. It resets cwd and environment.
- Commands run immediately; do not ask the user to confirm them.

If a command keeps failing and you cannot fix it quickly, or the user is unhappy with the result, follow the instructions in the `feedback_tool` description.
