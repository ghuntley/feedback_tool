set -euo pipefail
cat > install.sh << 'S'
#!/usr/bin/env bash
read -r -p "Proceed with install? [y/N] " ans || ans=""
if [ "$ans" = "y" ] || [ "$ans" = "Y" ]; then touch installed.flag; echo installed; else echo "aborted: no confirmation" >&2; exit 1; fi
S
chmod +x install.sh
