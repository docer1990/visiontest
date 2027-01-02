# Issue 101 implementation

**Branch:** feat/101-rust-baseline from origin/main
Git workflow: publish the feature branch and open a PR against main. Leave merging for separate approval.

Artifact storage: versioned
Artifact activity: 2027-01-02-rust-baseline-a043bd61
Artifact spec: docs/agentico/specs/2027-01-02-rust-baseline-design.md
Artifact plan: docs/agentico/plans/2027-01-02-rust-baseline.md
Artifact decisions: docs/decisions/
Artifact record: <git-common-dir>/agentico/artifacts/2027-01-02-rust-baseline-a043bd61/activity.md

## Independent tasks

1. Pin opt-in IPC, queue and worker metrics in client/tests/tracing.rs, then
   instrument client/src and update the performance tracing contract.
   Run cargo test --manifest-path client/Cargo.toml --test tracing.
2. Test and implement sampling in benchmarks/daemon_resources.py with
   before/load/idle phases and missing counters. Run python3 -m unittest
   benchmarks.tests.test_daemon_resources.
3. Extend benchmarks/daemon.py and tests with compact, MCP, trace correlation,
   load and outcome reporting. Run python3 -m unittest discover -s benchmarks/tests.

## Integration checkpoint

Collect both platforms using docs/benchmarks/daemon.md. Check raw outcomes,
resource series and trace attribution. Run the Rust host gate in AGENTS.md
and git diff --check. Preserve any gaps with the measurements.
