# Contributing to VisionTest

This guide is for changing VisionTest itself. For installing or using the
product, start with [README.md](README.md). Repository guidance for coding
agents lives in [AGENTS.md](AGENTS.md); the skill distributed into client
projects lives in
[app/src/main/resources/agent-instructions.md](app/src/main/resources/agent-instructions.md).
Behavioral contracts live under [docs/agentico/specs/](docs/agentico/specs/).

Before changing Kotlin MCP or CLI code under `app/src/`, read
[kotlin-mcp-server.instruction.md](kotlin-mcp-server.instruction.md). Preserve
the shared registrar operations used by MCP and CLI, and update the behavioral
specification whenever public behavior changes.

## Build from Source

```bash
git clone https://github.com/docer1990/visiontest.git
cd visiontest

# Build MCP Server JAR
./gradlew shadowJar
# Output: app/build/libs/visiontest.jar

# Build Android Automation Server APKs
./gradlew :automation-server:assembleDebug :automation-server:assembleDebugAndroidTest

# Install both APKs on a connected device (required for Android automation)
./gradlew :automation-server:installDebug :automation-server:installDebugAndroidTest

# Build iOS test bundle (macOS only)
xcodebuild build-for-testing \
  -project ios-automation-server/IOSAutomationServer.xcodeproj \
  -scheme IOSAutomationServer \
  -destination 'platform=iOS Simulator,name=iPhone 17'
```

### Configure Claude Desktop (from source)

```json
{
  "mcpServers": {
    "visiontest": {
      "command": "/ABSOLUTE/PATH/TO/visiontest/run-visiontest.sh"
    }
  }
}
```

The `run-visiontest.sh` launcher handles `JAVA_HOME`, `ANDROID_HOME`, and APK path setup automatically.

## Architecture

VisionTest has three components:

1. **MCP Server and CLI** (`app/`) — Kotlin/JVM application that exposes mobile automation through Model Context Protocol (stdio transport) and CLI subcommands
2. **Android Automation Server** (`automation-server/`) — Native Android app with UIAutomator API access via JSON-RPC, using the instrumentation pattern (like Maestro/Appium)
3. **iOS Automation Server** (`ios-automation-server/`) — Native iOS app with XCUITest access via JSON-RPC

### Project Structure

```
visiontest/
├── app/                              # MCP Server (Kotlin/JVM)
│   └── src/main/kotlin/dev/visiontest/
│       ├── Main.kt                   # Entry point (MCP server or CLI dispatch)
│       ├── ToolFactory.kt            # Thin coordinator wiring registrars
│       ├── cli/
│       │   ├── VisionTestCli.kt      # Root Clikt command
│       │   ├── CliErrorHandler.kt    # Exit-code mapping + runCliCommand
│       │   ├── CliExit.kt            # CliExit exception + ExitCode enum
│       │   ├── PlatformOption.kt     # Platform enum + --platform option helpers
│       │   ├── ComponentHolder.kt    # Lazy DI graph for CLI commands
│       │   └── commands/             # Clikt subcommand adapters
│       ├── tools/
│       │   ├── ToolDsl.kt            # ToolScope DSL + CallToolRequest helpers
│       │   ├── ToolRegistrar.kt      # Interface for modular registration
│       │   ├── ToolHelpers.kt        # Pure utility functions
│       │   ├── AndroidDeviceToolRegistrar.kt
│       │   ├── AndroidAutomationToolRegistrar.kt
│       │   ├── AndroidStopToolRegistrar.kt
│       │   ├── AndroidWaitToolRegistrar.kt
│       │   ├── IOSDeviceToolRegistrar.kt
│       │   ├── IOSAutomationToolRegistrar.kt
│       │   └── IOSWaitToolRegistrar.kt
│       ├── discovery/
│       │   └── ToolDiscovery.kt      # APK, Xcode project, xctestrun discovery
│       ├── android/
│       │   ├── Android.kt            # ADB communication (Adam library)
│       │   └── AutomationClient.kt   # JSON-RPC client (Android)
│       ├── ios/
│       │   ├── IOSManager.kt         # iOS simulator operations
│       │   └── IOSAutomationClient.kt # JSON-RPC client (iOS)
│       └── config/
│           ├── AppConfig.kt          # MCP server config
│           ├── AutomationConfig.kt   # Android automation constants
│           └── IOSAutomationConfig.kt # iOS automation constants
│
├── automation-server/                # Android Automation Server
│   └── src/
│       ├── main/                     # Main app (config UI only)
│       │   ├── MainActivity.kt
│       │   ├── config/ServerConfig.kt
│       │   ├── jsonrpc/JsonRpcModels.kt
│       │   └── uiautomator/
│       │       ├── BaseUiAutomatorBridge.kt
│       │       └── UiAutomatorModels.kt
│       └── androidTest/              # Instrumentation (actual server)
│           ├── AutomationServerTest.kt
│           ├── AutomationInstrumentationRunner.kt
│           ├── JsonRpcServerInstrumented.kt
│           └── UiAutomatorBridgeInstrumented.kt
│
├── ios-automation-server/            # iOS Automation Server (Xcode)
│   ├── IOSAutomationServer.xcodeproj
│   ├── IOSAutomationServer/          # Minimal host app
│   │   └── AppDelegate.swift
│   └── IOSAutomationServerUITests/   # XCUITest server
│       ├── AutomationServerUITest.swift   # Entry point
│       ├── Server/JsonRpcServer.swift     # Swifter HTTP server
│       ├── Bridge/XCUITestBridge.swift    # All XCUITest logic
│       └── Models/
│           ├── JsonRpcModels.swift
│           └── AutomationModels.swift
│
├── CLAUDE.md                         # AI assistant context
├── LEARNING.md                       # Architecture decisions & learnings
└── build.gradle.kts                  # Root build config
```

