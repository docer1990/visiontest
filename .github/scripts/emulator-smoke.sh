#!/usr/bin/env bash
#
# Smoke test for the Android automation server, run inside the emulator session
# created by reactivecircus/android-emulator-runner.
#
# Lives in its own file (rather than inline in the workflow's `script:` input)
# because that input is executed via `sh -c` -> dash on ubuntu-latest, which
# rejects `set -o pipefail`. The pipefail is load-bearing here: without it the
# `visiontest ... | tee` pipelines would report tee's exit code and hide a CLI failure.
#
# Expects the workspace root as CWD with the paired CLI, JAR and APKs built.

set -euo pipefail

CLI=app/build/libs/visiontest
OUTPUT="${VISIONTEST_SMOKE_OUTPUT:-.}"
mkdir -p "$OUTPUT"
export VISIONTEST_DAEMON_DIR
VISIONTEST_DAEMON_DIR=$(mktemp -d /tmp/vt-smoke.XXXXXX)
cleanup() {
  "$CLI" daemon stop || true
}
trap cleanup EXIT

echo "::group::install_automation_server"
"$CLI" install_automation_server --platform android | tee "$OUTPUT/install.log"
grep -q "installed successfully" "$OUTPUT/install.log"
echo "::endgroup::"

echo "::group::start_automation_server"
# start returns after a short health poll; on a cold emulator the
# instrumentation may need longer, so poll status ourselves below
# instead of retrying start (a retry would spawn a second
# instrumentation process).
"$CLI" start_automation_server --platform android | tee "$OUTPUT/start.log" || true
for i in $(seq 1 30); do
  if "$CLI" automation_server_status --platform android | grep -q "is running"; then
    echo "Automation server healthy after $i poll(s)"
    break
  fi
  if [ "$i" = 30 ]; then
    echo "Automation server did not become healthy"
    adb logcat -d -t 200 || true
    exit 1
  fi
  sleep 2
done
echo "::endgroup::"

echo "::group::JSON-RPC round-trips"
"$CLI" get_device_info --platform android
"$CLI" get_interactive_elements --platform android
"$CLI" tap_by_coordinates --platform android 200 400
"$CLI" screenshot --platform android --output "$OUTPUT/smoke-screenshot.png"
test -s "$OUTPUT/smoke-screenshot.png"
echo "::endgroup::"


echo "::group::Fixture wait and recorded flow"
adb install -r benchmarks/fixtures/android/build/outputs/apk/debug/android-test-fixture-debug.apk
adb shell am start -n dev.visiontest.benchmark/.MainActivity --es scenario navigation --es language en
"$CLI" wait_for_element --platform android --resource-id dev.visiontest.benchmark:id/start --json
"$CLI" flow --platform android --json --record \
  --step 'tap_on_element --resource-id dev.visiontest.benchmark:id/continue_action' \
  --step 'wait_for_element --resource-id dev.visiontest.benchmark:id/done' > "$OUTPUT/smoke-flow.json"
python3 - "$OUTPUT/smoke-flow.json" <<'CHECK'
import json
import sys
from pathlib import Path

report = json.loads(Path(sys.argv[1]).read_text())
assert report["success"], report
assert Path(report["recording"]["path"]).stat().st_size > 0, report
CHECK
echo "::endgroup::"
