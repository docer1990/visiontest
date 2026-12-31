---
id: TD-003
title: "Share handlers between MCP and CLI"
status: accepted
date: 2026-08-31
supersedes: null
superseded_by: null
tags: [mcp, cli, tools]
---

# TD-003: Share handlers between MCP and CLI

## Context

VisionTest exposes automation operations through MCP and a command-line interface. Both surfaces need the same device checks, client calls, response parsing, and user-facing results, but MCP request extraction and framing differ from CLI option parsing and exit handling.

## Decision

Both surfaces call the same operation handlers. Under [TD-022](TD-022-ship-the-rust-host.md),
the Rust MCP and CLI adapters parse their respective inputs and delegate to
shared operations. These replace the original Kotlin registrar handlers.

## Rationale

Sharing the behavior-bearing handler preserves platform semantics without duplicating device logic. Thin adapters let MCP retain its timeout and error contract while CLI retains its stdout, stderr, and exit-code contract.

## Consequences

- **Positive:** Fixes to device behavior apply consistently to MCP and CLI callers.
- **Positive:** Adapter tests can focus on argument and error translation rather than re-testing device logic.
- **Negative:** Changes to the shared handler contract affect both adapters.

## Alternatives Considered

### Duplicate CLI implementations

Rejected because behavior and error messages would drift between the two surfaces.

### Extract a separate core module

Rejected because the additional module boundary was not justified while the existing registrars already provide a cohesive reuse point.
