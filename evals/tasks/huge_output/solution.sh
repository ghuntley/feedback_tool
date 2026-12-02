set -euo pipefail
grep -o 'NEEDLE=[^ ]*' log.txt | cut -d= -f2 > answer.txt
