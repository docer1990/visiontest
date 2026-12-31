# Rust host maintenance and compiler support

Issue #112 preserves the [host runtime contract](2026-12-10-rust-host-runtime-design.md)
and the shared operations in TD-003 and TD-022. Keep one Cargo package.

## Compatibility

Separate MCP stdio framing, bounded admission and cancellation, tool schemas
and call preparation behind the existing entry point. Preserve tool order,
descriptions, validation, deadlines, cancellation and suppression of replies.
An uncertain action must still fence its platform against replay.

Keep [flow preparation](2026-10-19-flow-design.md) ahead of admission for
every input source. Separate execution from report formatting without changing
exit codes, diagnostics or evidence. Preserve the observation and
[recording](2026-10-22-flow-recording-design.md) boundaries in TD-016 and TD-018,
including finalization on failure.

## Toolchain and verification

Rust 1.91 is the minimum for the locked host. Rust 1.89 and 1.90 build the
dependencies but reject the host's use of `str::floor_char_boundary`.
CI builds with the minimum compiler and runs formatting, all-target and
all-feature Clippy with fatal warnings, tests and rustdoc on stable.

Use test-driven refactoring with the existing assertions. Compare test inventories
across the moves and run both Java-free smoke suites, the isolated legacy
upgrade check and the repository build. Keep the wire fixtures unchanged.
