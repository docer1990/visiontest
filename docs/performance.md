# Local host performance tracing

VisionTest can append host timing records to a local UTF-8 JSONL file. Tracing is
opt in and intended for measurement. It preserves command results, exit codes,
normally returned operation failures, and MCP JSON-RPC output. It adds no probes,
or retries. Traced RPCs request optional native timing metadata; older servers
continue to work and produce a `native.timing` record with `status: missing`.
No trace records enter stdout.

## Record a CLI command

Place the root option before the command, help, or version flag:

```bash
visiontest --trace-performance ./traces/android.jsonl get_device_info -p android --json
visiontest --trace-performance ./traces/ios.jsonl get_device_info -p ios --json
visiontest --trace-performance ./traces/help.jsonl --help
```

A missing or blank explicit path exits 2 before device components are created.
Relative paths resolve against the process working directory and normalize.
CLI mode ignores `VISIONTEST_TRACE_PERFORMANCE`. Command arguments containing
literal `--trace-performance` text remain command data.

## Record MCP tool calls

Set the environment variable on the server process, for example:

```bash
VISIONTEST_TRACE_PERFORMANCE=./traces/mcp.jsonl \
  visiontest serve
```

For a managed MCP server, configure the same variable in its server environment.
The server reads it once at startup; missing or blank values disable tracing.
Starting VisionTest without arguments or with `serve` selects MCP mode. Arguments
after `serve` are ignored, so use the environment rather than a CLI trace option
for that mode. Stop the server normally to allow the session to drain.

One process owns each trace file with an exclusive, nonblocking lock. Use different
paths for concurrent CLI processes or MCP servers. The sink creates missing parent
directories, appends to a regular file, and rejects a target symlink, directory,
or special file. It preserves existing bytes and permissions; it does not chmod
an existing file. Reusing a path appends another session rather than replacing it.
An existing final line without a newline receives one before new records.

A file failure, queue overflow, or incomplete shutdown can add the fixed stderr
diagnostic `VisionTest performance trace is unavailable or incomplete.`. It
contains no path or exception prose and does not change the operation result.

## Read the records

A `type: session` header carries `schemaVersion: 1`, `sessionId`,
`visionTestVersion`, `mode`, and monotonic `originNs`. Completed spans have no
`type` field. They carry `sessionId`, `invocationId`, `invocationSequence`,
`spanId`, nullable `parentSpanId`, `process: host`, nullable `platform`,
`operation`, `stage`, `startOffsetNs`, `durationNs`, `outcome`, and
`operationOutcome`. Optional `errorCategory` and `metrics` fields contain only
fixed categories and numeric measurements. Match records by IDs, not line order;
children can finish before parents and concurrent invocations can interleave.

For example, this command prints span timings in milliseconds using `jq`:

```bash
jq -r 'select(.stage != null) | [.invocationSequence, .operation, .stage, (.durationNs / 1000000), .outcome, .operationOutcome] | @tsv' ./traces/android.jsonl
```

`outcome` describes control flow (`returned`, `thrown`, `timeout`, `cancelled`).
`operationOutcome` separately describes an authoritative result (`success`,
`failure`, `unknown`). A returned span can report failure. Opaque results can
remain unknown. A normal return, absent element, English result text, or successful
child span does not establish the enclosing operation's success.

When a wait or HTTP request stops a Rust CLI command, look for
`timeout` or `cancelled` on both `operation` and `invocation`. A timeout after
dispatch can still leave the action outcome unknown. Check the CLI diagnostic
before deciding whether to retry.

Timings use the host monotonic clock. Divide nanoseconds by 1,000,000 for
milliseconds. Durations are inclusive and may overlap; adding parent and child
durations double counts work. Self time requires subtracting the union of child
intervals in the same clock domain. Never subtract host and device timestamps.
The session origin begins at the host entry point. Use external timing to
include process startup.

## What each stage measures

