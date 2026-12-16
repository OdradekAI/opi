---
name: opi-document
disable-model-invocation: true
description: >-
  Maintain Opi documentation by audience and publication surface, using shipped
  implementation evidence and keeping maintained language mirrors coherent.
---

# Opi Document

Maintain current Opi documentation from authoritative sources. Classify the
requested surface before editing so a repository landing page, a crate guide,
a public guide, an internal contract, and a changelog do not become one mixed
document. Historical evidence and evaluation material are not current product
truth.

## Inputs

```text
scope=<targeted | full>       # default: targeted
files=<path,...>              # targeted files, optional when the request names a surface
surface=<auto | root | crate | public | changelog | internal>  # default: auto
```

`surface=auto` is useful when the request names paths. Report the resolved
surface. Ask before editing when the path, audience, or publication boundary is
ambiguous. Do not infer a full audit from a dirty worktree or a recent code
change.

## Surface routing

Read [`references/document-taxonomy.md`](references/document-taxonomy.md) before
choosing a file. It defines the audience, placement, authority, language and
publication boundary for each surface.

- `root` maintains the repository landing README and its maintained Chinese
  counterpart.
- `crate` maintains public `crates/opi-*/README*` entry points and explicitly
  public crate detail pages. `opi-eval` remains an internal development and
  evaluation surface.
- `public` maintains the future `docs/site/` public-document site, including
  page roles, navigation, redirects, release boundaries and detail pages
  explicitly declared public by their owner.
- `changelog` edits only the requested `Unreleased` content. Released sections
  are immutable and version promotion belongs to `opi-release`.
- `internal` is opt-in for agent, engineering, ADR, iteration and skill
  documents. It does not make those documents public.

## Scope rules

- `scope=targeted` is the normal mode. Inspect only the named or clearly
  affected paths and the source contracts they depend on.
- `scope=full` reads [`references/full-audit.md`](references/full-audit.md) and
  audits the complete maintained public-document inventory. It reports every
  included path and every deliberate exclusion.
- Do not use a full audit to silently expand a targeted request. Do not use a
  targeted request to claim repository-wide documentation truth.
- Do not create `docs/site/` pages or site-tool configuration unless the user
  explicitly includes that work.

## Workflow

### 1. Classify the request

Resolve the surface, audience, publication boundary and intended outcome. For
`public`, also resolve the page role, navigation group, version boundary and
whether the request changes a redirect or site-level link. Use the taxonomy to
decide whether the content belongs in an entry page, a detailed guide, a
reference page, an internal contract or a changelog. Record unresolved
classification as `defer` and ask one actionable question.

### 2. Load applicable contracts

Always use the taxonomy and the task-scoped context. Load
[`references/document-checks.md`](references/document-checks.md) for evidence
and verification selection. For prose or agent-facing instructions, also read
[`references/prose-contract.md`](references/prose-contract.md). For `scope=full`,
load `references/full-audit.md`. Load
[`references/pi-docs-comparison.md`](references/pi-docs-comparison.md) only when
designing public information architecture or comparing Pi-derived choices.

### 3. Establish the source of truth

Read the owning implementation, public API or rustdoc, schema, behavior test,
generated help, manifest, accepted ADR or release source as applicable. A plan,
old README, test name or evaluation result may locate a claim, but it does not
prove current shipped behavior. Identify the single detailed owner before
copying a long explanation into an entry page.

Classify each proposition as `keep`, `add`, `trim`, `restore`, `restructure` or
`defer`. When a document is too broad, move durable detail to its proper owner,
leave a short accurate summary and add a link. Do not duplicate a full reference
table across root README, crate README, public guides and changelog.

For public pages, check the site contract as well as the prose. A page must have
one role, one navigation location, one detailed owner and a declared version
boundary. A changed or removed path needs a redirect decision. A page that is
not reachable from the public navigation is not complete public documentation.

### 4. Edit the owning unit

Use the root, crate and page-role templates in the taxonomy. Keep the root
README an entry point, crate README files package-oriented, public pages
task-oriented or reference-oriented, and CHANGELOG entries release-oriented.
Update an existing English/Chinese product pair together. English is the
canonical language for agent-facing and future public pages unless a maintained
Chinese counterpart or an explicit translation request exists.

For a changelog request, describe observable changes and migration actions in
the correct `Unreleased` category. Do not edit released sections. Do not add
implementation history, task state or a tutorial to the changelog.

### 5. Report coverage

For `full`, report one row per included public path, one row for the navigation
contract and one row for redirects when they exist. List exclusions with a
reason. For `targeted`, report the exact inspected paths, resolved surface,
page role when public, authority, result, edit classification, checks and any
limitation. Use the report fields in `references/full-audit.md` and state when
public-document coverage was not assessed.

### 6. Verify once

Run:

```text
python scripts/opi-doc-check.py
git diff --check
```

Run extra checks only for the affected surface. Use doctests or rustdoc checks
when public Rust API examples or rustdoc changed. Use the owning generator or
CLI snapshot check when generated or CLI output changed. Do not run the
workspace test suite for prose-only work.

## Boundaries

- Do not mutate runtime source, manifests, release versions, credentials, Git,
  publication state or site tooling unless the user explicitly includes that
  work.
- Do not weaken behavior tests to accommodate prose.
- Do not rewrite evaluation reports, research material, fixtures or completed
  internal documents as a side effect of a public-document audit.
- Mechanical checks prove file, metadata and link contracts only. They do not
  prove semantic quality, factual completeness or translation fidelity.
