set -euo pipefail
find files -type f -printf '%s\t%f\n' | sort -n | tail -1 | cut -f2 > answer.txt
