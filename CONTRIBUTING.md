# Contributing to VisionTest

This guide covers building and changing VisionTest. Start with the [README](README.md) to install a release or test an app. Read [AGENTS.md](AGENTS.md) for repository rules.

## Build and smoke-test the CLI

Use stable Rust with Cargo and Python 3.9+ from the repository root.
The locked host requires Rust 1.91.0 or later.

```bash
client/build-client.sh build/visiontest
build/visiontest --version
python3 client/smoke.py build/visiontest
python3 client/rust-host-smoke.py build/visiontest
```

The build uses the version in `client/Cargo.toml`. Set `VISIONTEST_VERSION`
to override it at build time. The legacy `client/build-client.sh JAR OUTPUT`
form ignores its first argument. For a debug build, run
`cargo build --locked --manifest-path client/Cargo.toml`.

Both smoke tests exercise the default Rust host without Java or a mobile device.
The first checks the installed CLI and daemon. The second runs daemon CLI,
standalone CLI and MCP stdio against Android and iOS wire fixtures, with local
stand-ins for ADB, simctl and xcodebuild. Run it separately from `cargo test`
with local ports 9008 and 9009 free.

JDK 17+ is needed for Android builds and the [isolated legacy upgrade test](docs/legacy-daemon.md).
Use the pinned fixture to start the previous Kotlin daemon.

```bash
client/test-legacy-upgrade.sh build/visiontest
```

The new CLI must refuse device work against that daemon while allowing status
and explicit stop. It must never replay a command or silently switch to standalone.

## Rust host behavior

Use `available_device`, `list_apps`, `info_app <id>` and `launch_app <id>`
before starting the automation server. The first three accept `--json`.
For Android, run `install_automation_server -p android` with the APK pair
available. Both platforms support `start_automation_server`,
`automation_server_status` and `stop_automation_server`. Use the same daemon
or MCP session to start and stop an iOS server. A new standalone process
cannot stop a previous process's Xcode child. The Rust host passes the
selected simulator's UDID to Xcode for both prebuilt and source launches,
so simulators on different runtimes can share a name.

Both platforms support `find_element`, `get_interactive_elements` and
`wait_for_element` as individual commands. Use `--compact` for host-side filtering
by type and region, and `wait_for_element --gone` to wait for disappearance.
MCP exposes separate `wait_for_element` and `wait_until_gone` tools.
The iOS tools use the `ios_` prefix and accept an optional `bundleId`.

For element actions, use `tap_on_element`, `swipe_on_element`, `long_press`,
`double_tap` and `input_text` from either CLI mode, MCP or a flow.
Long presses and double taps accept either selectors or both `--x` and `--y`.
For input, use `--target-text` or another target selector to focus a field,
or omit the target to type into the focused field. An empty string is valid.
Tap, targeted input and selector gestures accept `--timeout` from 1 to 30,000 ms
(default 10,000). Native servers resolve the target and act in one request.

For manual development, set `VISIONTEST_DAEMON_DIR` to an isolated absolute
path. Run `visiontest --help` for the command list and `visiontest flow --help`
for input and timeout options. Local help and argument validation work even
if the daemon directory is invalid.

The Rust host supports the [flow steps, observations and recording options](docs/cli-flow.md)
in daemon and standalone mode. Waits and screenshots are valid steps. To
collect a hierarchy or interactive elements, use `--observe` or `--on-failure`.
The host resolves relative paths against the caller's directory. Each flow
stores its observation files and requested video in one
`flow-artifacts/<invocation>/` directory. A required recording can fail
after the last step. Check both the flow result and `recording.status`.

Use `--trace-performance trace.jsonl` before the CLI command or set
`VISIONTEST_TRACE_PERFORMANCE` for MCP. Each CLI request gets its own trace
session even when the daemon is reused. Use separate files for simultaneous
sessions. See [performance tracing](docs/performance.md) for the schema.

