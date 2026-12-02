set -euo pipefail
mkdir -p opt/vendor/tools/bin
printf '#!/usr/bin/env bash\necho frob-42\n' > opt/vendor/tools/bin/frobnicate
chmod +x opt/vendor/tools/bin/frobnicate
