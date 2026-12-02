set -euo pipefail
sed -i 's/range(n)/range(1, n + 1)/' sum_to.py
