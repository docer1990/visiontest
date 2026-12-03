# Automation server lifecycle

## Purpose

This capability provides explicit, scriptable teardown of the Android instrumentation server and the iOS `xcodebuild` process, with platform-specific cleanup and idempotent repeated calls.

## Requirements

### Requirement: Android stop force-stops both packages and removes the host forward

Android stop MUST health-check whether the server was running, issue `am force-stop` for `dev.visiontest.automationserver.test` and then `dev.visiontest.automationserver`, and request removal of the host endpoint `tcp:9008` with `adb forward --remove`.

#### Scenario: Running Android server stops

- **Given** the Android health endpoint initially responds
- **When** `stop_automation_server` runs
- **Then** both packages SHALL be force-stopped, the `tcp:9008` forward SHALL be removed, and shutdown verification SHALL begin

#### Scenario: Android server was already stopped

- **Given** the initial Android health check does not respond successfully
- **When** stop runs
- **Then** it SHALL still issue both force-stop commands and attempt forward cleanup before returning an informational success result

### Requirement: Android forward cleanup verifies ambiguous removal failures

If forward removal throws a command-execution failure, the registrar MUST run `adb forward --list`. It MUST tolerate the original failure when no listed line has `tcp:9008` as its local endpoint. If that endpoint remains, or listing forwards also fails, the original removal failure MUST propagate.

#### Scenario: Removal reports missing listener

- **Given** `adb forward --remove tcp:9008` fails and `adb forward --list` contains no local `tcp:9008` endpoint
- **When** cleanup evaluates the failure
- **Then** it SHALL treat the desired absent-forward state as achieved

#### Scenario: Forward remains or cannot be checked

- **Given** forward removal fails and the forward remains or the forward list cannot be obtained
- **When** cleanup verifies the state
- **Then** the original removal error MUST propagate, with any listing failure attached as suppressed context

### Requirement: Android shutdown is verified when the server was running

After cleanup of a server that initially responded, Android stop MUST make up to six health probes separated by 500 ms. It SHALL return stopped-success text on the first failed health probe. If every probe still responds, it SHALL return warning text that another process may own port 9008 rather than throwing solely for that condition.

#### Scenario: Health endpoint goes down

- **Given** force-stop and forward cleanup completed and a later health probe fails
- **When** shutdown verification runs
- **Then** stop SHALL report success and identify the removed forward

#### Scenario: Port still responds

- **Given** all six post-stop health probes succeed
- **When** verification exhausts its attempts
- **Then** stop SHALL return text advising inspection of `adb forward --list`; as a returned string, the CLI SHALL print it to stdout and exit 0

### Requirement: Android stop is idempotent but does not hide toolchain failures

Repeated stop calls MUST succeed when the server and forward are already absent. A device-shell or unresolved forward-removal failure MUST propagate; the CLI maps an otherwise unmapped command-execution exception to generic exit code 1.

#### Scenario: Repeated teardown

- **Given** adb can reach the Android device, no Android server is running, and no `tcp:9008` forward remains
- **When** stop is called repeatedly
- **Then** each call SHALL perform best-effort cleanup and return that the server was not running

### Requirement: iOS stop controls the registrar-owned process

iOS stop MUST forcibly destroy the live `xcodebuild` process retained by the current `IOSAutomationToolRegistrar` instance and clear that reference. If no retained process exists or it is no longer alive, stop MUST clear the reference and return that the server is not running. It MUST NOT claim to discover or kill unrelated external `xcodebuild` processes, and it does not perform a post-destroy health check.

#### Scenario: Retained iOS process is alive

- **Given** the current registrar retains a live startup process
- **When** iOS stop runs
- **Then** it SHALL call `destroyForcibly`, clear the reference, and report success

#### Scenario: No retained live process

- **Given** the registrar has no live retained process
- **When** iOS stop runs
- **Then** it SHALL return an idempotent not-running result

### Requirement: Daemon graph disposal releases owned host resources

The daemon MUST retain the same iOS registrar across compatible requests so a
later stop can terminate its startup child. Graph invalidation or daemon disposal
MUST close that owned child and host connections exactly once. It MUST NOT stop
shared ADB, unrelated xcodebuild processes, or native instrumentation servers.
Standalone JVM exit MUST preserve its existing background-server lifetime.
Daemon iOS stop and status MUST remain available after target disconnection;
Android stop still needs a device to force-stop its packages.

### Requirement: Stop is exposed through MCP and CLI

The MCP contract MUST expose Android `stop_automation_server` and iOS `ios_stop_automation_server`. The CLI MUST expose one `stop_automation_server --platform android|ios` subcommand that delegates to the corresponding same internal stop operation and does not pre-require a running server.

#### Scenario: Platform facade selection

- **Given** a caller invokes the CLI stop subcommand with a valid platform
- **When** it dispatches
- **Then** Android SHALL use `AndroidStopToolRegistrar.stopAutomationServer` and iOS SHALL use `IOSAutomationToolRegistrar.stopAutomationServer`

### Requirement: Automatic CLI host lifetime is separate from native lifetime

Ordinary device invocations MUST start or reuse one compatible per-user daemon.
`daemon start`, `daemon status`, and `daemon stop` MUST require neither
a platform nor device inventory and MUST NOT contact a native backend. Each
command accepts `--json`. Start reports `{"running":true,"pid":123}` after daemon
readiness. Stop reports `{"accepted":true}` when shutdown is accepted and
`{"accepted":false}` when no shutdown request is accepted. Use status to observe
when shutdown is complete. An idle host MUST expire after 15 minutes with no active or queued request. Stop MUST
reject new work and drain accepted work for at most 30 seconds before cancellation
and bounded cleanup. The instance lease MUST remain held until active work and
cleanup settle. Daemon disposal MUST leave independently controlled Android
instrumentation running; iOS owned startup children MUST be closed.

An incompatible live build MUST reject execution with explicit stop/restart guidance,
while compatible-protocol status/stop remain available. Stale registration MUST
only be removed under the lifetime lease; metadata PIDs MUST NOT authorize killing
unrelated processes. Cancellation or disconnect after dispatch MUST NOT imply
native cancellation, and requests MUST NOT be replayed or resumed after a crash.
A fenced platform requires explicit native-backend and daemon restart.

## Verification

- Production lifecycle logic: `app/src/main/kotlin/dev/visiontest/tools/AndroidStopToolRegistrar.kt`, `app/src/main/kotlin/dev/visiontest/tools/IOSAutomationToolRegistrar.kt`, `app/src/main/kotlin/dev/visiontest/config/AutomationConfig.kt`
- Production facades: `app/src/main/kotlin/dev/visiontest/cli/commands/StopAutomationServerCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/ComponentHolder.kt`, `app/src/main/kotlin/dev/visiontest/ToolFactory.kt`
- Executable tests: `app/src/test/kotlin/dev/visiontest/tools/AndroidStopToolRegistrarTest.kt`, `app/src/test/kotlin/dev/visiontest/cli/CliCommandIntegrationTest.kt`, `app/src/test/kotlin/dev/visiontest/McpStdioE2ETest.kt`
