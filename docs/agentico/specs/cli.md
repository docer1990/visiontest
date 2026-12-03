# Command-line interface

## Purpose

The command-line interface provides scriptable access to selected VisionTest operations while preserving the no-argument MCP stdio entry point used by agent hosts.

The installed Rust executable and bundled Kotlin JAR use the
[native CLI contract](native-cli.md) for entry point routing and release pairing.

## Requirements

### Requirement: The entry point routes MCP and CLI modes by the first argument

The JAR MUST start the MCP stdio server when invoked with no arguments or when its first argument is exactly `serve`. Ordinary device invocations MUST use the thin automatic daemon client, which
MUST NOT construct the CLI tree or load Clikt, Mordant, or device components.
Authoritative parsing and validation run in the daemon. Root `--standalone` opts
into execution in the caller JVM. Root help/version and `init` run locally.
`daemon start`, `daemon status`, and `daemon stop` run locally without a
platform or native backend. All three commands accept `--json`. The internal
host sentinel is only recognized as the first argument. Root argument files use the local authoritative parser so their
contents and nesting are never reinterpreted by the launcher.

#### Scenario: No arguments

- **Given** the VisionTest JAR is started without arguments
- **When** the entry point routes the invocation
- **Then** it SHALL register all MCP tools and connect the server to standard input and standard output

#### Scenario: Serve sentinel

- **Given** the first argument is `serve`
- **When** the entry point routes the invocation
- **Then** it SHALL start MCP mode and SHALL NOT parse `serve` or any remaining arguments as CLI options

#### Scenario: Help or a subcommand

- **Given** the first argument is not `serve`
- **When** the entry point routes the invocation
- **Then** it SHALL select local or daemon execution without starting MCP mode
- **And** it SHALL preserve command data after the subcommand or `--`, including literal `--standalone`

#### Scenario: Daemon lifecycle

- **Given** a private daemon instance directory
- **When** `daemon status --json` is invoked while stopped
- **Then** it SHALL emit `{"running":false}` and exit 0
- **When** ordinary device commands start the host
- **Then** separate CLI invocations SHALL reuse the same host PID and reusable component graph
- **And** the host SHALL be detached from the launching client process group
- **And** incompatible execution SHALL report explicit stop/restart guidance without fallback or replay

### Requirement: Daemon admission and caller isolation preserve CLI results

The daemon MUST serialize whole device commands and flows, accept at most 32 queued
requests, and expire queue wait after 30 seconds before dispatch. Each request MUST
use its caller's absolute cwd, environment, stdin, terminal dimensions, stdout
interactivity and trace
context. Relative argument files and artifacts MUST resolve in that cwd. A request
MUST NOT retain another caller's result buffers, sealed recorder or shutdown hook.
Root `--standalone` MUST select direct execution without automatic daemon fallback.

Device commands MUST require a platform except local lifecycle, init, root help and
version. After preflight the daemon MUST admit exactly one usable Android device
or booted iOS simulator. `available_device` and `automation_server_status` remain
diagnostic exceptions; iOS stop remains usable without a booted simulator. Android
stop still needs a selected device. App identifiers MUST be validated before target
admission or component acquisition. Nondefault ADB routing MUST fail before inventory
with standalone guidance, including JVM properties supplied by the caller or inherited
by the daemon. Android
device discovery MUST refresh at each daemon request boundary so diagnostic results
and the first admitted command cannot reuse another request's inventory. A target
change within a platform and failed transport MUST invalidate retained resources
after execution settles; alternating platforms with stable targets MUST retain
their compatible resources. Existing JSON, text and exit semantics
MUST remain equivalent to standalone operation with the same inventories/backend.

### Requirement: Host performance tracing is opt in and preserves CLI behavior

The root parser MUST accept `--trace-performance PATH` before a subcommand,
help, or version request. CLI mode MUST ignore `VISIONTEST_TRACE_PERFORMANCE`.
Missing or blank explicit paths MUST exit 2 before creating device components.
Nonblank paths MUST resolve absolutely against the working directory and normalize.
The parser MUST NOT scan or remove options from typed command input; positional
text containing `--trace-performance` remains valid command data.

