# CLAUDE.md

Use [AGENTS.md](AGENTS.md) for repository rules and the [contributor guide](CONTRIBUTING.md)
for build commands, platform setup, and tests. The [README](README.md) is the
product entry point. The [distributed agent skill](app/src/main/resources/agent-instructions.md)
documents how to test a mobile app with VisionTest.

Before changing Kotlin CLI or MCP code under `app/src/`, read the
[Kotlin MCP server guidelines](kotlin-mcp-server.instruction.md).

## Start with the installed CLI path

```bash
client/build-client.sh app/build/libs/visiontest
app/build/libs/visiontest --help
python3 client/smoke.py app/build/libs/visiontest
python3 client/rust-host-smoke.py app/build/libs/visiontest
```

The Rust executable sends device commands to the per-user Rust daemon. For a
manual check, run the built executable with `get_device_info -p android --json`
or `-p ios` against the corresponding automation server. Use
`daemon {start|status|stop} [--json]` to manage the host, `--standalone` before
a command to run it directly, or `serve` for MCP stdio. All paths run without
Java. JDK 17+ is needed to build Android APKs and test the Kotlin reference
implementation, including upgrades with its daemon running.

## Implementation pointers

- **CLI and MCP.** In `client/src/`, adapt arguments in `host_cli.rs` and
  `host_mcp.rs`. Both surfaces call `host_operations.rs`. Keep transport in
  the platform clients. Update `McpStdioE2ETest.EXPECTED_TOOLS` and Rust
  discovery tests when the tool set changes.
- **Validation and flow.** Validate before acquiring device components. Use
  `host_flow.rs` to prepare flow steps. Preserve structured output,
  operation-level failures, and the CLI exit mapping. See the [CLI contract](docs/agentico/specs/cli.md)
  and [flow guide](docs/cli-flow.md).
- **Daemon.** Keep caller inputs and outputs request-scoped. Use an owned,
  private `VISIONTEST_DAEMON_DIR` for process tests. The
  [host contract](docs/agentico/specs/2026-12-10-rust-host-runtime-design.md)
  defines admission, reuse, and cancellation.
- **Native servers.** Android instrumentation serves port 9008 via ADB
  forwarding. iOS XCUITest serves port 9009. Both expose `GET /health`
  and `POST /jsonrpc`. Run the Android server through the emulator smoke
  workflow or its explicit instrumentation entry point. The server test
  stays running by design. See [LEARNING.md](LEARNING.md) for native design context.
- **Inspection.** Discover current command options with `visiontest COMMAND --help`
  and use MCP tool discovery for MCP schemas. Compact CLI and MCP inspection
  share the [compact-v1 schema](docs/cli-json.md#compact-interactive-elements).

## Test and release references

Use the narrowest affected tests while iterating and run the
[repository gate](AGENTS.md#verification) before opening a PR. The PR workflow
checks the Rust host and isolated daemon alongside the Kotlin reference and native
checks. The [Android emulator workflow](.github/workflows/android-emulator-smoke.yaml)
covers the device-side chain with the shared Android test fixture.

See the [installation guide](docs/installation.md) for platform setup, the
[release guide](docs/release.md) for distribution, and
[docs/decisions/](docs/decisions/) for architectural decisions.