| Stage | Boundary |
| --- | --- |
| `invocation` | One CLI dispatch or MCP timed tool handler; MCP formatting and framing remain outside it |
| `cli.prepare` | Entry through parser construction, parsing, and validation, ending at first lazy component access, validated `init` dispatch, or help/version/failure gateway |
| `component.init` | CLI lazy component graph construction, after preparation |
| `operation` | Shared registrar operation used by CLI and MCP |
| `health` | Existing health check; no extra check is introduced |
| `request.prepare` | JSON serialization and UTF-8 request encoding |
| `http.exchange` | Connection setup, body writes, HTTP status handling, and body reads |
| `response.process` | UTF-8 decoding and best-effort classification, or strict polling response parsing |
| `poll` | Appearance/disappearance polling, including all attempted finds |
| `poll.wait` | Each explicit delay between polling attempts |
| `screenshot.parse` | Existing capture-envelope parsing and validation |
| `screenshot.decode` | Base64 decoding |
| `screenshot.write` | Directory and temporary-file creation, writes, replacement, and cleanup |
| `device.discovery` | Existing Android discovery/cache access or iOS list query and parsing |
| `adb` | Android server startup, ADAM list/shell calls, or validated host ADB subprocess execution |
| `simctl` | Existing iOS process creation, wait, and stream drain through ProcessExecutor |
| `process.launch` | Detached instrumentation or xcodebuild process creation |

`cli.prepare` can begin before its correlated invocation span. It includes elapsed
parsing and validation time, not parser CPU time or device execution. An early
parser failure before trace configuration is available may leave no trace. MCP
startup creates components before invocations and has no individual component
spans; its session origin covers startup. A stage absent from one invocation can
mean that boundary was never reached, rather than zero time.

For commands forwarded to the Rust daemon, `cli.prepare` combines
two measured intervals.
The client measures from entry through validation, executable hashing, daemon
startup and connection. The daemon measures from request handling through
preparation. The `invocation` span's `startOffsetNs` gives the client portion
in nanoseconds. The handoff between those intervals, including socket transit,
is unmeasured. Use an external timer for end-to-end latency.

For Rust `daemon start`, `status` and `stop`, preparation ends after
argument validation. The invocation covers control requests and replies.
For `init`, preparation includes validating the selected agents and ends
before writing their files.

`requestBytes` and `responseBytes` count actual UTF-8 HTTP body bytes, including a
received error body; they are not wire traffic, model tokens, or agent image usage.
The Rust host counts request body bytes accepted by the socket and response
body bytes delivered by the HTTP client, including partial transfers. A local
write does not establish that the device processed the request.
`decodedBytes` counts decoded screenshot bytes. `pollCount` includes failed find
attempts. `waitNs` accumulates actual explicit polling delays, including interrupted
delays, and excludes requests and parsing. Unmeasured metrics remain absent.
Best-effort HTTP response classification parses only bodies with at most 64 nested
object/array levels. Deeper bodies report `operationOutcome: unknown` and still
return unchanged; braces and brackets in strings do not count toward the limit.
Backend errors and malformed polling results retain their failures and never
become element absence. Screenshot failures retain existing atomic replacement
and cleanup behavior. Android discovery cache hits add no ADB query. Detached
launch timings exclude server lifetime, later delays, and health polling.

## Check completeness before comparing runs

An orderly session ends with `type: session.end`, `sessionId`, `written`,
`dropped`, `invocationsStarted`, `invocationsCompleted`, and `complete`.
`written` counts accepted, persisted nonterminal records, including the header;
the footer is excluded. The default queue holds 4096 records. Offering never waits
for capacity; overflow drops records and reports the fixed diagnostic at most
once per sink. The footer reserves a path outside the queue.

Shutdown seals tracing admission and freezes invocation counts before draining.
It waits at most 1,000 ms. An invocation still active at that cutoff makes the
session incomplete even if it later finishes. Operations starting afterward still
run normally without new traced invocations. Completeness requires a terminal
record, zero drops, matching invocation counts at the cutoff, and successful drain,
flush, and close. A footer alone cannot prove resource cleanup succeeded.

Force kills, writer errors, or drain expiry can leave missing records or no footer.
Treat such sessions as incomplete and never fabricate missing span completions.
An injected writer that ignores interruption may finish an already admitted write
after shutdown returns; its frozen result stays incomplete and cleanup can remain
pending. Production FileChannel interruption closes the channel. This bounded
shutdown limits waiting; it does not guarantee a complete trace under every failure.

## Measurement limits

This delivery measures host work and imports optional native timing headers from
the current Android and iOS servers. Older installed APKs or bundles continue to
serve existing commands and produce `native.timing` records with `status: missing`;
the command is never replayed to recover absent metadata. Rebuild/install the
Android APK pair or update/rebuild the iOS bundle to collect native spans. Command
benchmarks now have a Python runner with paired tracing trials and finalized
host/native attribution. Real command baseline collection and agent usage
adapters remain incomplete #57 deliveries. Accepted native spans appear in separate
`native.timing` records using request-relative device offsets; never subtract these
from host timestamps. Missing or rejected native data means unavailable, not zero
native work or a measured one-way network latency. Existing additional CLI health
checks are preserved for future #63 measurements.

