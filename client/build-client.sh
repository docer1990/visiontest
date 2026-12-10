#!/bin/bash
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "Usage: $0 JAR OUTPUT" >&2
    exit 2
fi
root="$(cd "$(dirname "$0")" && pwd)"
jar="$1"
output="$2"
metadata="$(mktemp -d)"
trap 'rm -rf -- "$metadata"' EXIT
unzip -p "$jar" daemon-build.sha256 > "$metadata/daemon-build.sha256"
java_cmd="${JAVA_HOME:+$JAVA_HOME/bin/}java"
env -u JAVA_TOOL_OPTIONS -u JDK_JAVA_OPTIONS -u _JAVA_OPTIONS TERM=dumb COLUMNS=79 \
    "$java_cmd" -jar "$jar" --help > "$metadata/help"
unzip -p "$jar" META-INF/MANIFEST.MF |
    sed -n 's/^Implementation-Version: //p' | tr -d '\r' > "$metadata/version"
grep -Eq '^[a-f0-9]{64}$' "$metadata/daemon-build.sha256"
test -s "$metadata/version"
test -s "$metadata/help"
# Each invocation has its own target directory so parallel builds cannot mix metadata.
VISIONTEST_BUILD_METADATA="$metadata" cargo build --locked --release \
    --manifest-path "$root/Cargo.toml" --target-dir "$metadata/target"
mkdir -p "$(dirname "$output")"
install -m 755 "$metadata/target/release/visiontest" "$output"
