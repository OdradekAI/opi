---
name: opi-release
description: Publish a verified lockstep Opi release through explicit GitHub and crates.io gates.
arguments: "<version>"
disable-model-invocation: true
---

# Opi Release

Use this skill only for an explicitly requested release. Publish every
`publish = true` workspace crate at one stable semver, then publish the
matching GitHub Release from the CI-built assets. `opi-eval` is an unpublished
development calibration tool and is outside product release admission.

The release policy is already settled before this skill starts. A conflict with
that policy stops the release and moves the new decision to Wayfinder and an
ADR. Do not make a new release policy inside the run.

## Input and fixed boundaries

- `<version>` is required and has no `v` prefix. Accept only stable
  `MAJOR.MINOR.PATCH` until the tag and registry workflows explicitly support
  another form.
- The only supported asset strategy is the CI workflow in
  `.github/workflows/release.yml`. It builds the six Opi targets, four native
  `opi-sandbox` archives and the Windows unsupported-posture evidence. The
  Windows ARM64 Opi target is Tier 2 and may be absent when its workflow leg
  fails. The sandbox archives and all other declared Opi targets are required.
- The only command-line input is `<version>`. Formatting or clippy repairs,
  source-only publication and local asset upload are separate decisions and are
  not release modes.
- The editable release set is limited to workspace and internal dependency
  versions, `Cargo.lock`, current-version claims, the `Unreleased` promotion in
  `CHANGELOG.md` and ignored transient release notes. Do not edit source,
  tests, ADRs, `docs/site/` content or navigation during release preparation.
- Keep the two fresh confirmations. The first covers the public Git and
  GitHub Actions operations. The second is immediately before the first live
  crates.io publication. Do not stage broadly, force-push, rewrite history,
  yank without separate confirmation, run `cargo clean` or delete the shared
  Cargo cache.

## Entry and recovery

Inspect `.opi-release-state.json` before preflight. For a matching incomplete
release, read [recovery](references/recovery.md), reconcile GitHub and registry
facts and resume at the first unfinished transition. A state file is a short-
term recovery snapshot, never a historical progress record or proof of success.

Write the snapshot atomically after each verified external transition. Its
fields are `version`, `phase`, `base_sha`, `candidate_sha`, `changed_paths`,
`tag`, `draft`, `asset_strategy`, `assets`, `crates` and `public_release`.
`assets` contains only verified identities and checksums. `crates` records each
crate as `published`, `pending` or `unknown`. Keep timings, command output and
human verdicts in the final report or failure handoff, not in the snapshot.

A lost snapshot is reconstructed from remote truth. A changed candidate,
version, asset strategy or publication scope requires a new decision before
the affected public or irreversible transition.

## 1. Plan and prepare

For a fresh release, require all of the following before changing files.

1. The current branch is `main`, the working tree is clean and local `HEAD`
   equals the actual remote `refs/heads/main`. Preserve unrelated work by
   stopping. Do not stash, clean or switch branches.
2. The target version is greater than the latest remote release tag, and no
   local or remote `v<version>` tag or registry version already exists.
3. The license, root README, lockfile, publishable manifests, package readmes,
   metadata, MSRV, registry credentials and crate ownership are valid. Reject
   tracked secret-shaped files. Confirm that `opi-eval` remains excluded.
4. The exact baseline SHA has a successful `ci.yml` `required` result. Inspect
   the selected checks and URLs rather than relying on a badge. Reuse matching
   evidence for format, clippy, tests, doctests and rustdoc, and run only
   missing checks. `cargo audit` is optional unless the repository policy
   declares it required. A failed formatter or clippy gate stops the release
   for a separate reviewed fix.
5. The complete `Unreleased` section has at least one curated user-visible
   entry. A release with no user-visible change requires an explicit reason in
   that section and a release confirmation.
6. The affected-platform policy in [CI and platform policy](../../../docs/engineering/ci.md)
   selects the required candidate suite. A normal patch uses Linux product CI
   plus affected-platform smoke. A new `0.N` series, post-1.0 major, major
   milestone or unbounded platform change uses Linux, Windows and macOS full
   regression. A version bump alone never widens or narrows that policy.

Before the first Cargo command, read the shared [Cargo cache lifecycle](../_shared/references/cargo-cache-lifecycle.md),
inspect the selected persistent target once and coordinate writers. Cache
maintenance is a separate action.

Read the complete `Unreleased` section. Update the workspace version, internal
dependency version fields and generated lockfile. Refresh current-version
claims with the shared [version-document procedure](../_shared/references/version-documents.md).
This bounded preparation does not invoke `opi-document`.