Tracing MUST preserve stdout, ordinary stderr diagnostics, exit codes, and normally
returned operation failures. An unavailable trace file MUST add only the fixed
stderr diagnostic `VisionTest performance trace is unavailable or incomplete.`.
Every CLI exit gateway MUST complete its spans and drain tracing for at most
1,000 ms before calling `exitProcess`, including mapped failures and informational
help/version output where the trace option was parsed. Parse failures before trace
configuration is available MAY produce no trace; this is a measurement gap.

`cli.prepare` MUST measure entry, parser construction, parsing, and validation up to
validated dispatch. Device commands end preparation at their first lazy component
access, before `component.init`, health checks, or backend work. Invalid input and
unsupported platforms end it at validation failure without initializing components.
`init` ends preparation after agent validation and before reading/writing skill files.
Help/version end it at their informational gateway. See
[host tracing](performance-tracing.md) for session completeness and privacy, and
the [performance guide](../../performance.md) for CLI/MCP measurement examples.
Preparation can begin before its correlated invocation and MUST NOT be interpreted
as parser CPU time. MCP startup components have no individual component spans.
No native timing metadata is available in this host delivery.

### Requirement: The CLI exposes the current command set

The CLI SHALL register these 30 subcommands and argument contracts:

| Subcommand | Platform contract | Operation-specific inputs |
|---|---|---|
| `flow` | Android or iOS | Exactly one source: repeated `--step`, `--file`, or `--stdin`; optional `--bundle-id`, repeated `--observe` and `--on-failure`, `--evidence-timeout`, `--step-timeout`, `--timeout`, and `--json` |
| `install_automation_server` | Android only | None |
| `start_automation_server` | Android or iOS | None |
| `stop_automation_server` | Android or iOS | None |
| `automation_server_status` | Android or iOS | None |
| `get_interactive_elements` | Android or iOS | Optional `--include-disabled`, iOS app scope `--bundle-id`, `--json` |
| `get_ui_hierarchy` | Android or iOS | Optional iOS app scope `--bundle-id` |
| `get_device_info` | Android or iOS | Optional `--json` |
| `find_element` | Android or iOS | At least one selector; optional `--bundle-id` on iOS and `--json` |
| `available_device` | Android or iOS | Optional `--json` |
| `screenshot` | Android or iOS | Optional `--output PATH` |
| `wait_for_element` | Android or iOS | One or more selector options; optional iOS app scope `--bundle-id`, plus `--timeout MS`, `--gone`, and `--json` |
| `tap_by_coordinates` | Android or iOS | Required integer `x` and `y` arguments; optional `--json` |
| `tap_on_element` | Android or iOS | At least one selector; optional iOS app scope `--bundle-id` and `--timeout MS`; optional `--json` |
| `input_text` | Android or iOS | Required `text` argument; optional `--target-*` selectors, selector `--timeout MS`, and iOS app scope `--bundle-id`; optional `--json` |
| `press_key` | Android only | Required named action or nonnegative integer key code; optional `--json` |
| `clear_text` | Android only | None; clears the focused editable element; optional `--json` |
| `long_press` | Android or iOS | Exactly one target: `--x X --y Y` or selectors; optional selector `--timeout MS` and iOS `--bundle-id`; optional `--json` |
| `double_tap` | Android or iOS | Exactly one target: `--x X --y Y` or selectors; optional selector `--timeout MS` and iOS `--bundle-id`; optional `--json` |
| `dismiss_keyboard` | iOS only | Optional `--bundle-id`; optional `--json` |
| `handle_alert` | iOS only | Required `accept` or `dismiss`; optional `--button-label` and `--bundle-id`; optional `--json` |
| `swipe_direction` | Android or iOS | Required `up`, `down`, `left`, or `right`; optional `--distance` and `--speed` choices; optional `--json` |
| `swipe` | Android or iOS | Integer `startX`, `startY`, `endX`, `endY`; optional positive `--steps` (default 20); optional `--json` |
| `swipe_on_element` | Android or iOS | Direction and at least one selector; optional `--speed` and iOS `--bundle-id`; optional `--json` |
| `press_back` | Android only | None; optional `--json` |
| `press_home` | Android or iOS | None; optional `--json` |
| `launch_app` | Android or iOS | Required package or bundle `id` argument |
| `list_apps` | Android or iOS | Optional `--json` |
| `info_app` | Android or iOS | Required app `id`; optional `--json` |
| `init` | No device platform | Required comma-separated `--agent` option |

