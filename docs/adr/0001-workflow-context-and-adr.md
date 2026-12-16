# Workflow context and architectural decisions

**Status** accepted

**Date** 2026-12-14

## Context

The repository's Phase implementation flow and its root implementation state
file have been retired. Current work already uses task-scoped context, while
large unresolved decisions need a bounded way to map options and dependencies.
Accepted architectural choices need a durable rationale that can be read by
later work.

## Decision

- Use requested Wayfinder work for a large unresolved decision space.
- Record an accepted architectural choice and its trade-offs in a focused ADR.
- Use task-scoped context, focused briefs and current acceptance checks for
  implementation and verification.
- Do not initialize, update or restore the retired implementation state for
  current work.
- Keep historical Phase snapshots and audit records as read-only Git evidence
  when a historical review explicitly needs them.

## Consequences

Current contributors no longer maintain a second progress state machine. The
decision owner, accepted rationale and implementation acceptance remain in
their owning context and ADR. Historical audit tooling may inspect old records,
but it cannot create current work or authorize a change.

## Migration

The `opi-implement` skill and its state helpers are removed. Workspace smoke
wrappers remain repository-level verification scripts. New workflow guidance
points to Wayfinder, ADRs and task-scoped context.
