#!/bin/bash
set -eu

root="$(cd "$(dirname "$(readlink -f "$0" 2>/dev/null || echo "$0")")" && pwd)"
for client in "$root/app/build/libs/visiontest" "$root/visiontest" "${VISIONTEST_DIR:-$HOME/.local/share/visiontest}/visiontest"; do
    if [ -x "$client" ] && [ -f "$client" ]; then
        exec "$client" "$@"
    fi
done

echo "VisionTest executable not found. Run client/build-client.sh app/build/libs/visiontest or install VisionTest." >&2
exit 1
