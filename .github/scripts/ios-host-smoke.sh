#!/usr/bin/env bash
# Run against the simulator serving the XCUITest session on port 9009.
set -euo pipefail

cli=build/visiontest
app=dev.visiontest.benchmark
output=$(mktemp -d /tmp/vt-ios.XXXXXX)
"$cli" --trace-performance "$output/discovery.jsonl" --standalone available_device -p ios --json \
    > "$output/device.json" || {
    status=$?
    if [[ -s "$output/discovery.jsonl" ]]; then
        grep '"stage":"simctl"' "$output/discovery.jsonl" >&2 || true
    fi
    exit "$status"
}
target=$(python3 - "$output" <<'DISCOVERY'
import json
import sys
from pathlib import Path

output = Path(sys.argv[1])
with (output / "discovery.jsonl").open() as trace:
    inventory = next(event for event in map(json.loads, trace) if event.get("stage") == "simctl")
print(f"simctl list devices took {inventory['durationNs'] / 1e9:.3f}s", file=sys.stderr)
device = json.loads((output / "device.json").read_text())
assert device["state"] == "Booted", device
print(device["id"])
DISCOVERY
)
if [[ -n "${IOS_TARGET:-}" && "$target" != "$IOS_TARGET" ]]; then
    echo "Expected XCUITest simulator $IOS_TARGET, host selected $target" >&2
    exit 1
fi
echo "Testing $target with artifacts in $output"
if [[ -z "${IOS_FIXTURE_APP:-}" ]]; then
    xcodebuild build -project benchmarks/fixtures/ios/BenchmarkFixture.xcodeproj \
        -scheme BenchmarkFixture -destination "platform=iOS Simulator,id=$target" \
        -derivedDataPath "$output/fixture" -quiet
    IOS_FIXTURE_APP="$output/fixture/Build/Products/Debug-iphonesimulator/BenchmarkFixture.app"
fi
xcrun simctl install "$target" "$IOS_FIXTURE_APP"
xcrun simctl launch --terminate-running-process "$target" "$app" navigation en

# The simulator may be busy again after installing and launching the fixture.
# Exit 3 means the host failed its health probe before dispatching device.getInfo.
max_attempts=12
for ((attempt=1; attempt<=max_attempts; attempt++)); do
    trace="$output/info-$attempt.jsonl"
    if "$cli" --trace-performance "$trace" --standalone get_device_info -p ios --json > "$output/info.json"; then
        break
    else
        status=$?
    fi
    if [[ -s "$trace" ]]; then
        grep '"stage":"health"' "$trace" >&2 || true
    fi
    if (( status != 3 || attempt == max_attempts )); then
        exit "$status"
    fi
    echo "Waiting for iOS server readiness after fixture launch (attempt $attempt/$max_attempts)" >&2
    sleep 2
done

"$cli" --standalone wait_for_element -p ios --resource-id continue --bundle-id "$app" --json
"$cli" --standalone screenshot -p ios --output "$output/screen.png"
"$cli" --standalone flow -p ios --json --record \
    --step "tap_on_element --resource-id continue --bundle-id $app" \
    --step "wait_for_element --resource-id done --bundle-id $app" > "$output/flow.json"

python3 - "$output" <<'CHECK'
import json
import sys
from pathlib import Path

output = Path(sys.argv[1])
assert json.loads((output / "info.json").read_text())["success"]
assert (output / "screen.png").read_bytes().startswith(b"\x89PNG\r\n\x1a\n")
report = json.loads((output / "flow.json").read_text())
assert report["success"] and report["recording"]["status"] == "succeeded", report
assert Path(report["recording"]["path"]).stat().st_size > 0, report
CHECK