Promote the curated entries to `## <version> - YYYY-MM-DD` and retain an empty
`Unreleased` heading. Released sections remain immutable. Keep English and
Chinese counterparts together when both are maintained. Do not turn commit
history, evaluation material or research evidence into changelog entries.

Run `python scripts/opi-doc-check.py` and `git diff --check` after the final
local edits. Review the exact changed paths and keep the release manifest
explicit.

## 2. Candidate and GitHub assets

Read `cargo metadata --format-version 1 --no-deps`, select all publishable
workspace members and topologically order their internal path dependencies.
Use this graph for dry-runs, publication and final version checks. Run
`cargo publish --dry-run --allow-dirty --locked -p <crate>` in graph order while
the prepared local delta exists. Only an unavailable exact new internal version
may defer a dependent dry-run. Metadata, package content and unrelated
resolution failures block the candidate. Recheck every deferred package once
its exact dependency version is visible and before publishing that package.

Inspect `release.yml` and the CI policy for the selected platform suite and
expected asset classes. Do not duplicate the workflow matrix in this skill.
The workflow is the source of target names, artifact names and build commands.

Before any public Git operation, show the complete diff, exact staging
manifest, parent commit, target version, proposed tag, selected suite, asset
policy and planned Draft Release operation. Obtain the first fresh confirmation.

After confirmation, perform these transitions in order.

1. Stage only the reviewed manifest, verify cached names equal it and run
   `git diff --cached --check`.
2. Commit `chore: release v<version>`, record the candidate SHA and push
   `main` without force.
3. Wait for this candidate's `ci.yml` `required` result. Baseline evidence
   never proves the candidate.
4. Reuse exact-candidate platform results when their source, toolchain,
   features, targets and commands still match. Otherwise dispatch
   `platform-verify.yml` for each selected missing platform and suite. An
   unselected platform is not a passing result.
5. Create the annotated tag `v<version>` and push it without force.
6. Create a GitHub Draft Release for that tag from transient notes containing
   the promoted changelog section, candidate and tag identity, expected asset
   classes and installation links. Do not include internal state, commit dumps
   or evaluation material.
   The tag workflow waits for this Draft for a bounded interval. If creation is
   interrupted, retain its build artifacts and recover instead of substituting
   a public release.
7. Wait for the tag workflow and its mandatory sandbox evidence audit. Download
   the exact assets and `SHA256SUMS.txt`, verify every checksum and compare the
   set with the workflow policy. A missing required target or failed audit
   blocks. Missing Windows ARM64 is acceptable only under its declared Tier 2
   rule.
8. Update the Draft notes with the verified checksum file and actual optional
   asset outcome before registry publication. The uploaded checksum file and
   the final notes must describe the same asset set.

`release.yml` is the only uploader. It waits for a Draft Release and refuses to
upload to a public release or replace existing bytes. Do not introduce a local
uploader during this run.

## 3. Registry publication

Show the graph batches, dry-run results, registry versions, already verified
crates and remaining crates. Obtain the second fresh confirmation immediately
before the first live `cargo publish`.

Publish one crate at a time in graph order with `--locked`. Verify that each
exact version is visible in the registry before continuing. Allow at most three
retries for transient network, HTTP 5xx or bounded index propagation delays.
Authentication failures, validation failures, version conflicts, missing
dependencies and unknown exits require reconciliation and a new decision.

Crates.io versions are immutable. A yank or public rollback needs separate
explicit confirmation and never deletes published bytes. Prefer a new fixed
version when a published artifact is wrong.

## 4. Complete and recover

Reconfirm the candidate and tag identity, expected asset identities and
checksums, every registry version and the GitHub Draft state. Install the exact
published `opi-coding-agent` and `opi-sandbox` versions into isolated Cargo
roots with `--locked`. Verify `opi --version` and the sandbox's documented CLI
and doctor posture. Registry existence alone is not consumer build proof.
Download and verify the assets again only when their identities changed or the
recorded proof is incomplete.
Treat docs.rs as eventual and non-blocking unless repository policy says
otherwise.

Publish the Draft Release only after consumer and remote checks pass. Then
checkpoint completion and remove the recovery snapshot and empty transient
notes. Retain non-empty release artifacts and failure evidence by default.

The final report includes the candidate and tag, GitHub and crate URLs, actual
platform and suite coverage, required and optional asset outcomes, checksums,
consumer results, retries, measured stage times and snapshot disposition.
Command exit zero alone is not completion.

On failure, retain the exact diff, original proof and verified remote set. Use
[recovery](references/recovery.md), reconcile before retrying and never restart
already published work or silently widen authority.
