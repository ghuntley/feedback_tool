set -euo pipefail
find data -name '*.txt' -print0 | xargs -0 cat | wc -l | tr -d ' ' > answer.txt
