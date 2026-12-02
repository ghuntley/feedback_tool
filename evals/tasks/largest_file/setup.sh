set -euo pipefail
mkdir -p files/a files/b/c
head -c 1000 /dev/zero > files/a/small.bin
head -c 50000 /dev/zero > "files/b/c/big one.bin"
head -c 20000 /dev/zero > files/medium.bin
