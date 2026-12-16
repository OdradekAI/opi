# Documentation taxonomy

Classify a document by audience, publication boundary, page role and task before
choosing where to write. File extensions do not determine a document's role.

## Surface matrix

| Surface | Audience | Owns | Keep out | Language |
|---|---|---|---|---|
| Root README | First-time users, integrators and contributors | Opi identity, install, shortest Quickstart, capability map, product boundary, crate map and public links | Full provider, configuration, protocol and CLI references | English and maintained Chinese counterpart |
| Public crate README | Rust users and crate integrators | Crate role, boundary, stability, install, minimal example, core concepts and detail links | The whole Opi manual, exhaustive API tables and release history | English and maintained Chinese counterpart |
| Public site | Users, operators, integrators and contributors | Overview, user journeys, guides, concepts, safety, integration, reference, navigation and redirects | Internal decisions, task status and evaluation evidence | English canonical; Chinese when explicitly maintained |
| CHANGELOG | Upgraders and maintainers | Version deltas, breaking changes, migration actions and concise fixes | Tutorials, complete current behavior and implementation diary | English unless a separate maintained counterpart exists |
| Internal contract | Maintainers and agents | Engineering rules, context, ADRs, iteration briefs and skill contracts | Public product promises and release notes | English canonical unless the document has a maintained mirror |
| Evaluation or research evidence | Evaluators and researchers | Experiment identity, evidence, comparison and limitations | Current product promises and user onboarding | Preserve the owning record's language and identity |
| Fixture or generated material | Tests and tools | Reproducible input, output or generated content | Editorial prose and public navigation | Preserve the owning format |

`docs/site/` is reserved for future public-document source pages. The current
`docs/` tree is primarily repository context and governance. A crate `docs/`
directory becomes part of the public inventory only when its owner or README
explicitly presents it as public detail documentation.

`opi-eval` is an internal development and evaluation companion. Its README and
detail pages explain local operation and evidence contracts. They do not become
public product documentation by sharing a workspace or a README extension.

## Public site information architecture

The public site uses a conceptual navigation contract. The eventual site tool
may express it as JSON, YAML or another format, but the content must preserve
these groups and relationships:

1. **Get Started**
   - Overview
   - Quickstart
   - How Opi works
2. **Use Opi**
   - Run Opi in the terminal
   - Choose a model and provider
   - Manage sessions and context
   - Run Opi safely
   - Platform setup
3. **Configure and Extend**
   - Configuration
   - Packages and project resources
   - Skills and prompt resources
   - Extensions and command adapters
4. **Integrate and Embed**
   - Rust crate integration
   - SDK and Agent embedding
   - NDJSON and RPC integration
   - Terminal UI integration
5. **Reference**
   - CLI
   - Configuration and environment variables
   - Providers and models
   - Sessions and file formats
   - Schemas, events and protocols
6. **Safety and Operations**
   - Project trust
   - Tool permissions
   - Package and process boundaries
   - Credentials, traces and sensitive data
7. **Develop Opi**
   - Repository setup
   - Testing and verification
   - Architecture and contribution

The exact page set may grow or shrink with the product. A page belongs to one
primary group and one navigation location. Cross-links can serve other journeys
without duplicating the page in the tree.

The site root must provide an overview that routes at least these journeys:

- install Opi and complete a first task
- use Opi interactively or through automation
- configure a provider, project or package
- embed Opi or consume a protocol
- find an exact CLI, schema or configuration value
- understand the trust, permission and credential boundary
- contribute to Opi

## Page roles

Use one role per public page. The role controls the expected structure and
verification.

