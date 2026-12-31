# Host compatibility coverage

Issue #111 retires the 108 Kotlin test suites in
[the final reference tree](https://github.com/docer1990/visiontest/tree/07a5004592d1d56001be6a7b626f34c86cc7af4a/app/src/test).
The tables map each suite to the checks for its observable behavior. They group
cases by contract. Kotlin-specific internals are listed separately below.

Run the [host checks](../AGENTS.md#verification) from the repository root.
Paths below are relative to `client/`. Cargo runs the Rust module and
integration tests. [smoke.py](../client/smoke.py) exercises the installed
executable with a private runtime directory and no Java on the host's PATH.
[rust-host-smoke.py](../client/rust-host-smoke.py) runs real processes
against controlled Android and iOS HTTP servers, recording requests and
injecting timeouts, malformed responses and lost connections. Run it separately
with ports 9008 and 9009 free.

To run just the MCP or flow module tests from the repository root, use
`cargo test --locked --manifest-path client/Cargo.toml --bin visiontest host_mcp::`
or substitute `host_flow::` for the filter.

## Entry points and operations

| Removed suites | Replacement checks |
| --- | --- |
| MainDispatchTest, CliRoutingTest, VisionTestCliTest, CliCommandIntegrationTest, AppConfigTest | `src/main.rs`, `tests/standalone_output.rs`, `tests/argfiles.rs` and `smoke.py` check local routing, version, help, required platform, errors and the exact command list in [host-contract.json](../client/fixtures/host-contract.json). |
| McpStdioE2ETest, ToolDslTest | `smoke.py` checks the handshake and all tool names, descriptions and schemas against the same fixture in both stdio entry modes. Under `src/host_mcp/`, `catalog.rs` checks schemas, `calls/tests.rs` checks typed values and invalid requests, and `stdio/tests.rs` and `queue.rs` cover bounded framing, deadlines and cancellation. |
| InitCommandTest, InitCommandE2ETest | `src/host_init.rs` and `smoke.py` check offline file contents, paths, replacement and validation for Claude, Codex and OpenCode. |
| CliErrorHandlerTest, CliRequestExecutorTest, ParityCliTest, LoggingE2ETest | `tests/host_cli.rs`, `tests/standalone_output.rs` and both smoke scripts check validation before admission, stdout and stderr separation, mapped exit codes and returned failures in standalone and daemon modes. |
| ActionJsonOutputTest, ActionJsonE2ETest | `tests/host_cli.rs` exercises all 14 actions on both platforms, including unsupported pairs, step-level JSON rejection, raw output, unwrapped results, RPC errors and malformed replies. `rust-host-smoke.py` checks actual process output and dispatch counts. |
| InteractionCliTest, InteractionTargetSupportTest, ElementTapToolRegistrarTest, IOSInteractionToolRegistrarTest, IOSSwipeToolRegistrarTest | `tests/host_cli.rs`, `src/host_mcp/calls/tests.rs` and `check_element_actions` in the wire smoke test check target selection, app scope, gesture arguments and native RPCs. |
| InspectionOutputTest, AndroidWaitToolRegistrarTest, IOSWaitToolRegistrarTest, AutomationClientWaitTest, WaitOutputTest, WaitOutputE2ETest, WaitValidationCliTest | `tests/host_cli.rs`, `src/inspection.rs`, `src/host_operations.rs` and wire checks `check_inspection` and `check_wait_cancellation` cover response shapes, appearance and disappearance, polling, timeouts and cancellation. |
| CompactInspectionTest, CompactInspectionAdaptersTest, CompactInspectionFlowTest, CompactInspectionEvaluationTest | `tests/host_cli.rs`, `tests/compact_inspection.rs`, `src/host_operations/flow_read.rs` and `check_flow_reads` cover compact filters, counts, selectors, failed reads and all eight [reference projections](benchmarks/compact-inspection.md). |
| AndroidScreenshotToolTest, IOSScreenshotToolTest | `tests/read_operations.rs`, `tests/host_cli.rs` and `src/host_operations/flow_read.rs` check capture failures, missing methods, decoding, caller paths and file preservation. |

## Native clients and lifecycle

| Removed suites | Replacement checks |
| --- | --- |
| AutomationClientTest, IOSAutomationClientTest, RequestDeadlineTest | `tests/host_http.rs`, `tests/read_operations.rs` and the wire smoke test check health, exact RPC methods and parameters, typed responses, failed uploads, cancellation and deadlines. |
| DispatchEvidenceTest, JsonRpcMutationEvidenceTest | `src/actions.rs`, `src/host_operations.rs`, `src/host_flow/execution/tests.rs` and `tests/host_http.rs` distinguish confirmed failures from lost or mismatched replies. An accepted POST followed by disconnect must never send a second mutation. |
| AndroidDeviceSelectionTest, AndroidValidationTest, AndroidDeviceToolRegistrarTest, IOSDeviceToolRegistrarTest, IOSSimulatorParsingTest, IOSSimulatorTest, ToolFactoryHelpersTest | `tests/target_admission.rs`, `tests/host_cli.rs`, `src/management/devices.rs` and `check_management` cover inventory parsing, diagnostics, package validation, app metadata and launch. |
| AndroidAutomationToolRegistrarTest, AndroidStopToolRegistrarTest, ToolFactoryPathTest, ComponentHolderLifecycleTest | `src/management/android.rs`, `src/management/ios.rs` and `tests/management_mcp.rs` check discovery, installation order, forwarding, readiness, stop, process ownership and uncertain startup. |
| HostProcessContextTest, ProcessExecutorTest, CliRequestContextTest, CallerTerminalTest | `tests/host_process.rs`, `tests/argfiles.rs`, `tests/tracing.rs` and `smoke.py` exercise caller-specific directories, environment, tool resolution, redirected streams and process limits. |

## Daemon and cancellation

| Removed suites | Replacement checks |
| --- | --- |
| DaemonBuildIdentityTest, DaemonClientTest, DaemonE2ETest, DaemonLauncherTest, DaemonAdversarialE2ETest | `smoke.py` covers simultaneous starts, stale registration, PID reuse across requests, local commands and stop. `src/protocol.rs` and the [pinned upgrade fixture](legacy-daemon.md) check incompatible execution and explicit control across builds. |
| DaemonFramesTest, DaemonProtocolTest, DaemonSocketTest, DaemonRegistryTest | `src/protocol.rs`, `src/runtime.rs` and `smoke.py` exercise bounded reads, malformed frames, private paths, lock contention, publication and cleanup. |
| DaemonHostTest, DaemonHostQueueRaceTest, DaemonCancellationTest | `src/host_daemon.rs`, `src/host_dispatch.rs` and `check_cli_http_cancellation` check queued expiry, disconnect before dispatch, active cancellation, retained fences and stop. |
| DaemonComponentsTest, DaemonRetentionE2ETest, DaemonTargetGuardTest | `tests/target_admission.rs`, `src/management/ios.rs`, `src/management/android.rs`, `src/host_dispatch.rs` and `check_management` check request admission, retained process reuse, target changes, invalidation and cleanup. |

## Flows, recording and tracing

| Removed suites | Replacement checks |
| --- | --- |
| FlowBehaviorTest, FlowCommandTest, FlowCommandE2ETest, FlowInputTest, FlowPreparationTest, FlowPreparedExecutionTest | `src/host_flow/preflight.rs`, `src/host_flow/execution/tests.rs` and `rust-host-smoke.py` check repeated steps, files and stdin, tokenization, validation of every step before admission and execution order. |
| FlowExecutorTest, FlowObservationTest, FlowStrictJsonTest, FlowTextOutputTest, FlowWaitResponseTest | `src/host_flow/execution/tests.rs`, `src/host_flow/reporting.rs`, `src/host_operations/flow_read.rs`, `check_flow_reads`, `check_step_timeouts` and `check_cancelled_evidence` check first failure, text and structured reports, strict responses, lost replies, observations and evidence. |
| FlowRecordingBehaviorTest, FlowRecordingCommandTest, FlowRecordingE2ETest, FlowRecordingReportTest, FlowRecordingStartupTest | `src/host_flow/preflight.rs`, `src/host_flow/execution/tests.rs` and `check_recording` check preflight, startup deadlines, readiness, report fields and saved artifacts in both CLI modes. |
| FlowRecordingCancellationTest, FlowRecordingEvidenceTest, FlowRecordingFinalizationTest, FlowRecordingInterruptionTest | `src/host_flow/video.rs`, `src/recording/tests.rs` and `check_recording` preserve the primary failure, saved evidence and dispatch certainty during cleanup and interruptions. |
| AndroidRecordingCapabilitiesTest, AndroidRecordingProtocolTest, AndroidRecordingSessionTest, IosRecordingSessionTest | `src/recording/android.rs` and `src/recording/tests.rs` check time limits, owned recorder identity, simulator selection, completion, transfer and recovery. |
| RecordingContainerInspectorTest, RecordingProcessDeadlineTest, RecordingProcessRunnerTest | `src/recording/tests.rs` and `tests/host_process.rs` check structural readiness, corrupt sample tables and video descriptions, deadlines, cancellation and reaping. |
| JsonlTraceSinkTest, TraceActivationTest, TraceRecorderTest, RequestTraceTest, PerformanceTraceE2ETest | `src/trace.rs` and `tests/tracing.rs` check activation, per-caller paths, locking, output preservation, privacy, bounded queues, drain and completion. |
| HttpTraceTest, NativeTimingCodecTest, OperationTraceTest | `tests/host_http.rs`, `src/management/devices.rs`, `src/host_operations.rs`, `check_cli_trace` and `check_management_trace` check timing correlation, stage outcomes, polling and subprocess spans. |

## Retired implementation details

- CliConstructorCompatibilityTest and IOSAutomationClientPublicApiTest asserted JVM
  constructors and Kotlin overloads. The supported interfaces are the CLI, MCP
  and native wire methods. Their replacements are the discovery and RPC tests above.
- ErrorHandlerCoroutineTest, ErrorHandlerTest and RequestLoggerTest exercised Kotlin
  exceptions, coroutine retry delays and SLF4J destinations. Rust checks public
  error mapping, diagnostics and no replay in the CLI and transport tests above.
- JVM cache settings, terminal probes, classpath startup, heap retention, shutdown
  hooks and coroutine scheduling have no direct Rust equivalent. Tests cover
  observable resource lifetimes and request isolation. The former JVM line
  coverage metric does not measure Rust coverage.
- The eight Kotlin fixture and scenario helpers and three feature files supported
  the compact inspection, flow and recording suites above. Cargo and process
  fixtures now exercise those scenarios directly.

## Follow-up compatibility checks

For #100 and #102, extend the Rust HTTP and process fixtures with request and
connection counts when changing reuse or preflight. For #105 and #109, exercise
new identity fields, missing fields and older server replies in Rust wire and
process tests alongside Android and Swift tests. Document installed-bundle
compatibility and update discovery fixtures for public changes. The legacy
daemon fixture checks upgrade control only.
