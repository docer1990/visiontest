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
- [ ] Compare CLI text, JSON, stderr, exit statuses, and screenshot files against Kotlin using real Android and iOS targets. Run the existing native CLI checks listed in `AGENTS.md` in addition to the Rust host checks.

## Flow disconnect gate

**Review** — checkpoint.

- [x] Add a standalone flow that validates all steps before dispatch and performs a mutation against a controlled backend. Record that the backend received the request, then close the connection before responding. Assert that the flow reports uncertain outcome, stops at that step, and records exactly one dispatch.

The remaining CLI and MCP port, artifacts and tracing, and release cutover follow these gates. The acceptance criteria are recorded in [the design](../specs/2026-12-10-rust-host-runtime-design.md).