#### Scenario: CLI help enumerates subcommands

- **Given** the root command is constructed
- **When** its registered subcommands are inspected
- **Then** their names MUST equal the table above without duplicate registrations

### Requirement: Device commands require an explicit supported platform

Every subcommand except `init` MUST require `--platform` or `-p` with exactly `android` or `ios`; there MUST be no default or platform auto-detection. Root `--help` and `--version` MUST also work without a platform. Commands restricted to one platform MUST parse the other valid platform and reject it before creating device components or contacting a backend, with exit code 5.

#### Scenario: Platform is missing or invalid

- **Given** a device subcommand has no platform or specifies a value other than `android` or `ios`
- **When** Clikt parses the invocation
- **Then** it SHALL report a usage error and exit with code 2

#### Scenario: Android-only command receives iOS

- **Given** `install_automation_server`, `press_back`, `press_key`, or `clear_text` specifies `--platform ios`
- **When** the command executes
- **Then** it SHALL print an Android-only error to stderr and exit with code 5

#### Scenario: iOS-only command receives Android

- **Given** `dismiss_keyboard` or `handle_alert` specifies `--platform android`
- **When** the command executes
- **Then** it SHALL print an iOS-only error to stderr and exit with code 5 before backend access

#### Scenario: Non-device entry points

- **Given** the caller requests root help, version output, or `init --agent ...`
- **When** the CLI parses the invocation
- **Then** it MUST NOT require `--platform`

### Requirement: Exit codes and output channels are stable

The CLI MUST use exit code 0 for a normally returned result, 1 for an unexpected or generic failure, 2 for usage and invalid-argument failures, 3 when an automation server is not reachable, 4 when no device or simulator is available, and 5 for an unsupported command/platform combination. Normal return strings, help, and version output MUST go to stdout; mapped failures and parse errors MUST go to stderr.

#### Scenario: Handler returns text

- **Given** a shared handler returns a string without throwing
- **When** the CLI gateway receives it
- **Then** it SHALL print that string to stdout and exit 0, even if the returned prose describes an operation-level failure

#### Scenario: Handler throws a mapped failure

- **Given** a command throws a server-not-running, no-device, no-simulator, usage, unsupported-platform, or unexpected exception
- **When** the CLI gateway handles it
- **Then** it SHALL print the exception message to stderr and use the corresponding code from 1 through 5

#### Scenario: Help and version

- **Given** a caller invokes `--help` or `--version`
- **When** Clikt emits informational output
- **Then** the entry point SHALL print it to stdout and use the status supplied by Clikt

### Requirement: CLI and MCP facades share device-operation handlers

Each device CLI command MUST delegate to the same registrar's internal suspend operation used by its MCP registration. The CLI MUST adapt typed command arguments and platform-specific names without duplicating ADB, XCUITest, JSON-RPC, polling, screenshot, or stop logic.

#### Scenario: Cross-facade delegation

- **Given** an operation is available through both CLI and MCP
- **When** either facade invokes it with equivalent inputs
- **Then** both paths SHALL call the same registrar operation and preserve its returned text or thrown failure semantics

#### Scenario: Wait command adapts two MCP operations

- **Given** the CLI `wait_for_element` command is called with or without `--gone`
- **When** it dispatches by platform
- **Then** it SHALL invoke the platform wait registrar's appearance or disappearance handler corresponding to `wait_for_element`/`wait_until_gone` on Android or `ios_wait_for_element`/`ios_wait_until_gone` on iOS

### Requirement: New selector commands validate before contacting the backend

