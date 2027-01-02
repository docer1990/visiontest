# VisionTest Repository Guide

This file guides coding agents that modify the VisionTest repository. Product
usage belongs in `README.md`; the skill installed into other projects by
`visiontest init` is sourced from
`client/resources/agent-instructions.md`.

## Before changing code

- Read the relevant behavioral contract under `docs/agentico/specs/`.
- Preserve public behavior unless the task explicitly changes it, and update the
  contract and user documentation when it does.

## Architecture

The Rust host and both native servers share this repository.

- `client/`: installed Rust CLI, Unix socket client and daemon, MCP stdio, and shared operations
- `automation-server/`: Android UIAutomator instrumentation server
- `ios-automation-server/`: iOS XCUITest automation server

Both native servers expose health and JSON-RPC endpoints. MCP tools and CLI
commands must share operations. Keep transport in the platform clients and
validation and user-facing operation results in the shared operation layer.

In `client/src/host_mcp/`, keep tool definitions in `catalog.rs` and argument
validation in `calls.rs`. In `client/src/host_flow/`, validate every step in
`preflight.rs` before admission. Keep execution and reporting separate.

## Public contracts

- Device CLI commands require `--platform android` or `--platform ios`;
  `init`, daemon lifecycle commands, root `--help`, and root `--version` do not.
- Android-only commands must reject iOS with exit code 5.
- Validate CLI arguments before creating device components or contacting a
  backend.
- Preserve the documented exit codes and the distinction between thrown
  failures and normally returned operation failures.
- Structured CLI output must contain one JSON object without JSON-RPC framing.
- Update `client/fixtures/host-contract.json` and discovery tests when the CLI
  inventory or MCP tools change.
- Changes to native iOS JSON-RPC methods require Swift tests, Rust wire tests,
  process tests against older responses and installed-bundle compatibility guidance.
  See the [replacement checks](docs/host-test-coverage.md).
- Keep `client/resources/agent-instructions.md` self-contained because it
  is copied into unrelated repositories. Do not add repository-relative links.

## Verification

Before every merge, run the Trail of Bits `differential-review:differential-review`
skill on the full diff against the target branch. This applies to every branch,
including merges without a pull request. Repeat the review if the diff changes
before merge. Record the reviewed commits, findings by severity with file and
line references, checks run and coverage limits. State explicitly when there
are no findings. This security review is separate from the Rust review below.

Keep short Rust unit tests inline. When fixtures or scenarios make the
implementation hard to navigate, move the private test module to
`<module>/tests.rs` and declare it with `#[cfg(test)] mod tests;` in the
parent. Keep integration tests in `client/tests/`. Preserve private visibility
when moving tests.

Whenever you add, modify, rename or delete a Rust file (`*.rs`) anywhere in
the repository, you must use `beautiful-rust:rust-review` to review the Rust
diff before committing or reporting completion. This includes tests and build
scripts. Repeat the review if the Rust diff changes afterward.

Before opening or updating a pull request that includes Rust changes, use
`beautiful-rust:rust-review` on the full Rust diff against the target branch.
Summarize findings by priority, cite the affected files and lines, and report
the checks you ran. If there are no findings, say so explicitly.

For Rust host changes, build the executable and run these checks from the
repository root. Use stable Rust except for the minimum compiler build.
Keep the minimum version and lint policy in `client/Cargo.toml`. Run the wire
fixtures separately from Cargo tests with ports 9008 and 9009 free.

```bash
client/build-client.sh build/visiontest
cargo +1.91.0 build --locked --manifest-path client/Cargo.toml
cargo fmt --manifest-path client/Cargo.toml --check
cargo clippy --locked --manifest-path client/Cargo.toml --all-targets --all-features -- -D warnings
cargo test --locked --manifest-path client/Cargo.toml
RUSTDOCFLAGS="-D warnings" cargo doc --locked --manifest-path client/Cargo.toml --no-deps
python3 client/smoke.py build/visiontest
python3 client/rust-host-smoke.py build/visiontest
```

For a manual check against a configured target, run
`build/visiontest get_device_info -p android --json` or use `-p ios`
for iOS. Both smoke tests use isolated daemons and require no mobile device.

Use the narrowest relevant test while iterating, then run the full gate before
opening a pull request. Only Android builds and the isolated
[legacy daemon upgrade test](docs/legacy-daemon.md) require JDK 17+.

```bash
client/test-legacy-upgrade.sh build/visiontest
./gradlew build
```

For native iOS changes, also run:

```bash
xcodebuild test \
  -project ios-automation-server/IOSAutomationServer.xcodeproj \
  -scheme IOSAutomationServer \
  -destination 'platform=iOS Simulator,name=iPhone 17' \
  -only-testing:IOSAutomationServerTests
```

Do not lower coverage floors, regenerate detekt baselines, or refresh lint
baselines to make a change pass. Fix new findings and keep
`git diff --check` clean.

## Documentation ownership

- `README.md`: product value, installation, first use, and navigation
- `AGENTS.md`: repository instructions for coding agents
- `CLAUDE.md`: detailed Claude Code development context
- `CONTRIBUTING.md`: contributor setup, architecture, testing, and extension
- `client/resources/agent-instructions.md`: distributable VisionTest skill
- `docs/agentico/specs/`: externally observable behavior
- `docs/decisions/`: durable architectural choices
