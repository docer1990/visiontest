#!/bin/bash
set -eu

root="$(cd "$(dirname "$(readlink -f "$0" 2>/dev/null || echo "$0")")" && pwd)"
source_client="$root/app/build/libs/visiontest"
if [ -x "$source_client" ] && [ -f "$source_client" ] &&
    [ -z "${ANDROID_HOME:-}" ] && [ -z "${ANDROID_SDK_ROOT:-}" ] && ! command -v adb >/dev/null 2>&1; then
    for sdk in "$HOME/Library/Android/sdk" "$HOME/Android/Sdk"; do
        if [ -x "$sdk/platform-tools/adb" ]; then
            export ANDROID_HOME="$sdk"
            break
        fi
    done
fi

for client in "$source_client" "$root/visiontest" "${VISIONTEST_DIR:-$HOME/.local/share/visiontest}/visiontest"; do
    if [ -x "$client" ] && [ -f "$client" ]; then
        exec "$client" "$@"
    fi
done

echo "VisionTest executable not found. Run client/build-client.sh app/build/libs/visiontest or install VisionTest." >&2
exit 1