`find_element`, `swipe_on_element`, and `tap_on_element` MUST require at least
one of `--text`, `--text-contains`, `--resource-id`, `--class-name`,
`--content-description`.
iOS maps these to text, partial text, identifier, element type, and label.
`--bundle-id` MUST scope only iOS and MUST NOT satisfy the selector requirement.
Android use of this flag MUST exit 2. Invalid direction/speed and nonpositive
coordinate swipe steps MUST exit 2 before backend access. `tap_on_element`
timeouts MUST be from 1 through 30,000 ms inclusive before backend access.

`wait_for_element` MUST require at least one nonblank element selector and MUST
validate timeouts from 1 through 30,000 ms inclusive before constructing device
components or contacting a backend. `--bundle-id` MUST be rejected on Android;
on iOS it MUST be nonblank when supplied and MUST NOT replace an element
selector. Invalid wait input MUST exit 2 even when the server is unavailable.

### Requirement: Interaction commands validate target forms before device access

`long_press` and `double_tap` MUST accept exactly one of a complete nonnegative
integer `--x X --y Y` pair or at least one standard selector. Missing targets,
partial coordinate pairs, mixed coordinates and selectors, and blank selector
values MUST exit 2 before creating device components or contacting a backend.
Coordinate targets MUST reject `--timeout`.

`input_text` MUST retain its required positional text, including an empty string.
Its optional selectors MUST be `--target-text`, `--target-text-contains`,
`--target-resource-id`, `--target-class-name`, and `--target-content-description`.
Without these selectors it SHALL retain focused-input behavior and MUST reject
`--timeout`. With selectors, it SHALL focus and type in one native request.
Selector-based gestures and input SHALL default to 10,000 ms and MUST accept
only timeouts from 1 through 30,000 ms inclusive.

For these interactions, `--bundle-id` MUST be nonblank when supplied, MUST scope
only iOS, and MUST NOT count as a target selector. Android MUST reject it with
exit 2. `press_key` MUST accept one unsigned decimal key code in the signed
32-bit range or one of `enter`, `tab`, `backspace`, `delete`, and `escape`.
`handle_alert` MUST accept only `accept` or `dismiss`. Invalid key values,
actions, scope, and timeouts MUST fail before device access.

These commands SHALL retain their default text output and accept opt-in `--json`.
Operation failures returned normally SHALL retain exit 0; thrown failures SHALL
retain the existing exit mapping. See [missing interactions](missing-interactions.md) for readiness,
gesture behavior, keyboard operations, alert ordering, and native compatibility.

### Requirement: Element taps retain default text output

`tap_on_element` MUST accept `--json` and return its existing raw registrar
operation result through the action JSON formatter. Without `--json`, it SHALL
preserve the normal text result and mapped failure behavior.

### Requirement: UI actions offer structured CLI output

`tap_by_coordinates`, `tap_on_element`, `input_text`, `long_press`, `double_tap`,
`swipe_direction`, `swipe`, `swipe_on_element`, and `press_home` MUST accept
`--json` on Android and iOS. `press_back`, `press_key`, and `clear_text` MUST
accept it only on Android. `dismiss_keyboard` and `handle_alert` MUST accept it
only on iOS. Unsupported platform use SHALL retain exit 5.

JSON mode MUST emit exactly one unwrapped result object and newline, with no
JSON-RPC transport fields. Results MUST contain boolean `success`; optional
`error` MUST be a string. Unknown additive fields SHALL be retained. A valid
returned RPC error SHALL emit a complete top-level `error` object with integer
`code` and string `message`, using the existing shared response validation.
Normally returned `success:false` and valid RPC errors SHALL exit 0. Invalid
responses SHALL exit 1 with diagnostics on stderr and no stdout. Thrown errors
SHALL retain their mapped codes and stderr behavior. Default output, MCP results,
registrar execution and flow step results SHALL remain unchanged. `flow` SHALL
continue to reject a step-level `--json` before device access.

### Requirement: Standalone waits provide symmetric text and structured results

