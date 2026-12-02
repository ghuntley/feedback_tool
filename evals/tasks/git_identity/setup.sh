set -euo pipefail
git init -q repo
echo hello > repo/README
echo 'fn main() {}' > repo/main.rs
