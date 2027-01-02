# Operation failure refactoring

**Branch:** refactor/113-operation-failures off origin/main
Git workflow: refactor/113-operation-failures off origin/main, local commits, no push or PR.
Artifact storage: versioned
Artifact activity: 2027-01-01-operation-failures-b98c37ad
Artifact spec: docs/agentico/specs/2027-01-01-operation-failures-design.md
Artifact plan: docs/agentico/plans/2027-01-01-operation-failures.md
Artifact decisions: docs/decisions/
Artifact record: <git-common-dir>/agentico/artifacts/2027-01-01-operation-failures-b98c37ad/activity.md

Follow the linked specification and the verification commands in AGENTS.md.

1. Characterize a confirmed action followed by a lost reply and failed recorder
   cleanup in client/rust-host-smoke.py. Check exact dispatch counts and closed
   stdout with `python3 client/rust-host-smoke.py build/visiontest`.
2. Introduce exclusive failure states in client/src/host_operations.rs. Test
   cancellation and deadline on each side of dispatch. Migrate management,
   host_dispatch and host_mcp to shared diagnostics and fencing decisions.
   Run `cargo test --locked --manifest-path client/Cargo.toml`.
3. Carry the state through client/src/host_flow and keep accumulated replies
   separate through host_daemon completion. Check late replies, cleanup and
   skipped steps. Repeat Cargo tests and both isolated wire suites.
4. Review the full Rust diff and run all Rust, legacy upgrade and Gradle gates
   in AGENTS.md. Expect unchanged public contracts and passing checks.