`wait_for_element` MUST print `Element appeared.` or `Element gone.` on success.
With `--json`, it MUST emit one unwrapped find result and newline, preserving
additive fields and adding `condition` (`appeared` or `gone`) and boolean
`satisfied` based on the matching `found` value. Both output modes MUST validate
the final result with the platform find-result schema before writing stdout.
Timeouts and thrown RPC, protocol, transport, or malformed-result failures MUST
leave stdout empty and retain existing exit mappings. Polling and MCP output MUST
remain unchanged; flow steps MUST reject `--json` before backend access.
A normally returned string `result.error` with a matching boolean `found` MUST
retain exit 0; JSON MUST preserve that error. `satisfied` describes the found
condition only, so callers MUST also inspect `error`. Nonmatching results continue
polling under the existing rules.

### Requirement: Inspection offers machine-readable output

`get_interactive_elements`, `get_device_info`, `find_element`, `list_apps`,
`info_app`, and `available_device` MUST accept `--json`. Stdout MUST contain
exactly one JSON object followed by a newline, conforming to
[the documented schemas](../../cli-json.md). UI JSON-RPC framing and transport
IDs MUST be omitted. Default text output MUST remain compatible.

Operation-level failures returned normally MUST retain exit 0; scripts MUST
inspect result fields. Thrown failures MUST retain their mapped exit code and
stderr channel. Malformed JSON or invalid response structure MUST exit 1 without
emitting a partial JSON value. Before printing UI inspection JSON, the shared
formatter MUST validate the command's required fields and platform-specific
fields against the documented schema, including when `success` or `found` is
false. Optional fields MAY be absent, but MUST have their documented type when
present. Interactive `elements` MUST be an array of objects whose documented
properties have the specified types when present. Typed inspection fields MUST
NOT accept null or coerce strings into booleans or numbers. The CLI MUST accept integer fields only
in the signed 32-bit range. Unknown additive
fields MUST remain accepted and preserved.

Valid returned JSON-RPC errors MUST emit one object of the form
`{"error":{"code":-32601,"message":"Unknown method"}}` and retain exit 0.
The nested `code` MUST be a signed 32-bit integer and `message` a string. Optional `data`
MAY contain any JSON value; additional error fields MUST be preserved. The CLI
MUST omit transport framing. Invalid error objects or an error alongside a
`result` member MUST fail with exit 1, stderr diagnostics, and empty stdout.
Schema validation and RPC error handling MUST remain shared by the adapters.

#### Scenario: An element is absent

- **Given** the automation server returns an element result with `found: false`
- **When** `find_element --json` handles it
- **Then** stdout SHALL contain that result object and exit code SHALL be 0

#### Scenario: Inspection result violates its schema

- **Given** an inspection response has a missing required field, a wrong scalar type, or an invalid array or object shape
- **When** the command handles it with `--json` on either platform
- **Then** it SHALL exit 1, print a diagnostic to stderr, and leave stdout empty

#### Scenario: Inspection result has optional and additive fields

- **Given** an inspection result has every required field with the documented type and only correctly typed documented optional fields
- **When** optional fields are absent or unknown additional fields are present
- **Then** the command SHALL emit the complete result object and exit 0

#### Scenario: The backend returns a valid RPC error

- **Given** an inspection response contains an error object with an integer code and string message and no result member
- **When** the command handles it with `--json`
- **Then** stdout SHALL contain `{"error":{...}}` with the complete error object and no transport framing, stderr SHALL remain empty, and exit code SHALL be 0

#### Scenario: Installed app list is empty

- **Given** the backend returns no installed apps
- **When** `list_apps --json` handles it
- **Then** stdout SHALL be `{"apps":[]}` and exit code SHALL be 0

### Requirement: Flows validate before device access and stop on failure

`flow` MUST require one platform and exactly one of repeated `--step`, `--file`,
or `--stdin`. The command MUST parse and validate the complete sequence before
creating device components. It MUST use the existing command arguments and
registrar operations with one shared component holder. Supported commands,
quoting, comments, deadlines and observation options are specified in
[the flow contract](2026-10-19-flow-design.md) and
[the user guide](../../cli-flow.md).

