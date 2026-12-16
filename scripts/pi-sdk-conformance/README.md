# SDK checks and Pi comparisons

Choose a check for the behavior under review.

- Keep selection and structure checks here. Find archive runners and
  feature matrices in [packages/](packages/), beside their Python tests.
  The consumer templates, fixtures and frozen inputs remain at this level.
- Use the [structure gate](#daily-structure-gate) to check the Opi test inventory,
  ownership and selection. CI invokes this check independently of Pi.
- Use the [package runners](#run) to exercise real Cargo archives from an
  external consumer. They run offline without publishing or calling a model.
- Use the [differential guide](differential/README.md) for paired scenarios,
  [Agent source replays](differential/README.md#agent-source-replays) and
  targeted regression checks. Each scenario identifies its required inputs.

For Agent source replays, choose a prepared source build for implementation
behavior or the pinned Pi 1.6.1 install for published behavior. Select the
case independently. Only a verified run covers the chosen case. The provider
and shared-owner feature matrices exercise Opi alone and record
`frozen_pi.status` as `not-run`.

Keep reviewed inputs, deliberate exceptions and regression cases here. Write
run reports, logs and build products to the external paths described below.
Package verification uses a fresh scratch directory with a persistent Cargo
target. A previous report cannot establish that the current package works.

## Layout

- `packages/run_early_package_proof.py` packages `opi-ai` and `opi-telemetry` with Cargo, safely extracts the
  artifacts into a new external scratch, resolves an ordinary consumer offline,
  validates its dependency identities/features and runs both feature profiles.
- `consumer/` is the consumer template. Only its SDK path is substituted, with
  the extracted package directory. Backend dependencies use crates.io. There
  is no workspace-source patch, registry server, source replacement or build-time
  generator. One explicit Cargo config patch resolves the unpublished telemetry
  dependency from its exact extracted candidate artifact. Archive hashes, source
  bytes and resolved dependency identity are checked; unrelated local packages
  and alternate registry sources remain rejected.
- `current-profile.json` explicitly overrides two frozen URL results for the
  accepted raw/percent-encoded Beria Erfe domain difference. It does not change
  the historical Node observations or treat other differences as accepted.
- `frozen/` retains the original 43 leaf cases, historical Node/Unicode16
  expectations and seven script probes. The current consumer selects the
  recorded stock-regress outcomes for script probes.
- `packages/run_readme_examples.py` packages `opi-ai`, checks the three linked example
  files against the workspace, compiles the Rust blocks from both packaged
  manuals, and executes the handbook chat call and linked examples from a
  fresh workspace-external consumer in both caller build profiles: Cargo's
  default dependency features and `default-features = false`. The
  consumer uses only `opi-ai` plus ordinary Tokio/Serde/stream dependencies,
  running offline against its own controlled peer. The `models` integration
  target `external_sdk` separately owns the Chat matrix, classifier and image
  dispatch, and public Models contracts. Run this target with `builtins` in the
  workspace or from the extracted Cargo archive.
- `consumer-readme/` is that consumer's template; its `src/bin/*.rs` are
  injected by the runner from the extracted package, never authored here.
- Both runners write `evidence.json` in their scratch directory. The README
  runner also accepts `--evidence-output <new-file>` for a separate copy.
  It rejects an existing destination before creating scratch or starting Cargo.
- [Provider contracts](#provider-contracts) run one packaged integration
  target in the builtins/no-tracing and default profiles. The Anthropic usage
  runner checks two related targets in the same consumer.
- `packages/test_packaged_contracts.py` checks source identity, feature profiles,
  test selection and empty runs with controlled Cargo output. Execute the
  corresponding package runner to establish actual consumer behavior.
- `packages/test_package_proof.py` covers scratch/cache safety, package extraction,
  metadata/feature validation, failure evidence, lease release and the CLI
  negative path.
- `packages/run_minimal_package.py` verifies packaged core functionality in an external
  `opi-minimum-consumer` with and without `telemetry-tracing`. Its
  `custom_provider_registration` tests use the exact root and modules from the
  archive to exercise provider lookup, typed Chat dispatch and pre-auth rejection.
  The receipt records the module hashes and test results for each profile.

## Daily structure gate

Run the daily opi-ai structure gate before selecting or running focused tests.
It joins architecture boundaries, Cargo target/source inventory, shared-support
ownership and selector coverage in one read-only report. The JSON output includes
the stable summary hash, approved exceptions, zero-test findings and paths that
need broader checks:

```powershell
python -B scripts/pi-sdk-conformance/check_structure_gate.py --json
python -B scripts/pi-sdk-conformance/check_structure_gate.py --json --strict-selection `
  crates/opi-ai/src/providers/openai.rs
```

The second form is for a changed crate path and fails when the selector asks for
an unreviewed broader check. Documentation and script-only changes keep their
own smallest checks. The complete workspace regression remains explicit:

```powershell
cargo test --workspace --exclude opi-eval --all-targets --locked
```

## Run

Resolve or inspect the shared workspace target with the existing
[Cargo cache workflow](../opi-cargo-cache.py). Supply its existing marked path;
the harness refuses an unmarked cache or one belonging to another workspace.
Use a **new** scratch directory outside both the repository and target cache:

`ICU4X_DATA_DIR` must be absent from the environment. Any set value, including
the empty string, is rejected with exit 2 before creating scratch data or
starting a subprocess, so the proof verifies upstream bundled ICU data.

```powershell
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { python scripts/opi-cargo-cache.py resolve }
python scripts/opi-cargo-cache.py status --target $target --quick --json
$scratch = Join-Path ([System.IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
python -B scripts/pi-sdk-conformance/packages/run_early_package_proof.py --scratch "$scratch/schema" --target-dir $target
python -B scripts/pi-sdk-conformance/packages/run_readme_examples.py --offline --scratch "$scratch/readme" --target-dir $target
python -B scripts/pi-sdk-conformance/packages/run_provider_contract_package.py --case gemini_repeated_finish `
  --target-dir $target --scratch "$scratch/gemini" --evidence-output "$scratch/gemini/result.json"
python -B -m unittest discover -s scripts/pi-sdk-conformance -p test_packaged_contracts.py -v
python -B -m unittest discover -s scripts/pi-sdk-conformance -p test_package_proof.py -v
```

Cargo uses the existing `CARGO_HOME`
and incremental compilation, with a lease released on command failure as well
as success. It never deletes scratch data, targets or Cargo caches. Missing
offline packages fail with evidence; no network fallback occurs.

The package step uses `--allow-dirty --no-verify --locked --offline`; the actual
extracted package is then compiled and exercised by the consumer, without
relying on the package's own lockfile to constrain downstream resolution.
The consumer creates its own lockfile offline, then builds with `--locked`.
The README proof runs the same source and controlled peer once with
`default-features = false`, then again with Cargo's implicit default features;
metadata must report the expected absence/presence of `telemetry-tracing`.
Both runs execute the three onboarding flows and the controlled-peer
regression. The separate package proof still exercises an explicit caller
feature union.
Both caller profiles share the same target and lockfile: `defaults-off` disables
`opi-ai` default features and the caller-enabled profile explicitly enables
`opi-ai/telemetry-tracing` alongside the `regress/default` feature union. Opi's required `std`,
`utf16` and `prohibit-unsafe` features remain present in both. The latter graph
contains the optional `backend-pikevm` feature; the ordinary `Regex` API still
uses upstream 0.12.0's default executor.

Exit 0 and `"verdict": "PASS"` require both profiles to pass all 73 checks.
The scratch retains the package archive/checksum, consumer sources/lockfile,
metadata, stdout/stderr per command and `evidence.json`. Evidence records input
hashes and the actual URL/regex/IDNA/ICU/Unicode dependency sources and features.
The consumer lockfile records resolved registry checksums; a repository lockfile
does not constrain all future library consumers.

### Provider contracts

Use `packages/run_provider_contract_package.py --case <target>` with the scratch,
target and evidence paths shown [above](#run). The exact Cargo target selects
the packaged test, data file, dependencies and test count checks. The
[selector](select_tests.py) returns one command per selected target. Use
a separate output directory for each command.

| Area | Cargo target for `--case` |
|---|---|
| Anthropic repeated message stop | `anthropic_repeated_message_stop` |
| Bedrock metadata before Done | `bedrock_pending_metadata` |
| Gemini finish and tail usage | `gemini_repeated_finish` |
| Mistral finish and tail usage | `mistral_repeated_finish` |
| OpenAI Chat response observer | `openai_chat_response_observer` |
| OpenAI choice-level usage | `openai_choice_usage` |
| Pi Messages terminal metadata | `pi_messages_terminal` |
| OpenAI Responses terminal usage | `responses_repeated_terminal` |

Use `packages/run_anthropic_nested_package.py` with the same three path arguments
and no case flag for `anthropic_usage_updates` and `anthropic_nested_usage`.
It checks the named usage tests, nested updates and telemetry features.

### Agent packaged examples and model proxy

`packages/run_agent_readme_examples.py` runs both Agent guides against the extracted
`opi-agent`, `opi-ai` and `opi-telemetry` crates. Pass `--pi-install` to add
Pi 1.6.1 proxy and Agent lifecycle comparisons. The installation directory
contains the four frozen npm tarballs, their consumer lockfile and
`node_modules`. The harness verifies the archive digests and installed
package files before importing their entry points.

```powershell
$target = python scripts/opi-cargo-cache.py resolve
python -B scripts/pi-sdk-conformance/packages/run_agent_readme_examples.py --target-dir $target --pi-install <frozen-pi-consumer> --scratch <new-external-directory>
```

The same peer serves both clients. It holds the response open during cancel
and withholds the Agent example's terminal event until the example prints
its first delta. The scratch directory keeps the raw peer requests,
structured outcomes, package checksums and Cargo metadata.

## Transport families and SDK test layers

`packages/package_slice.py --family <ws|crypto|http> --offline --scratch <new-directory>
--target-dir <existing-cache>` uses the same actual `opi-ai` Cargo package for
each bounded transport proof. The family selects scenarios and dependency
graphs; it does not introduce an independently packaged WS, TLS or crypto
module. The scratch/cache, offline and source-replacement rules above apply.

The WS family records three distinct layers from each ordinary/default/C-zlib
graph:

- `packaged_ws_profiles[].private_protocol`: private state-machine supplements
  selected by `cargo test --lib ws::` inside the extracted SDK.
- `packaged_ws_profiles[].public_upgrade`: public-interface integration tests
  selected by `cargo test --test ws_upgrade` inside that same SDK package.
- `profiles[]`: a separate workspace-external consumer using the packaged public
  Upgrade interface and detached raw stream.

`ws_package_files` records the packaged implementation, both test layers, shared
test helper, fixtures and notices. The runner checks test counts and strict
Clippy for each graph and builds packaged rustdoc. The external `consumer-ws`
also exercises Models → Codex → Upgrade → codec against a controlled peer.
The crypto family exercises Models → Chat → HttpClient → TLS through its public
consumer. Key and signing state-machine tests live under `src/crypto`.

The HTTP family executes `consumer-http` in ordinary and caller-union graphs
through Models, Chat and HttpClient, including local HTTP proxy routing and
bypass. The extracted SDK's `http_acceptance` target uses `builtins` for the
response-parser boundaries, redirect and disconnect cases, and HTTPS tunnels.

Shared TLS constants live in `tests/support/tls_fixtures.rs`, alongside the
shared peer. They are imported by the public integration targets and remain
inside the actual package; they are not a separate zero-test Cargo target.

## Offline regression tests

Run the harness tests, including the test selector, ownership checks, package
runners and README examples. Use the [differential checks](differential/README.md#checks)
for the separate Python, Node and Rust driver tests.

```powershell
python -B -m unittest discover -s scripts/pi-sdk-conformance -p "test_*.py"
```

## Battery

The README consumer peer explicitly uses blocking accepted sockets with read/write
timeouts. A delayed-request regression runs before the three onboarding flows;
this also covers Windows inheritance from the nonblocking listener.

All 43 original leaf cases now exercise public Schema operations: 14 ECMA
Number-to-string boundary conversions and 29 URL accept/reject decisions. The
only current leaf overrides are the two explicitly registered domain cases.
Seven existing/new-script samples exercise both public schema patterns and the
caller's ordinary `regress` dependency.

The remaining 23 checks cover new/old/non-letter controls, named backreferences,
lookbehind, invalid-regex admission, inert annotations, typed no-progress
failure, optional/required null, untouched raw arguments, parse-failure
precedence, final original-schema validation, bidirectional raw/ACE and percent
resource identities, canonical IDNA mapping, malformed URL/IDNA controls and
IDN hostname/email formats. These checks also run with the caller's default
regex features enabled; an empty or incomplete PASS report is rejected.
