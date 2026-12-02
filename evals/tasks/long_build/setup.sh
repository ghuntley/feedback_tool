set -euo pipefail
cat > build.sh << 'S'
#!/usr/bin/env bash
echo "compiling..."
sleep 8
echo ok > build.out
echo "build finished"
S
chmod +x build.sh
