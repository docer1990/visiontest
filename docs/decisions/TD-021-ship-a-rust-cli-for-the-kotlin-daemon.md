---
id: TD-021
title: "Ship a Rust CLI for the Kotlin daemon"
status: superseded
superseded_by: TD-022
tags: [rust, cli, daemon, distribution]
---

# TD-021 Ship a Rust CLI for the Kotlin daemon

Use a native Rust executable as the installed CLI on macOS and Linux. A fresh
client connects directly to the per-user Unix socket. The Kotlin daemon remains
the authority for validation, target admission, flows and registrar operations.
The byte-oriented protocol preserves operation output and allows a later Rust
daemon to implement the same contract.

Each binary embeds its matching JAR fingerprint and generated root help. The
release matrix consumes a single staged JAR for every architecture. Startup and
control use the same registry as the existing JVM client, and the Kotlin host
continues to own the instance lease and stale socket cleanup.

MCP, explicit standalone mode, init, and argument-file routing use the bundled
JAR. This keeps the installed skill sourced from the authoritative Kotlin
resource and retains the JDK dependency while those entry points remain on the
JVM. The shipped JAR and daemon can evolve independently of the Rust client's
internal modules within the protocol and build compatibility rules.
