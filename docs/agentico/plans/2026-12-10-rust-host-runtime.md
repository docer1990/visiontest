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

- [ ] Port device request and response handling under `client/src/`. Assert both platforms issue `device.getInfo` and `ui.screenshot` through the native server protocol. Assert JSON-RPC errors and malformed responses remain distinguishable and invalid screenshot payloads leave an existing destination intact.
- [ ] Port Android and iOS lifecycle and target resolution required by the read operations. Use controlled host tooling and loopback fixtures to check zero targets, a single target, and ambiguous targets against the current contracts.
- [ ] Add a Rust daemon host selectable for development through `client/src/main.rs`. Exercise startup, request handshakes, validation before backend access, concurrent admission, deadlines, cancellation, and lifecycle shutdown with an isolated runtime directory.
- [ ] Wire MCP stdio to the shared operations. Compare initialization, tool schemas, operation responses, and protocol errors against the Kotlin implementation. Verify protocol output with a Java-free environment.
- [ ] Compare CLI text, JSON, stderr, exit statuses, and screenshot files against Kotlin using real Android and iOS targets. Run the existing native CLI checks listed in `AGENTS.md` in addition to the Rust host checks.

## Flow disconnect gate

**Review** — checkpoint.

- [ ] Add a flow that validates all steps before dispatch and performs a mutation against a controlled backend. Record that the backend received the request, then close the connection before responding. Assert that the flow reports uncertain outcome, stops at that step, and records exactly one dispatch.

The remaining CLI and MCP port, artifacts and tracing, and release cutover follow these gates. The acceptance criteria are recorded in [the design](../specs/2026-12-10-rust-host-runtime-design.md).