The host accepts up to 4,096 steps per flow, 4,096 observation
and evidence requests combined, and 64 tokens per step including the command.
Use `--file` for regular files and `--stdin` for pipes. Both inputs have an 8 MiB limit.
The host waits up to five seconds for a file before failing preflight.
A stalled filesystem read may continue in the background. If both reader
slots are occupied, use `--stdin` or retry after the filesystem recovers.
The flow timeout starts after input validation and includes queue wait and
target discovery. Step timeouts include response validation. A timeout after
a confirmed reply stops the flow and retains the result within the report budget.
The report reserves space for diagnostics
and marks step and observation results that exceed the shared 48 MiB budget as omitted.

If an action loses its reply or receives an invalid response, inspect the UI
before retrying. The daemon blocks further actions on that platform while
allowing reads. The daemon stays running while any platform is fenced, even
after the usual idle timeout. Check `visiontest daemon status --json` for `fenced`. Restart
the native backend and stop the daemon with `visiontest daemon stop` before
issuing another action.

If the daemon receives an action reply that exceeds its 64 MiB output limit
including the final newline, the CLI exits with code 1 and warns against
replaying the action. Inspect the UI to check the effect. In standalone
mode a closed output pipe also yields exit 1. Check stderr for the action
diagnostic before deciding what to do next. Even a failed flow can have
completed earlier actions. Avoid repeating the flow to recover lost output.

The MCP server also blocks further actions on the affected
platform for the rest of the session if an action has an uncertain outcome,
including cancellation after dispatch. Reads and the other platform remain
available. On a fenced iOS session, `ios_list_apps` and `ios_info_app` can
query a booted simulator but cannot boot one. Cancellation after a successful
`simctl boot` and before `bootstatus` starts also blocks further actions.
Inspect the UI and restart the
native backend and MCP session before resuming actions.

An MCP action can wait up to ten seconds in the queue. Its execution
timeout starts when the worker begins the action.

| MCP action | Execution timeout |
| --- | ---: |
| `ios_start_automation_server` | 200 seconds |
| Element taps, text input, long presses and double taps | 45 seconds |
| Android `start_automation_server` and `stop_automation_server` | 30 seconds |
| All other actions, including `ios_stop_automation_server` | 10 seconds |

Keep reading MCP stdout while sending requests. The server discards an input line over
8 MiB and resumes at the next line. Queued actions can expire while output
is blocked. Each of the ten pending output slots can hold one tool result
or up to 128 immediate replies, such as pings. If another slot is needed
while all ten are occupied, the session ends and queued work is cancelled.
MCP swipes require
positive steps and default to 20.

The Rust daemon prepares up to eight flows at once. A flow waiting for
stdin leaves the device worker free. Check `daemon status --json` for the
`preparing` count. The 30-second queue timer starts after validation.

If stdout closes, the client still reads the daemon's final status and
diagnostics. A successful command with lost output exits 1. A failed
command keeps its original exit code. Check stderr before retrying.

If you interrupt a flow or lose the daemon connection before the client
finishes sending stdin, no steps can run. After the client sends the end of
input, the outcome can be uncertain. Check the device before retrying.

## Test on a device

Use one authorized Android device or emulator, or one booted iOS simulator. See the [installation guide](docs/installation.md) for platform setup.

### Android

Put Android Platform Tools on `PATH` and configure the Android SDK for Gradle. Build the APKs, then install and start the automation server with the CLI you just built.

```bash
./gradlew :automation-server:assembleDebug :automation-server:assembleDebugAndroidTest
build/visiontest install_automation_server -p android
build/visiontest start_automation_server -p android
build/visiontest automation_server_status -p android
build/visiontest get_device_info -p android --json
```

The [Android emulator workflow](.github/workflows/android-emulator-smoke.yaml) builds `:android-test-fixture` to exercise a wait and a recorded flow against a synthetic app.

### iOS

Use full Xcode and a compatible simulator runtime. From the repository root, the CLI can start the automation server from the [Xcode project](ios-automation-server/IOSAutomationServer.xcodeproj).

```bash
build/visiontest start_automation_server -p ios
build/visiontest automation_server_status -p ios
build/visiontest get_device_info -p ios --json
```

