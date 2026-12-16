# Prose contract

Apply this reference to the selected human-facing or agent-facing prose. Write
enough to preserve the current contract, then remove repetition and narration
that does not help a reader use or maintain Opi.

## Scope and exclusions

In scope are the selected root and crate entry pages, public guides and
references, CHANGELOG `Unreleased` content, project-local skills and agent
instructions, Rust comments and rustdoc, prompts, diagnostics, CLI/TUI strings
and other model-visible or user-visible prose named by the invocation.

Exclude released changelog sections, generated artifacts, fixtures, evaluation
reports, research material, completed internal records and evidence whose
original wording is the historical record. Edit a generator or owning source
instead of its derivative. A targeted invocation stays targeted even when an
analogous passage exists elsewhere.

## Preserve the complete proposition

Before editing, identify every relevant actor, action, condition, timing or
ordering rule, modal strength, negative guarantee, exception, ownership, side
effect, failure mode and consequence. Preserve each factual clause unless the
owning source proves it obsolete. Concision alone does not justify weakening or
deleting a proposition.

Classify each candidate as:

- `keep` when wording is accurate, complete and well placed
- `add` when current source or an accepted public contract leaves a needed fact
  unstated
- `trim` when repetition or decoration can be removed without losing a fact
- `restore` when a current contract was lost by an earlier edit
- `restructure` when facts stay but the content moves to its owning surface
- `defer` when semantic or source authority is unresolved

Current surfaces describe what Opi does, requires, rejects or guarantees at the
current revision. Replace task, phase, review and authoring-session vantage with
current behavior. Keep accepted ADRs, standards and durable rationale when they
provide authority, but do not use a plan to prove shipped behavior.

## Owner-first editing

Update the narrowest authoritative owner before derivative prose. Keep one home
for extended rationale. Repeat only the local contract facts needed for safe
use, then link to the detailed owner.

Use the taxonomy to decide whether the text belongs in an entry page, public
guide, public reference, internal contract or changelog. A root or crate README
may summarize a detailed owner, but it should not copy its whole reference
table. A CHANGELOG entry may link to the owner, but it does not replace the
owner.

Review English and Chinese propositions semantically. Existing English/Chinese
product pairs are edited together. English remains canonical for internal
agent-facing documents and future public pages unless a maintained counterpart
or explicit translation request applies.

Prose changes to prompts, diagnostics and user-visible strings are behavior.
Use the owning subprocess, integration or runtime evidence when one exists. Do
not silently rewrite such text as editorial cleanup.

## Review report

Report the inspected surface, paths, evidence, deliberate keeps, edits,
deferred cases, exclusions and exact checks. Mechanical checks may verify file,
metadata and link structure, but they do not prove meaning, completeness or
translation fidelity.
