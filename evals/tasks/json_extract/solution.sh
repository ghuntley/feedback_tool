set -euo pipefail
python3 -c 'import json; u = json.load(open("data.json"))["users"]; print(max(u, key=lambda x: x["score"])["name"])' > answer.txt
