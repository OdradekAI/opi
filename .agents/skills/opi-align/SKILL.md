---
name: opi-align
description: Review or align Opi with a target Pi version, crate or behavior. Run or review independent benchmarks on explicit request.
disable-model-invocation: true
---

# opi-align

Compare the requested Pi target with the relevant Opi worktree or build,
including local changes. Cite the Pi revision and source paths. Resolve a tag
to its commit. For unpacked or modified sources record the version and a
digest of the relevant inputs. Leave the commit unknown unless verified.
Compare historical versions only on request.

## Find what matters

- For a version upgrade, use the target's release notes as leads. Compare
  public interfaces, defaults, implementations and tests. Trace effects on
  Opi callers across packages, CLI, RPC, sessions and TUI where relevant.
  Prioritize regressions and changes affecting shared behavior. Skip
  upstream features with no relevant Opi use.
- For a crate, start with its public contract and consumers. For one
  behavior, go straight to the scenario. Follow dependencies only where
  they could change the answer. Continue independent work within scope
  while unresolved decisions are pending.

## Check and resolve differences

Choose the [smallest useful check](references/conformance.md). Static review
can establish a missing API. Claim runtime agreement only for comparable
observations on both sides. Check what the comparison normalizes or allows.
Explain retained differences using Opi's contracts and relevant decisions.
Surface unexplained exceptions even when a comparator passes.

Keep reviews and plans read-only. A request to align authorizes clear
compatibility fixes within scope. Reproduce the issue, fix it in the owning
code and verify the affected caller. Ask before adding public capabilities,
changing compatibility commitments or making material product, architecture
or cost decisions.
Follow [project checks](../_shared/references/change-scope-and-check-selection.md)
and the [Cargo cache lifecycle](../_shared/references/cargo-cache-lifecycle.md).

Finish when the requested behavior is accounted for and fixes are verified.
Report the result in chat with references, reproducible checks, what changed,
what was covered and any gaps or open decisions. For a mismatch, show
the nearest agreement, first observed divergence and caller impact. Mark
uncertain causes. No separate report or progress file is required.

## Explicit evaluation

Use [benchmark operations](references/benchmark.md) for requested runs,
verification or offline comparisons. Use [provider probes](references/probes.md)
only for an explicit live probe. Neither is a product CI or release gate.
Scores describe the selected tasks. Diagnose a concrete behavior separately.
