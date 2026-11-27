# AGENTS.md

`opi` is a Rust AI agent toolkit with a terminal coding agent, CLI/RPC interfaces
and embeddable crates. When learning from [pi](https://github.com/earendil-works/pi)
or another project, record the source revision and paths in the comparison.
Judge adoption against opi's callers and the user's goal.

## Working principles

- **Think Before Coding.** Define what success would look like. Read the affected
  implementation, callers and tests in context before drawing conclusions. Use
  the agreed task to decide what should change. If a premise conflicts with a
  contract or the observed behavior, show the case and recommend a resolution.
- **Simplicity First.** Build the smallest complete change in the code that owns
  the behavior. Keep interfaces small and ownership explicit. Add a trait, crate,
  flag or compatibility path when a caller or an agreed requirement needs it.
- **Surgical Changes.** Follow local style and preserve behavior callers rely on
  outside the agreed change. Remove what the change makes obsolete. Review the
  diff against the requested outcome and leave unrelated cleanup for separate work.
- **Goal-Driven Execution.** Carry action requests through edits, documentation
  and verification. For multi-step work, identify how to check each outcome.
  Look up facts, make reversible choices within scope and disclose consequential
  assumptions. Ask when an unresolved choice materially affects scope,
  compatibility, safety or authority, or would be costly to reverse.
  Continue independent work while waiting and reuse authorization already given.

## Communication

Lead with the answer or outcome in plain language. Answer questions before
editing. Use precise project terms and explain unfamiliar ones. For a consequential
decision, show the trade-off with an example or trace. Give the evidence the
reader needs to act in the first answer. Expand on request.

Report findings, changed assumptions and blockers as they arise. At handoff,
give a self-contained account of the outcome, exact checks and results, and
remaining gaps. Record test impact as `add`, `update`, `delete`, `retain` or `none`.

## Where to look

Read the source that owns the question. Follow its dependencies as needed and
reuse what you have already verified.

| When | Start here |
|---|---|
| Writing or restructuring code | [Engineering](docs/engineering/README.md) covers module design, safe Rust, errors and resource lifecycles. |
| Starting a feature, resuming work or resolving conflicting requirements | [Task-scoped context](docs/agents/context.md) and the selected brief or issue. A clear request suffices for a small change. |
| Naming a concept or changing its meaning | Follow the [domain rules](docs/agents/domain.md) and record the resolved term in the [glossary](docs/GLOSSARY.md). |
| Changing an architectural decision | [ADR index](docs/adr/README.md) and the affected decision. |
| Checking behavior, usage, versions or dependencies | Owning README, source, tests, schemas, fixtures, generated help and Cargo manifests. |
| Finding another document | [Documentation map](docs/README.md). |

Update the owning contracts and existing English/Chinese counterparts with the
change, or explain why a counterpart needs no edit. Keep current behavior,
timing and failure contracts in comments and rustdoc. Put implementation history
in the iteration, changelog or Git.

## Shared work and skills

Assume a shared worktree. Preserve unrelated staged, unstaged and untracked
work. Delegate independent investigation or review when it helps. Bound each
assignment and verify its evidence. Keep dependent edits sequential and use one
writer per worktree.

Run an `opi-*` skill only when explicitly invoked. Reading or editing a skill
does not start it. For workflow selection, requested Matt flows or skill
maintenance, use the [skills manual](.agents/skills/README.md)
([中文](.agents/skills/README.zh.md)). Edit `.agents/skills/` and root
`AGENTS.md` at their canonical paths. `.claude/skills` and `CLAUDE.md` are
their respective aliases. Before changing workflow state, read the selected
`SKILL.md` for its artifacts and gates. Explicit user instructions take
precedence over skill guidance. If a gate blocks authorized work, cite its
source and the exact requirement.

## Verification

For ordinary work outside a skill, use [check selection](.agents/skills/_shared/references/change-scope-and-check-selection.md)
and [engineering checks](docs/engineering/README.md#verification) to verify every
affected surface. The agreed task sets the scope.

- For changes limited to docs, skill instructions or metadata, run
  `python scripts/opi-doc-check.py` and `git diff --check`.
- For code changes, verify at the affected consumer interface. Reproduce reported
  bugs and show the fix. For refactors, verify preserved behavior. Reuse existing
  coverage. Add a test when requested, required by the repo, or needed to catch
  a regression the suite would miss.
  Execute every new or changed test and confirm it actually ran.
- Fix failures caused by the change. Reuse checks whose inputs still apply.
  Rerun or broaden them when inputs change, checks fail or evidence is missing.
- Before the first Cargo build or cache maintenance, follow the
  [Cargo cache lifecycle](.agents/skills/_shared/references/cargo-cache-lifecycle.md).
  Keep incremental compilation and the persistent external target. Never use
  `cargo clean`, per-session targets or cache deletion as task cleanup.

## Git and releases

- Branch creation, commits, pushes, PR creation and releases require an explicit
  user request. Use `codex/` by default for new branches. Review a PR with
  `gh pr view`, `gh pr diff`, `gh api` or `git show`. Get permission before
  pulling or changing branches or worktrees.
- Before staging or committing, check status and stage task-owned paths
  explicitly. Use Conventional Commits and applicable `fixes #N` or `closes #N`.
  Exclude credentials, `.env` and Co-Authored-By trailers.
- Never use `git add -A`, `git add .`, `git reset --hard`, `git checkout .`,
  `git clean -fd`, `git stash`, `git commit --no-verify` or `git push --force`.
  Keep hooks enabled and preserve shared history. Abort and ask on a rebase
  conflict in a file you did not modify.
- Record user-visible changes in Unreleased. Read the whole section before
  editing it and reuse its subsections. Released sections are immutable.
- A release requires explicit `opi-release <version>`. For an interrupted
  release, follow [release recovery](.agents/skills/opi-release/references/recovery.md).
  Deleting a Git tag leaves the immutable crates.io version in place. A public Git rollback
  or registry yank requires explicit confirmation.