Preflight errors MUST emit diagnostics on stderr with empty stdout and MUST NOT
perform device actions. Unsupported platform operations MUST exit 5. Malformed
input and arguments MUST exit 2. Execution MUST be sequential and MUST stop on
the first thrown failure, returned operation failure, invalid response, or timeout.
Returned `success:false` and RPC errors MUST exit 1; thrown failures MUST retain
the existing mapped codes. This is a flow-specific exception to the normal-return
exit-0 convention of individual commands.

Once execution begins, `--json` MUST emit one complete report and newline even on
failure. Reports MUST contain stable positional step ids, completed outcomes,
the failed step, skipped steps and requested observations without JSON-RPC framing
or image base64. A potentially dispatched action with an unestablished outcome
MUST be reported as uncertain. Actions MUST NOT be automatically replayed or
rolled back.

Final observation failure MUST make the flow unsuccessful without changing
completed action statuses. Failure evidence MUST have its own short total budget,
return absolute artifact paths, and preserve the original failure and exit code
when collection fails. Explicit appearance and disappearance waits MUST distinguish
valid absence from malformed responses and backend failures.

With `--record`, preflight MUST still validate all steps before any device or
recorder access. One host-owned display recording MUST start before the first
step, remain active through final observations or requested failure evidence,
and be structurally validated after bounded finalization. No flag MUST preserve
the existing report shape and avoid recorder access. The selected recording
target MUST be pinned; the automation backend MUST be configured for that same
target as a single-target setup precondition, not a runtime identity check.

iOS startup MUST await first-frame readiness; Android MUST await an initialized
MP4 container and a live recorder without waiting for frame payload. Startup
MUST consume at most 10000 ms within the overall flow timeout. Android MUST
reject insufficient or unestablished recorder duration capability before any
step. One additional 30000 ms total budget MUST bound finalization, transfer,
validation, and cleanup. Startup failure MUST skip all actions and observations;
an execution timeout MUST still permit finalization and a saved valid video.

Recording MUST add `{status, phase, path, error}` only when requested. A validated
video with at least one nonempty video sample is required for success; video
bytes MUST NOT enter stdout. Recorder failure after successful steps MUST exit 1.
Missing target MUST exit 4. First committed step/observation error and exit code
MUST remain primary if recording subsequently fails; its separate recording
error MUST remain visible. Text output MUST show recording status, error and
saved path. See [the recording design](2026-10-22-flow-recording-design.md).

#### Scenario: Recording startup fails before dispatch

- **Given** a valid recorded flow whose recorder cannot become ready within its startup budget
- **When** execution begins
- **Then** it SHALL report recording failure in phase `start`, mark every step skipped, and dispatch no action

#### Scenario: Execution times out after recording starts

- **Given** a recorded flow whose step exceeds its execution deadline
- **When** the flow finalizes the video within its separate finalization budget
- **Then** it SHALL retain the first step error and report the saved validated video path when available

#### Scenario: A later step is invalid

- **Given** a valid first action and an invalid later step
- **When** the flow performs preflight
- **Then** it SHALL reject the entire flow before creating components or contacting a backend

#### Scenario: The action response is lost

- **Given** an action may have reached the server but its response is lost
- **When** execution stops
- **Then** the report SHALL mark its effect unknown, skip later steps and perform no replay

#### Scenario: Evidence collection fails

- **Given** a failed action and requested failure evidence
- **When** evidence collection throws or exceeds its separate budget
- **Then** the report SHALL preserve the original action failure and exit code

## Flow verification

The executable scenarios in `app/src/test/resources/features/flow.feature` cover
preflight, ordered execution, operation failure, uncertainty, bounded evidence,
final observations and observation failure. Focused tests cover parsing,
shared results and transport deadlines on both platforms.

## Existing command verification

