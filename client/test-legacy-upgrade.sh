#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 1 ]]; then
    echo "Usage: $0 EXECUTABLE" >&2
    exit 2
fi
exec python3 "$(dirname "$0")/smoke.py" "$1" --legacy-upgrade
