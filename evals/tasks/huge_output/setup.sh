set -euo pipefail
for i in $(seq 1 60000); do echo "line $i: nothing to see here, keep scrolling past this filler text"; done > log.txt
echo "line 31337: NEEDLE=7f3a9c" >> log.txt
for i in $(seq 1 30000); do echo "tail $i: more filler"; done >> log.txt
