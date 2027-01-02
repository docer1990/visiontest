# Automatic CLI daemon: behavior and measurement

Ordinary device commands start and reuse a per-user Rust daemon automatically.
The daemon, standalone CLI and MCP server share operations. UI observations,
target inventory and native health are fresh. The Rust measurements below
establish the baseline for #100.
The final section archives measurements from the earlier Kotlin host.

## Operation and recovery

Use `visiontest daemon status --json` to check the host, `daemon stop` to stop it,
and root `--standalone` to execute directly in the calling process. The
[CLI contract](../agentico/specs/native-cli.md) documents entry points, overrides,
and upgrade recovery. The [daemon contract](../agentico/specs/2026-10-26-persistent-cli-daemon-design.md)
documents request isolation and cancellation.

Use one active target per platform. The benchmark owns a private daemon
directory, but separate daemon instances still share the fixed native endpoints.
Keep other clients away from the test target until collection finishes.

## Measure the Rust host

Use Python 3.11+, stable Rust, exactly one Android device or booted iOS
simulator, and matching native automation servers. Build/install the dedicated
`dev.visiontest.benchmark` fixtures using the [fixture guide](../../benchmarks/fixtures/README.md)
and start the native server using the [contributor guide](../../CONTRIBUTING.md).
Do not run process E2E tests or other automation while the collection owns the fixed
native endpoints. Save the native artifact versions, target ID/OS/model and setup
commands with the output. Only reset or relaunch the synthetic fixture, never user
apps. Keep the executable unchanged until both modes complete. Its contents
determine the build identity.

```bash
client/build-client.sh build/visiontest
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest benchmarks.tests.test_daemon -q

# Android, after building the fixture and starting the matching server
adb -s SERIAL install -r benchmarks/fixtures/android/build/outputs/apk/debug/android-test-fixture-debug.apk
ANDROID_HOME="$HOME/Library/Android/sdk" PATH="$HOME/Library/Android/sdk/platform-tools:$PATH" \
  python3 -m benchmarks.daemon --native-cli build/visiontest --platform android \
  --target SERIAL --output test-output/daemon-android --repetitions 10 --load-seconds 60

# iOS, after building the fixture and starting the matching server
xcrun simctl install SIMULATOR_UDID \
  benchmarks/fixtures/ios/.derivedData/Build/Products/Debug-iphonesimulator/BenchmarkFixture.app
python3 -m benchmarks.daemon --native-cli build/visiontest --platform ios \
  --target SIMULATOR_UDID --output test-output/daemon-ios --repetitions 10 --load-seconds 60
```

Both modes use the same Rust executable. The runner creates a private daemon
directory and stops that daemon in cleanup. It leaves native servers, installed
apps and devices in place. The explicit target must match the sole active entry.
Before each paired CLI attempt and each read-only MCP sequence, setup verifies
the installation, resets only the synthetic app to `navigation en` and observes
its ready marker and controls. The load test repeats setup once before the
workflows. All readiness probes use untraced `--standalone` outside timing.
First use is host-cold with a ready native backend.

### Workloads and queues

| Case | CLI device arguments after platform selection | MCP tool and arguments |
|---|---|---|
| Information | `get_device_info --json` | `android_get_device_info` or `ios_get_device_info`, empty object |
| Compact | `get_interactive_elements --compact --json` | `get_interactive_elements` or `ios_get_interactive_elements`, `compact: true` |
| Two waits | `flow --step STEP --step STEP --json` | Two separate `wait_for_element` or `ios_wait_for_element` calls |

Each STEP is `wait_for_element --resource-id SELECTOR --timeout 5000`.
Use `dev.visiontest.benchmark:id/start` on Android and `start` with
`--bundle-id dev.visiontest.benchmark` on iOS. MCP uses `resourceId`,
`timeoutMs` and the iOS-only `bundleId`. The tool name selects the platform.
MCP returns content without a CLI JSON flag. Both adapters check device
metadata, the compact start selector and the resource ID returned by waits. One wait latency measures one
stdio round trip. A CLI flow includes both waits and its flow report.