`VisionTestCli` registers the CLI subcommands. The authoritative command and argument
contract is [docs/agentico/specs/cli.md](docs/agentico/specs/cli.md); use
`visiontest --help` to inspect the built artifact. CLI adapters delegate to the
same registrar operations exposed through MCP.

The installed Rust client in `client/` forwards device calls to the per-user
Unix-socket daemon. `--standalone` selects the JVM CLI. The thin JVM client remains
available through `java -jar` for source development and parity measurements. Lifecycle
commands run without platform/device setup. Authoritative parsing stays in the
existing CLI, and retained `DaemonComponents` wrap the same registrar graph. Keep
request cwd/environment/stdin/trace/output scoped to `CliExecutionContext`; never
change global streams or JVM properties to impersonate a caller. New operations
must preserve validation before graph acquisition.

For process tests use an isolated private `VISIONTEST_DAEMON_DIR`, own every child
you terminate, and leave fixed native ports free of real backends. Test-only hosts
may inject `DaemonHostOptions`; production flags must not bypass admission or
timeouts. Run `./gradlew :app:e2eTest --tests '*Daemon*E2ETest'` and
`python3 -m unittest benchmarks.tests.test_daemon -q` while iterating. The complete
repository gate remains required before opening a PR. See
[daemon measurements](docs/benchmarks/daemon.md) for reproducible paired runs.

Flow-compatible commands extend `PreparedCommand`. Their `prepareExecution()`
validates arguments synchronously and returns a suspend closure containing every
component access and device operation. `FlowPreparation` parses all steps through
these same command definitions before returning any executable sequence. Keep its
allowlist explicit. Shared operations expose typed screenshot and raw wait/tap
outcomes so flow classification does not interpret prose. Standalone adapters
retain their existing output and exit semantics. See [flows](docs/cli-flow.md).
Recorded flows use host-owned Android `screenrecord` or iOS `simctl recordVideo`
after full preflight. Keep the selected recorder target aligned with the native
automation server as a setup precondition; no runtime identity check exists.
Android waits for initialized MP4 structure; iOS waits for the first-frame
signal. A recording is a required result, with an extra 30000 ms total
finalization budget and first-failure precedence. Do not add timing fields to
the public report. Use the [recording probe](benchmarks/recording_probe.py) for
local measurements and keep generated artifacts out of version control.

`ToolFactory` composes the seven registrars shown above: `AndroidDeviceToolRegistrar`, `AndroidAutomationToolRegistrar`, `AndroidStopToolRegistrar`, `AndroidWaitToolRegistrar`, `IOSDeviceToolRegistrar`, `IOSAutomationToolRegistrar`, and `IOSWaitToolRegistrar`.

### Why Instrumentation?

The Android automation server uses the instrumentation framework instead of a regular service:

| Approach | UIAutomator Access | Security |
|----------|-------------------|----------|
| Exported Service | No | Risk |
| Regular Service | No | Safe |
| **Instrumentation** | **Yes** | **Safe** |

