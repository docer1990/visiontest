# Rust host baseline (#101)

Extend the paired daemon benchmark under TD-015 and TD-022. Preserve the
production admission, queue, health and HTTP policies. Optional trace metrics
distinguish IPC handshake, host queue delay and worker execution. Attribute
native service to correlated RPCs only. Leave unavailable measurements null.

On the sole selected target, prepare the navigation fixture outside timing.
Measure device information, compact inspection and two waits in standalone
and daemon modes. Compare equivalent tools through one initialized MCP
session. Retain startup, first use, subsequent samples and every failure.
Setup failures before the first dispatch belong to first use. On Ctrl-C,
finish and journal each submitted overlap request exactly once before exiting.
Run a 12-operation sequence and sustained mixed load, including simultaneous
CLI callers and MCP. Record wall throughput, latency distributions, daemon and
MCP CPU, RSS, thread, descriptor and socket series before, during and after load.
Publish reproducible commands and keep Kotlin evidence archival.

Create the collection directory and all output files with owner-only access
from creation, including the temporary replacement journal.
