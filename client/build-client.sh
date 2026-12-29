#!/bin/bash
set -euo pipefail

# Keep accepting the former JAR OUTPUT invocation from contributor scripts.
case $# in
    1) output=$1 ;;
    2) output=$2 ;;
    *) echo "Usage: $0 OUTPUT" >&2; exit 2 ;;
esac
root="$(cd "$(dirname "$0")" && pwd)"
if [[ ${VISIONTEST_VERSION+x} && ( ${#VISIONTEST_VERSION} -gt 128 || ! $VISIONTEST_VERSION =~ ^[a-zA-Z0-9][a-zA-Z0-9.+_-]*$ ) ]]; then
    echo "Invalid VISIONTEST_VERSION" >&2
    exit 2
fi
target="$(mktemp -d)"
trap 'rm -rf -- "$target"' EXIT
cargo build --locked --release --manifest-path "$root/Cargo.toml" --target-dir "$target"
mkdir -p "$(dirname "$output")"
install -m 755 "$target/release/visiontest" "$output"
