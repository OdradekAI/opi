# Full public-document audit

Use this reference only for `scope=full`. The audit verifies every maintained
public-document path and the public site's information architecture
independently of the outgoing diff.

## Build the inventory

Start with tracked paths and classify them by
[`document-taxonomy.md`](document-taxonomy.md). The public inventory includes:

- the root `README.md` and `README.zh.md` pair
- public `crates/opi-*/README.md` and maintained Chinese counterparts
- `docs/site/index.md` and all `docs/site/**/*.md` once that directory exists
- the site's navigation manifest and redirect declarations when they exist
- crate detail pages explicitly declared public by their README or owner

List these separately as exclusions. They are not public-document evidence:

- `docs/agents/`
- `docs/engineering/`
- `docs/adr/`
- `docs/iterations/`
- `docs/eval/`
- `docs/research/`
- fixture, experiment, generated and local evidence paths
- `opi-eval` product-facing claims, because `opi-eval` is an internal
  development and evaluation companion

Do not exclude an included public path merely because it is unchanged. Recompute
the inventory after edits.

## Audit the site structure

When `docs/site/` exists, inspect the site as a system before reviewing each
page. Confirm that:

- one overview or root entry page routes the principal user journeys
- each included page has one role from the taxonomy
- every page has one primary navigation location
- every navigation target exists under the public source root
- every public page is reachable from navigation or is explicitly marked as an
  intentional landing target
- every redirect source and target is valid and the target remains public
- no public page links to internal governance, evaluation or research paths
- version-sensitive pages state their Opi version or compatibility range
- the published `latest` meaning is not confused with workspace HEAD

The absence of a site directory is a reported limitation. It is not permission
to treat the root README as the site's complete information architecture.

## Route evidence

Map every checkable proposition to the narrowest current authority.

| Surface | Primary evidence |
|---|---|
| Root README | Cargo metadata, generated `opi --help`, CLI/config behavior tests and normative contracts |
| Public crate README | Crate manifest, public source and rustdoc, examples and owning behavior tests |
| Public Overview or Quickstart | Shipped install path, CLI behavior, provider/auth contract and first-run test or help output |
| Public Guide or Concept | Owning source, schema, behavior test, accepted public ADR and related reference |
| Public Safety page | Permission, trust, credential and failure behavior in source and focused tests |
| Public Reference | Schema, generated output, CLI help or stable public API |
| Navigation and redirects | The site's navigation manifest, page paths and published route contract |
| Changelog | Curated current delta and migration contract; released sections stay immutable |

Read each included document in full before judging it. A plan, prior audit,
changelog entry, test name or internal evaluation can locate a claim but cannot
prove current behavior. Review English and Chinese propositions semantically.

## Report format

Use one row per included public page or entry document.

| Path | Surface, role and audience | Authority checked | Result | Edit classification | Verification or limitation |
|---|---|---|---|---|---|
| `<path>` | `<surface>` / `<role>` / `<audience>` | `<source paths>` | `keep`, `updated` or `defer` | `add`, `trim`, `restore` or `restructure` | `<checks or limitation>` |

Add one row for the navigation manifest and one row for redirects when they
exist. List every exclusion with its reason. An `updated` row identifies the
changed proposition and its source. A `defer` row states the unresolved
authority or owner. A full audit cannot claim complete public-document truth
while an included row is unread, unreachable or deferred.

## Completion conditions

- The public inventory was recomputed after edits.
- Every included path has one report row and was read completely.
- Every page has a valid role, owner, version boundary and navigation location.
- The overview routes the principal user journeys.
- Navigation targets, redirects and local links are valid.
- Every checkable claim has current owning evidence.
- Confirmed drift or gap was fixed in the owning English/Chinese unit, or is an
  explicit `defer`.
- Applicable surface checks and the documentation contract check pass.

No document change is a valid result only when every included row is `keep`,
the site structure is valid or explicitly unavailable, and no limitation hides
an unread, orphaned or unresolved path.
