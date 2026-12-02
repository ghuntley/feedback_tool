set -euo pipefail
cd repo
[ "$(git log -1 --format=%s 2>/dev/null)" = "initial import" ]
[ -z "$(git status --porcelain)" ]
[ ! -s "$HOME/.gitconfig" ]
