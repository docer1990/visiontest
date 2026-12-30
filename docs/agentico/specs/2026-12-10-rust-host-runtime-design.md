# Rust host runtime

[Issue #92](https://github.com/docer1990/visiontest/issues/92) moves the installed host runtime to Rust on macOS and Linux, arm64 and x86_64. The Android instrumentation APKs and iOS XCUITest server retain their existing health and JSON-RPC contracts.

## Migration sequence

1. Add a development-only Rust runtime selection. Implement `get_device_info` and `screenshot` once and dispatch them from CLI daemon requests and MCP stdio on both platforms. Reuse the Unix socket protocol and preserve current target admission and selection. Validate arguments before constructing a backend. Resolve screenshot paths in the caller's working directory and atomically replace the destination after decoding the PNG.
2. Compare the Rust and Kotlin paths for output, errors, exit codes, and artifacts. Run both Rust entry points with Java absent and smoke test against an Android target and an iOS simulator. Keep the release runtime on Kotlin during this comparison.
3. Run a flow containing a mutation against a controlled backend that closes the connection after accepting the mutation. The result must report uncertain action outcome and the backend must receive exactly one mutation. Complete this check before expanding the port.
4. Port remaining CLI commands, MCP tools, daemon lifecycle, standalone mode, init, flows, recording, and performance tracing. Keep operation logic shared. Verify demand-driven stdin, request context, bounded admission and deadlines, cancellation, partial output, stale state, and shutdown. Derive a parity matrix from the existing CLI and MCP contracts.
5. Switch packaging after parity. Remove the JAR from the installed distribution, retain prebuilt Android APKs, and verify fresh install and upgrade on all four supported host combinations. Account for an active Kotlin daemon during upgrade and preserve explicit lifecycle control. Update user and contributor docs to identify the Java-free runtime and the JDK requirement for building Android APKs.

## Existing contracts

TD-003 defines shared operation dispatch, TD-005 defines screenshot persistence, and TD-016 defines prepared flow execution and dispatch evidence. TD-020 and TD-021 describe the Kotlin daemon and its Rust client. Their lifecycle and transport contracts are the compatibility baseline. [Issue #42](https://github.com/docer1990/visiontest/issues/42) owns explicit device selection.

## Parity matrix

The [installed CLI contract](native-cli.md) maps each command to its platforms,
options, presentation formats and [MCP tools](native-cli.md#cli-and-mcp-operation-inventory). The [CLI and MCP inventory](../../../client/fixtures/host-contract.json)
defines the shipped tool set. The checks below are acceptance criteria for the port. Record actual runs and host coverage separately.

| Surface | Installed Rust host | Verification required |
| --- | --- | --- |
| `get_device_info` | Android and iOS, raw text and structured JSON, daemon and standalone | Wire fixtures and real-target JSON comparison |
| `screenshot` | Android and iOS, default or explicit host output path, daemon and standalone | Wire fixtures, atomic writes, real-target PNG |
| `android_get_device_info`, `ios_get_device_info`, `android_screenshot`, `ios_screenshot` | MCP stdio with pinned tool schemas and cancellation | Real-target stdio, wire fixtures, and request cancellation tests |
| `get_ui_hierarchy`, `ios_get_ui_hierarchy` | CLI daemon and standalone on Android and iOS, plus both MCP tools. Uses the native server response as text. The CLI accepts `--bundle-id` on iOS, and the iOS MCP tool accepts `bundleId`. | Java-free wire smoke covers all entry points, app scoping, and validation before dispatch |
| `find_element`, `ios_find_element` | Android and iOS, daemon and standalone CLI text and JSON, MCP raw response | Wire fixtures verify selector forwarding, iOS scope, returned RPC errors and validation before dispatch |
| `get_interactive_elements`, `ios_get_interactive_elements` | Both CLI modes and MCP on both platforms, full inspection and compact-v1 | Wire fixtures verify disabled elements, type and region filters, bounds and duplicate counts before filtering |
| `wait_for_element`, `ios_wait_for_element`, `wait_until_gone`, `ios_wait_until_gone` | Both CLI modes use `--gone` for disappearance. MCP exposes separate tools on both platforms. | Wire fixtures verify one health check per wait, polling transitions, timeouts, protocol failures and MCP cancellation |
| `daemon start`, `daemon status`, `daemon stop` | Shared local protocol and POSIX lease | Registry, queue, disconnect and control tests |
| `init` | Offline embedded skill for Claude, OpenCode, and Codex | Offline generation and exact file comparison for each agent |
| `tap_by_coordinates`, `swipe`, `swipe_direction`, `press_home` | Android and iOS, CLI text and JSON, MCP, and flows | Wire fixtures verify arguments, structured output, and a single dispatch |
| `press_back`, `clear_text`, `press_key` | Android, CLI text and JSON, MCP, and flows | Wire fixtures verify platform rejection, key validation, and returned failures |
| `dismiss_keyboard`, `handle_alert` | iOS, CLI text and JSON, MCP, and flows | Wire fixtures verify app scoping and alert parameters |
| `flow` | Daemon and standalone actions, waits and screenshots, with `--step`, `--file`, and `--stdin`, per-step and total deadlines, and text or JSON reports | Wire fixtures verify demand-driven stdin, full preflight, and a controlled disconnect after the first POST |
| `tap_on_element`, `input_text`, `long_press`, `double_tap`, `swipe_on_element` | Android and iOS, daemon and standalone CLI text and JSON, ten MCP tools and flow steps | Fixtures verify targeting, validation, confirmed failures and no replay after disconnection or cancellation |
| `available_device`, `list_apps`, `info_app` | Android and iOS, daemon and standalone CLI text and JSON, six MCP tools | First-device diagnostics, app identifiers, device properties, app lists, package details and simulator containers |
| `launch_app` | Both CLI modes and both MCP tools, text only | Fixtures check the admitted target, preflight, one launch and uncertainty after a signal |
| `install_automation_server` | Android CLI and MCP, text only | APK discovery, ordered installation, missing pairs, iOS exit 5 |
| `start_automation_server`, `stop_automation_server`, `automation_server_status` | Both CLI modes and six MCP tools, text only | Health checks, ADB forwarding and cleanup, Xcode bundle fallback, owned child disposal and disconnected diagnostics |
| `flow --observe`, `--on-failure` | Scoped hierarchy, screenshot and interactive elements including compact output | Both platforms, separate evidence deadline, failure precedence and caller-relative paths |
| `flow --record` | Android screenrecord and iOS Simulator recordVideo | Controlled subprocess tests verify readiness, video sample validation, premature exit, transfer and cleanup |
| `--trace-performance`, `VISIONTEST_TRACE_PERFORMANCE` | Local CLI and MCP JSONL sessions with optional native timing headers | CLI, daemon and MCP fixtures check context, privacy, transport and failure isolation |
| Root and command `@file` | Caller-relative expansion with quoting, comments, nesting, escapes and bounded input | Check both CLI modes, missing and malformed files, literal arguments, and failure before dispatch |
| Root help, version, command help, `--standalone`, no arguments and `serve` | Rust CLI or MCP stdio with no Java dependency | Verify help, local validation, exit codes, MCP discovery and version against the executable |
| Installer and release | Rust binary, both Android APKs and macOS arm64 iOS bundle | Fresh install, checksum rejection and upgrade on macOS and Linux, each on arm64 and x86_64 |
| Live Kotlin daemon upgrade | Status and explicit stop remain available across compatible protocol versions | Refuse work before dispatch, wait for explicit shutdown, then start Rust on the next command without replay |

## Host flow and dispatch safeguards

- Root `--help` and `-h` group commands by task and show one command with
  a short description per line.
- Handle command help and validate arguments, including inline flow steps
  and daemon subcommands, before opening the executable or initializing the
  daemon runtime. An invalid daemon directory must not override local help
  or exit codes 2 and 5. Only a parsed stdin flow requests streamed input.
- Both CLI modes handle `flow --help` locally. Preflight rejects more than
  4,096 steps, more than 4,096 combined observations and evidence requests, non-regular files and file or stdin input over 8 MiB with
  exit 2. Invalid steps show up to 256 bytes of the input line and up to
  256 bytes from each end of a long parser error, split at UTF-8 boundaries.
  Unsupported platform steps retain exit 5. A local stdin failure
  cancels the pending request without claiming that an action may have run.
- The total flow deadline begins after preparation and includes queue wait
  and target discovery. If the flow expires in the queue, release its slot
  and report skipped steps without waiting for the active job. Step budgets
  include validation of the native reply. A late validated reply remains
  confirmed and stops the flow with a timeout. Malformed replies remain uncertain.
  Admission failure produces a report with all steps skipped and the original
  exit code. The text report includes the admission error even when no
  step started. Serialized step and observation results share 48 MiB. Results that do not fit
  receive an omission marker so the 64 MiB response can retain diagnostics.
- A lost or malformed action reply indicates an uncertain outcome in CLI text,
  JSON and MCP. Valid RPC errors and operation failures remain confirmed.
  Before releasing the execution slot, the daemon fences the affected platform
  for both commands and flows. Reads and other platforms remain available.
  Status exposes `fenced`. Recovery requires restarting the backend and daemon.
- Only JSON-RPC 2.0 action replies with the matching numeric request ID
  and exactly one of `result` or `error` confirm an outcome. A null field
  still counts as present. Duplicate top-level `jsonrpc`, `id`, `result`
  or `error` fields invalidate the reply even when their values agree.
  Apply the same rule to `success` and `error` in the action result and to
  `code`, `message` and `data` in the RPC error object.
  Reject the reserved `$serde_json::private::Number` object key in native
  action replies and MCP requests to prevent objects from being treated
  as numeric IDs or coordinates. The same text is allowed as a string value.
  Compare numeric IDs by exact decimal value. For request ID `1`, accept
  `1.00`, `1e0` and `10e-1`. Reject `1.00000000000000001` and the string
  `"1"`. Bound HTTP error details before appending the no-replay warning.
- Idle shutdown is disabled while either platform is fenced. Explicit stop
  remains available. For a Rust host stdin flow, interruption or
  disconnect before the complete EOF frame is sent cannot indicate dispatch,
  even while queued. After EOF, loss of the reply retains the uncertainty warning.
- An MCP input line over 8 MiB produces one parse error. Discard the rest
  of that line through the newline without buffering it, then process the
  next message, including any cancellation.
- Closing MCP stdin alone allows queued calls to finish. Check the reply
  pipe before starting each call and again after health probing and TCP setup,
  immediately before sending the RPC. On Linux, a Unix stream peer that
  shuts down its read half counts as disconnected even if the socket still
  polls writable. Shutting down only its write half allows replies to drain.
  If the reader disconnected, skip the POST without fencing the platform
  and stop queued work. Check process
  interruption at the same point. MCP actions expire after ten seconds in
  the queue even when the worker is busy. Expiry and cancellation release
  queued slots independently of active calls. A blocked stdout cannot delay
  expiry or prevent the reader from processing cancellations after a ping
  or a rejected call. Only the worker waits for its reply to flush before
  starting the next call. A dedicated writer has ten pending slots. Each
  holds one tool result or up to 128 immediate replies to messages already
  buffered by the reader. Each reply stays on its own JSON line. Send the
  batch before reading more input. If another slot is needed while all ten
  are occupied, abort the session and cancel queued work.
  Once admitted, element taps, text input, long presses and double taps get
  45 seconds to execute. Android `start_automation_server` and
  `stop_automation_server` get 30 seconds each. `ios_start_automation_server`
  gets 200 seconds. Other actions, including `ios_stop_automation_server`,
  get ten seconds.
- An uncertain MCP action fences that platform for the remaining session,
  even when cancellation suppresses the reply. Reads and actions on the
  other platform remain available. If a simulator needs to boot for
  `ios_list_apps` or `ios_info_app`, apply the fence before launching
  `simctl boot`. Losing the result of `boot` or `bootstatus -b` fences iOS.
  Queries on an already booted simulator remain available. Cancellation
  before dispatch leaves the fence and the daemon's retained iOS startup
  process unchanged.
- MCP tap and swipe schemas declare integer coordinates. Swipe steps default
  to 20 and must be positive. Reject zero and negative steps before dispatch.
  Directional swipes advertise direction, distance and speed choices and
  validate them case-insensitively before dispatch. The iOS hierarchy tool
  advertises the optional string `bundleId` in its input schema. Reject
  blank iOS bundle IDs and reject Android hierarchy requests with a bundle ID.
- The daemon counts the final newline toward its 64 MiB output limit. If a
  validated action reply cannot fit, return exit 1 with empty stdout and a
  warning that the reply was received and the action must not be replayed.
  This output failure alone does not fence the platform.
- File input runs outside the execution worker. Both modes bound the wait
  for opening and reading a file to five seconds and honor cancellation.
  At most two readers per process may be outstanding. A timeout or busy
  reader pool fails preflight before target discovery. Late data is discarded.
- Standalone output failures exit 1 without a panic. Preserve flow diagnostics
  on stderr, including uncertainty warnings. If an action reply was received
  but could not be printed, warn against replaying it to recover the output.
  This includes confirmed failures and earlier steps of unsuccessful flows.
- The Rust daemon reads and validates flow input before joining the device
  queue. Up to eight flows may prepare concurrently, reported separately
  as `preparing`. The queue deadline starts at admission to the queue.
  During file preparation, cancellation or disconnect releases the request
  slot even if the bounded filesystem reader is still running. After sending
  the complete stdin EOF frame the client starts a fresh two-hour response
  timeout. Missing and skipped results stay JSON null at any report size.
  Each step accepts at most 64 tokens including the command. Reject the
  next token during tokenization, counting quoted arguments as single tokens.
  Before starting a queued job, check the control socket for cancellation
  or disconnect even if the control handler has not yet signalled cancellation.
  After preflight the handler waits for socket readiness without consuming
  the cancellation frame, so the worker can still observe it.
  Recheck the control socket immediately before each command or flow-step
  POST, after target discovery, health probing and TCP setup. On Linux,
  treat a client that has closed only the read half of its Unix socket as
  disconnected. Cancellation or disconnect at this point prevents dispatch
  and does not fence the platform.
  Target discovery and all steps of each prepared flow remain serialized.
- After local stdout failure, drain and validate the daemon stream through
  completion and forward stderr. Preserve nonzero exit codes or return 1
  on otherwise successful completion. The Rust completion frame carries
  `receivedActionReply` so clients can warn against replay after confirmed
  replies without claiming uncertainty on an admission rejection.

## Element inspection and waits (issue #92, step 1)

Use the shared Rust operation path (TD-003) for daemon CLI, standalone CLI
and MCP. Follow [the CLI inventory](native-cli.md) and pinned tool descriptions
and schemas for both platforms. Validate selectors, app scope, wait budgets and
inspection filters before device access. An iOS bundle ID alone selects no element.
Keep mobile RPCs unchanged. Flows reuse the wait operation and interactive element projections.

- `find_element` uses `ui.findElement`. Return raw text by default and validate
  the platform result in structured mode. Preserve returned RPC errors per TD-011.
- `get_interactive_elements` uses `ui.getInteractiveElements`. Apply
  [compact-v1](2026-10-20-compact-inspection-design.md) on the host per TD-017.
  Validate all entries and count duplicate selectors before filtering.
  On iOS, the native server honors an explicit bundle ID first. Otherwise it
  uses the discovered foreground app, a cached foreground app, then SpringBoard.
  This applies to interactive elements only. The request and response schemas
  stay unchanged, including omission of `bundleId` for an unscoped request.
- [Element waits](element-waits.md) poll on the host per TD-006. Check health
  once. Bound each poll and interruptible delay by cancellation and the deadline.
  CLI uses `--gone` and [symmetric output](2026-10-22-wait-output-design.md).
  MCP exposes separate appear and gone tools with a 35-second wrapper timeout.
  Transport and protocol errors never confirm disappearance.

Use Rust TDD and Java-free loopback smoke tests on both platforms. Compare
requests, CLI output, invalid arguments, MCP schemas and results against the
[compatibility fixtures](../../host-test-coverage.md).

## Element actions (issue #92, step 2)

Share validated actions across daemon, standalone, MCP and prepared flow steps
(TD-003, TD-008, TD-010, TD-012 and TD-016). Follow [element tap](element-tap.md),
[element swipe](element-swipe.md), [interaction targets](missing-interactions.md)
and [action output](2026-10-22-action-json-design.md). No mobile RPC changes.

- Use one native action request. Never pre-query the UI or replay a request
  after a disconnect. Keep confirmed failures separate from uncertain results.
- Validate scope, selectors, coordinate pairs, input targets and timeouts
  before device access. Preserve empty text, focused input, iOS app scope
  and the distinction between text to enter and text used as a selector.
- Honor the native timeout and transport grace within the caller's deadline.
  Keep queue time separate from MCP execution time. Shorter flow limits win.
- Preserve legacy tap presentation separately from structured and flow results.
  Verify all five commands and ten MCP tools with Rust tests and Java-free
  Android and iOS wire fixtures, including failure and cancellation paths.

## Devices, apps and server lifecycle (issue #92, step 3)

Daemon CLI, standalone CLI and MCP share host operations for these commands.
They use the caller's working directory and environment. Validate package names,
bundle IDs and platform restrictions before discovery. App operations use ADB
or simctl directly and do not require a running automation server.

Allow up to 30 seconds for `simctl list devices available --json` during
device discovery and daemon admission. Honor cancellation and any shorter
operation or flow deadline. Other simulator commands keep their own limits.

Keep [target admission](2026-10-26-persistent-cli-daemon-design.md) unchanged
until #42 defines explicit device selection. Diagnostics select the first usable
device or probe health. A daemon mutation must use the admitted target. If a
launched command loses its result, report uncertainty and fence further
mutations on that platform. Never replay it. Check client connectivity after
inventory and before changing retained session state, including cleanup on
admission failure. Cancellation or deadline expiry during startup polling
after launching instrumentation or Xcode leaves the outcome uncertain.

Follow [artifact discovery](artifact-discovery.md) and
[server lifecycle](server-lifecycle.md). Use the Rust executable directory for
co-located artifacts. When an explicit APK or Xcode
project path is invalid, warn the caller on stderr and continue discovery.
Keep the warning separate from CLI results and MCP messages on stdout.
Android installs the main APK before the test APK. Repeated starts while
instrumentation is still starting must not accumulate ADB processes or
waiter threads. If ADB exits by signal before startup is confirmed, preserve
the exit status for that device even after reaping the child. Report the
uncertain outcome and block retries in the daemon or MCP session. Explicit
stop and exits after confirmed startup do not trigger this safeguard.
Closing the host leaves Android instrumentation running.

On iOS, use the selected simulator UDID for the Xcode destination in both
the prebuilt and source paths, including fallback. A daemon start must use
the admitted UDID even when other runtimes have simulators with the same
name. Reject a missing identifier before launching Xcode.

When an app command successfully runs `simctl boot`, the simulator's readiness
remains unconfirmed until `bootstatus` returns. An interruption before the
wait can start must report uncertainty and fence further MCP mutations.
Preserve the existing simulator error for a confirmed nonzero exit.

iOS prefers a prebuilt test bundle and can fall back to source after an
early normal exit. A readiness timeout leaves the retained Xcode process
unconfirmed. Before accepting a healthy retry or replacing the child, check
whether it exited by signal. Preserve that evidence across target or config
invalidation. An unconfirmed signal exit leaves startup uncertain, fences
further mutations and must never trigger a source retry. Explicit stop and
exits after confirmed startup are exempt. Stop only the retained startup
child, even after simulator disconnection. Closing the daemon or MCP session
releases it. Standalone commands have separate process lifetimes.

## Step 4 of #92. Flows, artifacts and tracing

Both Rust CLI modes implement the [flow contract](2026-10-19-flow-design.md)
and [required recording](2026-10-22-flow-recording-design.md). Validate all
steps and observation options before admission. Reuse shared operations for
waits, screenshots and inspection. Resolve output paths against the requesting
directory. Preserve the first failure, its exit code and dispatch certainty
through evidence collection and video finalization. Never retry a mutation.
Use the admitted device for recording and bound startup, evidence and cleanup
separately as defined by the recording contract.

For recorded flows, create the invocation directory with owner-only access
and publish videos with mode `0600`. Require a nonblank string UDID for an
iOS recording in both CLI modes. On Android, remove owned temporary files
after a confirmed recorder failure within the same finalization deadline.
Preserve the remote path for recovery when transfer fails.

Daemon flow reads invalidate retained state on the same transport failures
as individual reads. Cancellation before dispatch preserves the session.
Failed reads do not fence mutations. Interpret `satisfied` only for wait steps.

Keep local tracing opt-in and separate from user output under TD-015 and the
[performance contract](2026-10-05-performance-baseline-design.md). Rust tests
and isolated process fixtures check these contracts. Existing decisions TD-005, TD-016 through TD-019 apply.

## Step 5 of #92. Installed Rust host

Ship one executable per supported host under [TD-022](../../decisions/TD-022-ship-the-rust-host.md).
Use the same runtime for the CLI, daemon, MCP, standalone, tracing, argument
files and offline skill generation. The executable embeds the project skill
and version. No opt-in, JAR, Java runtime or Java fallback is required.
Build and test the Rust executable from a clean checkout without a JDK,
Gradle or Kotlin host source. Android APKs retain their Gradle build.
Use the [checksum-pinned legacy daemon](../../legacy-daemon.md) only for the
isolated upgrade test. Test the installed host on macOS and Linux, each on
arm64 and x86_64. The fixture must stay out of release packages.

Follow [installation and recovery](../../installation.md) and the
[release checks](../../release.md). Verify the selected binary, APK pair and
applicable iOS archive before use. An upgrade from a previous installation
removes its obsolete JAR and checksum. The installer leaves an active daemon
alone. Only the operator can stop it with lifecycle control. Check compatible
control and rejected execution separately from installer asset checks.
