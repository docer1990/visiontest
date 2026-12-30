# VisionTest Repository Guide

This file guides coding agents that modify the VisionTest repository. Product
usage belongs in `README.md`; the skill installed into other projects by
`visiontest init` is sourced from
`app/src/main/resources/agent-instructions.md`.

## Before changing code

- Read `kotlin-mcp-server.instruction.md` before modifying Kotlin MCP or CLI
  code under `app/src/`.
- Read the relevant behavioral contract under `docs/agentico/specs/`.
- Preserve public behavior unless the task explicitly changes it, and update the
  contract and user documentation when it does.

## Architecture

The installed host and native servers share this repository with a reference implementation.

- `client/`: installed Rust CLI, Unix socket client and daemon, MCP stdio, and shared operations
- `app/`: Kotlin/JVM reference implementation, compatibility tests, and embedded skill source
- `automation-server/`: Android UIAutomator instrumentation server
- `ios-automation-server/`: iOS XCUITest automation server

Both native servers expose health and JSON-RPC endpoints. MCP tools and CLI
commands must share operations. Keep transport in the platform clients and
validation and user-facing operation results in the shared operation layer.

## Public contracts

- Device CLI commands require `--platform android` or `--platform ios`;
  `init`, daemon lifecycle commands, root `--help`, and root `--version` do not.
- Android-only commands must reject iOS with exit code 5.
- Validate CLI arguments before creating device components or contacting a
  backend.
- Preserve the documented exit codes and the distinction between thrown
  failures and normally returned operation failures.
- Structured CLI output must contain one JSON object without JSON-RPC framing.
- Update `McpStdioE2ETest.EXPECTED_TOOLS` whenever the MCP tool set changes.
- Changes to native iOS JSON-RPC methods require matching Swift tests, Kotlin
  client tests, Rust wire tests, and compatibility guidance for installed bundles.
- Keep `app/src/main/resources/agent-instructions.md` self-contained because it
  is copied into unrelated repositories. Do not add repository-relative links.

## Verification

Whenever you add, modify, rename or delete a Rust file (`*.rs`) anywhere in
the repository, you must use `beautiful-rust:rust-review` to review the Rust
diff before committing or reporting completion. This includes tests and build
scripts. Repeat the review if the Rust diff changes afterward.

Before opening or updating a pull request that includes Rust changes, use
`beautiful-rust:rust-review` on the full Rust diff against the target branch.
Summarize findings by priority, cite the affected files and lines, and report
the checks you ran. If there are no findings, say so explicitly.

For Rust host changes, build the executable and run these checks from the
repository root. Run the wire fixtures separately from Cargo tests with ports
9008 and 9009 free.

```bash
client/build-client.sh app/build/libs/visiontest
cargo fmt --manifest-path client/Cargo.toml --check
cargo clippy --locked --manifest-path client/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path client/Cargo.toml
python3 client/smoke.py app/build/libs/visiontest
python3 client/rust-host-smoke.py app/build/libs/visiontest
```

For a manual check against a configured target, run
`app/build/libs/visiontest get_device_info -p android --json` or use `-p ios`
for iOS. Both smoke tests use isolated daemons and require no mobile device.

Use the narrowest relevant test while iterating, then run the full gate before
opening a pull request. JDK 17+ is needed for Android builds and Kotlin
reference checks, including the live daemon upgrade test.

```bash
./gradlew :app:shadowJar
python3 client/smoke.py app/build/libs/visiontest app/build/libs/visiontest.jar
./gradlew :app:test
./gradlew :app:e2eTest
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
- `app/src/main/resources/agent-instructions.md`: distributable VisionTest skill
- `docs/agentico/specs/`: externally observable behavior
- `docs/decisions/`: durable architectural choices