UIAutomator requires a valid `Instrumentation` object to access `UiAutomation`. Only the test framework provides this — creating an empty `Instrumentation()` doesn't work.

See [LEARNING.md](LEARNING.md) for deeper architecture decision records.

### Flutter App Support

Flutter apps expose text labels via `content-desc` (contentDescription) instead of `text`. When searching for elements:

1. First try `find_element` with the `text` parameter
2. If not found, retry with `contentDescription` parameter

The automation server uses reflection-based hierarchy dumping via `UiDevice.getWindowRoots()` (inspired by Maestro) to support Flutter and other cross-platform frameworks.

## JSON-RPC API

Both automation servers expose a JSON-RPC 2.0 API. Most users interact through the MCP tools, but the API is useful for debugging and direct integration.

**Android**: `POST http://localhost:9008/jsonrpc` | Health: `GET http://localhost:9008/health`
**iOS**: `POST http://localhost:9009/jsonrpc` | Health: `GET http://localhost:9009/health`

### Available Methods

| Method | Parameters | Android | iOS |
|--------|------------|---------|-----|
| `ui.dumpHierarchy` | - | Yes | Yes |
| `ui.tapByCoordinates` | `x`, `y` | Yes | Yes |
| `ui.tapOnElement` | `text`, `textContains`, `resourceId`, `className`, `contentDescription`, `timeoutMs`; iOS optional `bundleId` app scope. Waits natively, then directly taps an actionable match. | Yes | Yes |
| `ui.longPress` | Exactly one target: `x` and `y`, or selectors with optional `timeoutMs`; iOS selectors accept `bundleId` | Yes | Yes |
| `ui.doubleTap` | Exactly one target: `x` and `y`, or selectors with optional `timeoutMs`; iOS selectors accept `bundleId` | Yes | Yes |
| `ui.swipe` | `startX`, `startY`, `endX`, `endY`, `steps` | Yes | Yes |
| `ui.swipeByDirection` | `direction`, `distance`, `speed` | Yes | Yes |
| `ui.swipeOnElement` | `direction`, selector, `speed` | Yes | Yes |
| `ui.findElement` | `text`, `resourceId`, etc. | Yes | Yes |
| `ui.getInteractiveElements` | `includeDisabled` | Yes | Yes |
| `ui.screenshot` | - | Yes | Yes |
| `device.getInfo` | - | Yes | Yes |
| `ui.inputText` | `text`; optional `target*` selectors and selector `timeoutMs`; iOS optional `bundleId` | Yes | Yes |
| `ui.pressKey` | Exactly one nonnegative `keyCode` or named `action` | Yes | No |
| `ui.clearText` | - | Yes | No |
| `ui.dismissKeyboard` | Optional `bundleId` | No | Yes |
| `ui.handleAlert` | `action`; optional `buttonLabel` and `bundleId` | No | Yes |
| `device.pressBack` | - | Yes | No |
| `device.pressHome` | - | Yes | Yes |

### Example Requests

```bash
# Android
curl -X POST http://localhost:9008/jsonrpc \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","method":"ui.dumpHierarchy","id":1}'

# iOS
curl -X POST http://localhost:9009/jsonrpc \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","method":"device.getInfo","id":1}'
```

## MCP Tools Reference

### Device Management

| Tool | Platform | Description |
|------|----------|-------------|
| `available_device_android` | Android | Get first available device info |
| `list_apps_android` | Android | List installed apps |
| `info_app_android` | Android | Get app details (requires `packageName`) |
| `launch_app_android` | Android | Launch app (requires `packageName`) |
| `ios_available_device` | iOS | Get first available simulator info |
| `ios_list_apps` | iOS | List installed apps |
| `ios_info_app` | iOS | Get app details (requires `bundleId`) |
| `ios_launch_app` | iOS | Launch app (requires `bundleId`) |

### UI Automation (Android)

