# Decision index

Read only decisions relevant to the current change. An accepted decision records
an intended trade-off, not proof that all planned behavior shipped. If code,
current requirements and a decision disagree, use [conflict resolution](../agents/context.md#resolve-a-conflict-where-it-occurs).

| ID | Decision | Status |
|---|---|---|
| [0001](0001-workflow-context-and-adr.md) | Current work uses Wayfinder for unresolved decisions and ADRs for accepted architectural choices | accepted |

Add a decision only for a costly-to-reverse, non-obvious choice with real
alternatives. Use the next unused number and a short rationale. Mark proposed,
accepted, deprecated or superseded (link successor); preserve old rationale.
A routine refactor needs no ADR. [Domain rules](../agents/domain.md) own usage.
