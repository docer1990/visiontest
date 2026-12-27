# Rust host runtime implementation plan

**Goal** — Prove host runtime parity for the first Rust operations and the flow disconnect gate before expanding the port.

**Branch** — `feat/rust-host-runtime` off `main`.

**Git workflow** — Local commits on the feature branch. Open a PR on request.

**Decisions** — TD-003, TD-005, TD-016, TD-020, TD-021.

Artifact storage: versioned
Artifact activity: 2026-12-10-rust-host-runtime-72be49a1
Artifact spec: docs/agentico/specs/2026-12-10-rust-host-runtime-design.md
Artifact plan: docs/agentico/plans/2026-12-10-rust-host-runtime.md
Artifact decisions: docs/decisions/
Artifact record: <git-common-dir>/agentico/artifacts/2026-12-10-rust-host-runtime-72be49a1/activity.md

## Read operations

**Review** — checkpoint.

- [x] Port device request and response handling under `client/src/`. Assert both platforms issue `device.getInfo` and `ui.screenshot` through the native server protocol. Assert JSON-RPC errors and malformed responses remain distinguishable and invalid screenshot payloads leave an existing destination intact.
- [x] Port target admission to `client/src/target_admission.rs`. Check zero targets, a single target, ambiguous targets, caller ADB routing, and forward ownership against the Kotlin daemon.
- [x] Port loopback HTTP to `client/src/host_http.rs`. Test `GET /health` and `POST /jsonrpc`, HTTP error status, a stalled response, and cancellation. Disable automatic retries and redirects. A controlled disconnect fixture must observe one POST.
- [x] Wire inventory subprocesses with scoped cwd and environment, bounded output, cancellation, and deadlines.
- [ ] Port platform startup. The read-only smoke tests use native servers started independently or controlled HTTP fixtures.
- [x] Add a Rust daemon host selectable for development through `client/src/main.rs`. Route Rust development mode before the JAR check. Give the Rust host a distinct protocol build identity, and acquire the existing POSIX `lock` before touching registration or socket paths. Exercise startup, request handshakes, validation before backend access, concurrent admission, deadlines, cancellation, and lifecycle shutdown with an isolated runtime directory.
- [x] Wire MCP stdio to the shared operations. Compare initialization, tool schemas, operation responses, and protocol errors against the Kotlin implementation. Verify protocol output with a Java-free environment.
- [x] Run the Rust CLI reads on the Android API 37 arm64 emulator and the iPhone 17 iOS 27.2 simulator. Structured device info matched Kotlin on both targets and both Rust screenshots had a valid PNG signature. The iOS Kotlin comparison used standalone mode with IPv4 enabled.
- [x] Run MCP stdio device info and screenshot against both native targets with an empty PATH. Match device info to the Rust CLI and inspect the saved PNG signature.
- [ ] Extend the real-target comparison to raw output and error mapping. The loopback smoke covers validation before daemon startup and a flow disconnect with Java unavailable.
- [x] Verify Kotlin and Rust daemon controls across build identities. Observe the original Kotlin PID after Rust rejects an execution attempt, then stop it explicitly and verify that the Kotlin client can control the newly started Rust daemon.
- [x] Port standalone reads and offline `init`. Verify agent selection before writes, generated skill contents, and matching Kotlin output across the tested cases.

## Flow disconnect gate

**Review** — checkpoint.

- [x] Add a standalone flow that validates all steps before dispatch and performs a mutation against a controlled backend. Record that the backend received the request, then close the connection before responding. Assert that the flow reports uncertain outcome, stops at that step, and records exactly one dispatch.

The remaining CLI and MCP port, artifacts and tracing, and release cutover follow these gates. The acceptance criteria are recorded in [the design](../specs/2026-12-10-rust-host-runtime-design.md).

## Step 1 of the remaining work for #92

**Branch:** `feat/rust-element-inspection` off `main`. Local commits only.
**Decisions:** TD-003, TD-006, TD-011, TD-017. Keep the existing artifact context.

The Rust library owns validation, RPC construction, projection and polling.
CLI and MCP adapt arguments to the same operation. The Python fixture exercises
both mobile protocols without Java. Follow the element inspection section of
the linked design, element-waits.md and the compact inspection contract.

### 1. Shared element operations and CLI

**Review:** checkpoint