| Tool | Description |
|------|-------------|
| `install_automation_server` | Install both APKs on device |
| `start_automation_server` | Start JSON-RPC server via instrumentation |
| `stop_automation_server` | Force-stop server processes and remove port forwarding (idempotent) |
| `automation_server_status` | Check if server is running |
| `get_ui_hierarchy` | Get XML of all visible UI elements |
| `get_interactive_elements` | Get filtered list of interactive elements |
| `find_element` | Find element by text, resourceId, className, etc. |
| `wait_for_element` | Poll until an element appears (optional `timeoutMs`, max 30s) |
| `wait_until_gone` | Poll until an element disappears (spinners, dialogs) |
| `android_tap_by_coordinates` | Tap at screen coordinates |
| `tap_on_element` | Wait for a visible, enabled selected element and tap it directly |
| `android_long_press` | Long-press coordinates or a selected element |
| `android_double_tap` | Double-tap coordinates or a selected element |
| `android_swipe` | Swipe by coordinates |
| `android_swipe_direction` | Swipe by direction with distance and speed |
| `android_swipe_on_element` | Swipe on a specific element |
| `android_get_device_info` | Get display size, rotation, SDK version |
| `android_input_text` | Type into the focused element or an optional selector target |
| `android_press_key` | Press a key by nonnegative key code or named action |
| `android_clear_text` | Clear the currently focused editable element |
| `android_press_back` | Press the back button |
| `android_press_home` | Press the home button |
| `android_screenshot` | Capture a PNG and save it on the host |

### UI Automation (iOS)

| Tool | Description |
|------|-------------|
| `ios_start_automation_server` | Start XCUITest server (pre-built bundle or source build) |
| `ios_automation_server_status` | Check if server is running |
| `ios_get_ui_hierarchy` | Get XML of all visible UI elements |
| `ios_get_interactive_elements` | Get filtered list of interactive elements |
| `ios_find_element` | Find element by text, identifier, etc. |
| `ios_wait_for_element` | Poll until an element appears (optional `timeoutMs`, max 30s) |
| `ios_wait_until_gone` | Poll until an element disappears (spinners, sheets) |
| `ios_tap_by_coordinates` | Tap at screen coordinates |
| `ios_tap_on_element` | Wait for an existing, enabled, hittable selected element and tap it directly |
| `ios_long_press` | Long-press coordinates or a selected element |
| `ios_double_tap` | Double-tap coordinates or a selected element |
| `ios_swipe` | Swipe by coordinates |
| `ios_swipe_direction` | Swipe by direction with distance and speed |
| `ios_swipe_on_element` | Swipe inside a selected element |
| `ios_get_device_info` | Get display size, rotation, iOS version |
| `ios_input_text` | Type into the focused element or an optional selector target |
| `ios_dismiss_keyboard` | Dismiss a visible software keyboard and verify it disappears |
| `ios_handle_alert` | Accept or dismiss an app or system alert |
| `ios_press_home` | Press home button |
| `ios_stop_automation_server` | Stop the running XCUITest server |
| `ios_screenshot` | Capture a PNG and save it on the host |

## Testing

### Running Tests

```bash
# Run all Gradle unit tests (MCP server + Android automation server)
./gradlew test

# Run only MCP server (app/) tests
./gradlew :app:test

# Run only Android automation server tests
./gradlew :automation-server:test

# Run a specific app test class (use the task that owns the test)
./gradlew :app:test --tests "ErrorHandlerTest"

# Run packaged-JAR end-to-end tests (builds and launches the fat JAR)
./gradlew :app:e2eTest

# Run iOS automation server unit tests
xcodebuild test \
  -project ios-automation-server/IOSAutomationServer.xcodeproj \
  -scheme IOSAutomationServer \
  -destination 'platform=iOS Simulator,name=iPhone 17' \
  -only-testing:IOSAutomationServerTests
```

The Gradle `test` tasks run pure JVM unit tests (no device or emulator required). The separate `:app:e2eTest` task assembles the fat JAR and launches it in subprocesses to verify packaged-JAR behavior; it also requires no device or emulator. iOS tests run on the simulator but don't need a separately running automation server.

### Test Coverage