Native coverage follows platform boundaries. Android records request decoding,
operation and response encoding, explicit wrapped UI-idle waits, supported polling,
and screenshot capture/PNG/base64 work. It cannot separate request queue delay or
all synchronization performed inside UIAutomator. iOS records request decoding,
operation and response encoding, main-thread queue delay, exposed polling waits,
and screenshot capture/PNG/base64 work. It cannot expose all XCTest scheduling or
SDK synchronization, and it freezes the snapshot at the existing HTTP completion
boundary. iOS polls include the first readiness check and finish at the actual
polling boundary, before later actions and response encoding. Their `waitNs` adds
elapsed explicit delays; these disjoint delays do not create a contiguous
`poll_wait` interval, so that stage stays missing. iOS focus polling includes the
tap needed to acquire focus and ends before typing. On iOS, freezing during polling
omits the unfinished poll and its partial metrics, even if the operation later
finishes. Android polling wrappers can include the eventual interaction.
In either platform, `missingStages` means unmeasured, omitted, or
unfinished work; it does not mean zero duration. These records remain bounded to
32 spans and an 8,192-character response header.

Use controlled fixtures and separate trace files for repeated measurements. Record
the VisionTest version, platform, server bundle, fixture state, and tracing setting
outside the trace. Compare complete runs with the same conditions and retain
failed or ambiguous outcomes. No speedup or tracing-overhead baseline is claimed
by this implementation. Trace events exclude arguments, serials, app IDs, paths,
UI text, image data, response bodies, and exception prose.

See the [behavioral contract](agentico/specs/performance-tracing.md) for exact
schema and lifecycle requirements and the [contributor guide](../CONTRIBUTING.md)
for verification practices.


## Reproduce command measurements

Use the isolated synthetic fixtures and platform manifest copies described in
[the HTTP baseline collection guide](benchmarks/http-baseline.md). That guide
contains exact smoke and paired CLI/MCP commands, metadata requirements, expected
artifacts, and the current pending collection status. The runner uses only Python's
standard library. Its reports preserve failed attempts, separate warmups and
host lifecycles, and leave unavailable timing boundaries as gaps. They do not
claim speedups or agent usage from command timings.

Each tracing pair resets the same fixture revision before both attempts and
alternates off/on order. The default CLI manifest uses `build/visiontest --standalone`.
External timing includes process startup and trace drain. CLI operation-only overhead is unavailable with tracing disabled;
MCP tools/call overhead excludes verification and initialization. Per-sample
process overhead is unavailable in persistent warm MCP. Full details are in the
[benchmark behavioral contract](agentico/specs/performance-benchmarks.md).

## Run the manual CI matrix

The dedicated [Command Benchmarks workflow](../.github/workflows/command-benchmarks.yaml)
supports manual dispatch only. Once the workflow exists on the default branch,
use **Actions → Command Benchmarks → Run workflow** or run:

```bash
gh workflow run command-benchmarks.yaml -f ref=main
gh workflow run command-benchmarks.yaml -f ref=refs/pull/123/head
```

The optional source ref accepts a branch, SHA or PR head ref; blank uses the
dispatched workflow ref. A resolver pins it once for all eight Android/iOS,
CLI/MCP and warm/host-cold jobs. Each hosted machine builds current artifacts,
starts one native server and runs fixture smoke before five warmup and thirty
measured tracing pairs for every case. Native-cold is excluded. Startup and
uncertain operations are never replayed. Failed jobs retain partial evidence and
do not cancel their siblings. Measurement failures still fail the workflow even
when its final evidence report succeeds.

Job summaries link to artifacts containing manifests, actual environment and
artifact identity, logs, raw samples, summaries, traces and per-attempt PNGs.
The final report lists every expected configuration and marks missing/failed
evidence honestly. It downloads the current run attempt only; rerun the entire
workflow for a complete fresh matrix. Moving `ubuntu-latest` and `macos-26`
labels do not identify fixed hardware. Actual image/runtime versions are recorded
where available. CI measurements remain separate from the archived Mac baseline
and from other source/environment populations. Manual dispatch does not establish
a main-versus-PR speedup or an agent token/image/cost evaluation.

Eight measurement jobs each have a 120-minute limit and may run concurrently.
Budget for fixture setup, smoke and build time as well as 4,480 requested attempts;
these can consume up to 960 runner minutes plus resolver/report work. Hosted
runner billing depends on the account and runner type. See the
[benchmark guide](../benchmarks/README.md#manual-github-actions-collection) for
the exact matrix, evidence layout, lifecycle wrapper and download commands.
