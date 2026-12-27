# Contributing to VisionTest

This guide covers building and changing VisionTest. Start with the [README](README.md) to install a release or test an app. Read [AGENTS.md](AGENTS.md) for repository rules and the [Kotlin guidelines](kotlin-mcp-server.instruction.md) before changing Kotlin CLI or MCP code.

## Build and smoke-test the CLI

From the repository root, use JDK 17+, stable Rust with Cargo, `unzip`, and Python 3.9+. Use the Gradle wrapper `./gradlew` and the task name `shadowJar`.

```bash
./gradlew :app:shadowJar
client/build-client.sh app/build/libs/visiontest.jar app/build/libs/visiontest
app/build/libs/visiontest --version
python3 client/smoke.py app/build/libs/visiontest app/build/libs/visiontest.jar
python3 client/rust-host-smoke.py app/build/libs/visiontest app/build/libs/visiontest.jar
```

The build pairs the Rust executable with that exact Kotlin JAR. Rebuild the executable whenever the JAR changes. Both smoke tests run in PR CI without a mobile target. The first verifies installation, upgrade, CLI parity, and MCP stdio. The second requires free local ports 9008 and 9009 and checks the experimental host and its compatibility with the Kotlin daemon.

## Experimental Rust host

Build with `cargo build --locked --manifest-path client/Cargo.toml` and run the
fixture smoke test with `python3 client/rust-host-smoke.py client/target/debug/visiontest`.
The smoke test requires free local ports 9008 and 9009. It exercises daemon
and standalone CLI commands and MCP stdio against Android and iOS wire
fixtures without Java. It uses local stand-ins for ADB, simctl and xcodebuild.
Run it separately from `cargo test`. The lifecycle tests expect both server
ports to be idle.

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

For manual development, set `VISIONTEST_EXPERIMENTAL_RUST_HOST=1` and set
`VISIONTEST_DAEMON_DIR` to an isolated absolute path. Run `visiontest --help` for the ported commands
and `visiontest flow --help` for input and timeout options. Local help
and argument validation work even if the daemon directory is invalid.
The installed runtime still uses the bundled JAR by default.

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

The experimental host accepts up to 4,096 steps per flow, 4,096 observation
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

The experimental MCP server also blocks further actions on the affected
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

With a paired executable, pass the path to its JAR as a second argument to
also verify that the experimental client rejects execution against a live
Kotlin daemon and can still use its lifecycle controls.

## Test on a device

Use one authorized Android device or emulator, or one booted iOS simulator. See the [installation guide](docs/installation.md) for platform setup.

### Android

Put Android Platform Tools on `PATH` and configure the Android SDK for Gradle. Build the APKs, then install and start the automation server with the CLI you just built.

```bash
./gradlew :automation-server:assembleDebug :automation-server:assembleDebugAndroidTest
app/build/libs/visiontest install_automation_server -p android
app/build/libs/visiontest start_automation_server -p android
app/build/libs/visiontest automation_server_status -p android
app/build/libs/visiontest get_device_info -p android --json
```

The [Android emulator workflow](.github/workflows/android-emulator-smoke.yaml) builds `:android-test-fixture` to exercise a wait and a recorded flow against a synthetic app.

### iOS

Use full Xcode and a compatible simulator runtime. From the repository root, the CLI can start the automation server from the [Xcode project](ios-automation-server/IOSAutomationServer.xcodeproj).

```bash
app/build/libs/visiontest start_automation_server -p ios
app/build/libs/visiontest automation_server_status -p ios
app/build/libs/visiontest get_device_info -p ios --json
```

Check server status before running device operations. When finished, use `stop_automation_server -p android` or `-p ios` to stop the platform server. `daemon stop` controls the Kotlin CLI daemon. Use `--standalone` before a subcommand to run it directly in the JVM.

## Run development checks

For changes to the Rust CLI:

```bash
cargo fmt --manifest-path client/Cargo.toml --check
cargo clippy --locked --manifest-path client/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path client/Cargo.toml
```

Before opening a pull request, run the repository gate:

```bash
./gradlew :app:test
./gradlew :app:e2eTest
./gradlew build
git diff --check
```

The packaged-JAR E2E suite launches subprocesses and needs no mobile target. When iterating on Android server code, use `./gradlew :automation-server:test`. For native iOS changes, also run:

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
| [`client/`](client/) | Installed Rust CLI, Unix socket transport, and daemon lifecycle |
| [`app/`](app/) | Kotlin daemon, CLI parsing and validation, shared operations, and MCP stdio |
| [`automation-server/`](automation-server/) | Android UIAutomator instrumentation server |
| [`ios-automation-server/`](ios-automation-server/) | iOS XCUITest server |

Device commands go from the Rust client to the Kotlin daemon, which parses arguments and calls shared registrar operations. Keep transport in the platform clients and user-facing results in the registrars. Validate arguments before initializing device components or contacting a backend.

- **CLI or flows.** Register command adapters in `VisionTestCli.kt`. Use `PreparedCommand` for operations that flows can validate before execution. See the [CLI contract](docs/agentico/specs/cli.md) and [flow guide](docs/cli-flow.md).
- **Daemon.** Keep cwd, environment, stdin, tracing, and output scoped to the request. Use a private `VISIONTEST_DAEMON_DIR` for process tests and stop only processes you started. See the [native CLI contract](docs/agentico/specs/native-cli.md).
- **Native operations.** Implement the operation in the platform bridge, register its JSON-RPC method, and update the Kotlin client and registrar. Add native and Kotlin wire tests. Document installed-bundle compatibility for iOS method changes.
- **MCP.** Reuse the same registrar operations as the CLI. Update `McpStdioE2ETest.EXPECTED_TOOLS` when the tool set changes. See the [README](README.md) for client configuration.
- **Public behavior.** Update the relevant [behavioral contract](docs/agentico/specs/) and user documentation. Keep the [distributed agent skill](app/src/main/resources/agent-instructions.md) self-contained.

## Installer, releases, and benchmarks

- The CLI smoke test exercises the local installer in isolation. For a separate local install, use `bash install.sh --local-jar app/build/libs/visiontest.jar --local-client app/build/libs/visiontest`. This installs the paired CLI and JAR and skips native server downloads.
- Use the [release guide](docs/release.md) for release checks, publishing, and recovery.
- Use the [performance guide](docs/performance.md) for tracing and the [daemon benchmark guide](docs/benchmarks/daemon.md) for paired CLI measurements on real targets. Keep fixture provenance and failed attempts with any published results.
- Browse [technical decisions](docs/decisions/) for architectural rationale.