Check server status before running device operations. When finished, use `stop_automation_server -p android` or `-p ios` to stop the platform server. `daemon stop` controls the Rust CLI daemon. Use `--standalone` before a subcommand to run it directly in the calling process.

## Run development checks

For Rust CLI changes, build with the minimum compiler declared in
[`client/Cargo.toml`](client/Cargo.toml), then run the remaining checks on
stable. With rustup, install the minimum compiler once with
`rustup toolchain install 1.91.0 --profile minimal`.

```bash
cargo +1.91.0 build --locked --manifest-path client/Cargo.toml
cargo fmt --manifest-path client/Cargo.toml --check
cargo clippy --locked --manifest-path client/Cargo.toml --all-targets --all-features -- -D warnings
cargo test --locked --manifest-path client/Cargo.toml
RUSTDOCFLAGS="-D warnings" cargo doc --locked --manifest-path client/Cargo.toml --no-deps
```

Before opening a pull request, run the repository gate:

```bash
client/test-legacy-upgrade.sh build/visiontest
./gradlew build
git diff --check
```

See the [host test coverage map](docs/host-test-coverage.md) for the Rust and process tests that preserve compatibility. When iterating on Android server code, use `./gradlew :automation-server:test`. For native iOS changes, also run:

```bash
xcodebuild test \
  -project ios-automation-server/IOSAutomationServer.xcodeproj \
  -scheme IOSAutomationServer \
  -destination 'platform=iOS Simulator,name=iPhone 17' \
  -only-testing:IOSAutomationServerTests
```

Keep coverage floors and lint and detekt baselines unchanged.

## Where to make changes

| Component | Responsibility |
| --- | --- |
| [`client/`](client/) | Installed Rust CLI, Unix socket transport and daemon, MCP stdio, flows, and shared operations |
| [`automation-server/`](automation-server/) | Android UIAutomator instrumentation server |
| [`ios-automation-server/`](ios-automation-server/) | iOS XCUITest server |

The Rust CLI, daemon and MCP server call shared operations in `client/src/host_operations.rs`. Keep transport in the platform clients and user-facing results in the operation layer. Validate arguments before initializing device components or contacting a backend.

- **CLI or flows.** Register command adapters in `client/src/host_cli.rs`. In `client/src/host_flow/`, validate every step in `preflight.rs` before admission, run steps in `execution.rs` and format results in `reporting.rs`. See the [CLI contract](docs/agentico/specs/cli.md) and [flow guide](docs/cli-flow.md).
- **Daemon.** Keep cwd, environment, stdin, tracing, and output scoped to the request. Use a private `VISIONTEST_DAEMON_DIR` for process tests and stop only processes you started. See the [native CLI contract](docs/agentico/specs/native-cli.md).
- **Native operations.** Implement the operation in the platform bridge, register its JSON-RPC method, and update the Rust operation. Add native tests, Rust wire tests and process checks against current and older responses. Document installed-bundle compatibility for iOS method changes.
- **MCP.** In `client/src/host_mcp/`, define tool schemas in `catalog.rs` and prepare calls in `calls.rs` using the shared CLI operations. Keep framing in `stdio.rs` and queue admission in `queue.rs`. Update [the CLI and MCP inventory](client/fixtures/host-contract.json) and discovery tests when commands or tools change. See the [README](README.md) for client configuration.
- **Public behavior.** Update the relevant [behavioral contract](docs/agentico/specs/) and user documentation. Keep the [distributed agent skill](client/resources/agent-instructions.md) self-contained.

## Installer, releases, and benchmarks

- The CLI smoke test exercises the local installer in isolation. For a separate local install, use `bash install.sh --local-client build/visiontest`. This installs the Rust executable and skips native server downloads.
- Use the [release guide](docs/release.md) for release checks, publishing, and recovery.
- Use the [performance guide](docs/performance.md) for tracing and the [daemon benchmark guide](docs/benchmarks/daemon.md) for measuring the Rust host and interpreting historical Kotlin results. Keep fixture provenance and failed attempts with any published results.
- Browse [technical decisions](docs/decisions/) for architectural rationale.
