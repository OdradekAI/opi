# Opi skills user manual

Canonical skills live in `.agents/skills/`; `.claude/skills` is an alias.
Every `opi-*` skill requires explicit invocation. Reading or maintaining a
skill does not start its workflow. Open the selected `SKILL.md` and only load
the references needed for the current mode.

## Choose an entry

- Ordinary work starts with the agreed outcome and [task-scoped context](../../docs/agents/context.md).
  Small settled work proceeds directly. A large unresolved decision space uses
  requested Wayfinder work, and an accepted architectural choice is recorded in
  an ADR.
- Alignment, documentation, evaluation and release work uses the named skill below. None
  is a mandatory stage of every iteration.
- Commit, publication, credentials and paid trials keep their own explicit
  authorization boundaries.

The normal loop is user goal → inspect and clarify → implement a small slice →
verify → synchronize affected context.

## Skill reference

| Skill | Outcome / owned artifact | Entry or stop boundary |
|---|---|---|
| `opi-align` | Review or align Opi by Pi version, crate or behavior. Run or verify independent benchmarks on request | [Usage](opi-align/SKILL.md). Reviews and plans are read-only. Alignment includes clear compatibility fixes. Live trials require explicit scope and budget |
| `opi-document` | Maintain Opi documentation by audience and publication surface | Targeted is the default; full public-document audits are explicit |
| `opi-release` | Version, packages, public Git and crates.io release | Public Git and irreversible publication gates are separate |

## Shared verification

Use [check selection](../../docs/engineering/README.md#verification) and the
shared [change-scope reference](_shared/references/change-scope-and-check-selection.md)
to select applicable checks. Before builds or cache maintenance, read the
[Cargo cache lifecycle](_shared/references/cargo-cache-lifecycle.md).
`opi-align` can use tests and replays independently. The unpublished
`opi-eval` crate runs benchmarks and compares evidence offline. Neither
is a product CI or release gate.

The [documentation map](../../docs/README.md) owns context routing. Accepted
architectural choices belong in focused ADRs. Evaluation, research and other
historical evidence remain outside the public-document inventory unless a task
explicitly selects them.

## Maintenance

Keep skill-specific references beside their skill. Shared references contain
only cross-skill contracts used by the retained skills. Repository-wide checks,
cache and release helpers stay in root `scripts/`.
