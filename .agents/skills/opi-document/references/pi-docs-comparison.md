# Pi documentation comparison

This note records the upstream comparison used to shape the Opi documentation
taxonomy and future public site contract. It is design evidence, not an Opi
product contract.

## Source identity

- Repository `earendil-works/pi`
- Revision `da59fe3b2604c0e92b6f8be2ba9fedc511ad74b7`
- Branch observed `main` on 2026-12-15

Compared paths:

- [`packages/coding-agent/README.md`](https://github.com/earendil-works/pi/blob/da59fe3b2604c0e92b6f8be2ba9fedc511ad74b7/packages/coding-agent/README.md)
- [`packages/coding-agent/docs/index.md`](https://github.com/earendil-works/pi/blob/da59fe3b2604c0e92b6f8be2ba9fedc511ad74b7/packages/coding-agent/docs/index.md)
- [`packages/coding-agent/docs/docs.json`](https://github.com/earendil-works/pi/blob/da59fe3b2604c0e92b6f8be2ba9fedc511ad74b7/packages/coding-agent/docs/docs.json)
- [`packages/coding-agent/docs/quickstart.md`](https://github.com/earendil-works/pi/blob/da59fe3b2604c0e92b6f8be2ba9fedc511ad74b7/packages/coding-agent/docs/quickstart.md)
- [`packages/coding-agent/docs/providers.md`](https://github.com/earendil-works/pi/blob/da59fe3b2604c0e92b6f8be2ba9fedc511ad74b7/packages/coding-agent/docs/providers.md)
- [`packages/coding-agent/docs/packages.md`](https://github.com/earendil-works/pi/blob/da59fe3b2604c0e92b6f8be2ba9fedc511ad74b7/packages/coding-agent/docs/packages.md)

The current online site pages consulted were
[`docs.pi.dev/latest`](https://docs.pi.dev/latest),
[`Quickstart`](https://docs.pi.dev/latest/quickstart),
[`How Pi Works`](https://docs.pi.dev/latest/how-pi-works),
[`Use Pi in the terminal`](https://docs.pi.dev/latest/usage),
[`CLI`](https://docs.pi.dev/latest/cli) and
[`SDK`](https://docs.pi.dev/latest/sdk).

## Observed site system

### User journeys

The overview routes several journeys rather than presenting a file list. It
points readers to first use, interactive operation, model setup, session
continuation, configuration, automation, embedding and safety.

### Navigation hierarchy

The site navigation has these top-level groups:

- Get Started
- Guides
  - Run Pi
  - Customize Pi
  - Build on Pi
- Reference
- Changelog as an external entry

The nested groups separate task guides from exact lookup pages. A page has one
primary navigation location even when other pages link to it.

### Navigation and route data

`docs.json` declares group and subgroup titles, page titles, source paths and
redirects. Redirects preserve old paths after page renames. This makes the
navigation file part of the public documentation contract rather than a purely
visual site setting.

### Page structure and site capabilities

The site exposes an overview, page table of contents, search, copy-page and
edit-page affordances. Quickstart uses ordered steps and next-step links. These
features are partly renderer behavior, but page roles and heading structure must
give the renderer stable input.

### Release boundary

The public route uses `/latest`. The source content therefore needs a clear
meaning for current release documentation and must not silently describe
workspace HEAD or unreleased behavior. Changelog remains a separate release
history entry.

## Adopted for Opi

- Keep repository and crate README files as entry points.
- Give future public pages a separate source root and an explicit navigation
  contract.
- Route the site through Get Started, Use Opi, Configure and Extend, Integrate
  and Embed, Reference, Safety and Operations, and Develop Opi.
- Assign each page one role such as Overview, Quickstart, Concept, Guide,
  Reference, Safety or Development.
- Preserve redirects and prevent orphaned public pages.
- Separate first-use guides, task guides, integration material and exact
  reference material.
- Keep CHANGELOG as a release record and link to current documentation for
  durable detail.

## Not adopted automatically

- Pi's TypeScript, npm, extension and package behavior does not define Opi's
  Rust, Cargo or provider contracts.
- Pi's site generator and navigation file are not an Opi dependency until a
  site tool is selected.
- Pi's product claims, commands, configuration names and release details are
  not evidence for Opi.
- Renderer features such as search and copy-page behavior are not promises that
  Opi must reproduce before a site tool and product need exist.