- [x] In `client/src/inspection.rs`, `compact.rs`, `lib.rs`, `host_cli.rs`,
  `host_operations.rs` and `main.rs`, implement the three CLI commands, local
  help and a reusable inspection constructor for MCP. Validate the complete
  native result for JSON, preserve raw output and distinguish returned errors.
  Test selector and scope validation, compact duplicates before filtering,
  invalid elements, deadlines, cancellation, and both wait conditions in
  Rust unit tests and `client/tests/host_cli.rs`. Keep flow preflight unchanged.
  Run `cargo test -q --locked --manifest-path client/Cargo.toml --lib --test host_cli`
  and expect zero failures.

### 2. MCP adapters

**Review:** checkpoint

- [x] In `client/src/host_mcp.rs`, add the eight Android/iOS tools, matching
  Kotlin descriptions, schemas, timeouts and results. Test inventory, bad
  inputs before queueing, raw appearance and descriptive disappearance.
  Run `cargo test -q --locked --manifest-path client/Cargo.toml host_mcp`
  and expect zero failures.

### 3. Java-free integration and parity tracking

**Review:** checkpoint

- [x] Extend `client/rust-host-smoke.py` for both platforms, daemon, standalone
  and MCP. Exercise filters, polling transitions, protocol errors, timeout,
  cancellation and invalid input without dispatch. Update CONTRIBUTING.md
  and the Rust host design parity table. Run `cargo build --locked --manifest-path client/Cargo.toml`
  then `python3 client/rust-host-smoke.py client/target/debug/visiontest`.
  Expect exit 0. Run the repository native CLI checks before final review.

## Step 2 of the remaining work for #92

**Branch:** `feat/rust-element-actions` off `main` after #95.
Local commits only. Same artifact context. TD-003, TD-008, TD-010, TD-012, TD-016.

The action library owns targeting and request construction. CLI and MCP
adapt their inputs to those operations. Follow the design's element actions
section and linked contracts. Use Rust TDD for each change.

### 1. Shared actions, CLI and flows

**Review:** checkpoint

- [x] Extend client/src/actions.rs, host_cli.rs, main.rs and the shared
  operation, dispatch and flow paths. Factor target validation into a focused
  Rust module and reuse selector handling. Add tap_on_element, input_text,
  long_press, double_tap and swipe_on_element with Kotlin help, platform
  validation, native request shapes, timeouts, text and JSON results. Keep
  one dispatch and preserve uncertainty handling. Test parsing, rendering,
  native deadlines, flow preflight and returned failures in client/tests/host_cli.rs
  and affected modules. Verify zero failures with
  `cargo test -q --locked --manifest-path client/Cargo.toml --lib --test host_cli`
  and `cargo test -q --locked --manifest-path client/Cargo.toml host_flow`.

### 2. MCP element actions

**Review:** checkpoint

- [x] Add ten Android and iOS tools in client/src/host_mcp.rs and a focused
  registration module as needed. Match Kotlin schemas, descriptions, tool
  budgets and output. Reuse shared validation and uncertainty fencing.
  Test inventory, arguments before queueing, timeouts and returned failures.
  Run `cargo test -q --locked --manifest-path client/Cargo.toml host_mcp`
  and expect zero failures.

### 3. Wire coverage and docs

**Review:** checkpoint

- [x] Exercise both platforms and all five actions in client/rust-host-smoke.py
  across both CLI modes, MCP and flows. Check single dispatch, invalid
  arguments, cancellation and controlled disconnect without replay. Update
  CONTRIBUTING.md and the design parity table. Verify
  `cargo build --locked --manifest-path client/Cargo.toml` and
  `python3 client/rust-host-smoke.py client/target/debug/visiontest` exit 0.

## Step 4 of the remaining work for #92

**Branch:** `feat/rust-flow-artifacts-tracing` off `main` after #97.
Local commits only. Keep the existing artifact context and TDD workflow.

### Rust flow and trace parity

**Review:** checkpoint

- [x] Extend client/src/host_flow.rs and host_dispatch.rs with shared wait,
  screenshot, observation and failure handling. Verify preflight, deadlines,
  artifact paths and failure priority using cargo test host_flow.
- [x] Add client/src/recording.rs with owned Android and simulator sessions,
  bounded readiness and cleanup, transfer and video validation. Exercise
  platform adapters with cargo test recording and controlled process fixtures.
- [x] Restore local tracing through main.rs, daemon, MCP and transport with
  client/src/trace.rs. Check JSONL, isolation, redaction and disabled behavior
  with cargo test trace and process tests.
- [x] Integrate recording and trace with flows and expand client/rust-host-smoke.py.
  Verify both modes with no Java, run Rust checks and isolated daemon smoke,
  then update CONTRIBUTING.md and the design parity table.