| Role | Purpose | Minimum content |
|---|---|---|
| `Overview` | Orient a new or returning reader | Product identity, primary journeys, capability summary, boundaries and links to next steps |
| `Quickstart` | Reach a first successful result | Prerequisites, install, credentials or login, first run, expected result, continue path, next steps and cleanup or uninstall |
| `Concept` | Explain a stable mental model | Terms, actors, lifecycle, important boundaries, examples and links to related guides and reference |
| `Guide` | Complete a task | Goal, prerequisites, ordered steps, alternatives, verification, failure recovery, safety notes and next steps |
| `Reference` | Look up exact behavior | Applicability or version, complete fields or commands, defaults, ordering, errors, limits and authoritative source |
| `Safety` | Make a safe operational decision | Threat or trust boundary, permissions, data handling, failure posture, safe defaults and incident or recovery action |
| `Development` | Build or contribute to Opi | Repository setup, owning source, checks, compatibility rules and contribution path |
| `Changelog entry` | Explain a release delta | Observable change, affected surface, migration action and link to durable documentation |

Page titles, URL paths and section headings should make the role apparent. A
guide may link to a reference, but a reference should not become a tutorial by
accumulating setup prose.

## Navigation contract

When a site navigation manifest exists, it must define:

- one root entry page
- group and subgroup titles
- one path for every included page
- a stable ordering within each group
- redirects for intentionally renamed or removed paths
- no target that is missing or outside the public source root
- no included public page that is unreachable from the tree

Redirects preserve known incoming links. A rename without a redirect decision is
an incomplete public-document change. The site checker may enforce these rules
once the site tool and manifest format are selected.

## Placement decisions

Use the smallest surface that can carry the complete proposition.

- A first-use path belongs in the root or crate entry page when it is needed to
  reach a first successful result.
- A task with several options, platform branches or safety consequences belongs
  in a public guide.
- Exact fields, flags, schemas and wire values belong in a public reference.
- A stable mental model belongs in a Concept page and should be linked from the
  relevant guides.
- A release delta and migration action belong in `CHANGELOG.md`.
- Repository process, accepted decisions and task context belong in internal
  documents.
- Experiments, comparisons and sealed evidence remain evaluation or research
  material.

Keep an entry page concise when a detailed owner exists. Replace a copied long
section with a factual summary and a link. A link does not excuse omitting a
critical warning or a condition needed for safe first use.

## Entry-page templates

### Root README

Use this order unless a product constraint requires a local exception:

1. Project identity and intended use
2. Installation
3. Shortest Quickstart
4. Capability overview
5. Product boundaries and safety notes
6. Crate or component map
7. Public documentation links
8. Development and contribution entry
9. License

### Public crate README

Use this order unless the crate has no meaningful section:

1. Crate identity and role
2. Boundary with neighboring crates
3. Stability and publication status
4. Installation or dependency declaration
5. Minimal runnable example
6. Core concepts and API entry points
7. Common integration paths
8. Detailed documentation and rustdoc links
9. Compatibility, platform and security limits
10. License

If a crate has no install command or runnable example, state the reason and
show the narrowest valid usage instead of filling the section with unrelated
material.

## Promotion and splitting

When a proposition is needed in more than one surface, keep one detailed owner.
The other surfaces carry a short summary, the local condition or warning, and a
link to the owner.

Promote content to the root README only when it is central to choosing or
starting Opi. Keep it in a crate README when it is necessary to use that crate.
Move it to a public guide or reference page when it has multiple workflows,
platform branches, exact tables or repeated maintenance pressure.

Do not use CHANGELOG as a fallback for missing current documentation. Do not
use an ADR or an evaluation report as proof that a planned behavior shipped.

## Version and publication boundary

Every version-sensitive public page declares the Opi version or compatibility
range it describes. `latest` is a publication route for the current release and
does not mean the current workspace HEAD. Unreleased behavior belongs in an
explicit development page or the `Unreleased` changelog section until released.

`opi-release` supplies the release version and release facts. The future site
publishing process owns route generation or version selection. `opi-document`
checks that page claims and links respect that boundary.

Generated site output is a derivative. Edit the Markdown source and navigation
inputs, then run the site tool's build or check mode when one exists.

## Language and publication

English is the canonical language for internal agent-facing documents and future
public pages. Existing English/Chinese product pairs remain synchronized. Add or
refresh Chinese prose when the counterpart is maintained or the task explicitly
requests translation. A future Chinese site must mirror the navigation and page
roles, not silently become a second information architecture.