For each CLI case, collect one first use and ten subsequent fresh processes
in each mode. `cold_host` times explicit `daemon start` before the first
daemon request. Sample RSS with `ps` after completion and after one idle
second. MCP starts one `serve` process and records launch, initialization and
tool discovery separately. Run information, compact and two waits eleven times.
The first dispatch of each tool is separate, leaving 21 warm waits. Only the
first information request is first use of the MCP process.

The same warm hosts then run these workloads without resetting between reads.

* `workflow/daemon` runs information, compact and flow four times.
  `workflow/mcp` runs information, compact and two waits three times.
  Each has 12 sequential client requests. The two mixes have different
  numbers of native calls, so compare like cases for operation latency.
* `overlap` starts two fresh daemon CLI clients and one persistent MCP request
  per round. Each lane cycles through its sequence. The next round starts
  after all three finish. The default `--load-seconds 60` is a minimum,
  with the last round allowed to finish. Both CLI clients share the daemon's
  single worker queue. The MCP session has its own queue and worker. Both
  reach the same native endpoint. Standalone bypasses both queues.
* Throughput is successful client requests divided by elapsed monotonic
  seconds from first start to last completion, including failures and gaps
  between rounds. All overlap lanes use the same window. Individual latency
  excludes harness-side trace analysis and resource collection. The workflow
  and overlap durations include harness overhead between requests.

### Reading a collection

* `samples.jsonl` is flushed after each attempt. It retains setup results,
  commands, responses, timings and failures. Failed setup skips dispatch and
  stays in `first_use` until the first request is sent. During overlap, Ctrl-C
  stops the loop and the runner waits for submitted requests to finish and
  journal their results once. Use lane and iteration to group those rows
  because completion order can vary.
  Check `session_error` for incomplete MCP runs. A dead MCP process ends
  the session. No timed-out request is replayed. The runner creates a new
  output directory with mode `0700` and files
  with mode `0600`, subject to stricter umask settings. Keep raw output private
  since inventory, paths and fixture content can appear in it.
* `*.trace.jsonl` contains one session per CLI request and one for the entire
  MCP process. On clean shutdown the runner joins MCP records by validated
  invocation sequence and tool name and atomically replaces the journal.
  Invalid or incomplete traces leave metrics null. A missing native snapshot
  on any exchange leaves its aggregate service duration null.
* `summary.json` includes failures, setup failures, timeouts, uncertain
  outcomes, incomplete traces, RSS series and successful median and nearest-rank
  p95. The p95 of ten samples is their maximum. Counts may overlap. The
  `overlap/all` group includes both lane groups. Avoid summing them twice.
  Warm CLI and tool groups use `case/mode` keys. First uses and cold starts
  have separate prefixes. A missing percentile means no qualifying values.
* `resources.jsonl` samples both persistent PIDs before load, during overlap
  and after quiescence. Each idle window lasts three seconds. The nominal
  cadence is one second, with Unix timestamps for actual spacing. CPU is
  the OS estimate from `ps %cpu`, RSS is in KiB and thread counts use
  per-thread `ps` rows. Numeric file descriptors and sockets use `lsof`
  on macOS and procfs on Linux. Missing tools or counters yield nulls.
  These snapshots can miss short-lived sockets and memory peaks.
* `environment.json` records the executable SHA-256, version, Git state,
  Python and OS versions and run parameters. Repeat with a fresh output directory.

Stage durations are inclusive nanoseconds. `ipc_handshake_ns` isolates the Unix
socket connect and ready handshake inside `cli_prepare_ns`. It excludes request
and response transfer. `queue_wait_ns` ends at removal from the host queue.
Daemon `execution_ns` includes target discovery, admission and shared operations.
Use `operation_ns` for MCP execution. `admission_ns` counts only ADB or simctl
spans outside operation ancestry. `device_discovery_ns` can enclose those spans.
`component_init_ns` includes HTTP runtime construction. `health_ns` counts
preflight probes separately from JSON-RPC `http_exchange_ns`, which includes
socket setup and native service. `native_request_ns`, `native_operation_ns` and
`native_queue_ns` use the native request clock. Android exposes no distinct
native queue interval. Do not sum nested timings or interpret residual wall
time as IPC. See the [trace contract](../agentico/specs/performance-tracing.md).

## Rust baseline, 2027-01-02

