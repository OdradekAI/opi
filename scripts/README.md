# Repository scripts

Run commands from the repository root. The top-level scripts are workspace
commands. Their tests live in [tests/](tests/). Model catalog maintenance
lives in [pi-catalog/](pi-catalog/).

| Task | Start here |
|---|---|
| Verify documentation | `python scripts/opi-doc-check.py` |
| Select Opi AI tests and related archive or differential checks | `python -B scripts/pi-sdk-conformance/select_tests.py --json <changed-path>` |
| Check test ownership, architecture and selection in CI | [Structure gate](pi-sdk-conformance/README.md#daily-structure-gate) |
| Compare Pi with Opi | [Agent replays](pi-sdk-conformance/differential/README.md#agent-source-replays) and [other SDK checks](pi-sdk-conformance/differential/README.md) |
| Test extracted Cargo packages | [Consumers and provider contracts](pi-sdk-conformance/README.md#run) |
| Check workspace builds | [Cargo cache lifecycle](../.agents/skills/_shared/references/cargo-cache-lifecycle.md) and the [PowerShell](opi-workspace-smoke.ps1) or [shell](opi-workspace-smoke.sh) smoke wrapper |
| Compare or update the bundled model catalog | [Catalog commands](../crates/opi-ai/resources/catalog/README.md) in `pi-catalog/` |
| Reproduce the bundled TLS roots | [Node root store extractor](extract-node-root-store.py) |
| Inspect stored artifacts or CI scope | [Artifact audit](opi-artifact-audit.py) and [CI selection](opi-ci-scope.py) |

When moving a script, update its callers and examples. Run
`python scripts/opi-doc-check.py` to catch broken local links and missing
`scripts/...` files in these guides and the Opi AI test READMEs. Run the
affected commands separately to check arguments and behavior.

## SDK checks

- [pi-sdk-conformance/](pi-sdk-conformance/) owns test selection, architecture
  and inventory checks. Its [packages/](pi-sdk-conformance/packages/) directory
  contains archive consumers, feature matrices and their tests.
- [differential/](pi-sdk-conformance/differential/README.md#directories)
  groups paired checks by behavior. Each group contains the replay commands,
  comparators and tests. The same group under `tools/` holds the Node and Rust
  observers. For example, [Agent replays](pi-sdk-conformance/differential/agent/)
  use [Agent observers](pi-sdk-conformance/differential/tools/agent/).

Keep generated reports outside the repository. [The deferred provider
probe](opi-deferred-provider-probe.ps1) contacts a live service and requires
an explicit request.
