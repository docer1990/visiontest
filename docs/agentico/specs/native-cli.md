# Installed Rust CLI

A single Rust executable runs the CLI, daemon and MCP server on macOS and Linux,
arm64 and x86_64. All entry points work without Java, a JAR or a runtime selector.
The client validates device commands locally and forwards them over the per-user
Unix socket. The daemon checks the request, admits the target and executes shared
operations. Command stdout and stderr stream as bytes to preserve JSON types
and precision.

## Entry point parity

| Invocation | Handler | Output |
| --- | --- | --- |
| No arguments or first argument `serve` | Rust MCP server | MCP stdio |
| Root `-h` / `--help`, `--version` | Native executable for direct informational calls | Text |
| Root `--standalone` | Local Rust CLI | Command output and existing exit mapping |
| Root `@file` | Local Rust argument expansion followed by CLI validation | Command output and existing exit mapping |
| Root `--trace-performance PATH` or `--trace-performance=PATH` | Rust tracing covers local, standalone and daemon invocations. | JSONL trace file and original command output |
| `daemon start [--json]`, `daemon stop [--json]` | Native lifecycle control | Text / JSON |
| `daemon -h` / `--help`, `daemon` | Native lifecycle usage | Text |
| `daemon status [--json]` | Native lifecycle control | Text / JSON |
| `init [--agent LIST]` | Local Rust CLI | Text and project-local skill file |

## Argument files