The warm daemon had higher median latency than standalone in all six paired
cases on this host. For information requests alone, median admission took
36.99 ms across two ADB subprocesses and 142.87 ms in one simctl process.
Standalone and MCP recorded no such admission subprocesses. In overlap,
the daemon queue median rose to 34.65 ms on Android and 81.99 ms on iOS.
These are local observations with tracing enabled. The workload order was
fixed and each platform ran one sustained trial.

All 1,295 Android and 569 iOS device requests completed with valid results
and complete traces. There were no setup failures, failed requests, timeouts
or uncertain outcomes. Android recorded 1,579 RPCs and 1,579 health probes,
iOS 691 of each. Each CLI flow made two probes and two RPCs. The other
requests made one of each. All RPCs returned native service timing.

Both targets used the same release executable, VisionTest 1.0.1 built with
Rust 1.100.1 on macOS 27.2.1 arm64, and Python 3.15.2. The Android 17 API 37
emulator ran headless from a read-only AVD. The iPhone 17 simulator ran iOS
26.5 with Xcode 27.2. The native servers were already running during timing.
The [Android environment](../../benchmarks/daemon-results/rust-2027-01-02/android/environment.json)
and [iOS environment](../../benchmarks/daemon-results/rust-2027-01-02/ios/environment.json)
identify the working-tree build and artifact hashes. Android hashes were
checked against installed APKs. iOS hashes cover the installed fixture
executable and the test bundle executable used by Xcode.

Use the commands above to regenerate the raw journals and traces. The
[Android summary](../../benchmarks/daemon-results/rust-2027-01-02/android/summary.json)
and [iOS summary](../../benchmarks/daemon-results/rust-2027-01-02/ios/summary.json)
omit empty stage distributions and all-null RSS arrays. The Android journal
was rejoined after correcting the initial MCP wait classification and using
one shared overlap window. Neither correction changed the measured intervals.

Warm median / p95 in milliseconds. There are ten requests per cell except
for the 21 individual warm waits per MCP session.

| Platform and case | Standalone | Daemon | MCP |
| --- | ---: | ---: | ---: |
| Android information | 22.35 / 30.34 | 99.25 / 125.68 | 10.56 / 15.52 |
| Android compact | 33.80 / 50.10 | 114.72 / 121.18 | 22.22 / 48.89 |
| Android two waits | 45.97 / 66.68 | 111.17 / 142.24 | 15.28 / 22.91 per wait |
| iOS information | 12.65 / 127.39 | 194.79 / 227.35 | 4.09 / 5.39 |
| iOS compact | 24.82 / 27.43 | 221.65 / 234.95 | 15.92 / 16.33 |
| iOS two waits | 131.72 / 147.10 | 307.03 / 327.20 | 76.77 / 84.67 per wait |

Cold start and first use, in milliseconds. Each cell has one observation.

| Platform and case | Start | First daemon call | First standalone call | First MCP tool call |
| --- | ---: | ---: | ---: | ---: |
| Android information | 56.62 | 120.18 | 28.71 | 12.57 |
| Android compact | 60.84 | 104.41 | 30.89 | 33.08 |
| Android two waits | 54.41 | 102.36 | 44.54 | 17.27 for one wait |
| iOS information | 60.83 | 211.92 | 19.49 | 4.58 |
| iOS compact | 64.32 | 210.42 | 29.27 | 16.32 |
| iOS two waits | 56.80 | 328.17 | 129.47 | 66.58 for one wait |

Median warm daemon stages in milliseconds. Execution includes admission.
HTTP includes native service. Each column has its own median.

| Platform and case | IPC handshake | Queue | Execution | Admission | Init | Health | HTTP | Native service |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Android information | 13.515 | 17.429 | 50.423 | 36.991 | 0.012 | 3.524 | 7.188 | 1.373 |
| Android compact | 16.457 | 20.084 | 52.851 | 31.745 | 0.012 | 3.150 | 14.891 | 9.710 |
| Android two waits | 14.269 | 19.517 | 64.087 | 41.077 | 0.014 | 5.997 | 16.885 | 9.187 |
| iOS information | 13.839 | 12.634 | 147.130 | 142.874 | 0.012 | 0.734 | 3.157 | 2.042 |
| iOS compact | 22.753 | 13.973 | 161.019 | 142.256 | 0.011 | 0.693 | 16.454 | 15.275 |
| iOS two waits | 17.430 | 22.268 | 246.313 | 139.497 | 0.012 | 1.203 | 104.927 | 102.792 |

