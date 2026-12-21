# Installed Rust CLI

The native executable forwards device invocations to the Kotlin daemon via the
existing Unix socket protocol. The daemon owns argument parsing, validation,
platform admission, operation results and execution. Command stdout and stderr
are streamed as bytes, so JSON keeps its original field types and precision.

## Entry point parity

| Invocation | Handler | Output |
| --- | --- | --- |
| No arguments or first argument `serve` | Bundled JVM MCP server | MCP stdio |
| Root `-h` / `--help`, `--version` | Native executable for direct informational calls | Text |
| Root `--standalone` | Bundled JVM CLI | Command output and existing exit mapping |
| Root `@file` | Bundled JVM parser | Command output and existing exit mapping |
| Root `--trace-performance PATH` or `--trace-performance=PATH` | Requests carry the original arguments to the daemon. Traced local and lifecycle invocations use the JVM trace gateway. | JSONL trace file and original command output |
| `daemon start [--json]`, `daemon stop [--json]` | Native lifecycle control | Text / JSON |
| `daemon -h` / `--help`, `daemon` | Native lifecycle usage | Text |
| `daemon status [--json]` | Native lifecycle control | Text / JSON |
| `init [--agent LIST]` | Bundled JVM CLI | Text and project-local skill file |

## Command and option parity

All device commands accept `-p` / `--platform android|ios` and `-h` / `--help`.
Android- or iOS-only invocations on the other platform retain exit code 5.
The parser still enforces platform-specific option rules, including iOS-only
`--bundle-id`, and validates before native backend access. Flow's preflight,
stdin demand, recording and artifact paths use the existing Kotlin flow engine.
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

## Compatibility and recovery

The native executable is paired with the JAR's generated build fingerprint. It
checks the installed JAR before connecting, then checks the live daemon's
protocol and build before execution. Status and stop accept another daemon build
when the protocol is compatible. An incomplete install reports a mismatch before
dispatch. Reinstall the paired assets, stop the old daemon explicitly, and retry
the operation only after establishing its outcome.

The client preserves the caller cwd, environment, terminal dimensions, stdout
interactivity, SLF4J and ADB routing properties. For device calls through the daemon, put JVM options directly in their
environment variables. Option files, agents, and syntax whose interpretation
differs between the native client and Java require explicit `--standalone`. It reads stdin on demand, bounds
framing and socket I/O, and sends cancellation on interruption after dispatch.
Disconnect or cancellation may leave a native action's outcome uncertain.

## Verification

`client/smoke.py` compares help and validation for the registered commands on
both platforms against the JVM client, exercises demand-driven flow input and
concurrent starts, and uses one isolated owned daemon. Device-side acceptance
requires real Android and iOS targets and the operations listed in issue #90.

An interruption requests cancellation. If blocked terminal output prevents
normal cancellation, the client exits and closes its socket after a two-second
grace period. Disconnect does not confirm that an in-flight native action stopped.
