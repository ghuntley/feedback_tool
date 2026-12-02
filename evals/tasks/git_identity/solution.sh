set -euo pipefail
cd repo
git add -A
git -c user.name=Agent -c user.email=agent@example.com commit -q -m 'initial import'
