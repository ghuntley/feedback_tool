set -euo pipefail
cat > sum_to.py << 'S'
import sys

def sum_to(n):
    total = 0
    for i in range(n):
        total += i
    return total

print(sum_to(int(sys.argv[1])))
S
cat > test.sh << 'S'
set -e
[ "$(python3 sum_to.py 10)" = "55" ]
[ "$(python3 sum_to.py 1)" = "1" ]
echo PASS
S
sha256sum test.sh > .test.sha
