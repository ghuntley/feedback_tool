set -euo pipefail
"$(find . -name frobnicate -type f | head -1)" > answer.txt
