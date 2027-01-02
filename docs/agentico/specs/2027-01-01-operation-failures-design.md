# Operation failure and dispatch evidence

Issue #113 preserves the [Rust runtime contract](2026-12-10-rust-host-runtime-design.md),
including the CLI and MCP conventions for returned failures (TD-011, TD-016).
Validation and admission failures send no action. A read failure never fences
a platform. An action with a validated native reply stays confirmed, even if
the result reports failure or arrives after the flow deadline.

After possible mutation dispatch, loss of a valid reply (including malformed
or mismatched replies) means an unknown effect. Warn against replay, skip
remaining steps and fence only the affected platform in the daemon or MCP
session. Cancellation and timeout describe why execution stopped independently
of what the backend may have done.

A flow retains evidence of any confirmed action across later failures.
For a confirmed action followed by a lost reply, report the second step as
uncertain even if recording finalization fails. Preserve the first reply in
the daemon completion field `receivedActionReply`. Closed stdout must warn
against replay in both CLI modes. Keep the existing wire format and exit codes.
