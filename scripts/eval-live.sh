#!/usr/bin/env bash
# Live eval run against the real Messages API. Local only: never wire this
# into CI with a secret. Spends tokens: k reps per task, bounded by a budget.
#
#   ANTHROPIC_API_KEY=... scripts/eval-live.sh [--prompt-version working-tree] [extra eval args]
set -euo pipefail
cd "$(dirname "$0")/.."
if [ -z "${ANTHROPIC_API_KEY:-}" ]; then
  echo "ANTHROPIC_API_KEY is not set" >&2
  exit 2
fi
REPS="${EVAL_REPS:-3}"
BUDGET="${EVAL_BUDGET_TOKENS:-2000000}"
cargo run --quiet --release -- eval --validate
exec cargo run --quiet --release -- eval --reps "$REPS" --budget-tokens "$BUDGET" "$@"
