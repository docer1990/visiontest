---
id: TD-022
title: "Ship the Rust host"
status: accepted
date: 2026-12-29
supersedes: [TD-020, TD-021]
superseded_by: null
tags: [rust, cli, daemon, mcp, distribution]
---

# TD-022: Ship the Rust host

## Context

TD-020 and TD-021 paired a Rust CLI with a Kotlin daemon and required a JDK
and matching JAR for every installation. Issue #92 moves the remaining host
entry points to Rust while preserving mobile RPCs and the lifecycle protocol.

## Decision

Ship one executable per supported host for CLI, daemon, standalone, MCP and
offline initialization. Keep the prebuilt Android APKs and iOS bundle.
Retain Kotlin for reference tests and upgrades from a running daemon.

## Rationale

Sharing operations across all Rust entry points preserves the boundary in
TD-003. Embedding the same skill source as TD-009 keeps initialization offline.
A single executable gives the client and daemon one build identity.

## Consequences

- Users can install and run VisionTest without Java. Android builds and Kotlin
  reference checks still require a JDK.
- Verify each host architecture independently. Explicit status and stop remain
  available for compatible older daemons. Reject mismatched execution without replay.

## Alternatives considered

Keeping a JVM fallback would retain the JAR distribution and version pairing
that the [migration](../agentico/specs/2026-12-10-rust-host-runtime-design.md)
removes. Automatically replacing an older host could interrupt active commands.