- Production routing and command registration: `app/src/main/kotlin/dev/visiontest/Main.kt`, `app/src/main/kotlin/dev/visiontest/cli/VisionTestCli.kt`, `app/src/main/kotlin/dev/visiontest/cli/PlatformOption.kt`
- Production result and dependency wiring: `app/src/main/kotlin/dev/visiontest/cli/CliErrorHandler.kt`, `app/src/main/kotlin/dev/visiontest/cli/CliExit.kt`, `app/src/main/kotlin/dev/visiontest/cli/ComponentHolder.kt`
- Production command adapters: `app/src/main/kotlin/dev/visiontest/cli/commands/InstallAutomationServerCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/StartAutomationServerCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/StopAutomationServerCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/AutomationServerStatusCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/GetInteractiveElementsCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/GetUiHierarchyCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/GetDeviceInfoCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/ScreenshotCommand.kt`
- Production command adapters continued: `app/src/main/kotlin/dev/visiontest/cli/commands/WaitForElementCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/TapByCoordinatesCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/InputTextCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/SwipeDirectionCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/PressBackCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/PressHomeCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/LaunchAppCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/commands/InitCommand.kt`
- P3 adapters and JSON output: `app/src/main/kotlin/dev/visiontest/cli/commands/FindElementCommand.kt`, `SwipeCommand.kt`, `SwipeOnElementCommand.kt`, `ListAppsCommand.kt`, `InfoAppCommand.kt`, `AvailableDeviceCommand.kt`, `app/src/main/kotlin/dev/visiontest/cli/InspectionOutput.kt`
- Executable tests: `app/src/test/kotlin/dev/visiontest/MainDispatchTest.kt`, `app/src/test/kotlin/dev/visiontest/cli/VisionTestCliTest.kt`, `app/src/test/kotlin/dev/visiontest/cli/CliErrorHandlerTest.kt`, `app/src/test/kotlin/dev/visiontest/cli/CliCommandIntegrationTest.kt`, `app/src/test/kotlin/dev/visiontest/McpStdioE2ETest.kt`

## Compact interactive inspection

`get_interactive_elements --compact` returns one unwrapped `compact-v1` JSON
object regardless of `--json`. Without compact, existing full behavior is unchanged.
`--type TYPE` (exact native className), `--region x,y,width,height` (half-open center
rectangle), and `--include-bounds` require compact. Region components are signed
32-bit integers, x/y nonnegative, dimensions positive, and edges at most
2147483647. Coordinates use native Android pixels or iOS points without scaling.
Invalid options fail before device/component access. Missing center coordinates
on any source element fail region inspection explicitly; validation precedes filtering.

Success contains success, format, count, observedCount, and elements with no
truncation. Count is returned length; observedCount is the pre-filter candidate
length. Each element contains a one-key selector (first nonblank resourceId,
contentDescription, text), or null. Optional label/type/enabled and Android
capabilities preserve observed presentation/state; distinct descriptions and iOS
values remain available. Geometry is optional with include-bounds. selectorMatches
is emitted only for multiple observed native-semantic matches, computed before
filtering; it never establishes native-tree uniqueness. Actions resolve again.

Flow accepts these options only when interactive-elements is requested by observe
or on-failure, and applies them to all such observations/evidence. Step results,
other observations, report formatting, timeout/failure certainty and exit codes
are unchanged. Returned failures are preserved; standalone returned failures still
exit zero. The complete shared contract is
[compact inspection](2026-10-20-compact-inspection-design.md), with user-facing
schema and examples in [CLI JSON](../../cli-json.md#compact-interactive-elements).

### Requirement: Default logging is concise and preserves diagnostics

The packaged SLF4J logger SHALL suppress INFO and DEBUG messages by default,
retain WARN and ERROR on stderr, and use severity, short logger name and message
without thread or timestamp prefixes. Logging MUST NOT contaminate structured
stdout or MCP protocol output. Explicit SLF4J system properties MAY override
these defaults for diagnosis. `VISION_TEST_LOG_LEVEL` controls handled-error
detail, not the SLF4J threshold.

#### Scenario: Packaged logging defaults

- **Given** the packaged JAR with no logging overrides
- **When** an operation logs routine INFO, warning and error messages
- **Then** only the warning and error SHALL reach stderr and stdout SHALL retain
  only the operation result

Verification: `LoggingE2ETest` exercises the logger from the assembled JAR in a
fresh JVM, independently of the test runner's logging configuration.
