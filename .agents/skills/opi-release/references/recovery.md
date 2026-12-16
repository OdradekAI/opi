# Release recovery

Use this reference only when a release may have been interrupted or when an
external command returned an unknown result. Reconcile the requested version,
candidate identity and current GitHub and crates.io facts before mutating
anything. A remembered exit code or a snapshot field is not remote proof.

## Snapshot contract

The ignored `.opi-release-state.json` is a short-term recovery snapshot. It
contains only the following fields.

| Field | Purpose |
| --- | --- |
| `version` | Stable target version without the `v` prefix |
| `phase` | Current release transition |
| `base_sha` | Verified main baseline |
| `candidate_sha` | Release commit when it exists |
| `changed_paths` | Exact release manifest |
| `tag` | Annotated tag identity and verification state |
| `draft` | GitHub Draft Release identity and state |
| `asset_strategy` | The reviewed CI strategy |
| `assets` | Verified artifact identities and checksums |
| `crates` | Per-crate `published`, `pending` or `unknown` state |
| `public_release` | Final GitHub publication state |

Write the snapshot atomically after each verified external transition. Do not
add command logs, timings, historical progress or human verdicts. Reconstruct
missing facts from the remote tag, release, Actions run and registry entries.

## Resume transitions

| Observed state | Next action |
| --- | --- |
| Local preparation only | Match the recorded base and exact release manifest. If unknown edits exist, stop and reconcile them. |
| Candidate committed and pushed, no tag | Verify the candidate SHA and its required CI and platform runs. Resume the candidate gate. |
| Tag exists, Draft missing | Verify that the annotated tag points to the candidate. With the public-operation authorization still applicable, create the Draft Release. A mismatch stops. |
| Draft or assets exist | Verify the Draft state, candidate identity, complete required asset set and downloaded checksums. Reuse only exactly matching bytes. Conflicting bytes require replacement review. |
| Some crates are published | Query every graph member and target version. Treat matching registry entries as recovery facts, then publish only missing crates after the fresh registry confirmation. |
| Public GitHub Release exists | Verify the candidate, assets and every registry version. Do not overwrite or recreate the public release. If registry entries are incomplete, retain the public release and request a new confirmation before publishing only the missing crates. |
| Any external result is unknown | Stop retries. Query the exact tag, release, Actions run or registry version and classify the result before continuing. |

A changed candidate, version, asset set, strategy or publication scope needs a
new decision for the affected public or irreversible boundary. Preserve old
state and evidence when facts conflict.

Before public changes, retain the local delta and fix forward within scope. If
the user chooses abandonment after public Git changes, delete the confirmed
Draft or tag and create a revert commit. Never rewrite history. After crates.io
publication, versions remain immutable. Yanking requires separate explicit
confirmation.

A completed release is reconstructed from public Git and registries. Delete the
temporary snapshot only after final verification. Retain non-empty artifacts
and original failure evidence. Cache maintenance remains a separate action.
