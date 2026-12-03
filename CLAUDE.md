# CLAUDE.md

Use [AGENTS.md](AGENTS.md) for repository rules and the [contributor guide](CONTRIBUTING.md)
for build commands, platform setup, and tests. The [README](README.md) is the
product entry point. The [distributed agent skill](app/src/main/resources/agent-instructions.md)
documents how to test a mobile app with VisionTest.

Before changing Kotlin CLI or MCP code under `app/src/`, read the
[Kotlin MCP server guidelines](kotlin-mcp-server.instruction.md).

## Start with the installed CLI path

```bash
./gradlew :app:shadowJar
client/build-client.sh app/build/libs/visiontest.jar app/build/libs/visiontest
app/build/libs/visiontest --help
python3 client/smoke.py app/build/libs/visiontest app/build/libs/visiontest.jar
```

The Rust executable sends device commands to the per-user Kotlin daemon. For a
manual check, run the built executable with `get_device_info -p android --json`
or `-p ios` against the corresponding automation server. Use
`daemon {start|status|stop} [--json]` to manage the host, `--standalone` before
a command to run it in the JVM, or `serve` for MCP stdio. Rebuild the executable
whenever the JAR changes.

## Implementation pointers

- **CLI and MCP.** `VisionTestCli.kt` registers command adapters and
  `ToolFactory.kt` composes MCP registrars. Put reusable device operations on
  registrars under `tools/` and keep transport in the platform clients.
  Update `McpStdioE2ETest.EXPECTED_TOOLS` when the MCP tool set changes.
- **Validation and flow.** Validate before acquiring device components. Use
  `PreparedCommand` for flow-compatible steps. Preserve structured output,
  operation-level failures, and the CLI exit mapping. See the [CLI contract](docs/agentico/specs/cli.md)
  and [flow guide](docs/cli-flow.md).
- **Daemon.** Keep caller inputs and outputs request-scoped. Use an owned,
  private `VISIONTEST_DAEMON_DIR` for process tests. The
  [daemon contract](docs/agentico/specs/2026-10-26-persistent-cli-daemon-design.md)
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
checks the Rust client and isolated daemon parity alongside the JVM and native
checks. The [Android emulator workflow](.github/workflows/android-emulator-smoke.yaml)
covers the device-side chain with the shared Android test fixture.

See the [installation guide](docs/installation.md) for platform setup, the
[release guide](docs/release.md) for distribution, and
[docs/decisions/](docs/decisions/) for architectural decisions.