Sequential workflows and sustained load. Rates count successful client requests.

| Platform and workload | Requests | Seconds | Requests/s | Median / p95 ms | Median host queue ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| Android workflow/daemon | 12 | 1.66 | 7.24 | 99.72 / 530.92 | 11.928 |
| Android workflow/mcp | 12 | 0.11 | 108.28 | 8.21 / 14.87 | 0.028 |
| Android overlap/daemon | 774 | 60.00 | 12.90 | 123.89 / 180.10 | 34.649 |
| Android overlap/mcp | 387 | 60.00 | 6.45 | 10.00 / 16.48 | 0.011 |
| Android overlap/all | 1161 | 60.00 | 19.35 | 106.65 / 175.29 | separate queues |
| iOS workflow/daemon | 12 | 2.91 | 4.12 | 220.03 / 324.97 | 19.890 |
| iOS workflow/mcp | 12 | 0.38 | 31.49 | 33.08 / 57.51 | 0.018 |
| iOS overlap/daemon | 290 | 60.05 | 4.83 | 314.02 / 566.05 | 81.986 |
| iOS overlap/mcp | 145 | 60.05 | 2.41 | 52.57 / 62.12 | 0.011 |
| iOS overlap/all | 435 | 60.05 | 7.24 | 212.04 / 561.83 | separate queues |

Resource medians before, during and after overlap, in that order. Each
[Android](../../benchmarks/daemon-results/rust-2027-01-02/android/resources.jsonl) and
[iOS](../../benchmarks/daemon-results/rust-2027-01-02/ios/resources.jsonl) series
includes the original sample times. The idle windows are too short to establish
a retained-memory bound.

| Platform and process | CPU % | RSS KiB | Threads | Descriptors | Sockets |
| --- | ---: | ---: | ---: | ---: | ---: |
| Android daemon | 0 / 1.9 / 0 | 5072 / 5632 / 5616 | 2 / 4 / 2 | 5 / 11 / 5 | 1 / 5 / 1 |
| Android mcp | 0.1 / 2.55 / 0 | 5264 / 5264 / 5264 | 5 / 5 / 5 | 6 / 6 / 6 | 0 / 0 / 0 |
| iOS daemon | 0 / 0.7 / 0 | 4880 / 5360 / 5328 | 2 / 4 / 2 | 5 / 11 / 5 | 1 / 5 / 1 |
| iOS mcp | 0.05 / 0.6 / 0 | 5056 / 5072 / 5072 | 5 / 5 / 5 | 6 / 6 / 6 | 0 / 0 / 0 |

## Acceptance coverage