| Module | Test File | Coverage Area |
|--------|-----------|---------------|
| `app/` | `MainDispatchTest.kt` | CLI versus MCP server routing |
| `app/` | `McpStdioE2ETest.kt` | Packaged JAR handshake and exact MCP tool contract |
| `app/` | `ToolFactoryHelpersTest.kt` | Tool output parsing and formatting helpers |
| `app/` | `ToolFactoryPathTest.kt` | Project, APK, iOS bundle, and source-project discovery |
| `app/android` | `AndroidValidationTest.kt` | Package-name and ADB argument validation |
| `app/android` | `AutomationClientTest.kt` | Android JSON-RPC requests and health checks |
| `app/android` | `AutomationClientWaitTest.kt` | Android element polling, timeouts, and malformed responses |
| `app/cli` | `CliCommandIntegrationTest.kt` | CLI delegation, waits, screenshots, stop behavior, and exit codes |
| `app/cli` | `ActionJsonOutputTest.kt` | Structured action results, errors, platform restrictions, and flow preflight |
| `app/cli` | `ActionJsonE2ETest.kt` | Packaged CLI action JSON output with an isolated backend |
| `app/cli` | `FlowCommandE2ETest.kt` | Packaged flow reports and isolated operation failure |
| `app/cli` | `CliErrorHandlerTest.kt` | CLI exception-to-exit-code mapping |
| `app/cli` | `InitCommandE2ETest.kt` | Packaged JAR agent-instruction installation |
| `app/cli` | `InitCommandTest.kt` | Agent selection, paths, validation, and idempotent writes |
| `app/cli` | `ParityCliTest.kt` | Six parity commands, selectors, JSON output, and platform errors |
| `app/cli` | `VisionTestCliTest.kt` | Subcommand contract and platform argument parsing |
| `app/config` | `AppConfigTest.kt` | Default application configuration |
| `app/ios` | `IOSAutomationClientTest.kt` | iOS JSON-RPC requests and health checks |
| `app/ios` | `IOSSimulatorParsingTest.kt` | Simulator JSON, plist, bundle ID, and shell validation |
| `app/ios` | `IOSSimulatorTest.kt` | Simulator operations with a mocked process executor |
| `app/ios` | `ProcessExecutorTest.kt` | Process output, errors, and timeouts |
| `app/tools` | `AndroidAutomationToolRegistrarTest.kt` | Android automation handlers and validation |
| `app/tools` | `AndroidDeviceToolRegistrarTest.kt` | Android device tool handlers |
| `app/tools` | `AndroidScreenshotToolTest.kt` | Android screenshot paths, persistence, and error handling |
| `app/tools` | `AndroidStopToolRegistrarTest.kt` | Idempotent stop and port-forward cleanup |
| `app/tools` | `AndroidWaitToolRegistrarTest.kt` | Android wait-tool selectors and timeout bounds |
| `app/tools` | `ElementTapToolRegistrarTest.kt` | Element-tap registrar schemas and handlers, validation, timeout defaults, and failure mapping |
| `app/tools` | `IOSDeviceToolRegistrarTest.kt` | iOS device tool handlers |
| `app/tools` | `IOSSwipeToolRegistrarTest.kt` | iOS element-swipe schema, validation, and delegation |
| `app/tools` | `IOSScreenshotToolTest.kt` | iOS screenshot paths, persistence, and error handling |
| `app/tools` | `IOSWaitToolRegistrarTest.kt` | iOS wait-tool selectors and timeout bounds |
| `app/tools` | `ToolDslTest.kt` | Tool registration DSL argument extraction |
| `app/utils` | `ErrorHandlerCoroutineTest.kt` | Retry timing and cancellation |
| `app/utils` | `ErrorHandlerTest.kt` | MCP error mapping and retry outcomes |
| `automation-server/config` | `ServerConfigPortTest.kt` | Port validation boundaries |
| `automation-server/jsonrpc` | `JsonRpcModelsTest.kt` | JSON-RPC error factories and model defaults |
| `automation-server/uiautomator` | `BaseUiAutomatorBridgeFilterTest.kt` | Interactive-element visibility and filtering |
| `automation-server/uiautomator` | `UiAutomatorModelsTest.kt` | Automation result models and defaults |
| `automation-server/uiautomator` | `XmlUtilsTest.kt` | Invalid XML character replacement |
| `automation-server/androidTest` | `AutomationServerTest.kt` | Long-running instrumentation JSON-RPC server entry point |
| `ios-automation-server/` | `AutomationModelsTests.swift` | Result dictionaries and enum values |
| `ios-automation-server/` | `HelpersTests.swift` | XML, bounds, and parameter helpers |
| `ios-automation-server/` | `JsonRpcModelsTests.swift` | JSON-RPC parsing, error factories, and codes |
| `ios-automation-server/` | `AutomationServerUITest.swift` | Long-running XCUITest JSON-RPC server entry point |

## Performance measurements

Host tracing is opt in. Use the [performance guide](docs/performance.md) for CLI
and MCP activation, schema interpretation, file ownership, and completeness.
When running the source JAR, place the root flag before the command:

```bash
java -jar app/build/libs/visiontest.jar --trace-performance ./traces/source.jsonl get_device_info -p android --json
```

Use a separate path for each concurrent process. Compare only complete sessions
under recorded fixture/version conditions; include failed and ambiguous attempts.
Inclusive spans overlap, body bytes are not wire traffic or model usage, and
`missingStages` identifies unavailable or unfinished native work. Current Android
and iOS servers return bounded timing metadata; older installed APKs/bundles keep
existing commands working and yield `status: missing` without replay. Android
cannot isolate its request queue or all UIAutomator synchronization. iOS cannot
isolate all XCTest scheduling/SDK synchronization and freezes timing at the
existing HTTP completion boundary. No benchmark or overhead result is claimed
yet. Keep existing CLI health checks while measuring their costs.

Command benchmarks use isolated native fixtures and a Python standard-library
runner. Follow the [HTTP baseline collection guide](docs/benchmarks/http-baseline.md)
for local manifest preparation, fixture smoke, paired CLI/MCP runs and evidence
review. The runner reports real attempts and trace gaps; baseline device
collection is still pending. Run its deterministic host tests with:

```bash
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s benchmarks/tests -p 'test_*.py' -q
```

The five fixture smoke tests are opt-in and require the selected isolated target
and a running native automation server. Keep local manifests and preliminary
runs under ignored `test-output/`. Commit sanitized actual measurements with
the generated run ID and environment/build provenance; synthetic test timing is
not baseline evidence.

Tracing changes must preserve disabled behavior, public results, stdout framing,
exit codes, validation order, request counts, and the fixed stderr diagnostic.
Use deterministic clocks for recorder tests rather than timing thresholds. Existing
recorder, sink, activation, HTTP, operation, process, and packaged-JAR tests cover
correlation, privacy, failure isolation, and bounded shutdown. Run the full gates
before a PR:

```bash
./gradlew :app:test
./gradlew :app:e2eTest
./gradlew build
git diff --check
```

Keep coverage floors and lint/detekt baselines unchanged. Host-only tracing needs
no Swift gate; native method changes also require the iOS tests and installed-bundle
compatibility checks described in the repository instructions.

## Manual Testing

### Android

```bash
# Terminal 1: Start the server
adb shell am instrument -w -e port 9008 \
  -e class dev.visiontest.automationserver.AutomationServerTest#runAutomationServer \
  dev.visiontest.automationserver.test/dev.visiontest.automationserver.AutomationInstrumentationRunner

# Terminal 2: Test the server
adb forward tcp:9008 tcp:9008
curl http://localhost:9008/health

# Stop the server
visiontest stop_automation_server -p android
```

### iOS

```bash
# Terminal 1: Start the server
xcodebuild test \
  -project ios-automation-server/IOSAutomationServer.xcodeproj \
  -scheme IOSAutomationServer \
  -destination 'platform=iOS Simulator,name=iPhone 17' \
  -only-testing:IOSAutomationServerUITests/AutomationServerUITest/testRunAutomationServer

# Terminal 2: Test the server (no port forwarding needed)
curl http://localhost:9009/health
curl -X POST http://localhost:9009/jsonrpc -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","method":"device.getInfo","id":1}'

# Stop the server: kill the xcodebuild process (Ctrl+C in Terminal 1)
```

### Building and testing the Rust CLI

Install stable Rust, Cargo, Java 17+, and `unzip` for a source build. Build the
fat JAR and generate a matching executable from that exact JAR.

```bash
./gradlew :app:shadowJar
client/build-client.sh app/build/libs/visiontest.jar app/build/libs/visiontest
cargo fmt --manifest-path client/Cargo.toml --check
cargo clippy --locked --manifest-path client/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path client/Cargo.toml
python3 client/smoke.py app/build/libs/visiontest app/build/libs/visiontest.jar
```

`run-visiontest.sh` picks up the adjacent executable automatically. Build it again
after modifying the JAR. The build obtains root help from Kotlin and embeds the
JAR's version and fingerprint. Init executes in the paired JAR and reads its
embedded skill resource directly. Release builds use the same staged JAR for
all four macOS and Linux architecture builds. Installed release users need Java
but can install without Rust or Cargo.

### Testing the Installer

You can test `install.sh` locally without publishing a release using `--local-jar`:

```bash
# Build the fat JAR first
./gradlew shadowJar

# Create and validate an isolated HOME; keep these commands in one shell
INSTALL_TEST_BASE="${TMPDIR:-/tmp}"
INSTALL_TEST_BASE="${INSTALL_TEST_BASE%/}"
INSTALL_TEST_ROOT=$(mktemp -d "$INSTALL_TEST_BASE/visiontest-installer-test.XXXXXX") || exit 1
case "$INSTALL_TEST_ROOT" in
  "$INSTALL_TEST_BASE"/visiontest-installer-test.??????) ;;
  *) printf 'Refusing unsafe temporary path: %s\n' "$INSTALL_TEST_ROOT" >&2; exit 1 ;;
esac
cleanup_installer_test() {
  case "${INSTALL_TEST_ROOT:-}" in
    "$INSTALL_TEST_BASE"/visiontest-installer-test.??????) rm -rf -- "$INSTALL_TEST_ROOT" ;;
    *) printf 'Refusing unsafe cleanup path: %s\n' "${INSTALL_TEST_ROOT:-}" >&2; return 1 ;;
  esac
}
trap cleanup_installer_test EXIT

INSTALL_TEST_HOME="$INSTALL_TEST_ROOT/home"
INSTALL_TEST_BIN="$INSTALL_TEST_HOME/.local/bin"
INSTALL_TEST_DATA="$INSTALL_TEST_HOME/.local/share/visiontest"
mkdir -p "$INSTALL_TEST_HOME"

# Run the installer without touching your real wrapper or shell profiles
HOME="$INSTALL_TEST_HOME" \
  VISIONTEST_DIR="$INSTALL_TEST_DATA" \
  PATH="$INSTALL_TEST_BIN:$PATH" \
  bash install.sh --local-jar "$PWD/app/build/libs/visiontest.jar"

# Verify it works
HOME="$INSTALL_TEST_HOME" PATH="$INSTALL_TEST_BIN:$PATH" \
  "$INSTALL_TEST_BIN/visiontest" --help
```

The `EXIT` trap removes only the validated temporary root. Local-JAR mode uses
a matching executable next to the JAR, a binary passed with `--local-client
PATH`, or a source build through `client/build-client.sh` when Cargo is available.
It skips APK and iOS bundle downloads. Agent setup is no longer performed by `install.sh`; use `visiontest init --agent <agents>` to install agent instructions when needed.

## Extending VisionTest

### Adding New JSON-RPC Methods

1. Add the native operation to Android's `BaseUiAutomatorBridge.kt` or iOS's
   `XCUITestBridge.swift`.
2. Register it in Android's `JsonRpcServerInstrumented.kt` or iOS's
   `JsonRpcServer.swift`.
3. Add the matching Kotlin client method in `AutomationClient.kt` or
   `IOSAutomationClient.kt`.
4. Add focused native and Kotlin wire-contract tests.
5. Expose the operation through the appropriate registrar under `tools/`.

### Adding New MCP Tools

1. Add the tool to the appropriate registrar in `tools/` using the `ToolScope` DSL
2. Extract the handler body into an `internal suspend fun` on the registrar (for CLI reuse)
3. The MCP tool is automatically registered via `ToolFactory.registerAllTools()`
4. Update `McpStdioE2ETest.EXPECTED_TOOLS` to preserve the packaged MCP contract
5. Add a CLI adapter in `cli/commands/` when the capability belongs in the CLI,
   then register it in `VisionTestCli.kt`
6. Update the relevant behavioral specification and public documentation

## Error Codes

| Code | Description |
|------|-------------|
| `ERR_NO_DEVICE` | No Android device available |
| `ERR_CMD_FAILED` | Command execution failed |
| `ERR_PKG_NOT_FOUND` | Package not found |
| `ERR_TIMEOUT` | Operation timed out |
| `ERR_NO_SIMULATOR` | No iOS simulator available |

## Additional Resources

- [CLAUDE.md](CLAUDE.md) — AI assistant context with full build commands and patterns
- [LEARNING.md](LEARNING.md) — Architecture decision records and design rationale
- [Installation guide](docs/installation.md) — supported hosts, installed assets, and CLI setup
- [Release guide](docs/release.md) — local verification, publishing, and release recovery
- [Behavior specifications](docs/agentico/specs/) — current externally observable contracts
- [Technical decisions](docs/decisions/) — durable architectural choices and rationale
