set -euo pipefail
sha256sum -c --quiet .test.sha
bash test.sh