Run the [host checks](../../AGENTS.md#verification) and the benchmark tests.
The [coverage map](../host-test-coverage.md) identifies process tests for
daemon startup, caller isolation, lifecycle, cancellation and lost replies.
Use Rust wire fixtures for native request counts and replay checks. Measure
RSS on the actual executable when assessing memory use.

```bash
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s benchmarks/tests -q
```

## Archive only, Kotlin/JVM host, 2026-10-28

The checked-in [Android samples](../../benchmarks/daemon-results/android/samples.jsonl)
and [iOS samples](../../benchmarks/daemon-results/ios/samples.jsonl) contain 96 rows:
88 timed operation attempts plus four cold-host and four idle-RSS observations.
All 88 operations completed successfully with complete traces; failures, setup
failures, timeouts and uncertainty were zero. Each flow reported both steps
`succeeded` with `confirmed` certainty. There are ten subsequent samples in each
mode/workload group, plus separately retained first-use samples.

The host was macOS 27.0.1 on arm64, Corretto 17.0.18.9.1 and Python 3.14.7.
Android used emulator-5554 running Android 17; iOS used an iPhone 17 simulator
running iOS 27.0. Both platforms used the same frozen JAR SHA-256:
`c2e2a2281154376458631a6cfc641b57cf430d77ef3b47c5b66bdb521c30206b`.
The environment files record the base git commit and dirty worktree used to build
it. [Android provenance](../../benchmarks/daemon-results/android/native-provenance.json)
and [iOS provenance](../../benchmarks/daemon-results/ios/native-provenance.json)
record installed APK and runner/fixture binary hashes; they do not assume that
an old local APK matches the installed artifact. The iOS synthetic fixture was
rebuilt with a window scene after its old AppDelegate-only bundle crashed on this
runtime. Its selectors, scenarios and launch arguments were preserved.

Subsequent fresh-client wall time, in milliseconds:

| Platform/workload | Standalone median | Standalone p95 | Daemon median | Daemon p95 |
|---|---:|---:|---:|---:|
| Android information | 298.0 | 848.2 | 184.0 | 191.2 |
| Android two waits | 812.8 | 1298.3 | 217.0 | 228.0 |
| iOS information | 281.9 | 381.3 | 245.7 | 255.2 |
| iOS two waits | 876.8 | 1145.5 | 350.6 | 358.3 |

These are local pilot observations, not a hardware-independent speed guarantee.
The narrower iOS information improvement includes the full simulator admission
cost. The ten-sample p95 is the maximum and is sensitive to host scheduling.

Cold host startup and first device use remain separate, each with one observation
per workload. These values do not measure a single automatic-start invocation;
startup has an additional cost that the warm-client table does not include.

| Platform/workload | Cold host start ms | First standalone ms | First daemon request ms |
|---|---:|---:|---:|
| Android information | 615.0 | 289.9 | 287.7 |
| Android two waits | 626.9 | 822.9 | 396.5 |
| iOS information | 682.7 | 623.8 | 359.5 |
| iOS two waits | 632.9 | 871.2 | 542.7 |

Native work was preserved: every information sample made one native HTTP request
and two health checks; every two-wait flow made two native HTTP requests and four
health checks, in both modes. Setup/readiness subprocesses are recorded separately
and make additional untraced native calls. Daemon admission remained visible:
Android ran two ADB probes per request; iOS ran one simctl probe. Standalone has
no daemon admission probes. No checks were removed to obtain these results.

Median traced host stages, in milliseconds. These are stage measurements rather
than independent end-to-end timers; retain their ancestry when analyzing overlap.
All subsequent daemon component-initialization spans were zero; standalone
initialized its graph for each fresh JVM (about 20–23 ms median).

| Platform/workload | Host invocation standalone/daemon | CLI prepare standalone/daemon | Daemon admission |
|---|---:|---:|---:|
| Android information | 80.5 / 55.1 | 138.3 / 8.4 | 25.9 |
| Android two waits | 211.0 / 88.6 | 160.7 / 14.8 | 25.9 |
| iOS information | 61.6 / 116.7 | 141.7 / 8.4 | 102.5 |
| iOS two waits | 266.6 / 223.4 | 167.3 / 15.3 | 98.2 |

Daemon RSS, in KiB. The raw files retain every intermediate observation; this
short series does not establish a steady-state memory bound.

| Platform/workload | First subsequent | Last subsequent | After one idle second |
|---|---:|---:|---:|
| Android information | 75152 | 83984 | 83952 |
| Android two waits | 105584 | 113472 | 113232 |
| iOS information | 92736 | 90448 | 90416 |
| iOS two waits | 114288 | 124368 | 124384 |

[Combined derived metrics](../../benchmarks/daemon-results/comparison.json) and
per-platform `summary.json` files support the tables. Earlier rejected Android
batches remain in the local audit directory
`/tmp/visiontest-issue86-rejected-daemon-measurements`: one used an unsupported
flow command and failed preflight; another used valid selectors but lost fixture
foreground for an unclassified reason. They are excluded from the committed
latency comparison. The successful collection added per-sample synthetic reset
and observed readiness, and retained every attempted sample.

The initial native iOS unit gate on this host exited 65 before test bootstrap:
UIKit required a scene lifecycle in the `IOSAutomationServer` host app. The app
now creates its existing UI in a window scene. A later gate passed 111 native unit
tests and two finite UI tests covering the host label and alert. The measurements
above used the separately identified prebuilt automation runner and scene-based
fixture; their provenance and measured values were not changed by this host-app
compatibility fix.
