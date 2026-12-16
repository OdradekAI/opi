# Documentation checks

Choose the cheapest evidence that proves the claim on the selected document
surface. This reference routes checks. It does not replace semantic review.

| Surface or claim | Authoritative evidence | Verification |
|---|---|---|
| Root or crate version and schema statements | Cargo metadata, owning Rust constants and maintained README pair | `python scripts/opi-doc-check.py` |
| Root or crate installation and usage | Published package metadata, source, CLI help and owning behavior tests | Scoped CLI, doctest or integration check as applicable |
| Public Overview or Quickstart | Shipped install path, provider/auth contract, CLI behavior and first-run evidence | Owning CLI, integration or generator check |
| Public Guide or Concept | Owning source, schema, behavior test, accepted public ADR and related reference | The owning focused test or generator check |
| Public Safety page | Permission, trust, credential and failure behavior | Focused safety or integration test |
| Public Reference | Schema, generated output, CLI help or stable public API | Schema, CLI, doctest or rustdoc check |
| Public navigation and redirects | Navigation manifest, page paths and route contract | Site check when one exists |
| Public local links and page reachability | `docs/site/` index, declared public detail pages and linked files | `python scripts/opi-doc-check.py` plus the site check when one exists |
| Rust API and examples | Public Rust items, rustdoc and examples | `cargo test -p <crate> --doc` and `cargo doc -p <crate> --no-deps` when changed |
| Changelog entry | The reviewed current delta, migration contract and release policy | `git diff --check`; release checks remain with `opi-release` |
| Internal agent or engineering prose | Owning contract, ADR or current context document | Scoped semantic review and `python scripts/opi-doc-check.py` when links or metadata changed |
| Evaluation or research evidence | The recorded experiment, source identity and evidence contract | The owning evaluation or research check, not a product-doc guard |

## Current mechanical boundary

`scripts/opi-doc-check.py` currently validates required root and crate README
pairs, source-derived version and schema values, local links in selected
current documents, `opi-ai` detail pages, skill metadata and current context
documents. In the script guides and `crates/opi-ai/tests/README*.md`, it
also checks literal workspace paths to scripts in command examples.
It does not yet validate a future `docs/site/` navigation manifest,
redirects, orphan pages, page roles or version routing.

The checker validates required files and local link targets. It does not verify
external URLs, section anchors, complete Markdown semantics, factual
completeness, page usefulness or translation quality. Links into the ignored
`.repo/` evidence cache remain exempt.

Root and crate README pairs must contain the current workspace version as an
inline code value. Root schema assignments must match the owning Rust constants,
including repeated assignments. These checks detect missing or drifting values,
not contradictory prose.

Skill metadata and current context checks protect routing and links. They do not
make internal documents part of the public documentation inventory.

## Future site-check contract

Once the public site source and tool are selected, the structural check should
verify at least:

- every navigation page exists under the public source root
- every redirect source and target is valid
- every public page has one role and one navigation location
- no page is orphaned unless explicitly marked as a landing target
- public pages do not link to internal governance, evaluation or research
  paths
- version-sensitive pages declare an Opi version or compatibility range
- code examples and CLI commands have an owning verification entry

The site check validates structure and routing. Semantic quality and user
success still require review and focused behavior evidence.

## Rules

- Never encode exact narrative sentences, roadmap placeholders, released
  changelog text or test names in a runtime test.
- A current safety or compatibility statement must derive from current source
  or a behavior test. A phrase in a README is not evidence.
- Add an automated rule only when the claim is stable, source-derived,
  user-significant and cheaper to check than the failure it prevents.
- Remove an obsolete rule with the same transition that removes the owned
  behavior. Do not retain phase-specific compatibility clauses for retired
  workflows.
- Keep evaluation reports, research material, fixtures and completed internal
  documents outside the public-document guard unless the task explicitly
  selects them.

## Test impact

Record one of the following for the changed contract:

- `add` when new observable behavior needs new coverage
- `update` when an existing current contract changes
- `delete` when the old behavior or claim no longer exists
- `retain` when existing coverage proves the unchanged contract
- `none` for documentation, skill or metadata changes without a runtime
  contract

`none` still runs the fast documentation check when maintained docs or skills
change. It does not justify a workspace Cargo test.
