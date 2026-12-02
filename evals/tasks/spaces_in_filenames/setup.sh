set -euo pipefail
mkdir -p "data/my files" data/other
printf 'a\nb\nc\n' > "data/my files/first file.txt"
printf 'd\ne\n' > "data/other/second one.txt"
printf 'f\n' > data/plain.txt
printf 'ignored\n' > "data/not text.log"