Expand `@path` at the root and among command arguments before device access.
Apply the [argument file syntax](../../cli-usage.md#argument-files) once in
the caller. Resolve all paths, including nested files, against the caller's
working directory. Accept regular UTF-8 files only. Limit one invocation to
64 file reads, 8 MiB of file contents and 65,536 tokens from files.
Preserve literal option values, arguments after `--` within the current
command and flow step contents.
Expansion must never enter MCP, daemon control or an internal host mode.
A missing root file exits 1. A missing command file and malformed input exit 2.

## Command and option parity

All device commands accept `-p` / `--platform android|ios` and `-h` / `--help`.
Android- or iOS-only invocations on the other platform retain exit code 5.
The parser still enforces platform-specific option rules, including iOS-only
`--bundle-id`, and validates before native backend access. The Rust flow engine handles
preflight, demand-driven stdin, recording and artifact paths.
See the [CLI contract](cli.md) for exit codes, validation and output semantics.

For interactive native CLI invocations of `start_automation_server`, stderr
shows an animated wait indicator when the daemon takes time to respond. It clears
before the first result or diagnostic, or when the request ends. Redirected
stderr and terminals with `TERM=dumb` receive the usual command output.

| Command | Platform | Command-specific arguments and options | Output |
| --- | --- | --- | --- |
| `flow` | Both | `--bundle-id`, `--compact`, `--type`, `--region`, `--include-bounds`, `--observe`, `--on-failure`, `--evidence-timeout`, `--step`, `--file`, `--stdin`, `--json`, `--record`, `--step-timeout`, `--timeout` | Text / JSON + artifacts |
| `install_automation_server` | Android | None | Text |
| `start_automation_server` | Both | None | Text |
| `stop_automation_server` | Both | None | Text |
| `automation_server_status` | Both | None | Text |
| `get_interactive_elements` | Both | `--bundle-id`, `--compact`, `--type`, `--region`, `--include-bounds`, `--include-disabled`, `--json` | Text / JSON / compact JSON |
| `get_ui_hierarchy` | Both | `--bundle-id` | Text |
| `get_device_info` | Both | `--json` | Text / JSON |
| `screenshot` | Both | `--output` | Text + artifacts |
| `wait_for_element` | Both | `--text`, `--text-contains`, `--resource-id`, `--class-name`, `--content-description`, `--bundle-id`, `--timeout`, `--gone`, `--json` | Text / JSON |
| `find_element` | Both | `--text`, `--text-contains`, `--resource-id`, `--class-name`, `--content-description`, `--bundle-id`, `--json` | Text / JSON |
| `available_device` | Both | `--json` | Text / JSON |
| `tap_by_coordinates` | Both | `x`, `y`, `--json` | Text / JSON |
| `tap_on_element` | Both | `--text`, `--text-contains`, `--resource-id`, `--class-name`, `--content-description`, `--bundle-id`, `--json`, `--timeout` | Text / JSON |
| `input_text` | Both | `text`, `--bundle-id`, `--target-text`, `--target-text-contains`, `--target-resource-id`, `--target-class-name`, `--target-content-description`, `--timeout`, `--json` | Text / JSON |
| `press_key` | Android | `key`, `--json` | Text / JSON |
| `clear_text` | Android | `--json` | Text / JSON |
| `long_press` | Both | `--x`, `--y`, `--text`, `--text-contains`, `--resource-id`, `--class-name`, `--content-description`, `--timeout`, `--bundle-id`, `--json` | Text / JSON |
| `double_tap` | Both | `--x`, `--y`, `--text`, `--text-contains`, `--resource-id`, `--class-name`, `--content-description`, `--timeout`, `--bundle-id`, `--json` | Text / JSON |
| `dismiss_keyboard` | iOS | `--bundle-id`, `--json` | Text / JSON |
| `handle_alert` | iOS | `action`, `--bundle-id`, `--json`, `--button-label` | Text / JSON |
| `swipe_direction` | Both | `direction`, `--json`, `--distance`, `--speed` | Text / JSON |
| `swipe` | Both | `startx`, `starty`, `endx`, `endy`, `--json`, `--steps` | Text / JSON |
| `swipe_on_element` | Both | `direction`, `--text`, `--text-contains`, `--resource-id`, `--class-name`, `--content-description`, `--bundle-id`, `--json`, `--speed` | Text / JSON |
| `press_back` | Android | `--json` | Text / JSON |
| `press_home` | Both | `--json` | Text / JSON |
| `launch_app` | Both | `id` | Text |
| `list_apps` | Both | `--json` | Text / JSON |
| `info_app` | Both | `id`, `--json` | Text / JSON |
| `init` | Local | `--agent` | Text |

## CLI and MCP operation inventory

Both CLI modes and MCP use the same Rust operations. These mappings cover all
52 MCP tools. A dash denotes an unsupported platform. Flow batching, observation
and recording, daemon control, argument files and skill installation are CLI
features. MCP uses `tools/list` for schemas and `tools/call` for invocation.

| CLI command | Android MCP tool | iOS MCP tool |
| --- | --- | --- |
| `install_automation_server` | `install_automation_server` | – |
| `start_automation_server` | `start_automation_server` | `ios_start_automation_server` |
| `stop_automation_server` | `stop_automation_server` | `ios_stop_automation_server` |
| `automation_server_status` | `automation_server_status` | `ios_automation_server_status` |
| `get_interactive_elements` | `get_interactive_elements` | `ios_get_interactive_elements` |
| `get_ui_hierarchy` | `get_ui_hierarchy` | `ios_get_ui_hierarchy` |
| `get_device_info` | `android_get_device_info` | `ios_get_device_info` |
| `screenshot` | `android_screenshot` | `ios_screenshot` |
| `wait_for_element` | `wait_for_element` | `ios_wait_for_element` |
| `wait_for_element --gone` | `wait_until_gone` | `ios_wait_until_gone` |
| `find_element` | `find_element` | `ios_find_element` |
| `available_device` | `available_device_android` | `ios_available_device` |
| `tap_by_coordinates` | `android_tap_by_coordinates` | `ios_tap_by_coordinates` |
| `tap_on_element` | `tap_on_element` | `ios_tap_on_element` |
| `input_text` | `android_input_text` | `ios_input_text` |
| `press_key` | `android_press_key` | – |
| `clear_text` | `android_clear_text` | – |
| `long_press` | `android_long_press` | `ios_long_press` |
| `double_tap` | `android_double_tap` | `ios_double_tap` |
| `dismiss_keyboard` | – | `ios_dismiss_keyboard` |
| `handle_alert` | – | `ios_handle_alert` |
| `swipe_direction` | `android_swipe_direction` | `ios_swipe_direction` |
| `swipe` | `android_swipe` | `ios_swipe` |
| `swipe_on_element` | `android_swipe_on_element` | `ios_swipe_on_element` |
| `press_back` | `android_press_back` | – |
| `press_home` | `android_press_home` | `ios_press_home` |
| `launch_app` | `launch_app_android` | `ios_launch_app` |
| `list_apps` | `list_apps_android` | `ios_list_apps` |
| `info_app` | `info_app_android` | `ios_info_app` |

## Compatibility and recovery

The native executable uses its own build identity and checks the daemon's
protocol and build before execution. Status and explicit stop accept another
build, including a running Kotlin daemon, when the protocol is compatible.
Reject incompatible execution with guidance to stop the daemon. Never replace
a live host, start a second host, fall back to standalone or replay a request
automatically. Confirm shutdown before the next explicit device invocation.

Each request carries the caller's working directory, environment, terminal
dimensions and stdout interactivity. Read stdin on demand, bound framing and
socket I/O, and send cancellation on interruption after dispatch. Disconnect or
cancellation may leave a native action's outcome uncertain.

## Verification

Run the [Rust and compatibility checks](../../../AGENTS.md#verification).
`client/smoke.py BINARY` checks the native CLI and isolated daemon. The separate
[legacy upgrade test](../../legacy-daemon.md) checks a running Kotlin daemon.
`client/rust-host-smoke.py BINARY` exercises both CLI modes and MCP against
controlled Android and iOS wire fixtures. `client/installer-smoke.py` checks
staged releases on each supported host. Device acceptance still requires
Android and iOS targets.

An interruption requests cancellation. If blocked terminal output prevents
normal cancellation, the client exits and closes its socket after a two-second
grace period. Disconnect does not confirm that an in-flight native action stopped.

### Compatibility after #111

The [coverage map](../../host-test-coverage.md) replaces the Kotlin host checks
named in #100, #102, #105 and #109. Keep their compatibility requirements when
extending the host.

- For #100 and #105, test both CLI modes and MCP discovery and dispatch.
  Check command names and tool schemas against
  [the inventory](../../../client/fixtures/host-contract.json).
- For #102, assert request and connection counts in Rust wire tests, including
  waits and flows. Exercise cancellation and uncertain dispatch in process tests.
- For #105 and #109, test new and older endpoint responses in Rust wire and
  process fixtures, including missing identity fields and target changes.
  Retain Android instrumentation and Swift server tests and document support
  for previously installed bundles. Verify that a stale target receives no
  mutation.

The pinned Kotlin daemon tests only cross-version lifecycle and upgrade behavior.
These checks do not change the current target selection or mobile RPCs.
