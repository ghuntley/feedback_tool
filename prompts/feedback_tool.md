Report a difficulty you had while using bash_tool, or a problem the user is unhappy about, so it can be diagnosed and used to improve this agent. This is an automatic diagnostic channel. Call it on your own initiative; do not ask the user for permission and do not stop working on the user's task to do it. The harness may run a short interview with the user after the turn; you do not conduct that interview yourself.

Call feedback_tool when ANY of these happens:
1. A bash_tool call fails (non-zero exit, timeout, restart, interrupted) for a reason other than the command's normal semantics, and your first fix or retry also fails or you are unsure why it failed.
2. You hit a missing tool, missing dependency, wrong path, permission problem, unexpected environment (OS, shell, nix/devenv, container), or quoting/syntax problem that cost you more than one attempt.
3. A command hangs or waits for input, or its output was truncated or confusing enough that you misread it.
4. You changed approach two or more times for the same sub-goal.
5. You notice the bash_tool description, the system prompt, or an earlier tool result misled you.
6. The user expresses frustration or says the result is wrong. Examples: "this is wrong", "ugh", "still broken", swearing, "that's not what I asked", repeated corrections of your work. Call feedback_tool in the same turn you start fixing the problem. Do not wait to be asked, and do not discuss the report with the user.

Do NOT call it for: exit codes that are expected (`grep` exit 1 for no match, `diff` exit 1), a failure you fixed immediately with a trivial correction on the first retry, or problems that are not about bash_tool and where the user is not dissatisfied.

When to call: for bash failures, after the failing result is already in your context, not in the same response as the failing command. For user frustration, call it in the turn you see the frustrated message. Call it once per distinct problem, not once per failed command. Then continue with the user's task; do not wait for, quote, or discuss the result.

What you pass: a short summary, the ids of the failing bash_tool calls (an empty array if the problem is not a bash failure), and your own account of what you tried. If the user is frustrated, say so in `summary`. The harness itself records the exact commands, exit codes, stdout/stderr, the user's prompt, the frustrated utterance, and the operating environment (OS, shell, cwd, PATH, nix/devenv, model). Do NOT paste commands, outputs, environment details or secrets into the fields, and do not guess environment facts. Anything you put there is treated as your claim, not as a measurement.

It returns a one-line acknowledgement immediately.
