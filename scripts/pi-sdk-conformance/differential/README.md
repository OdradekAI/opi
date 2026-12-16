# SDK behavior comparisons

Choose the narrowest check that exercises the calling boundary.

| Question | Starting point | Required input |
|---|---|---|
| Does a comparator reject a regression? | [Offline checks](#checks) | Synthetic inputs or [captured cases](fixtures/regressions/) |
| Which tools and results reach the next Agent request? | [Agent source replays](#agent-source-replays) | Isolated build of the requested Pi tree and current Rust executables |
| Which SDK decision led to the next Agent request? | [Agent context and overflow](#agent-context-and-overflow) | Prepared Pi build or pinned install and a release library log |
| Does the current Chat adapter keep interleaved text? | [Chat interleaving](#openai-chat-interleaving) | Current Rust test executable |
| Which symbols does a release expose? | [SDK entries](#pi-161-sdk-compatibility-and-utility-entries) | Matching published install and optional independent inventory |
| When do provider dispatch, EOF, cancellation and release occur? | [Lifecycle cases](#lifecycle-cases) | [Sealed materials](#record-a-new-candidate) for the historical replay |

Use fresh external output paths. A captured example tests the comparator
or a specific regression. Only matching observations from both implementations
support a claim about a new target. Check the verdict, differences and
exceptions even when the command exits successfully.

Regression samples retain the original filename and SHA-256, and the Pi
revision where recorded. The original reports are recoverable from the Git
history of `fixtures/`. Keep small positive and negative cases when a contract
changes. Do not replace an expectation with a fresh run's output.
`phase1-baseline.json` and `phase5-model-catalog.json` are still inputs to
the historical freezer.

Pass `--snapshot <prepared-build-or-snapshot>` explicitly to all eight
terminal protocol comparators. They record `pi_runtime` with the selected
snapshot, package version and hashes of the files imported by each observer.
For a prepared build they also verify the source and compiled output before
and after replay. For a plain snapshot the revision is unknown. Its entry
hashes identify the files exercised without proving which commit built them.
The OpenAI Responses observer imports TypeScript directly. The other seven
use compiled JavaScript. Their source hashes alone cannot identify that code.

## Directories

Start with a replay in the relevant directory. Its comparator and tests
live beside it. Follow the same directory name under [tools/](tools/) for
the observer. Shared Pi preparation, release verification and Rust probe
support live here. Stable inputs stay in [fixtures/](fixtures/).

| Directory | What it exercises |
|---|---|
| [agent/](agent/) | Agent dispatch, history, tools, authorization, cancellation and cleanup |
| [streaming/](streaming/) | Chat streams, argument parsing, transcript, context and overflow |
| [providers/](providers/) | Provider requests, routing, terminal events and usage |
| [codex/](codex/) | Codex transport, continuation, reconnects and WebSocket frames |
| [auth/](auth/) | Credential resolution, OAuth, Radius and Copilot profiles |
| [catalog/](catalog/) | Model catalogs, classification, images and lookup |
| [hosts/](hosts/) | First use, lazy dependencies, deferred results and host behavior |
| [sdk/](sdk/) | Package exports, schemas, CLI, TLS and candidate profiles |
| [lifecycle/](lifecycle/) | Lifecycle events, telemetry and historical comparisons |
| [performance/](performance/) | Benchmarks, session retention and soak tests |

Run the file by its path from the repository root. For example, use
`python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_tool_schema.py --help`.
For focused unit tests, keep the discovery root below and change the
filename pattern to select the desired test.

## Checks

Run from the workspace root. The Python suite includes the Rust driver test.

```powershell
python -B scripts/pi-sdk-conformance/differential/tools/test_acceptance_materials.py -v
node --experimental-import-meta-resolve --test scripts/pi-sdk-conformance/differential/tools/test_inspect_acceptance_materials.mjs scripts/pi-sdk-conformance/differential/sdk/test_tls_migration.mjs
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p "test_*.py" -v
```

The driver test builds once through the shared Cargo-cache wrapper, then runs
the compiler-reported executable with a separate watchdog. Provider credentials
and proxy variables are not inherited by either runtime probe. Cargo builds
retain their own normal environment and shared incremental cache.

## Builtin provider routes

`providers/replay_builtin_routes.py` compares the public Pi 1.6.1 factories with Rust
`register_builtin` using the compiler-reported `external_sdk` executable.
The fixture selects one published record per provider, operation, API and
base URL. The SDKs send actual HTTPS requests through a loopback CONNECT
server with a locally generated CA. The server keeps the original authorities
and paths and serves synthetic responses. Use Node 24 and OpenSSL, the pinned
release snapshot, and a new output directory.

```text
python -B scripts/pi-sdk-conformance/differential/providers/replay_builtin_routes.py --snapshot <release-evidence/pi-1.6.1> --rust-executable <external_sdk> --output <new-directory>
```

## Pi 1.6.1 TLS migration

Build the default release `tls_contract` test target and use its executable
reported by Cargo. Point the Node 24 runner at the installed Pi 1.6.1 npm
release and a new output directory.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --release --offline --locked -p opi-ai --test tls_contract --no-run
node scripts/pi-sdk-conformance/differential/sdk/replay_tls_migration.mjs local <pi-install> <tls_contract> <new-dir>
node scripts/pi-sdk-conformance/differential/sdk/replay_tls_migration.mjs verify <new-dir>/local.json
node --test scripts/pi-sdk-conformance/differential/sdk/test_tls_migration.mjs
```

The loopback peer uses the existing synthetic `tls_fixtures.rs` certificates
and a synthetic bearer key. Three rounds use a fresh process for each call.
The runner verifies successful TLS handshakes, request bodies, callback order,
stream termination and socket closure. Rejection cases verify zero model
requests. On Linux, the system-root case redirects only the child CA loader
to the fixture file. On Windows, Node's system option reads the Windows store
and the Rust system loader accepts the fixture file override.

The separate live command reads `ZHIPU_API_KEY` from the supplied file and
passes it through the standard `ZAI_CODING_CN_API_KEY` input. It runs one
default-profile call per SDK with redirects disabled. Its result records only
event metadata, HTTP status and whether the answer was `OK`.

```text
node scripts/pi-sdk-conformance/differential/sdk/replay_tls_migration.mjs live <pi-install> <tls_contract> <env-file> <new-json>
```

## Pi 1.6.1 Faux

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-ai --no-default-features --test test_support_tests --no-run
python -B scripts/pi-sdk-conformance/differential/hosts/replay_faux.py --snapshot <release>/pi-1.6.1 --rust-executable <Cargo-reported-test_support_tests> --output <fresh-dir> --rounds 3
python -B scripts/pi-sdk-conformance/differential/hosts/test_faux_replay.py -v
```

The runner compares the published Faux entry points and Rust's public
`test_support::faux`. Both sides use the same queue actions, model records,
transcripts and scripted replies. It captures factories, synthetic response
callbacks, block deltas, usage, deferred handles and cancellation. Faux calls
stay in the process. The Rust test target also exercises concurrent ready
fetches and release of a cancelled factory. The `faux-types.mts` fixture
checks the published declarations with a strict external TypeScript consumer.

### Faux Q05 performance

On one Linux host, build the minimum `opi-ai` profile in release mode. Use
the selected executable from Cargo's artifact record. Reserve one logical CPU
for both consumers and run the controller on the other allowed CPUs.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --release --offline --locked -p opi-ai --no-default-features --test test_support_tests --no-run
python -B scripts/pi-sdk-conformance/differential/performance/measure_faux_q05.py --snapshot <release>/pi-1.6.1 --rust-executable <release-test_support_tests> --cpu <id> --output <fresh-dir>
```

The [frozen settings](fixtures/faux-q05.json) select a 1,000-character ASCII
reply, a fixed chunk size of four tokens, no token-rate limit and no session
cache. Three untimed rounds check the normalized route, full output, usage,
cost, and stream events against the same expected trace. The complete consumer
reads the final outcome only. The stream consumer iterates to EOF, assembles
only the deltas and reads the final outcome. Both release per-request output.
Each concurrency has one sequential lane per outstanding request.

Each of the six combinations uses five warmup batches and 40 pairs of 1,024
requests, alternating which runtime goes first. Request latency runs from
constructing the call to obtaining the result. Throughput uses the batch's
wall time across the lanes, including output validation. The controller samples
the child process CPU clock from sending the run command to its acknowledgement,
covering both user and system time across threads, including validation,
sample assembly and framing. Imports, queue setup and sending raw samples are
outside these windows. The observer checks that all calls consumed the queue.
The scoring runner rejects timings below 100 clock units.

The scorer takes the nearest-rank p95 and p99 per batch. It computes the
Rust/Pi ratio of equal-weight mean batch statistics for each metric. A seeded,
20,000-draw percentile bootstrap resamples whole paired batches and estimates
the one-sided upper 95% bounds for latency and CPU and lower 95% bounds for
throughput. The [configured Q05 limits](fixtures/faux-q05.json)
apply independently to all 24 bounds. The output directory contains the
release and executable identities, both preflight traces, all warmup and
scored samples, and the score. Exit 1 records an unmet budget. Invalid runs
exit 2. Use `--preflight-only` to recheck traces without performance scoring.

### Q05 cold start and peak RSS

Prepare a working directory on the same native Linux filesystem as the pinned
Pi install. Copy [the external consumer](tools/cold-start-consumer/Cargo.toml)
and its source into a `consumer` subdirectory. Replace `@OPI_AI@` with the
absolute path to `crates/opi-ai`. Seed the consumer with the workspace
`Cargo.lock` and resolve its slice with
`cargo metadata --offline --all-features --format-version 1 --manifest-path <bench>/consumer/Cargo.toml`.
Use the same persistent Cargo target for each build. Copy the executable
reported by Cargo to `<bench>/minimum`, `<bench>/single` or `<bench>/full`
before building the next configuration. The minimum uses no consumer feature.
The other two add `--features single` or `--features full` respectively.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- build --release --offline --locked --manifest-path <bench>/consumer/Cargo.toml
```

Copy [the Pi observer](tools/performance/observe_cold_start_q05.mjs) as `<bench>/observe.mjs`,
[the launcher source](tools/performance/launch_cold_start_q05.c) as `<bench>/launch.c`,
and `crates/opi-ai/resources/catalog/providers/anthropic.json` as
`<bench>/anthropic.json`. Compile the launcher and run the observer and peer
on separate logical CPUs in a namespace with only loopback enabled.

```text
cc -std=c17 -O2 -Wall -Wextra -Werror <bench>/launch.c -o <bench>/launch
python -B scripts/pi-sdk-conformance/differential/performance/measure_cold_start_q05.py --snapshot <release>/pi-1.6.1 --bench <bench> --output <fresh-dir>
python -B scripts/pi-sdk-conformance/differential/performance/measure_cold_start_q05.py --output <recorded-dir> --regrade
```

The [policy](fixtures/cold-start-q05.json) checks three pairs per configuration
before warmup. Both consumers take only the final public SDK result. The
minimum uses local Faux. The single provider registers only the Anthropic
catalog and adapter. The full configuration registers all 43 providers and
selects the same Anthropic model. The single and full profiles use the same
loopback SSE transcript. The peer verifies the actual request and synthetic
key before scoring and checks the request count and route during scoring.

Five warmup and 32 scored pairs use a fresh process per side and alternate
which runtime goes first. Timing starts inside the native launcher just before
spawning the observer and ends on receipt of its first complete result line.
Linux `wait4` reports the observer's peak RSS through exit. For each profile,
compute the ratio of startup medians and the ratio of the largest RSS peaks.
A seeded, 20,000-draw paired bootstrap gives a one-sided 95% upper bound for
each ratio. Both bounds must be at most 1.10 for each configuration. Exit 1
records an unmet budget and exit 2 indicates invalid evidence. Use
`--preflight-only` to check behavior without collecting scored samples.

### Q05 catalog refresh

Copy the [external consumer](tools/catalog-refresh-consumer/Cargo.toml) and its
source into a scratch project. Replace `@OPI_AI@` with the absolute path to
`crates/opi-ai`. Seed the consumer with the workspace lockfile and resolve
its subset with `cargo metadata --offline --format-version 1`. Build the
observer in the persistent Cargo target with no opi-ai default features.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- build --release --offline --locked --manifest-path <consumer>/Cargo.toml
python -B scripts/pi-sdk-conformance/differential/performance/measure_catalog_refresh_q05.py --snapshot <release>/pi-1.6.1 --rust <release-observer> --output <fresh-dir>
python -B scripts/pi-sdk-conformance/differential/performance/measure_catalog_refresh_q05.py --output <recorded-dir> --regrade
```

The [policy](fixtures/catalog-refresh-q05.json) generates one shared workload
of ten custom providers with one hundred ordered chat models each.
Preflight compares the seeded catalog, writes, refresh result and model
lookup when all providers succeed, one fails, one waits for release, and
one is cancelled at the barrier. All nine peers must publish before the
held provider is released. Use `--preflight-only` to run these checks alone.

Pin the consumers and controller to distinct physical cores under Linux.
Each scored batch times 32 successful refreshes from empty in-memory
stores. Both consumers prepare the provider data before timing, retain the
results, and verify all public and stored rows afterward. The controller
reads each consumer's process CPU clock around the run command. It alternates
the runtimes for five warmup and 32 scored pairs and retains the full
preflight traces and batch measurements. The paired bootstrap uses 20,000
draws. Both Rust/Pi upper bounds for wall time and CPU must be at most 1.10.

### S04/S05 stream and resource soak

Run both soak suites on Linux. Their live observers use `SIGALRM` for timeouts.

Build the public observer under the persistent Linux Cargo target, then run
the driver against the verified Pi 1.6.1 publication in a loopback-only
network namespace. Each runtime reuses its model collection across the
whole matrix. The peer sends the same SSE frames and checks the actual
payload, authorization and session marker.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test -p opi-ai --no-default-features --features provider-openai-chat --test resource_soak --release --offline --locked --no-run
python -B scripts/pi-sdk-conformance/differential/performance/replay_resource_soak.py --snapshot <release>/pi-1.6.1 --rust <release-test-executable> --output <fresh-dir>
python -B scripts/pi-sdk-conformance/differential/performance/replay_resource_soak.py --output <recorded-dir> --regrade
```

Use `--short` for the three rounds of paired preflight and the long argument
cases. The full run adds 10,000 lifecycle requests per scenario at each of
1, 8 and 32 concurrent calls. The stop case consumes the first text delta
and releases a raw callback barrier. The unread case never polls a public
event or the result. Both check delivery of the remaining raw frames
before dropping the handle. Separate preflights drain the retained
queues and verify the complete public event sequence.

Every 1,000 requests, compare descriptor counts to the post-warmup
baseline plus peer connection release. The Pi observer tracks async
resources, abort listeners and weak references across GC turns. The Rust
observer checks live tasks, owned TCP descriptors and request callback
weak references. The long tool streams additionally retain early,
middle and final previews. Rust's preview ownership test checks the
shared parser objects directly after the parser and snapshots are
released. RSS is recorded alongside object and resource counters.

### S04/S05 transport and registration soak

Use `performance/replay_transport_soak.py` with the pinned Pi 1.6.1 snapshot, a Rust release
test executable and a fresh output directory. The driver uses the public SDKs
and isolated loopback peers. It runs three preflights before the five
10,000-call cells at each concurrency (1, 8 and 32), with checks every 1,000
calls. Set `--short` for preflights and the small ownership control. The
production phases for stop and unread leave the rest of the event queue
alone, and preflight reads the held queue after the producer finishes.

| Lane | Rust release test and features |
| --- | --- |
| `openai-responses-sse`, `azure-responses-sse`, `anthropic-messages-sse`, `bedrock-converse-stream`, `bedrock-http2`, `gemini-generate-content-sse`, `vertex-express-sse`, `mistral-conversations-sse`, `pi-messages-sse` | `transport_soak`, default features |
| `codex-responses-sse`, `codex-responses-websocket`, `codex-auto-fallback` | `transport_soak`, default features |
| `anthropic-single-feature` | `transport_soak --no-default-features --features provider-anthropic` |
| `faux-minimal` | `local_resource_soak --no-default-features` |

Build with the repository's persistent target. Pass the reported executable
from the Cargo output to the driver.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --release --offline --locked -p opi-ai --test transport_soak --no-run
python -B scripts/pi-sdk-conformance/differential/performance/replay_transport_soak.py --snapshot <pi-1.6.1> --rust <executable> --lane codex-auto-fallback --output <new-folder>
python -B scripts/pi-sdk-conformance/differential/performance/replay_transport_soak.py --regrade --output <new-folder>
```

Bedrock uses explicit synthetic signing material and isolated empty AWS profile
files. The HTTP/2 lane generates a loopback CA and checks ALPN, stream closure,
and the cold, warm and dropped-client resource states. Run that lane with
OpenSSL available. The minimal lane also replaces the same provider repeatedly,
rotates distinct provider IDs, and observes serialized deferred handles with
pending values, pending factories, completed results and cancelled jobs.

### S04 default session retention

Use the verified Pi 1.6.1 publication and a Rust release observer on the same
loopback host. Each SDK keeps one Faux provider and one Codex namespace
throughout the exercise. The peer checks real WebSocket upgrades, SSE
requests, full and incremental input, and completed Close exchanges.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test -p opi-ai --test openai_codex_responses --release --offline --locked --no-run
python -B scripts/pi-sdk-conformance/differential/performance/replay_session_retention.py --snapshot <release>/pi-1.6.1 --rust-executable <release-test-executable> --output <fresh-dir>
python -B scripts/pi-sdk-conformance/differential/performance/replay_session_retention.py --regrade <recorded-dir>
python -B scripts/pi-sdk-conformance/differential/performance/test_session_retention.py -v
```

The script creates 10,001 Faux prompt keys, 96 pooled Codex sessions and
1,025 Codex fallback keys. It asserts event order, usage, live socket membership
and reconnect payloads on either side of cleanup, capacity and expiry. The
logical clock advances with real loopback I/O still in use. Separate Rust tests
observe proactive cache expiry without another read and retry a Close with a
withheld acknowledgement. The recorded Pi contract includes its unbounded
default Faux and fallback state and its separate Codex debug reset.

## Record a new candidate

Use a new `--output` path for the freezer and every replay, including
the OpenAI Chat response-observer comparison.
The freezer is offline and verifies the saved raw catalog against its pin.
It inventories dist/source data, resolves nested dependencies from the actual
AI importer and distinguishes internal validity from pinned identity. Use
`--snapshot` to bind an isolated upstream candidate. The default upstream tree
is `.pi/pi-1.5.0` under `--repo`, which identifies the Rust workspace. Set
`$snapshot` to the isolated candidate and `$scratch` to a writable directory
outside the workspace. Run from the repository root.

```powershell
python -B scripts/pi-sdk-conformance/differential/tools/freeze_acceptance_materials.py `
  --repo . `
  --snapshot "$snapshot" `
  --output "$scratch/materials.json"

python -B scripts/pi-sdk-conformance/differential/lifecycle/run_lifecycle_differential.py `
  --repo . `
  --materials "$scratch/materials.json" `
  --output "$scratch/lifecycle.json"
```

Use a fresh schema-v3 materials manifest. It records the absolute upstream path
and hashes the files and trees at that location. The runner takes the upstream
path from `--materials` and checks the manifest bytes and material identities
before and after replay. Manifests that bind the archived tool paths remain
records of the original runs. Freeze a fresh manifest with the current tools
before replaying. The runner records three repetitions of each TypeScript case
and fails on inconsistent observations. Receipts retain build identity, exact
commands, stdout/stderr, raw traces and comparisons.

## Agent source replays

Use a trusted local Pi tree at the requested revision. Choose the closest
caller boundary below and reuse the same prepared build across replays.
The examples use local peers or in-process fixtures and synthetic credentials.
Source builds cannot establish npm release contents or the full export set.

| Behavior | Runner | Example selection |
|---|---|---|
| [Tool declarations](#pi-161-agent-tool-declarations-and-custom-apis) | `agent/replay_agent_public.py` | `--case dynamic` |
| [API dispatch and declarations](#pi-161-shared-agent-and-ai-call-paths) | `agent/replay_agent_ai_shared.py` | `--case forward` |
| [Parallel result order](#pi-161-agent-history-and-request-options) | `agent/replay_agent_history_options.py` | `--case parallel-chat` required for source |
| [Estimate and recovery](#agent-context-and-overflow) | `agent/replay_agent_context_overflow.py` | `--case chat-length-at-clamp` |
| [Arguments and authorization](#agent-tool-arguments-authorization-and-schema-projection) | `agent/replay_agent_tool_schema.py` | `--case openai-chat-sse/deny` |
| [Streaming arguments](#pi-161-agent-and-sdk-partial-json) | `agent/replay_agent_partial_json.py` | `--case openai-responses-sse/done-invalid` |
| [Deferred results](#pi-161-agent-and-sdk-faux-deferred-results) | `agent/replay_agent_faux_deferred.py` | Run the complete in-process lifecycle |
| [Strict tools and cleanup](#pi-161-agent-and-sdk-strict-tool-session-cleanup) | `agent/replay_agent_strict_cleanup.py` | `--case bedrock-agent-retry` |
| [Compatibility calls](#pi-161-agent-and-sdk-compatibility-calls) | `agent/replay_agent_compatibility.py` | `--case anthropic-selection` |

For streaming arguments and tool authorization, list the available cases
before preparing Pi or building Rust. Run `--list-cases` alone.

```text
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_partial_json.py --list-cases
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_tool_schema.py --list-cases
```

Cases appear in fixture order. Each line gives an exact `--case` ID, a tab
and its entry points. `SDK` calls the SDK directly. `Agent` starts at the Agent.
`SDK,Agent` selects both variants with one ID. For example,
`openai-chat-sse/coercion` exercises the Agent alone and
`openai-responses-sse/done-invalid` exercises both. The list describes
available inputs. Only a replay can establish behavior on a specific target.

Prepare once in a fresh directory outside the source. The preparer copies
build inputs, verifies Pi's catalog pin, runs npm ci with lifecycle scripts
disabled and compiles the workspace's telemetry, schema, AI and Agent
packages. Preparation needs the locked dependency cache or registry access.
Pass `--catalog <models.all.json>` to use a local pinned catalog instead of
downloading it. Use a trusted source because its build tools execute locally.
The original tree is left untouched. A clean Git checkout records HEAD and
input digests. For an unpacked or modified tree the commit remains unknown.
Check the recorded version and source path against the requested target.

```text
python -B scripts/pi-sdk-conformance/differential/pi_source.py <pi-source> <new-build>
```

Follow the [Cargo cache lifecycle](../../../.agents/skills/_shared/references/cargo-cache-lifecycle.md)
to select and inspect the persistent target. From the first command's
compiler output take the executable for the agent_event_contract test.
Capture the second command's JSON lines as UTF-8.

```text
python scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-agent --test agent_event_contract --no-run
python scripts/opi-cargo-cache.py run --target <target> -- build --release --offline --locked -p opi-agent -p opi-ai --lib > <cargo-jsonl>
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_public.py --source-build <new-build> --test-binary <agent_event_contract> --output <new-declarations>
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_history_options.py --source-build <new-build> --case parallel-chat <cargo-jsonl> <new-parallel>
```

The other Cargo log runners use the same argument order as the parallel
example. These two runs check streaming argument handling and tool
authorization with separate fixtures.

```text
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_partial_json.py --source-build <new-build> --case openai-chat-sse/coercion --case openai-responses-sse/done-invalid <cargo-jsonl> <new-partial>
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_tool_schema.py --source-build <new-build> --case bedrock-converse-stream/allow --case openai-chat-sse/deny <cargo-jsonl> <new-tools>
```

Repeat `--case` for exact selections in fixture order, except for the single
parallel case. The streaming runner includes both SDK and Agent variants
where available and always checks the parser utilities during verification.
Strict and compatibility cases keep the whole session group, including its
cleanup steps. Omit the filter for full coverage and all negative controls.
A selection runs just the controls applicable to those cases.

Source runs verify by default. For a capture use `--observe-only` with
`--rounds 1` for declarations, deferred results, strict cleanup or compatibility,
and `--repeat 1` for other runners. Use a new directory for verification.
Inspect the exit code, the case list and each runner's comparison output.
A passing check can include deliberate differences in authorization,
redaction, request count or lifecycle. Check the recorded traces before
claiming identical behavior.

For streaming arguments, compare the per-side request and execution counts
in `graded.json`. Use `cases.json` and `round-1.json` to trace a difference
to its case and entry point. The [streaming comparator](agent/compare_agent_partial_json.py)
allows different outcomes for unfinished tool blocks and terminal backfill.
For tool authorization, inspect `retained` alongside `defects` in each
`comparison-<round>.json`.

For the six runners covering shared API dispatch, tool arguments,
streaming arguments, deferred results, cleanup and compatibility, the
positional release path in the detailed examples is equivalent to
`--snapshot <release-evidence/pi-1.6.1>`. Keep `--verify` on the shared API
and tool schema release commands. The older release invocation without
that flag only records observations or diagnostics.

Each replay checks the prepared workspace links, source, lock and compiled
output. Use a fresh build after a change. The declaration replay compares
history, events and sent declarations, normalizing volatile timing and
representation differences. The parallel replay delays A until B completes,
checks the B/A notifications and A/B result messages, history and next
request, then reverses each order separately to test the comparator.

To run just one declaration case, add `--case dynamic` or
`--case pending-and-continue` to the first replay. Repeat `--case` to select
both. For either replay, replace `--source-build <new-build>` with
`--snapshot <release-evidence/pi-1.6.1>` to check the same case against the
pinned release. Keep the case selection explicit when switching materials.
The release defaults include custom APIs for declarations and the full AI
and Agent suites for history. Source builds support the two declaration
cases and require `--case parallel-chat` for history. The old positional
`<new-build> <cargo-jsonl> <new-parallel> --parallel-only` command still works.

The declaration and history runners write paired observations to
`report.json`. For a quick capture add `--observe-only` and optionally
`--rounds 1` for declarations or
`--repeat 1` for history. A capture has no verdict. For verification use
a fresh output path, omit `--observe-only` and check the exit code and
`verification.json`. Declaration verification writes this file after all
checks pass. Parallel verification requires at least three rounds, no
differences and both order mutations detected. The historical `--before`
mode checks known differences on the old declaration candidate only.

## Pi 1.6.1 Agent tool declarations and custom APIs

Build the Agent event integration test with the persistent Cargo target.
Use the test executable reported in the compiler output.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-agent --test agent_event_contract --no-run
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_public.py --snapshot <release-evidence/pi-1.6.1> --test-binary <agent_event_contract> --output <new-directory> --rounds 3
python -B scripts/pi-sdk-conformance/differential/agent/test_agent_public_replay.py -v
```

The runner checks the fixed npm packages and source bytes. A loopback peer
records the two model request bodies. Each streamed block waits for the Agent
subscriber before the peer writes the next one. The report includes histories,
event payloads, and the exact model and replayed assistant API identities. The
old candidate can be replayed with `--before`.

## Pi 1.6.1 shared Agent and AI call paths

Build the ordinary SDK release libraries and keep the Cargo JSON output.
Run the same commands in Windows and WSL with their persistent targets.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- build --release --offline --locked -p opi-agent -p opi-ai --lib > <cargo-jsonl>
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_ai_shared.py <release-evidence/pi-1.6.1> <cargo-jsonl> <new-directory> --repeat 3 --verify
```

The released Pi exports and a standalone consumer of the release libraries
use the same loopback peer. The peer records request bodies, authorization,
declaration-event acknowledgements relative to each POST, and stream
acknowledgements. The report keeps raw process outputs and histories.
Verification checks both registration orders, native and simple SDK calls,
Agent model switches with serialized history, an in-flight route replacement,
unregistered API errors, and the two declaration timing scenarios.

## Pi 1.6.1 Agent history and request options

Build the ordinary release libraries and use the recorded Cargo JSON output.
Run on Windows and WSL with their persistent targets.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- build --release --offline --locked -p opi-agent -p opi-ai --lib > <cargo-jsonl>
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_history_options.py <release-evidence/pi-1.6.1> <cargo-jsonl> <new-directory> --repeat 3
```

The runner reuses the transcript and request-utilities fixtures, peers,
and public SDK observers. Both Agents start with the same restored history
and registered definitions. A second fixture uses a barrier in tool A and
releases it from tool B's completion listener. Compare both actual POSTs
with the ordered tool results and the delivered Agent events.
The comparison also runs six mutations covering history, callback timing,
strict preflight, payload overrides, and tool completion.

## Agent context and overflow

Reuse the prepared build and release library log from
[Agent source replays](#agent-source-replays). Choose IDs from
[the Agent fixture](fixtures/agent-context-overflow.json). Repeat `--case`
to combine cases in fixture order. For example, these two Agent paths share
one direct SDK failure input.

```text
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_context_overflow.py --source-build <new-build> --case chat-explicit-restart --case chat-explicit-repeated <cargo-jsonl> <new-directory>
```

Selected runs keep the referenced histories, shared recovery inputs and
matching direct SDK requests. An anchor with `"direct": false` has no
matching SDK request. A missing required input fails selection. Omit
`--case` to include the full [context](#context-estimation) and
[overflow](#overflow) corpora and all Agent cases. For the pinned release,
replace `--source-build <new-build>` with `--snapshot <release-evidence/pi-1.6.1>`
or keep the original positional command.

```text
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_context_overflow.py <release-evidence/pi-1.6.1> <cargo-jsonl> <new-directory> --repeat 3
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p test_agent_context_overflow.py -v
```

`report.json` records the target, scope, case IDs, suites and observations.
Use `--observe-only --repeat 1` for a capture without a verdict. Verification
requires at least three paired rounds and writes `verification.json`. Any
unexpected difference returns a nonzero exit. Read the suite and case for
each difference. A direct SDK failure can coexist with matching Agent traces.
Full verification checks six deliberate mutations, including excess requests
and lost cancellation usage. Selected runs check only applicable mutations.

Check the fixture for accepted differences before claiming identical behavior.
For example, `chat-length-missing` ends with `length` and no reported usage.
The fixture expects Pi to allow recovery and Opi to stop. Both expectations
must hold for that case to pass.

The fixture supplies compacted history through public hooks or idle state
replacement. The comparison covers the original task, request bodies, output
limits, cancellation, subscriber callbacks and settled history under that
policy. It does not establish automatic compaction by the default Agent.

## Pi 1.6.1 Models dispatch

Use the `external_sdk` test executable from the persistent Cargo target.
The runner checks the installed SDK and frozen source before starting a
shared loopback peer. It keeps actual requests, ordered callbacks, events,
result identity, and unmodified process output.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-ai --test external_sdk --no-run
python -B scripts/pi-sdk-conformance/differential/catalog/replay_models_dispatch.py --snapshot <release-evidence/pi-1.6.1> --rust-executable <external_sdk> --output <new-directory>
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p test_models_dispatch_replay.py -v
```

The report distinguishes intended protected-header rejection, early wire
validation, and equivalent single-text encodings from unexpected differences.

## Pi 1.6.1 SDK compatibility and utility entries

`sdk/replay_entry_behavior.py`, `streaming/replay_transcript.py` and `streaming/replay_request_utilities.py`
check the exercised modules and behavior without reading historical documents.
To check the exact symbol sets for those modules, supply `--entry-map <release.tsv>`
from an independent inventory for the matching release. The TSV needs
`package`, `export` (such as `./compat`) and `observed_npm_runtime_symbols`
(comma and space separated). The `exportCheck` field records the scope and,
when supplied, the inventory digest. A scenario only covers its selected modules.

Build the two Rust tests through the persistent Cargo target. Use the
`external_sdk` executable reported by Cargo and the log that binds
`oauth_radius` to its features and executable. Each replay writes to a fresh
output directory.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-ai --test external_sdk --test oauth_radius --no-run
python -B scripts/pi-sdk-conformance/differential/sdk/replay_entry_behavior.py --snapshot <release-evidence/pi-1.6.1> --rust-executable <external_sdk> --output <new-directory>
python -B scripts/pi-sdk-conformance/differential/auth/replay_radius_callback.py --snapshot <release-evidence/pi-1.6.1> --cargo-log <build-log> --output <new-directory> --rounds 3
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p test_entry_behavior_replay.py -v
```

The peer receives both SDKs' actual requests and supplies the same synthetic
responses. The report keeps export names, requests, callback phases, finish
and retry decisions, Unicode boundaries, timer cancellation and HTML
observations. The Radius test additionally checks response headers and waiting
through token exchange. To check the published declarations, copy
`fixtures/entry-behavior-types.mts` into a new probe directory next to the
frozen consumer's `node_modules` and run the pinned TypeScript compiler with
`--module NodeNext --strict --skipLibCheck --noEmit`. The probe checks
successful imports and expected diagnostics.

## Pi 1.6.1 transcript conversion and replay

The shared transcript fixture exercises the three published conversion
subpaths and actual loopback requests from Pi and Rust `Models`. It covers
Chat Completions, Responses, Anthropic Messages and Gemini GenerateContent.
The peer records actual HTTP bodies with ordered messages, blocks and tool
history. Each SDK records credential resolution, callbacks, results and
preflight failures.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test --offline --locked -p opi-ai --test external_sdk --no-run
python -B scripts/pi-sdk-conformance/differential/streaming/replay_transcript.py --snapshot <release-evidence/pi-1.6.1> --rust-executable <external_sdk> --output <new-directory>
```

The Rust executable runs the ignored
`paired_transcript::observe_pi_1_6_1_transcript` selector explicitly. The
report keeps both public projections, all HTTP requests including original
IDs, and the order of authentication, payload and response callbacks. The
comparison admits the recorded text shorthands, stable association-preserving
Anthropic ID rewrite, missing-result wording and preflight decisions.
`fixtures/transcript-types.mts` probes the installed Pi declarations under
TypeScript `--strict --noEmit`.

## Pi 1.6.1 request utilities

`fixtures/request-utilities.json` exercises `api/simple-options` and both
header converters, the short hash, `StringEnum`, and UUIDv7. It sends the
same Chat Completions, Responses and Anthropic Messages inputs from the
published Pi SDK and the public Rust SDK to isolated HTTP peers. The
comparator checks option defaults, callback inputs, wire bodies and headers,
advisory retry delays, duplicate fields, and callback ordering at each
failure boundary. The snapshots retain both SDKs' original observations.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test --offline --locked -p opi-ai --test external_sdk --no-run
python -B scripts/pi-sdk-conformance/differential/streaming/replay_request_utilities.py --snapshot <release-evidence/pi-1.6.1> --rust-executable <external_sdk> --output <new-directory>
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p test_request_utilities_replay.py -v
```

The installed TypeScript declarations are checked with
`fixtures/request-utilities-types.mts` in a consumer directory resolving the
pinned installed packages. The Rust driver compiles against `opi_ai`'s
public types and runs the exact ignored test
`paired_request_utilities::observe_pi_1_6_1_request_utilities`.

## Context estimation

To compare source behavior, replace `--snapshot <release-evidence/pi-1.6.1>`
below with `--source-build <new-build>` from
[Agent source replays](#agent-source-replays). Only the pinned release
checks the published export set.

`fixtures/context-estimate.json` covers all five functions in
`@earendil-works/pi-ai/utils/estimate`. It compares public results for text,
images, system messages, tool declarations and arguments, cache counters and
timestamped history. The request cases call Chat Completions, Responses and
Anthropic Messages through both public SDKs. They capture the output limit and
model-facing history. The follow-up calls reuse replies returned by both SDKs
after usage reporting, no usage, rejection, a truncated stream or cancellation.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test --offline --locked -p opi-ai --features builtins --test external_sdk --no-run
python -B scripts/pi-sdk-conformance/differential/streaming/replay_context_estimate.py --snapshot <release-evidence/pi-1.6.1> --rust-executable <external_sdk> --output <new-directory>
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p test_context_estimate_replay.py -v
```

The Rust driver selects
`paired_context_estimate::observe_pi_1_6_1_context_estimate`.
`fixtures/context-estimate-types.mts` checks the npm declarations from a
consumer directory with the pinned install on its resolution path. The
replay stores the original payloads and typed values so equivalent request
forms and explicit usage defaults can be checked separately.

## Overflow

For a prepared [source build](#agent-source-replays), replace
`--snapshot <release-evidence/pi-1.6.1>` with `--source-build <new-build>`.
Compare diagnostic decisions with and without a window and whole-call retry
classification. A retry classification alone does not prove a second request.
The source comparison keeps independent Rust expectations and ignores shifts
in pattern numbering. The pinned release still checks exports and pattern
order. The `opencode-decoded-body` input comes from the OpenCode Go example
in Pi 1.10.0 `packages/ai/src/utils/overflow.ts`.

`fixtures/overflow.json` probes the three public functions in
`@earendil-works/pi-ai/utils/overflow`, including all 27 pattern entries in
the Pi 1.6.1 release. It checks provider diagnostics, cache buckets and
the length and unknown-usage boundaries. Both public SDKs send requests to an isolated
loopback peer for Chat Completions, Responses, Anthropic Messages, Gemini,
Mistral and Bedrock. The replay stores original requests, callback order,
terminal events, usage, safe failure categories and socket closure.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test --offline --locked -p opi-ai --features builtins --test external_sdk --no-run
python -B scripts/pi-sdk-conformance/differential/streaming/replay_overflow.py --snapshot <release-evidence/pi-1.6.1> --rust-executable <external_sdk> --output <new-directory>
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p test_overflow_replay.py -v
```

The selected Rust test is `paired_overflow::observe_pi_1_6_1_overflow`.
Compile `fixtures/overflow-types.mts` with TypeScript in strict mode from a
consumer directory that resolves the pinned npm install.

## Pi 1.6.1 Copilot headers

`fixtures/copilot-headers.json` runs all three public helpers and sends
synthetic Copilot requests through Chat Completions, Responses and Messages.
The comparison checks temporal system handling, vision from a user or tool
result, catalog identity, header precedence, session affinity, authentication,
callback order, response terminals and the sent bodies. The published OAuth
fixture resolves a synthetic account origin, which its fetch maps to loopback.
The Rust credential supplies the corresponding explicit loopback base.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test --offline --locked -p opi-ai --test external_sdk --no-run
python -B scripts/pi-sdk-conformance/differential/auth/replay_copilot_headers.py --snapshot <release-evidence/pi-1.6.1> --rust-executable <external_sdk> --output <new-directory>
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p test_copilot_headers_replay.py -v
```

The selector is `paired_copilot_headers::observe_pi_1_6_1_copilot_headers`.
Compile `fixtures/copilot-headers-types.mts` in a consumer directory linked
to the pinned npm install. A comparison difference exits 1 after writing
the HTTP and SDK traces. A failed probe or invalid input exits 2.

## Pi 1.6.1 Mistral

Use the `external_sdk` executable reported by the Cargo cache wrapper.
The replay checks the pinned npm package and source, then runs a loopback
peer for the native Conversations API and the explicit Chat compatibility
route. The peer records actual POSTs and confirms closure while each client
is still running. The output preserves raw callbacks, wire bodies, stream
events, results and typed Rust errors.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-ai --test external_sdk --no-run
python -B scripts/pi-sdk-conformance/differential/providers/replay_mistral.py --snapshot <release-evidence/pi-1.6.1> --rust-executable <external_sdk> --output <new-directory> --rounds 3
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p "test_mistral*.py" -v
```

## Pi 1.6.1 Pi Messages

Use the Cargo-reported `external_sdk` executable. The replay runs the published
direct, lazy, registered and Radius SDK calls against a loopback gateway.
The peer gates the final tool arguments on receipt of the preview. For
cancellation, it holds the response open and reports whether the connection
closed while the client was still running.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-ai --test external_sdk --no-run
python -B scripts/pi-sdk-conformance/differential/providers/replay_pi_messages.py --snapshot <release-evidence/pi-1.6.1> --rust-executable <external_sdk> --output <new-directory> --rounds 3
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p "test_pi_messages*.py" -v
```

The Rust selector is `paired_pi_messages::observe_pi_1_6_1_pi_messages`.
Compile `fixtures/pi-messages-types.mts` in a consumer directory linked to
the pinned npm install. The report retains the actual request and raw frame
order, terminal metadata, typed Rust failures and closure checks. A
comparison difference exits 1. Invalid inputs or a failed probe exit 2.

## Pi 1.6.1 standalone AI CLI

Use the npm package's declared `pi-ai` bin and Cargo's `opi-ai` executable.
Each case uses a fresh current directory and isolated environment. The replay
captures raw stdout and stderr, process status, OAuth loopback requests, and
credential file outcomes. It compares browser authorization queries while
accounting for generated challenge, state, device and callback values.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --locked --offline -p opi-ai --bin opi-ai
python -B scripts/pi-sdk-conformance/differential/sdk/replay_ai_cli.py --snapshot <release>/pi-1.6.1 --rust-executable <opi-ai-binary> --output-dir <fresh-dir>
python -B scripts/pi-sdk-conformance/differential/sdk/test_ai_cli_replay.py
```

The replay uses a loopback Kimi device endpoint and an OpenRouter callback
denial. It returns 1 for a difference outside the recorded behavior and 2
for a bad input or a failed probe. On Linux, select an output directory
on a filesystem that honors POSIX file permissions to verify mode `0600`.

## Pi 1.6.1 image generation and classifiers

Build the `external_sdk` test binary through the persistent target, then call
the replay with the frozen release's `pi-1.6.1` source directory. The script
uses the absolute `executable` reported for `external_sdk` by Cargo.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test --offline --locked -j 3 -p opi-ai --test external_sdk --no-run
python -B scripts/pi-sdk-conformance/differential/catalog/replay_image_classifiers.py --snapshot <release>/pi-1.6.1 --rust-executable <external_sdk-executable> --output-dir <fresh-dir>
python -B scripts/pi-sdk-conformance/differential/catalog/test_image_classifiers_replay.py -v
```

The published Pi imports and the Rust public `Models` entry points use one
loopback listener with synthetic credentials. For each caller the trace
includes actual request headers and bodies, payload and response callback
order, status and retry timing, socket release and the complete public result.
The classifier peer can release a response body only after its headers were
observed and records when a fallback timer released it. For llama.cpp, compare
independent tokenization and template requests within each completion's setup
group and preserve the raw arrival order in the trace. The report records
expected Rust result differences and uses exit 1 for new differences or exit
2 for invalid inputs or a failed probe.

### Pi 1.6.1 OpenRouter image catalog

Use the locked coding-agent installation and the Cargo-reported optimized
`opi_coding_agent` library test executable. The replay uses the published
OpenRouter factory through the SDK and the ordinary product registry or harness.
Both runtimes use a loopback HTTP peer and synthetic credentials.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test --release --offline --locked -j 3 -p opi-coding-agent --lib --no-run
python -B scripts/pi-sdk-conformance/differential/catalog/replay_openrouter_image_catalog.py --snapshot <release>/pi-1.6.1 --pi-archive <coding-agent.tgz> --pi-install <locked-product-install> --rust-executable <opi_coding_agent-test-executable> --rounds 3 --output <fresh-dir>
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p '*image*replay.py' -v
```

Each round checks all 74 release records through both entry points. The peer
captures ordered request parts, response bodies, errors and held-socket
closure. The report records provider results and TCP cleanup separately. A Pi
held-body socket that reaches the peer deadline after `aborted` is counted
separately. A Rust timeout or a terminal that requires the peer to close the
socket fails verification. The response cases also check empty success,
malformed JSON, retained partial results and JSON served as `text/plain`.
The full run verifies the three Pi rounds before starting Rust.

### Pi 1.6.1 OpenRouter product login and profile

Use the locked Pi coding-agent installation and the two Cargo-reported release
executables. The Rust `opi` test drives the production listing and RPC cores.
The library test runs the normal TUI, login presenter, browser callback and
model picker with loopback endpoints and a restartable synthetic keychain.
Pi runs the published CLI on a real terminal for login and uses its list and
RPC commands for migration. The Windows terminal uses `pywinpty` and checks
the listening table with `psutil`. The WSL replay uses a POSIX PTY and loopback
network namespace. Each round has isolated user and workspace directories.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test -p opi-coding-agent --release --offline --locked --lib --bin opi --no-run
python -B scripts/pi-sdk-conformance/differential/catalog/replay_openrouter_product.py --snapshot <release>/pi-1.6.1 --pi-install <locked-product-install> --pi-archive <coding-agent.tgz> --output <fresh-pi-dir> --side pi
python -B scripts/pi-sdk-conformance/differential/catalog/replay_openrouter_product.py --snapshot <release>/pi-1.6.1 --pi-install <locked-product-install> --pi-archive <coding-agent.tgz> --rust-cli <opi-test-executable> --rust-tty <opi_coding_agent-test-executable> --output <fresh-paired-dir>
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p test_openrouter_product_replay.py -v
```

Repeat Pi-only and then paired runs three times per platform. The peer records
the authorization code exchange, public shard, account query and model request
separately. Held responses let the driver observe persistence, model selection,
denials, cancellation and socket release before reopening. The paired checks
also record the old provider-only cache, the Rust account-scoped cache and the
history sent after an abort.

### Pi 1.6.1 classifier cache and product routes

The two replays use the same pinned Pi SDK. The product replay also verifies
the published coding-agent tarball and its installed classifier modules. Both
build Rust consumers from the exact Cargo-reported release libraries.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --offline --locked -j 3 -p opi-coding-agent --lib > <cargo-jsonl>
python -B scripts/pi-sdk-conformance/differential/catalog/replay_classifier_cache.py <release>/pi-1.6.1 <cargo-jsonl> <fresh-dir>
python -B scripts/pi-sdk-conformance/differential/catalog/replay_classifier_routes.py <release>/pi-1.6.1 <locked-product-install> <pi-coding-agent-tarball> <cargo-jsonl> <fresh-dir>
python -B scripts/pi-sdk-conformance/differential/catalog/test_classifier_replays.py -v
```

The cache fixture serves different label IDs at one address. It records
initial tokenizations, account and model changes, refresh, held requests,
cleanup and the next call. Each runtime has explicit expectations for the
retained cache differences. The product replay uses separate Pi and Rust
profiles, synthetic credentials, and a loopback HTTP listener. It checks
operation-qualified discovery, full JSON request bodies, retries, response IDs,
cancelled response closure and session reopen. Formal runs use at least three
rounds and the complete scenario matrix. For the additional native and lazy
protocol cases, use the image and classifier replay above with a
`--release` Cargo test build.

## Pi 1.6.1 Telemetry

Supply the Pi 1.6.1 source archive, extracted snapshot and matching published install.
The runner checks the published packages, locks, and the source paths used by
the probes. Build the Rust examples with the persistent Cargo-cache wrapper.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- build --offline --locked -p opi-ai --example lifecycle_differential
python -B scripts/opi-cargo-cache.py run --target <target> -- build --offline --locked -p opi-telemetry --example memory_differential
python -B scripts/pi-sdk-conformance/differential/lifecycle/replay_telemetry.py model-error --snapshot <release-evidence/pi-1.6.1> --rust-driver <lifecycle_differential> --output <model-error.json>
python -B scripts/pi-sdk-conformance/differential/lifecycle/replay_telemetry.py memory --snapshot <release-evidence/pi-1.6.1> --rust-driver <memory_differential> --output <memory.json>
```

The model cases inject a first chunk event fault or a result attribute fault
while the controlled provider is set up to fail after a text delta. The memory
case follows the same parent and links through the settled store and renderer.
The runner checks recording times before replacing them and the generated IDs
with fixed values for the text comparison. It also transfers serialized carriers
in both directions between independent Pi and Rust processes.

### Pi 1.6.1 Telemetry testing

Build the `adapter_conformance` test binary in the requested profile. Use
`--no-default-features` for `core` or `--features tracing` for `tracing`.
Pass the executable from Cargo's artifact output and a fresh output directory.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-telemetry --no-default-features --test adapter_conformance --no-run
python -B scripts/pi-sdk-conformance/differential/lifecycle/replay_telemetry_testing.py --snapshot <release-evidence/pi-1.6.1> --rust-driver <adapter_conformance-binary> --profile core --output <new-directory>
```

The replay imports the published package root and `./testing` and runs the
exact ignored Rust observer. Each round compares the 14 suite cases, the
fixture faults and the open and settled recorder snapshots. It verifies
cleanup order and retained fault causes, and aligns generated scope IDs and
numeric ID bases before comparing the recorded span graphs. The summary
records the assertions and the hashes of each raw pair.

### Pi 1.6.1 Telemetry public contracts

Use the same frozen install and a new output directory for each platform and
profile. The runner links an external consumer to the non-test optimized
libraries in the Cargo JSON report. Redirect the wrapper's stdout to preserve
that report. The tracing profile also uses the two ordinary release examples.

```text
build --release --offline --locked -p opi-telemetry --no-default-features --lib
build --release --offline --locked -p opi-telemetry --features opi-telemetry/tracing --example memory_differential -p opi-ai --example lifecycle_differential
python -B scripts/pi-sdk-conformance/differential/lifecycle/replay_telemetry_public.py --snapshot <release-evidence/pi-1.6.1> --cargo-json <build-report.jsonl> --profile <core-or-tracing> --output <new-directory>
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p test_telemetry_public_replay.py -v
```

Each of the three rounds checks actual npm import resolution, rendering,
cursor continuation and malformed inputs, clock invariants, and direct
backend failures. It exchanges stored error records between the two
renderers. The paired host fixture flushes a real local file before returning
its snapshots, then closes it even when the fixture returns an error. Rust
also drops the fixture during a pending flush or close. The tracing profile
replays the §15 memory fixture and the controlled Models success, failure and
cancellation observations, including source cleanup and host diagnostics.
The declaration fixture `fixtures/telemetry-public-types.mts` compiles in a
scratch consumer with the verified published Telemetry package and the
source lock's TypeScript toolchain. Use `--strict --noEmit --target ESNext
--module nodenext --moduleResolution nodenext`. Removing its four
`@ts-expect-error` comments must yield four errors at the intended calls.

## Interpretation

- `FAIL` / exit 1: actual mismatch or failed probe. Known source-tail failures
  remain failures even when other material gates are blocked.
- `BLOCKED_WITH_RECORDED_OBSERVATIONS` / exit 2: observations were recorded but
  required material provenance is unresolved.
- `DIFFERENCES_REQUIRE_DECISION` / exit 0: the replay detected differences.
  Review the case comparisons and the caller impact before claiming agreement.
- `SHARED_OBSERVATIONS_PASS` / exit 0: the recorded checks passed in every
  case and the replay reported zero differences.
- Stale/changed materials stop replay or invalidate its result.

## Retained partials

The [partial replay](streaming/replay_partial_aliases.py) compares gated OpenAI Chat and
Faux events against a sealed `partial_aliases` Rust test executable. Build the
test with `test -p opi-ai --test partial_aliases --no-run --locked --offline`
through the shared Cargo-cache wrapper. Preserve the executable reported by
Cargo and its SHA-256. Supply matching sealed materials, local Pi Git repository,
executable, SHA-256 and a new evidence path to the replay. The program
verifies the original lock and compiled Pi tree, checks each selected source
against the pinned Pi Git revision, and records three runs per side. The
[alias sample](fixtures/regressions/partial-aliases.json) retains the earlier
Chat order. The live Rust alias test follows the repaired order.

## OpenAI Chat interleaving

The [interleaving replay](streaming/replay_chat_interleaving.py) checks one fixture with
ordinary and whitespace-only text after a tool delta. Run
`streaming/replay_chat_interleaving.py --current-rust <openai_chat_interleaved>` with
the Cargo-reported test executable to check current event order, previews,
finish timing, final blocks and next requests against the captured Pi trace.
This single-sided regression does not execute Pi or Durable.

The historical comparison requires the original `api/openai.rs` mapper
and sealed builds from that period. Supply `--before-materials`
and `--after-materials`, their sealed Rust `--before-build` and `--after-build`
receipts, `--pi-repo`, and a fresh `--output`. Each Rust receipt identifies the
cache-wrapper command and Cargo-reported executable, the executable's SHA-256,
and the bound mapper, test and fixture hashes. The Pi snapshot and its original
lock are shared. The report retains public events, both Chat HTTP request
bodies, the Anthropic assistant payload and the frozen Durable projection.

## OpenAI Chat output limits

The [output-limit replay](streaming/replay_chat_output_limits.py) runs the same model,
messages, compatibility settings and loopback replies through native, simple
and injected-auth calls. Build `openai_chat_output_limits` through the shared
Cargo-cache wrapper with `test -p opi-ai --test openai_chat_output_limits
--no-run --locked --offline`. Supply the sealed `--materials`, the recorded
`--rust-build`, the local `--pi-repo`, and a new `--output`. The replay checks
both Chat limit field names, all 42 complete JSON bodies, resolver use, and the
result of each call.

## Lifecycle cases

`models-no-consumption` and `models-stop-consumption` compare the provider
dispatch checkpoint at public call return and at the source gate before any
consumer poll. In the second case Pi returns the outer iterator after
`start`, and Rust stops polling after `Start` while retaining the call.
Each checks one dispatch, a source terminal after gate release, source EOF
and the public result after EOF. Separate Rust example tests drop the
consumer and observe source completion.

`models-result-before-source-eof` starts observing the public result while
the source terminal is held. After the source emits `Done`, a second gate
holds source EOF. The Pi driver checks the promise state at a named event-loop
checkpoint and the Rust driver polls its pinned result future. Both release
EOF and collect the same result operation. The trace records the state at
the gate and checks the final stop reason and request identity.

`models-terminal-and-span-before-source-eof` reads public `Start` and
observes one next operation across both gates. Each driver samples an
in-memory request span while the source terminal is held and while source
EOF is held. After release, it checks actual source EOF, public `Done`,
outer EOF and the matching result. Pi awaits the delegated request span's
promise before reading the settled span. Rust uses `Recorder::spans()`
after source Drop and public EOF. The held-EOF checkpoint records terminal
readiness and span settlement.

`models-result-attribute-write-failure` injects one failed `pi.ai.request`
attribute write carrying `stop` and `usage.input`. The actual recorder
backs each test adapter, and the write hook samples source EOF at the
fault. The drivers check public `Done`, outer EOF and the matching result.
Pi records host `unhandledRejection` events and span state through a
post-fault event-loop checkpoint. Rust samples the span after execution
and records finish calls, wrapper Drop and tracing diagnostics. With this
fault, Rust reports one write failure and ends the span through the
in-memory backend. A separate Rust test also fails the finish attempt
and checks both warnings and the successful model result.

`models-first-chunk-event-write-failure` injects one failed
`pi.ai.first_chunk` event write while observing public `Start`. With the
provider terminal held, both drivers sample the next public item and the
request span. The Pi trace records iterator `return()` completion, generator
`finally`, natural EOF and source `result()` calls. The Rust trace records
natural EOF, source Drop, span completion and the tracing warning. The
comparison reports the difference in business outcome as well as source
release, telemetry and host diagnostics.
The accepted difference for this single write failure preserves the provider
outcome in Rust and reports the observer failure to the host.

`models-request-duration-histogram-creation-failure` fails creation of
`pi.ai.request.duration` once on a fresh recorder. The traces sample
dispatch and request span state at the factory fault, call boundary and
final checkpoint. Pi throws the injected error synchronously and records
zero dispatches and no request span. Rust reports a startup WARN, returns a
handle and runs the provider through source EOF, Drop and a successful
result. The initial Rust trace recorded an open span and zero finish calls.
After moving instrument creation ahead of span start, both drivers record
zero request spans at every checkpoint. The accepted difference covers
public call delivery, subsequent provider execution and the host
diagnostic for this single factory fault.

`models-request-span-start-failure` fails one `pi.ai.request` start after
four successful instrument creations. Both calls return a handle, dispatch
once and record zero request spans. Pi closes the controlled source iterator
and delivers an error from accessing `span.addEvent`. The host records the
injected start rejection and a separate `setAttributes` TypeError. Rust
reports one startup WARN and reaches natural source EOF and Drop, public
`Done` and a matching successful result. The accepted difference covers
the public business result, source exit and host diagnostics for this single
pre-dispatch span start fault.

`models-first-chunk-duration-record-failure` emits `Done` as the first
source event and fails one `pi.ai.first_chunk.duration` record after the
span's first chunk event. Both public calls deliver `Done`, outer EOF and
the matching successful result. Pi completes source iterator `return()`
and settles the request span with `stop: error`. Rust records a WARN,
finishes the span with no `stop` and keeps the first public item pending
until natural source EOF and Drop. The accepted difference covers terminal
timing, source exit, span status and attributes, duration measurements and
host diagnostics for this single typed record error on a terminal first
event.

`models-request-duration-record-failure` injects one failed
`pi.ai.request.duration` record after the real source EOF and final span
attributes. The traces check `stop` and `usage.input` at the fault and
retain source cleanup, recorded metrics, span state and host diagnostics.
Both sides deliver the successful `Done` and matching result. The original
baseline records both request spans open. The repaired replay records the Rust
span settled with one backend finish, the original stop and the original
WARN. Pi remains open at the bounded checkpoint. The accepted difference
covers span settlement and host diagnostics for this single typed fault.

`models-missing-provider` requests the same absent route on both sides.
`models-auth-setup-failure` registers a provider on each side and releases a
pre-dispatch auth resolver to the same controlled failure. The Pi probe passes
an in-memory API key to select the resolver before a store await. Each setup
case checks one error, EOF, and a final result carrying the observed failure.
Both failure messages must carry the requested provider and model. The traces
retain resolver entry timing, event and result channels, and diagnostics.

`models-deferred-wait0-pending-then-ready` calls the public fetch helper
twice with one handle and an explicit zero wait. It checks one dispatch
per call, the pending handle and ready message, and one `pi.ai.poll`
child of the caller span per call. Both sides record two duration samples per
poll and add token and cost counters only for the ready result. The
traces retain the span state and measurement names at result return and
the settled records at the following checkpoint. The replay records
the timing difference at the ungated result checkpoint.

`models-deferred-result-before-source-eof` uses one ready zero-wait
fetch with gates before source `Done` and before EOF. Both runtimes
can deliver the outcome while the source is held and the poll span is open.
Releasing EOF settles the poll and the Rust driver observes source Drop.
The earlier replay used the old Rust fetch path, which waited for source EOF,
and also exercised the early readiness path and the Durable Harness on
the original-lock snapshot.

`models-deferred-local-cancel-after-done` cancels the local fetch at
the same held EOF gate. Both backends receive the cancellation state
and their scripted source waits for the gate. Rust releases the source
and settles the poll with its cached ready result. The Pi source and
poll settle after the driver releases EOF. Both keep the remote cancel
entry unused and return the ready message on an explicit refetch with
the original handle. The comparison retains the local cleanup and poll timing
difference for cancellation after a successful cached terminal.

`models-deferred-local-cancel-before-done` cancels one zero-wait fetch
after `Start`, with the successful terminal gate still closed. The Pi
fixture observes the forwarded signal and emits an `aborted` terminal.
Pi fulfills the fetch with that message. Rust cancels the pending source
and returns a typed `Cancelled` failure carrying an `Aborted` message.
The settled poll records agree. Pi reads the source result and finishes
the span after the public await. Rust drops the source and settles the
span before returning. Both leave remote cancel unused and explicitly
refetch the ready result on the original handle. The comparison retains the typed
result channel, diagnostic and local cleanup differences and verifies
the Durable application abort path on the same Pi snapshot.

`models-deferred-remote-cancel-then-fetch` obtains a handle from the compiled
Pi Faux provider and pairs it with Rust's scripted deferred backend. Each
backend receives a pending zero-wait fetch, one explicit cancel with caller
telemetry, then one failed fetch of the same handle. The cancel emits no SDK
AI telemetry. The first replay fails on missing provider and model IDs in
the Rust error message. The repair uses the handle as the identity for a
synthesized failure before any partial. The replay compares the repaired
payload, final poll attributes, request duration and counters. The negative
control retains the missing first-chunk observation. The Durable probe
checks how the caller handles both diagnostics.

`models-deferred-auth-setup-failure` holds authentication before dispatch
for one zero-wait fetch. Each side reaches the resolver once with an open
poll span and no measurements. Releasing the gate yields the error outcome
with zero fetch or cancel dispatches. Pi records first-chunk telemetry in
both this case and the refetch after remote cancel. The repaired Rust
observer records one first-chunk event and duration sample on the first
typed failure. The comparator requires both observations. Result channels,
typed causes and diagnostics remain visible as differences.

The comparator retains the typed `AuthFailed` result and
current diagnostic as intentional differences. The pinned Durable Harness
records each diagnostic and settles the failed fetch as `unanswered/model_error`
with zero retries. The resolver 503 control retries once under either
diagnostic. The SDK and Durable receipts preserve the distinct error text.

`models-deferred-positive-wait` passes a `50` ms wait and an independent
`25` ms handle hint to a controlled backend. Each public call dispatches
once and stays pending while its backend source holds the first event.
The first release returns `deferred` with the original handle. A second
explicit call returns the ready message after its own release. The paired
case checks both settled poll records and zero remote cancel calls.

`models-deferred-handle-expiry` uses a ready job with expiry metadata and
three explicit zero-wait fetches. Just before expiry and with the Rust
clock omitted, both SDKs resolve auth, dispatch once and return the same
ready payload and settled poll measurements. At equality Rust returns a
`Config` failure before auth or dispatch. Frozen Pi forwards the handle
after auth and Faux returns the ready payload. Opi
delegates expiry by default and preserves the caller's opt-in cutoff.

`models-deferred-handle-route-mismatch` changes the provider, model and
API independently on one job handle. Pi resolves auth and dispatches each
fetch before Faux rejects it. Rust rejects each invalid handle before auth
and dispatch. The direct Rust validator returns `Unsupported` for provider
and API and `RouteMismatch` for model. The fourth fetch uses the original
handle and returns the same ready payload on both sides. The rejection
stage, result channel, diagnosis and route labels remain recorded.
A second check compares explicit cancel. Faux
accepts all three mismatched cancels and changes the original job's
state. Opi rejects them before auth and the original handle stays usable.

`models-deferred-unknown-job-id` changes only the job ID. The Rust handle
validator accepts the route and both SDKs resolve auth and dispatch the
zero-wait fetch once. Both backends report a missing job, with matching
error payload fields and settled poll measurements. The original handle
still returns the ready payload on a second explicit fetch. The result
channel, fixture cause and diagnostic remain in the raw comparison.

The frozen Durable Harness
classifies the four exact diagnostics as `model_error` with no retry or
remote cancel. Rust's public result preserves the scripted backend's
cause and its message classifies as terminal. The `Config` diagnostic
reflects the fixture's mapping of a backend job state.

The replay of both cases uses the same original-lock Pi snapshot.
The Rust provider and API mismatch rows name the missing registration
in the fetch error and poll status. The model mismatch, original handle
refetch, and complete unknown-job-ID case remain unchanged. The public Rust
contract test also checks the registration diagnostic on explicit cancel.

In `models-deferred-stream-source-cleanup`, both current public calls
deliver `Done` and public EOF with source EOF held. Background execution
releases the source and settles the poll after EOF, including when the
consumer stops after `Done` or public EOF. The current Rust trace also
checks that `result_after_cleanup()` remains pending at the gate and
that the poll settles once after the source is released.

Earlier runs recorded the older direct and started Rust
collectors. The direct collector's final `next()` waited at the source
gate. The started collector drained in the background and joined
that work before public EOF or its result.

The comparator supports those captured completion and Drop traces
alongside the current public stream observations.
Set `OPI_LIFECYCLE_DRIVER` to the current Cargo-reported executable to
run the Python subprocess tests against that build.

The result-only consumer probe runs Pi Durable against the same frozen
source snapshot. It holds the pending and ready fetch tails while the
application schedules the next poll and writes the answer. Run it with
`node --conditions=source --experimental-strip-types` followed by the probe
path and `--snapshot <path>`.

[Probe](tools/hosts/observe_deferred_result_consumer.mjs)

`models-deferred-ready-before-source-eof` reuses the result timing fixture
and calls `Models::fetch_deferred` on Rust. The comparator requires both outcomes
at the held EOF gate with the poll open, followed by source release and settled telemetry.

The deferred failure consumer probe runs the pinned Durable Harness on the
same snapshot. It exercises transient and quota errors, two overflow paths,
a provider abort and an application abort during a fetch. Use the same Node
flags and `--snapshot` argument as the result-only consumer probe. The public
Rust failure-input test emits the corresponding `CallFailure` observations
with `--nocapture`.

[Probe](tools/hosts/observe_deferred_failure_consumer.mjs)

The overflow alignment checks both diagnostics through the public predicate,
deferred failure input and whole-call retry tests. The lifecycle replay
binds the updated Rust source to the same original-lock snapshot.

The legacy provider abort control compares the preserved `Aborted` message
with the same frozen Durable observation. The Rust readiness test checks
the caller's live token and poll settlement after the held tail releases.

The retry classification proof evaluates the same diagnostic inputs with
the frozen Pi predicate and overflow gate. The Rust deferred controls read
the canonical message classification and the typed cause retry flag.

The Responses failure probe feeds the same synthetic `response.failed`
fixtures through the pinned Pi OpenAI, Azure and Codex SSE entries. Run
`node --conditions=source` followed by the probe path and `--snapshot <path>`.
The Rust wire control records the explicit whole-call decision, prepared
acquisition seal, partial message and telemetry settlement.

[Probe](tools/codex/observe_responses_failed.mjs)

The top-level SSE error probe uses the same snapshot and Node flags. It
exercises named and data-only SDK errors and the Codex field precedence.
The Rust fixtures check public failures, whole-call request counts, and
Codex WebSocket reconnect and continuation boundaries.

[Probe](tools/codex/observe_responses_error.mjs)

The Codex connection-limit probe reuses the same snapshot and flags.
The shared fixture records the sends before SSE handoff, the cached
increment and full input, the subsequent session call and the failed
POST budget. The Rust loopback controls exercise post-Upgrade acquisition
and cancellation of the active fallback.

[Probe](tools/codex/observe_codex_connection_limit.mjs)

The Codex failed-response probe replays the same nested recovery frames
as the Rust loopback test. It records the shared retry budgets, cached
input, the final failure status and the distinct outcomes after a public
text delta. Use the same Node flags and snapshot.

[Probe](tools/codex/observe_codex_failed_recovery.mjs)

The Codex terminal probe replays 16 shared frame sequences on both
transports with the same Node flags and snapshot. The paired Rust
controls exercise terminal status, usage, response identity, diagnostic
round trips, SSE release and cached WebSocket continuation.

[Probe](tools/codex/observe_codex_terminal.mjs)

The Codex WebSocket idle-input probe uses the native Node WebSocket
against a loopback peer. It batches the first terminal with its tail
and verifies the next result, raw callbacks, Ping/Pong order, and
cached input. Run it with the same Node flags and snapshot.

[Probe](tools/codex/observe_codex_websocket_idle.mjs)

The Codex WebSocket identity probe delivers the old terminal after the
peer receives the second create. It records the nested response ID,
usage, raw callback order and next-turn continuation. Run it with the
same Node flags and snapshot.

[Probe](tools/codex/observe_codex_websocket_identity.mjs)

The Codex WebSocket idle-timeout probe uses a loopback peer with continuous
Ping or Pong, silence, progress events, and a slow raw callback. It records
the Close code and reason, current terminal, and the next session route.
Run it with the same Node flags and snapshot.

[Probe](tools/codex/observe_codex_websocket_idle_timeout.mjs)

The Codex session cleanup probe reuses the idle-timeout frames with the same
snapshot and Node flags. It calls the public package cleanup export after
two sessions fall back to SSE. A healthy pooled connection controls for
cleanup scope. The Rust test awaits `Models::cleanup_session_resources`
and records the effects, next requests and results.

[Probe](tools/codex/observe_codex_session_fallback_cleanup.mjs)

The Pi 1.6.1 Codex transport replay runs the published AI SDK and Rust `Models`
against the same loopback peer script. It records upgrades, `response.create`
frames, decoded SSE POST bodies, callbacks, public events and Close exchanges.
It verifies reuse in all three WebSocket modes, reconnect after idle loss,
cached continuation recovery, bounded rejection retries, early SSE fallback,
post-output transport loss, and cancellation on WebSocket or fallback SSE.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test --offline --locked -p opi-ai --test openai_codex_responses --no-run
python -B scripts/pi-sdk-conformance/differential/codex/replay_codex_transport.py --snapshot <release>/pi-1.6.1 --rust-driver <openai_codex_responses-test-executable> --output <fresh-dir> --rounds 3
python -B scripts/pi-sdk-conformance/differential/codex/test_codex_transport_replay.py -v
```

### Codex continuation and SSE retry budgets

The replay uses the Pi 1.6.1 published AI SDK and a standalone consumer
linked to Cargo release libraries. A loopback peer scripts each WebSocket
rejection and HTTP response. Its trace includes the full decoded request,
the continuation and history items, each response status, and the Close
exchanges. Selected responses stay open until the consumer cancels.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --offline --locked -p opi-ai --lib > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/codex/replay_codex_continuation.py <release-install>/pi-1.6.1 <release-cargo-log> <fresh-dir> --rounds 3
python -B scripts/pi-sdk-conformance/differential/codex/compare_codex_continuation.py <capture-dir> <comparison-json>
```

Explicit retry limits use the public Rust prepared-call entry. The report
records its admissions for explicit SSE and verifies that a WS-family call
spends its SSE budget inside the same call. The replay supplies a synthetic
bearer and runs on loopback. WSL can use a network namespace with only
loopback enabled.

### Codex Upgrade authentication and interleaved text

The same peer also exercises successful and rejected HTTP Upgrade, managed
headers and account isolation, a native connect timeout, and cancellation before
and after Upgrade. Fragmented UTF-8 text with an intervening Ping, interleaved
text and refusal parts, a tool between text frames, and a preceding response's
late terminal test frame ownership. Each run checks both full and incremental
history, public event indexes, actual wire frames, and peer-observed release.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test -p opi-ai --test openai_codex_responses --release --offline --locked --no-run > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/codex/replay_codex_continuation.py <release-install>/pi-1.6.1 <release-cargo-log> <fresh-dir> --suite ws-frames --rounds 3
python -B scripts/pi-sdk-conformance/differential/codex/compare_codex_ws_frames.py <capture-dir> <comparison-json>
```

Use `--pi-only` to establish the published baseline without linking the Rust
consumer. The comparator checks the recorded trace hashes and rejects altered
credentials, frame indexes, continuation, history, release and terminal order.

### Codex history signatures

The same loopback peer accepts saved text signatures through each SDK's public
message type. It also returns signed text for subsequent calls to replay.
The suite checks legacy IDs, v1 phases, UTF-16 length and generated IDs, a model
switch and return, and a detour through Chat Completions. It captures complete
payload callbacks and the actual WebSocket and SSE requests. Controlled
rejections exercise recovery on a new connection, terminal errors before and
after text, and cancellation followed by full replay.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test -p opi-ai --test openai_codex_responses --release --offline --locked --no-run > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/codex/replay_codex_continuation.py <release-install>/pi-1.6.1 <release-cargo-log> <fresh-pi-dir> --suite signatures --pi-only
python -B scripts/pi-sdk-conformance/differential/codex/compare_codex_signatures.py <fresh-pi-dir> <pi-comparison-json>
python -B scripts/pi-sdk-conformance/differential/codex/replay_codex_continuation.py <release-install>/pi-1.6.1 <release-cargo-log> <fresh-paired-dir> --suite signatures
python -B scripts/pi-sdk-conformance/differential/codex/compare_codex_signatures.py <fresh-paired-dir> <paired-comparison-json>
```

The observer loads the published Chat Completions module before starting the
call deadline. Each replay runs three rounds by default. The comparer rejects
changes to item IDs, phases, history and continuation, raw rejection and event
order, and peer-observed release.

### Codex mixed WebSocket text and binary JSON

The same peer captures RFC 6455 bytes for each write, including fragments,
Ping/Pong, and packets that contain several messages. A passive Node listener
records text and Blob arrivals with the native `binaryType`. Both SDKs record
decoded provider callbacks and public events. Some writes wait for a decoded
event. Burst writes send mixed messages together to exercise Node's Blob decode
order without an artificial delay.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test -p opi-ai --test openai_codex_responses --release --offline --locked --no-run > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/codex/replay_codex_continuation.py <release-install>/pi-1.6.1 <release-cargo-log> <fresh-pi-dir> --suite mixed-ws --pi-only
python -B scripts/pi-sdk-conformance/differential/codex/compare_codex_mixed_ws.py <fresh-pi-dir> <pi-comparison-json>
python -B scripts/pi-sdk-conformance/differential/codex/replay_codex_continuation.py <release-install>/pi-1.6.1 <release-cargo-log> <fresh-paired-dir> --suite mixed-ws
python -B scripts/pi-sdk-conformance/differential/codex/compare_codex_mixed_ws.py <fresh-paired-dir> <paired-comparison-json>
```

The comparer checks text and tool item IDs, message and decode order,
empty and invalid JSON, actual history and continuation, and cancellation
both before fragment completion and after a public text delta.

### Codex proxy and saved OAuth

Pass `--product-install` and `--product-archive` to the transport replay to
run the same cases using WSS and HTTPS inside an HTTP CONNECT tunnel. The
Pi process uses its published product dispatcher. The comparison requires
exactly one tunnel per upgrade or SSE POST, no origin authorization on
CONNECT, and zero remaining tunnels after cleanup.

The extra retry replay runs the continuation matrix through the same CONNECT
proxy and published dispatcher. Supply the `chatgpt.com` fixture certificate
files from the saved-profile setup below. The proxy maps that authority to
loopback, and both consumers use the fixture CA. Run the published Pi sequence
before the paired sequence.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test -p opi-ai --release --offline --locked --test openai_codex_responses --no-run > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/codex/replay_codex_continuation.py <release-install>/pi-1.6.1 <release-cargo-log> <fresh-pi-dir> --suite connect-retry --product-install <locked-install> --product-archive <coding-agent.tgz> --fixture-tls <fixture-directory> --pi-only
python -B scripts/pi-sdk-conformance/differential/codex/compare_codex_connect_retry.py <fresh-pi-dir> <pi-grade.json> --pi-only
python -B scripts/pi-sdk-conformance/differential/codex/replay_codex_continuation.py <release-install>/pi-1.6.1 <release-cargo-log> <fresh-paired-dir> --suite connect-retry --product-install <locked-install> --product-archive <coding-agent.tgz> --fixture-tls <fixture-directory>
python -B scripts/pi-sdk-conformance/differential/codex/compare_codex_connect_retry.py <fresh-paired-dir> <paired-grade.json>
```

The verifier maps WSS Upgrade and HTTPS POST to the actual origin-side TCP
port of the corresponding CONNECT. It checks the request inside TLS, origin
authorization, both ends of each tunnel, and the first full POST after
fallback. It also covers refused CONNECT, cancellation during Upgrade or
the second SSE POST, and waits beyond the original retry deadline when
canceling a backoff. Finite SSE replies send `Connection: close` in these
fixtures. Cancellation is checked before targeted cleanup or teardown.

The saved Codex profile replay uses the published Pi `AuthStorage` and the
Rust product startup with a restartable test keychain. Its local proxy
routes the two official authorities to a synthetic TLS origin. Supply a
fixture directory with `ca.pem`, `origin.pem` and `origin-key.pem`. The leaf
must be valid for `chatgpt.com` and `auth.openai.com`. The verifier covers
saved model selection, access reuse, refresh form and storage, a revoked
grant, and an explicit CONNECT refusal before SSE. Use a network namespace
with loopback enabled where available.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test --release --offline --locked -p opi-coding-agent --lib --no-run
python -B scripts/pi-sdk-conformance/differential/codex/replay_codex_profile.py --product-install <locked-install> --product-archive <coding-agent.tgz> --ai-archive <pi-ai.tgz> --rust-driver <release-lib-test-executable> --fixture-tls <fixture-directory> --output <fresh-dir> --rounds 3
```

The same runner has an explicit, single-round access-only mode. Use
`--live-access-from <authorized-codex-auth.json> --local-proxy-port <port>
--rounds 1` in place of the fixture arguments. This reads a currently valid
access token and uses it only for `chatgpt.com` inside a verified TLS
tunnel. The returned trace contains transport and event summaries. The
runner checks that the source file stayed byte-for-byte unchanged.

When the caller stops at `Done`, Pi's forwarder continues, while the
Rust direct collector releases the unfinished source and leaves the
in-memory poll open. The Rust stop after public EOF now observes a
completed source drain. The controls compare ready result fields and
check dispatch with the original handle, zero wait and zero remote
cancels.

The Rust resumption controls drop a pending final `next()` future while
keeping the direct collector. Both `result()` and `.start()` poll the same
held tail before the EOF gate is released. The started worker also does
so after its consumer is dropped. The controls check natural EOF, source
release, one settled poll and the cached ready fields where observable.

Use `tools/lifecycle/observe_upstream.mjs --case <case> --snapshot <path>` for the raw
`lazyStream` cases `lazy-no-consumption`, `lazy-stop-consumption` and
`lazy-setup-failure-phases`. The raw construction counter measures the
`lazyStream` setup callback. The public replay measures provider dispatch
in the completion cases and resolver entry in the controlled auth failure.
The [lifecycle controls](fixtures/regressions/lifecycle-controls.json) retain the raw setup cases.

The Chat finish probes hold `finish_reason`, usage, `[DONE]` and HTTP EOF
separately. `streaming/replay_chat_finish_timing.py` checks eight matched request pairs
on sealed Rust/Pi inputs; `streaming/replay_chat_finish_consumers.py` checks a real Opi
Agent call and recorded-event projections into the frozen real Durable
Harness. Both repeat observations three times and refuse to overwrite an
existing receipt. The original verdict was **repair-required**, with
`strict_alignment=false`; passing these observation checks does not accept
the timing differences. The consumer runner rejects source drift against
the Agent build receipt before merging current observation inputs.

### Repaired Chat terminal boundary

The Pi 1.5.0 Chat timing and consumer receipts verify the historical contract:
finish/usage remain pending; sentinel or valid EOF settles; late failures
suppress tools; the peer is released at the terminal. The only accepted
block-end sequence difference in the eight pairs is cancellation: Opi
preempts queued events without synthetic ends, while frozen Pi can close
blocks during SDK abort unwind. The report retains `strict_alignment=false`
and scopes its comparison explicitly; partial aliasing is not hidden by
normalization or claimed as aligned.

To reproduce that revision, use its source-bound executable and material
manifest with `streaming/replay_chat_finish_timing.py` and
`streaming/replay_chat_finish_consumers.py`. The [early completion checkpoints](fixtures/regressions/premature-finish.json)
intentionally fail the repaired contract. The
unit suite checks that rejection, leaked responses, early tools/storage,
wrong results, cancellation ends, source drift and overwrite refusal.

### Schema corpus for Pi 1.6.1

Run `python -B scripts/pi-sdk-conformance/differential/sdk/replay_schema_corpus.py
--snapshot <pi-1.6.1> --cargo-log <cache-wrapper-log> --output <new-directory>`
from the repository root. The snapshot lives under the installed oracle root.
Use a Cargo cache-wrapper log containing one `opi-ai` library feature profile.
The runner verifies the released package, source archive and all Draft 7 and
2020-12 fixtures. Both observers read the original JSON files. The report
compares validation, ordered errors, coerced values and post-coercion errors.
It requires the pinned upstream expected failures and records numeric
representation differences by case.

### Schema draft and annotation controls for Pi 1.6.1

Use the same pinned install on Windows and WSL. Keep the cache wrapper's
stdout as `<release-cargo-log>`.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --locked --offline -p opi-ai --lib
python -B scripts/pi-sdk-conformance/differential/sdk/replay_schema_corpus.py --snapshot <release-install>/pi-1.6.1 --cargo-log <release-cargo-log> --release --draft-controls --output <new-external-directory>
```

The report gives the per-file case counts, diagnostics for the nine upstream
expected failures and the four retained numeric representation differences.
The 57 controls exercise the compile-wide draft, custom meta-schemas,
explicit format assertions, metadata and evaluation annotations. The two
observers share the fixture bytes and check the original input and the
converted value through the public validators. The runner fails on control
verdict, conversion or diagnostic mismatches and retains the traces.

### Schema number and declaration boundaries for Pi 1.6.1

Run these commands on each platform with the verified Pi release install.
Save the cache wrapper's stdout as `<release-cargo-log>`.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --locked --offline -p opi-ai --lib
python -B scripts/pi-sdk-conformance/differential/sdk/replay_schema_boundaries.py --snapshot <release-install>/pi-1.6.1 --cargo-log <release-cargo-log> --output <new-external-directory>
```

Both probes read the original Draft 7 and 2020-12 bignum fixtures and the
same declaration cases. The runner requires three identical Pi traces and
the Cargo-reported optimized Rust libraries. It records compile and check
outcomes, ordered diagnostics, coercion, the serialized values and the
binary64 bits. The Pi probe calls `parse`. The Rust probe composes `coerce`
and `errors` using the public SDK. The report identifies the existing native
integer and JSON number spelling differences.

### Schema formats and builders for Pi 1.6.1

Run on Windows and Linux with the pinned release install. Save the Cargo
cache wrapper's stdout as `<release-cargo-log>`.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --locked --offline -p opi-ai --lib
python -B scripts/pi-sdk-conformance/differential/sdk/replay_schema_formats_builders.py --snapshot <release-install>/pi-1.6.1 --cargo-log <release-cargo-log> --output <new-external-directory>
```

The probes read one expanded JSON fixture. They exercise the 21 exported
format predicates, default and explicit tables, and custom options. The
constructors produce and serialize their own declarations, and both probes
recompile the serialized JSON before comparing checks, diagnostics and
conversion. The runner requires three identical Pi traces and a Rust
release build. It records each retained case with its expected result on
both sides, including Pi's conversion of some JSON values to host bigints.

### Schema static types and host values for Pi 1.6.1

Run on each platform with Node, the native TypeScript 7.0.2 compiler from
the Pi source lock, the verified release install and the matching Cargo
toolchain. Save the cache wrapper's stdout as `<release-cargo-log>`.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --locked --offline -p opi-ai --lib
python -B scripts/pi-sdk-conformance/differential/sdk/replay_schema_static_host.py --snapshot <release-install>/pi-1.6.1 --tsc <native-tsc> --cargo-log <release-cargo-log> --output <new-external-directory>
```

The TypeScript consumer resolves the public npm declarations from a staged
install. Pass `--typebox <typebox-install>` with the locked TypeBox 1.3.27
package if the snapshot has only its runtime files. The probe compiles
positive examples, removes the negative examples' suppression comments and
checks each diagnostic. A separate run checks exact optional property types.
Rust compiles the positive consumer against the release libraries and checks
the diagnostic locations and codes for calls that cross the JSON type boundary.

Both probes read the same fixture. The Node observer creates real
`bigint`, `Uint8Array` and `undefined` values, and captures the actual
`JSON.stringify` result or exception. Rust observes the rows with JSON
declarations and inputs. The report requires three identical Pi traces and
compares check results, diagnostic order, conversion, validation after
conversion and serialization. It lists host-only inputs and the expected
differences when Pi converts a shared JSON input to a host value.

## Pi 1.6.1 provider dependencies

Use the verified `pi-1.6.1` snapshot inside the frozen release install
directory. Build and run the existing Rust tests through the persistent
Cargo target, and retain the wrapper log with its compiler artifact records.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test --locked --offline -p opi-ai --test external_sdk --test public_utilities
python -B scripts/pi-sdk-conformance/differential/providers/replay_provider_wire.py --snapshot <release-install>/pi-1.6.1 --cargo-log <saved-wrapper-log> --output <new-external-directory>
```

The replay runs the identified `external_sdk` executable three times. Each
provider test sends the Rust and Pi requests to the same scripted loopback
peer. The replay verifies the published tarballs, source archive and lock,
the selected dependency versions, the Rust executable and rlib, and the
execution count of every named test. The report retains raw traces and
records differences in the request, callback order, events and terminal.
The `public_utilities` test and the Pi utility probe both check the shared
JSON preview inputs.

The Anthropic auth matrix calls the published Anthropic provider through
Models and invokes the native protocol entry with injected subscription auth.
The peer records the Claude Code User-Agent and the `anthropic-beta` projection
after the payload hook. It also records JWT bearer grants separately from
generation, including optional IDs, token reuse, re-exchange after generation
401, and failures before generation. The cases use synthetic credentials and
store labels for presented tokens. A non-loopback HTTP federation endpoint
fails locally. The Rust test checks send counts, redaction, and header/body
placement in ordinary Cargo runs as well.

`provider_dependencies::anthropic_auth::anthropic_beta_header_options` pairs
model and call beta options, resolver transforms, and direct calls. It records
what the transform and payload hook see, then verifies the exact header value
and the number of fields received. It exercises null and empty values, raw
configured defaults after a payload edit, Latin-1, and invalid values before
and after federation exchange.

`provider_dependencies::anthropic_auth::anthropic_beta_header_sources` uses
the same fixture and selector prefix. It checks dynamic resolver options,
configured provider precedence, per-call removal, transform omission and
injected auth. A 503 followed by success verifies that retry reuses auth, the
header transform and the payload with one budget. The Pi observer supplies provider config through the auth
overlay used by the product composer. One paired case verifies Rust's early
rejection of an attempted managed-key override. The product test
`custom_provider_map::custom_anthropic_configured_beta_reaches_the_wire`
exercises the TOML configuration and actual runtime route.

`custom_provider_map::configured_auth::configured_header_templates_are_resolved_for_each_call`
loads mapped provider TOML through the product factory. With
`OPI_PI_PROVIDER_SNAPSHOT` set to the verified Pi 1.6.1 release and
`OPI_PI_CONFIGURED_AUTH_SOURCE` set to the pinned product source with its
locked dependencies installed, it runs `ModelRuntime` with the published AI
package against the same loopback peer. The test compares provider and model
auth lookups, case-insensitive header precedence, environment and credential
overlays, missing-value recovery, and the results and request counts on
Responses, Chat Completions, and Messages. The retry case supplies a budget
of one retry on each side and checks that header and payload transforms run
once. Without the paired inputs, Cargo still checks the Rust assertions.

`provider_dependencies::anthropic_auth::anthropic_messages_payload_selectors`
records how Messages moves user profile and workspace IDs from the payload
to headers. It checks header precedence and removals before the payload hook,
absent, null, empty and Latin-1 payload values, and one field per selector on
the wire. The peer verifies that the federation grant keeps its own
workspace, that invalid payload values fail before a grant, and that a 503
retry reuses the projected headers.

`provider_dependencies::anthropic_auth::anthropic_messages_output_format`
pairs the deprecated `output_format` body with the projected
`output_config.format`, including absent and null values. It checks that effort
and token budget survive, a conflict precedes header validation and sends
neither a grant nor a model request, and a 503 retry reuses the payload's
projected format and selectors. The Pi observer freezes the callback values
before handing them to the published SDK.

`provider_dependencies::anthropic_federation_transport::` runs the locked
SDK's default Fetch against the same two loopback origins as Rust. It
captures each hop's method, selected headers, synthetic-assertion presence,
client ALPN offer, negotiated HTTP version, and call outcome. The samples
exercise same-origin and cross-origin redirects, HTTPS downgrade, malformed
targets, token reuse, grant errors and generation retries. TLS uses an
explicit test CA and includes unknown roots, an expired leaf, a hostname
mismatch, and an HTTP/2-only peer. The comparison verifies the request
sequences on both sides and records Rust's endpoint and credential
protections.

`provider_dependencies::anthropic_threads::anthropic_message_threads`
replays complete session histories against the same scripted peer. It
compares the entire request body, beta header, callback order, response ID,
stop reason, text and diagnostic category. It covers incremental text and
tool results, effort changes, native tool updates, cancellation, stale
threads, unsupported endpoints, and local cleanup. Output format samples
verify the original `output_config` fingerprint, the effect of a conflict on
a matching and a nonmatching reply, and the format sent on a thread resend.
The report records the
exact hostname check, empty-ID guard, shared retry budget and error-text
redaction as retained differences.

Ordinary OpenAI Responses cases exercise the mapped route, typed
`Models::stream` with a resolver, and `Models::stream_direct` with injected
auth. Pi runs the corresponding Models methods and protocol `stream`.
The shared fixture specifies route, model and call inputs, including removals.
The comparison checks the options seen by the awaited transform, the exact
send count, field octets displayed as Latin-1 and the JSON cache fields.
Encoding errors occur after the payload callback. Transform rejection
occurs before payload. Both paths require one error terminal and zero sends.
For managed auth and configured endpoint selection the report requires each
side's expected behavior and records the difference.

For OpenCode Zen and OpenCode Go, the replay uses the published factories and
Rust's built-in registration. It checks the session header before and after the
options transform, including omissions, nullable and empty values, provider
aliases, and the raw protocol entry. Separate cases forward the exact OpenCode
host, a subdomain, and a lookalike to the loopback peer while preserving the logical authority.
The peer records each field occurrence so duplicate values fail the check.

The Anthropic Messages, Chat Completions, and Gemini cases cover both brands'
factory `stream` and `streamSimple`, resolver-backed calls, and injected-auth
protocol adapters. A Rust prepared call is paired with Pi Models `stream`.
The shared matrix checks a single POST for accepted options and zero sends for
invalid ByteStrings. Anthropic and OpenAI Chat validate the exact-spelling
overlay. Gemini folds names before validation. The test uses common catalog
records and explicit body options where the two entry points take those
options in different forms. The full catalog inventory is tracked separately.

The dynamic Responses resolver case reuses the same resolver, Models
instance, callback definitions, and loopback peer for consecutive calls.
The replay checks each call's transform input and HTTP request independently.
Other cases apply model and call overrides, nullable removals, empty and
Latin-1 values, and a transform replacement on a prepared call. The resolver
may supply editable metadata. The comparison records Pi's acceptance of an
explicit authorization override and Rust's local, redacted rejection.

The 1.6.1 replay requires the same cancellation event sequence on both
sides, including the empty or nonempty delta in an admitted frame and the
end of an open Chat Completions text block. Azure resource cases preserve
the logical authority while forwarding over loopback. Custom Azure Responses
bases, duplicate query parameters, cache keys, and affinity headers have
explicit wire expectations. The report records the Rust cache opt-out case
when Pi still generates a session key. Ordinary custom Responses cases check
cache key modes, request opt-out, absent and empty IDs, and the exact affinity
header names and values at the loopback peer. Bedrock cases compare request
IDs across both representations, including precedence and the length limit.

### SDK credential queries for Pi 1.6.1

`auth/replay_get_auth.py` runs the exact `auth_contracts` test executable reported
by Cargo. Use the following with the persistent target and an explicit
Pi 1.6.1 release snapshot.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-ai --test auth_contracts
python -B scripts/pi-sdk-conformance/differential/auth/replay_get_auth.py --snapshot <pi-1.6.1> --cargo-log <saved-cargo-output> --output <new-directory>
```

The same peer serves synthetic OAuth refreshes for the published
`Models.getAuth` and Rust `Models::get_chat_auth_with_options`. The fixture
compares key-method selection, credential reads and mutations, selected
account and model fields, refresh failures, concurrent requests and
cancellation. The report binds the three runs to the verified source and
published release files, test executable, rlib and feature profile. Direct
Cargo runs also assert Rust's expectations with the loopback peer.

### Builtin cloud credential queries and dispatch

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-ai --test builtin_native_scoped --no-run
python -B scripts/pi-sdk-conformance/differential/catalog/replay_cloud_lookup.py --snapshot <pi-1.6.1> --cargo-log <saved-cargo-output> --output <new-directory>
```

The replay runs `lookup::builtin_cloud_options_select_auth_before_lookup_and_dispatch`
from the reported executable. The published `Models.getAuth` and `completeSimple`
share one loopback peer with Rust's scoped lookups and model calls. The fixture
records both query forms, store reads, model requests, and the source GET and STS
POST for Vertex external-account ADC. Rust lookups return usable credentials and
can perform ADC exchanges. Pi lookups check configuration and leave the exchanges
to dispatch. Both runtimes send Express and ADC requests to the configured
Vertex collection, including deployment prefixes and versioned project paths.
The SDK fixture also checks the dedicated override's priority over `base_urls`
and the collection base returned by both Rust lookup forms.
The inputs use synthetic credentials and isolated AWS paths. An ordinary Cargo
run checks the Rust half.

### Responses first use in Pi 1.6.1

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-ai --test external_sdk --no-run
python -B scripts/pi-sdk-conformance/differential/hosts/replay_lazy_responses.py --snapshot <pi-1.6.1> --cargo-log <saved-cargo-output> --output <new-directory>
```

The replay selects `provider_dependencies::lazy_responses::public_responses_defers_first_send_and_preserves_requested_reasoning`.
Published `openAIResponsesApi()` and Rust's registered Responses API share
one loopback peer. Paired cases cover pre-cancellation, missing auth,
cancellation during auth, the first rejected model request, recovery, reuse,
and direct dispatch. The peer checks the actual sends and effective reasoning
effort. Each managed call's span keeps the caller's requested level.
The Pi observer also records when the OpenAI implementation loads and how
the public `lazyApi` handles a rejecting or pending caller-supplied loader.
Rust selects compiled adapters through Cargo features.

### Bedrock and OAuth registration in Pi 1.6.1

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-ai --test external_sdk --no-run
python -B scripts/pi-sdk-conformance/differential/hosts/replay_lazy_bedrock_oauth.py --snapshot <pi-1.6.1> --cargo-log <saved-cargo-output> --output <new-directory>
```

The named `bedrock_and_oauth_registration_cancel_failure_and_reuse` test runs
both implementations against the same loopback peer. It records the first
Bedrock 503 under a one-attempt budget, cancellation after the peer accepts a
request, and reuse through the simple, native and direct entry points. Radius
uses a custom gateway to exercise login cancellation, discovery failure,
device login, token rotation and reuse. The Pi observer also measures the
published lazy registration hooks, a held Bedrock loader, and a rejected
OAuth import resolution. Request and error records contain fixture identities
and redaction checks. The standalone feature builds exercise Rust's compiled
adapter and OAuth store entry points.

### Bedrock host embedding and OAuth first use in Pi 1.6.1

Build `opi-ai --test external_sdk --no-run` with the Cargo cache reporter.
Pass the frozen 1.6.1 npm snapshot, the matching source workspace with its
locked `esbuild` and Miniflare install, and the Bun 1.4.4 binary.

```text
python scripts/pi-sdk-conformance/differential/hosts/replay_lazy_hosts.py --snapshot <release>/pi-1.6.1 --tooling <locked-source>/pi-1.6.1 --bun <bun-1.4.4> --cargo-log <build.log> --output <fresh-dir>
```

The runner uses the same loopback peer for the Rust candidate, the published
static Bedrock module, a compiled Bun program, and an esbuild-split Node Worker.
The pinned workerd runtime exercises a browser-target bundle and records the
opaque import failure at first use. OAuth lookup covers eight first-use flows
with synthetic stored credentials. Radius and the Meta resolution-failure case
are covered by the preceding registration replay. Use `--expect-pre-fix --rounds 1`
with the pre-fix Cargo outputs at capture time. To rerun a sealed executable,
set `OPI_PI_OAUTH_FIRST_USE` to the pinned snapshot and run the exact OAuth
libtest name in the receipt. The pre-fix run exits 101.

Add `--worker-node-compat` to run `cloudflare_node_compat_lazy_registration`
on the same peer. The lock supplies Wrangler 4.155.0. The runner tests the
existing browser bundle with the Node compatibility flag, a Wrangler default
browser build with explicit loaders, and an explicit Node build with
`WRANGLER_BUILD_PLATFORM=node` and `WRANGLER_BUILD_CONDITIONS=workerd,worker,node`.
Wrangler builds locally with `deploy --dry-run`. The generated copies record
when Bedrock, Anthropic OAuth and Radius OAuth initialize. The peer checks
registration, cancellation, first failure, recovery and reuse. The explicit
Node build honors `AWS_MAX_ATTEMPTS=1`. The default browser build sends three
attempts for the forced Node HTTP/1.1 503 and its Smithy body collector fails.

### Concurrent provider first use in Pi 1.6.1

Run on Windows and in WSL with Node 24.13.0, Bun 1.4.4 and the same locked
esbuild, Miniflare, workerd and Wrangler installation as the Bedrock host
replay. Use fresh output paths. The native probe uses the default Cargo
release libraries and the public SDK.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build -p opi-ai --lib --release --offline --locked > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/hosts/replay_host_first_use.py bind-native --cargo-log <release-cargo-log> --output <native>
python -B scripts/pi-sdk-conformance/differential/hosts/replay_host_first_use.py prepare --snapshot <release>/pi-1.6.1 --tooling <locked-source>/pi-1.6.1 --bun <bun> --stage <observed>
python -B scripts/pi-sdk-conformance/differential/hosts/replay_host_first_use.py prepare --snapshot <release>/pi-1.6.1 --tooling <locked-source>/pi-1.6.1 --bun <bun> --stage <stock> --stock
python -B scripts/pi-sdk-conformance/differential/hosts/replay_host_first_use.py capture --stage <observed> --output <pi-only> --rounds 3
python -B scripts/pi-sdk-conformance/differential/hosts/replay_host_first_use.py capture --stage <stock> --output <stock-control> --rounds 1
python -B scripts/pi-sdk-conformance/differential/hosts/replay_host_first_use.py capture --stage <observed> --output <paired> --rounds 3 --rust <native>/host-first-use
python -B scripts/pi-sdk-conformance/differential/hosts/replay_host_first_use.py validate --baseline <pi-only> --stock <stock-control> --paired <paired> --output <verdict.json>
```

Use `host-first-use.exe` on Windows. Keep WSL staging on its native filesystem.
The loopback peer holds the first eight model requests before replying. Trace
records distinguish per-call loader invocations, module evaluation, API key
resolution, physical POSTs, and the consumer's response and stream events.
The stock control uses the published bytes as installed. Measured builds
prepend a single evaluation counter to each of three copied package modules.
The profiles include linked Bedrock in standalone Bun, split Node Worker,
and browser and Node-compatible builds in workerd.

### Pi 1.6.1 Cloudflare Worker binding and AI Gateway

Use the same Node 24.13.0, source lock, and workerd tooling as the preceding
replay. Both bundles use the published Pi AI package bytes. The browser and
Wrangler Node builds run on the workerd `Ai` binding with a loopback fetcher.
The native probe uses default-feature release libraries and the public SDK.
Its HTTPS calls use an allowlisted CONNECT peer and a temporary fixture CA.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build -p opi-ai --lib --release --offline --locked > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/providers/replay_cloudflare_gateway.py bind-native <release-cargo-log> <native>
python -B scripts/pi-sdk-conformance/differential/providers/replay_cloudflare_gateway.py prepare <release>/pi-1.6.1 <locked-source>/pi-1.6.1 <programs>
python -B scripts/pi-sdk-conformance/differential/providers/replay_cloudflare_gateway.py capture <programs> <profile> <baseline>/<profile>/<round>
python -B scripts/pi-sdk-conformance/differential/providers/replay_cloudflare_gateway.py capture <programs> <profile> <paired>/<profile>/<round>/pi
python -B scripts/pi-sdk-conformance/differential/providers/replay_cloudflare_gateway.py capture <programs> <profile> <paired>/<profile>/<round>/rust --native <native>/native.json
python -B scripts/pi-sdk-conformance/differential/providers/compare_cloudflare_gateway.py <baseline> <paired> <verdict.json>
python -B scripts/pi-sdk-conformance/differential/providers/test_cloudflare_gateway_replay.py
```

Run rounds 1 through 3 for each of `workerd-browser` and `workerd-node`. Finish
the Pi-only captures before collecting the pairs. Use new output paths for
each capture. The peer checks 44 chat scenarios and two raw HTTP scenarios
per runtime. It sends SSE keepalive comments after the held text chunk and
watches for the connection to close before disposing of the Worker. The
comparator verifies the provider path, auth headers, request body, response
headers, event order, result usage, cancellation and the next successful call.

### Pi 1.6.1 standalone coding agent CLI

Use Node 24.13.0 and Bun 1.4.4 from the first-use replay, the pinned
`pi-1.6.1-source.tar.gz`, the Coding Agent and AI npm archives, and an npm
cache populated from the published Coding Agent install lock. The script
compiles the installed `dist/bun/cli.js` with the release flags and both worker
entries from the source archive. Bun can acquire the pinned baseline runtime
for the target during compilation. Supply `--bun-target` with that version's
matching baseline executable to compile from local inputs.

```text
python -B scripts/pi-sdk-conformance/differential/sdk/prepare_full_pi_cli.py --source <source.tar.gz> --product <coding-agent.tgz> --ai <ai.tgz> --bun <bun> --npm-cache <npm-cache> --output <new-pi-build>
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build -p opi-coding-agent --bin opi --release --offline --locked > <release-cargo-log>
```

Rename `<new-pi-build>/install` to `frozen-install` before capture. Preserve
the `release`, `binary-only`, and build graph outputs. Replay with an isolated
profile and synthetic keys on each host. The Windows replay checks for a saved
Anthropic keychain target before running the native binary. On WSL use a
local-only network namespace with loopback enabled.

```text
python -B scripts/pi-sdk-conformance/differential/sdk/replay_full_pi_cli.py --pi <pi-build> --output <baseline>
python -B scripts/pi-sdk-conformance/differential/sdk/replay_full_pi_cli.py --pi <pi-build> --output <paired-pi>
python -B scripts/pi-sdk-conformance/differential/sdk/replay_full_pi_cli.py --rust <release-bin> --cargo-log <release-cargo-log> --output <paired-rust>
python -B scripts/pi-sdk-conformance/differential/sdk/compare_full_pi_cli.py --baseline <baseline> --pi <paired-pi> --pi-build <pi-build> --rust <paired-rust> --before <pre-fix-rust-capture> --output <verdict.json>
python -B scripts/pi-sdk-conformance/differential/sdk/test_full_pi_cli_replay.py
```

The comparator uses three independent rounds for each paired runtime and
binds the Pi observations to the built release. For the pre-fix control,
capture one round using `--rounds 1` with the preserved pre-fix binary and
its Cargo log. The 23 scenarios cover offline help and model listing,
relocation, actual requests with API-key, bearer and SigV4 authentication,
terminal output, CLI exit codes and reopening after a denied request.

### Consecutive Radius browser callbacks in Pi 1.6.1

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-ai --test oauth_radius --no-run
python -B scripts/pi-sdk-conformance/differential/auth/replay_radius_callback.py --snapshot <release>/pi-1.6.1 --cargo-log <build.log> --output <fresh-dir>
```

`radius_browser_token_non_ok_fails_typed_without_echo` checks an HTTP 400 token
exchange and a successful login immediately afterward. The browser callback
waits for the exchange, gets 502 or 200, and frees the port for the next login.
The probe checks both requests per login and records only redaction and result
flags. `--expect-pre-fix --rounds 1` verifies the recorded failure on the
pre-fix Cargo artifact. The pinned source suite can preload
`tools/auth/radius_callback_connection.mjs` with `--import` to close each browser
callback connection when running the source tests with Node 24.13.0 on WSL.

### Radius login links and token validity in Pi 1.6.1

Use the same `oauth_radius` build log to run both interaction tests against
the published Radius provider and `Models.getAuth`.

```text
python -B scripts/pi-sdk-conformance/differential/auth/replay_radius_interaction.py --snapshot <release>/pi-1.6.1 --cargo-log <build.log> --output <fresh-dir>
```

The peer counts discovery, device starts, exchanges and refreshes. The link
case stops after presentation and checks that invalid links never reach the
presenter. The validity case compares the selected token and acknowledged
rotation, including short lifetimes and an explicit minimum. The report
records the observed expiry representation and the outcome after real expiry.
For a sealed pre-fix binary, pass `--case endpoint` or `--case expiry` with
`--expect-pre-fix --rounds 1`.

### Radius catalog credentials in Pi 1.6.1

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-ai --test radius_builtin_catalog --no-run
python -B scripts/pi-sdk-conformance/differential/auth/replay_radius_catalog_auth.py --snapshot <release>/pi-1.6.1 --cargo-log <build.log> --output <fresh-dir>
```

Both runtimes call their public Models refresh API against one loopback peer.
The two credential tests compare the OAuth margin, credential persistence
before the authenticated catalog request, cancellation, failure and offline
restore. The peer records the credential identity read from an isolated
fixture file when each request arrives. The comparator checks the retained
real-expiry guard and offline credential access separately. Use
`--case threshold --expect-pre-fix` with a pre-fix build log to check the
extra rotation with 330 seconds remaining.

```text
python -B scripts/pi-sdk-conformance/differential/auth/replay_radius_catalog_lifecycle.py --snapshot <release>/pi-1.6.1 --cargo-log <build.log> --output <fresh-dir>
```

The two lifecycle tests hold the response to the actual token POST, cancel or
start an overlapping refresh, then inspect credentials when the catalog GET
arrives. A separate run delays the older catalog response until the newer
catalog has been read back from storage. The peer counts SDK requests and uses
test-only HTTP barriers to coordinate the Pi observer. The legacy fixture
imports an isolated Pi OAuth JSON entry offline, checks the persisted catalog,
and exercises cache precedence and the same-origin check. Use
`--case legacy --expect-pre-fix` with a pre-import build log to reproduce the
missing Rust cache.

### Product migration of a Pi Radius profile

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-coding-agent --bin opi --no-run
python -B scripts/pi-sdk-conformance/differential/auth/replay_radius_profile.py --snapshot <release>/pi-1.6.1 --pi-install <locked-product-install> --pi-archive <earendil-works-pi-coding-agent-1.6.1.tgz> --rust-driver <Cargo-reported-opi-test-executable> --output <fresh-dir> --rounds 3
python -B scripts/pi-sdk-conformance/differential/auth/test_radius_profile_replay.py -v
```

The replay starts the locked Pi CLI and the Rust config, listing and RPC
command cores. A restartable synthetic keychain backs the Rust process.
Both products read matching isolated Pi profiles and send requests to the
same loopback gateway. The cancellation case sends RPC abort after the
gateway receives the OAuth request, closes stdin while the response is held,
and starts a fresh process after credential settlement. The report contains
normalized checks and raw synthetic requests. Pass the optional
`--rust-before` to confirm that the pre-migration product rejected the
Radius route. The Windows replay records Pi's known libuv assertion only
after a successful online turn has settled.

### Product-configured chat auth for Pi 1.6.1

Run the product integration target, then replay its two named tests against
the pinned release and the source mirror with its locked dependencies installed.

```text
python -B scripts/opi-cargo-cache.py run --target <target> -- test --offline --locked -p opi-coding-agent --test custom_provider_map
python -B scripts/pi-sdk-conformance/differential/auth/replay_configured_auth.py --snapshot <pi-1.6.1> --source <source-mirror> --cargo-log <saved-cargo-output> --output <new-directory>
```

The same loopback peer sees Anthropic Messages, OpenAI Chat Completions and
ordinary Responses. The explicit-key fixture compares the provider and model
queries, credential reads, header transform order, model sends, a 503 retry,
and the subsequent call's use of the original stored key. The header fixture
still checks per-call expansion and precedence without a candidate key.

## Agent tool arguments, authorization, and Schema projection

Use the frozen installed Pi 1.6.1 packages and a Cargo log from a release
library build. The replay links one external public-API consumer and runs the
published Agent and provider adapters against a shared loopback peer on each
host. The peer captures HTTP and WebSocket request bodies and serves SSE or
Smithy events. It uses synthetic credentials.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --offline --locked -p opi-ai -p opi-agent --lib > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_tool_schema.py <release-install>/pi-1.6.1 <release-cargo-log> <new-external-directory> --repeat 3 --verify
```

The comparison checks registration, authorization and execution arguments,
zero execution after denial, progress and result ordering, and the tool
fields seen by the peer on every request. It records approved differences
such as redacted errors and the raw observation hook. Full verification also
runs nine negative controls. Use `--case <route>/<scenario>` for exact matching.
The earlier `--select <substring>` filter remains available. The Bedrock
adapter uses its own HTTP client, so its requests are observed at the local
endpoint without supplying a custom fetch callback.

## Pi 1.6.1 Agent and SDK partial JSON

Build the libraries in the persistent target and save the Cargo JSON output.
The runner links an external consumer against those release libraries.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --offline --locked -p opi-ai -p opi-agent --lib > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_partial_json.py <release-install>/pi-1.6.1 <release-cargo-log> <new-external-directory> --repeat 3
```

The comparison reuses the parser fixtures and two long argument streams. Six loopback routes pause at selected argument frames until
the consumer has read the event. Faux uses the same 32-character slices and
pacing on both runtimes. The comparator checks final arguments, Agent authority,
terminal events, and the tool history received in the next model request.
It also checks that it rejects six mutations of the recorded observations.
To grade an existing capture again, run `agent/compare_agent_partial_json.py <capture>`.

The OpenAI Responses SSE cases also alternate 32-character fragments from two
function calls. The SDK and Agent observations retain the output index, raw
fragments, final tool IDs and the results sent in the next request.
On Linux, run `performance/measure_tool_arguments_q05.py --interleaved` with the release
`tool_arguments_q05` executable to measure that SDK workload. The scorer uses
the combined JSON byte count of the two calls. Regrade it with
`--interleaved --regrade <capture>`.

Use `--mixed-custom` with `--route azure-responses-sse`,
`--route codex-responses-sse`, or `--route codex-responses-websocket` to
interleave a JSON function with a Lark grammar tool. Both caller programs
verify the declared grammar, the streamed JSON wrapper, the two final
arguments, and both closing positions. Repeat the same flags for `--regrade`.
The allocation observer runs on Windows and Linux.

Pass `--event-cost` to `agent/replay_agent_partial_json.py` for the two SSE routes.
Select `--event-route codex-responses-websocket` for the same workload over
a real WebSocket upgrade and two `response.create` messages.
The Agent subscribers serialize each public event and record its size and
serialization duration. The assertions also cover validated tool execution
and the custom and function outputs in the next provider request. For the
real product CLI projection use the sealed Pi and Rust binaries:

```text
node scripts/pi-sdk-conformance/differential/tools/performance/replay_product_event_cost.mjs <pi-binary> <opi-binary> <new-external-directory> 3
```

The product runner uses an Azure loopback endpoint, synthetic credential,
isolated homes, and no tools. It records per-update line bytes, actual stdout
bytes, and the wire-to-exit time for default and compact JSON. In headless WSL
use `dbus-run-session --` inside the loopback network namespace for the native
credential lookup and environment fallback.

The path-change replay compares the published parser's ordered changes and
snapshots against the Rust public parser. It runs separately from consumption
of assistant events.

```text
python -B scripts/pi-sdk-conformance/differential/streaming/replay_streaming_json_changes.py <release-install>/pi-1.6.1 <release-cargo-log> <new-external-directory> --rounds 3
```

## Pi 1.6.1 Agent and SDK Faux deferred results

Use the installed Pi publication and the Cargo JSON from an ordinary release
library build. The replay links a standalone Rust consumer of the public
Models and Agent APIs.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --offline --locked -p opi-ai -p opi-agent --lib > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_faux_deferred.py <release-install>/pi-1.6.1 <release-cargo-log> <new-external-directory> --rounds 3
```

The in-process fixture checks the model, original input, wait behavior,
response callbacks, local and remote cancellation, and saved handle ownership.
Agent checks include queued continuation with a ready text reply and explicit
delivery of a fetched tool reply through the host's public streaming adapter.
The traces include the history received by each subsequent Faux request.
The replay records known lifecycle differences and rejects seven mutated traces.

## Pi 1.6.1 Agent and SDK strict-tool session cleanup

Build the ordinary release libraries in the persistent target and retain the
Cargo JSON. The runner links the public Rust consumer and runs both SDKs
against one HTTPS loopback peer using the checked-in test CA and synthetic
credentials.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --offline --locked -p opi-ai -p opi-agent --lib > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_strict_cleanup.py <release-install>/pi-1.6.1 <release-cargo-log> <new-external-directory> --rounds 3
```

The peer checks every POST, the projected tool schemas, the Bedrock invocation
headers, and whether a held response closes while its consumer is still alive.
The replay checks the observed 20/21-tool and 16/17-union boundaries with
controlled responses, retry and downgrade order, cancellation, exact session
isolation and cleanup. The comparator rejects eight deliberately changed
observations. Use `agent/compare_agent_strict_cleanup.py <round-N.json>` to grade an
existing capture.

## Pi 1.6.1 Agent and SDK compatibility calls

Use the ordinary release Cargo JSON and the same local HTTPS peer as the
strict-tool replay. The cases cover Pi `compat.stream*` and `compat.complete*`,
the Anthropic alias, the Bedrock lazy factory, and Agent with a compatibility
stream function. The Rust consumer exercises the corresponding `Models`
entries and registers a typed route for Agent.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --offline --locked -p opi-ai -p opi-agent --lib > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/agent/replay_agent_compatibility.py <release-install>/pi-1.6.1 <release-cargo-log> <new-external-directory> --rounds 3
```

The comparison checks selected catalog models, native and neutral options,
credential selection, missing routes, strict-tool fallback and retries,
cancellation before and after the stream begins, and the first request after
session cleanup. The server requires a separate client acknowledgment for
each cancelled held response before the process can exit. Seven negative
controls exercise the comparator.

## Pi 1.6.1 Bedrock native options and Smithy retry

Use the Pi 1.6.1 installed publication and a release Bedrock test build. Its
Cargo log includes the TLS and HTTP/2 server libraries for the duplicate-field peer.
The replay uses Tokio's test clock to advance prepared-call backoff deadlines
between attempts. The HTTPS requests, frame reads and connection cleanup use
live transport timers. The Pi observer substitutes the same jitter draws
and intercepts only Smithy backoff and adaptive limiter timers.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- test --release --offline --locked -p opi-ai --test bedrock_retry --no-run > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/providers/replay_bedrock_native.py <release-install>/pi-1.6.1 <release-cargo-log> <new-external-directory> --rounds 3
```

The loopback peer verifies SigV4 attachment, payload hashes, the native
Converse document and invocation headers. The replay checks metadata
boundaries, guardrail trace and usage, quota exhaustion, adaptive refill and
cancellation on either side of send admission. It verifies a held response
closes while its consumer is alive and checks the first call after cleanup.
The HTTP/2 peer sends duplicate standard `Retry-After` fields with TLS ALPN.
Use `providers/compare_bedrock_native.py <capture>` to grade an ungraded capture. The
comparator exercises fourteen deliberate mutations. In the Linux wire Q05
runner, select `--protocol bedrock-http2` for the same scoring matrix over
the TLS HTTP/2 lane.

## Pi 1.6.1 Vertex Express and ADC credentials

The replay links a public SDK consumer against ordinary Rust release
libraries. It uses OpenSSL to issue a short-lived fixture CA and routes
model requests and canonical OAuth through an allowlisted loopback CONNECT
peer. Subject-token retrieval and synthetic STS use loopback HTTP.

```text
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --offline --locked -p opi-ai --lib > <release-cargo-log>
python -B scripts/pi-sdk-conformance/differential/providers/replay_vertex_credentials.py <release-install>/pi-1.6.1 <release-cargo-log> <new-external-directory> --rounds 3
python -B scripts/pi-sdk-conformance/differential/providers/compare_vertex_credentials.py <capture>
```

The comparison checks configuration and lookup, source selection, the
original host and path, signed JWT claims, token forms, the model body
and its authorization and quota headers. The peer holds selected token
and model responses until the cancellation step. The same SDK instance
reopens the session after cleanup. Nine negative controls check the
verdict. Use a fresh capture directory for each run.

## Pi 1.6.1 Schema and Telemetry source conditions

Provide the frozen Schema and Telemetry npm tarballs and the Pi source
archive in the same directory. Use the locked Pi source workspace for
TypeScript 7.0.2 and Node declarations. Use Node 24.13.0 and Bun 1.4.4
from the host first-use replay. The runner extracts two isolated consumers
for the npm files and the archived source packages.

```text
python -B scripts/opi-cargo-cache.py status --target <persistent-target> --quick --json
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --locked --offline -p opi-ai -p opi-telemetry --lib --no-default-features > <minimal-cargo-log>
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --locked --offline -p opi-ai -p opi-telemetry --lib > <default-cargo-log>
python -B scripts/pi-sdk-conformance/differential/sdk/replay_npm_source_conditions.py --release <tarball-directory> --toolchain <locked-pi-workspace> --node <node> --bun <bun> --cargo-minimal <minimal-cargo-log> --cargo-default <default-cargo-log> --output <fresh-external-directory>
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p test_npm_source_conditions_replay.py -v
```

Each runtime records resolution, dynamic import, and the first public call.
The compiler traces branch selection and checks positive and negative typed
consumers. An explicit `source` lookup in the npm tarballs fails at runtime
even when TypeScript falls back to a declaration and succeeds. The archived
source with workspace links provides a separate control with real `src`
targets. The Rust consumer links each feature-specific release library from
the hashed Cargo artifact and checks the optional tracing adapter separately.

## Pi 1.6.1 standalone CLI interactive OAuth

Use the Pi binary, `programs.json` and both layouts from the full CLI replay.
The bare directory contains only the executable. Supply the same Rust
product, terminal and RPC executables used by the reference runs. The
comparator reads the output of `sdk/compare_full_pi_cli.py` and the paired
`report.json` from `catalog/replay_openrouter_product.py`. It requires the same
platform and checks executable digests across the OAuth rounds. Missing
reference runs leave this comparison unverified.

```text
python -B scripts/opi-cargo-cache.py status --target <persistent-target> --quick --json
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --locked --offline -p opi-ai --bin opi-ai
python -B scripts/pi-sdk-conformance/differential/auth/replay_standalone_oauth.py --programs <programs.json> --pi <layout-executable> --layout <bare-or-release> --side pi --output <run-root>/base-<layout>-<round>
python -B scripts/pi-sdk-conformance/differential/auth/replay_standalone_oauth.py --programs <programs.json> --pi <layout-executable> --layout <bare-or-release> --rust-cli <product-rpc-test> --rust-tty <product-terminal-test> --rust-ai <opi-ai-release> --rust-product <opi-release> --output <run-root>/pair-<layout>-<round>
python -B scripts/pi-sdk-conformance/differential/auth/compare_standalone_oauth.py --input <run-root> --cli-report <full-cli.json> --product-report <openrouter/report.json> --rounds 3 --output <verdict.json>
python -B -m unittest discover -s scripts/pi-sdk-conformance/differential -p test_standalone_oauth_replay.py -v
```

Run on both Windows x64 and WSL Linux x64 with three baseline runs per
layout before pairing. Windows uses `pywinpty` and `psutil`. WSL uses
POSIX PTYs and a loopback-only network namespace. The runner uses OpenSSL
to create a root for its local CONNECT peer. It follows the printed
OpenRouter callback and Kimi device URL using synthetic authorization
material. The authorization pages and any proxy connection terminate
locally. The first Kimi request on Rust reads the committed file and uses
the configured environment input of a mapped provider. The comparison
checks the platform interrupt status and the post-login catalog request
as part of their respective CLI contracts.

## Pi 1.6.1 standalone OAuth provider and browser replay

Use the same Pi build receipt and layouts for section 131. Each side runs in
an isolated profile. The fixture puts a recorder on its private launcher PATH
and makes the browser request to the recorded target over the allowlisted,
loopback CONNECT peer. On Windows, name the recorder `rundll32.exe`. On WSL,
name it `xdg-open` and run the replays in a loopback-only network namespace.
The applications use the generated CA and synthetic credentials from their
isolated profiles. The replay ends at the launcher and its HTTP handoff.

```text
rustc --edition 2024 scripts/pi-sdk-conformance/differential/tools/auth/record_oauth_browser.rs -o <launcher-path>
python -B scripts/opi-cargo-cache.py run --target <persistent-target> -- build --release --locked --offline -p opi-ai --bin opi-ai > <cargo-log>
python -B scripts/pi-sdk-conformance/differential/auth/replay_standalone_oauth_providers.py bind-native --cargo-log <cargo-log> --output <sdk-reader-directory>
python -B scripts/pi-sdk-conformance/differential/auth/replay_standalone_oauth_providers.py --programs <programs.json> --pi <layout-executable> --layout <bare-or-release> --launcher <launcher-path> --output <run-root>/base-<layout>-<round>
python -B scripts/pi-sdk-conformance/differential/auth/replay_standalone_oauth_providers.py --programs <programs.json> --pi <layout-executable> --layout <bare-or-release> --launcher <launcher-path> --rust <opi-ai-release> --rust-reopen <sdk-reader-executable> --output <run-root>/pair-<layout>-<round>
python -B scripts/pi-sdk-conformance/differential/auth/compare_standalone_oauth_providers.py --root <run-root> --output <comparison.json>
```

Run rounds 1 through 3 for both layouts on each host, starting with Pi alone.
The replay uses ConPTY on Windows and POSIX PTYs on WSL. It holds the exchange
or poll, interrupts the process, then checks server-side closure, the callback
status, and the persisted record in a new process. The external Rust reader
uses the public credential store and resolver with a file loaded by the host.
The grader checks the fixed request values and keeps per-provider post-save
catalog requests in the raw traces. It mutates the wire contract, opener,
cleanup, reopened credential, and serialized scope to check rejection.

## Windows and WSL packaged SDK candidates

Inspect the persistent Cargo target on each host before building. Freeze the
three local `.crate` files with the workspace lock and run the Agent guides
from outside the workspace. Use the four Pi 1.6.1 npm tarballs with their locked
install. The runner checks the extracted npm files against those tarballs.

```text
python -B scripts/opi-cargo-cache.py status --target <target> --quick --json
python -B scripts/pi-sdk-conformance/packages/run_agent_readme_examples.py --release --pi-install <npm-install> --target-dir <target> --scratch <frozen>
python -B scripts/pi-sdk-conformance/packages/build_sdk_candidate_consumers.py --group consumers --version 0.8.4 --frozen <frozen> --target-dir <target> --scratch <consumers>
python -B scripts/pi-sdk-conformance/packages/build_sdk_candidate_consumers.py --group observers --version 0.8.4 --frozen <frozen> --target-dir <target> --scratch <observers>
python -B scripts/pi-sdk-conformance/differential/sdk/replay_sdk_candidate_profiles.py --install <npm-install> --catalog <archived-anthropic-json> --minimum <minimum-exe> --single <single-exe> --full <full-exe> --output <first-results>
```

Each path under `<consumers>/bin` is paired with its Cargo artifact record,
consumer lock, metadata, and feature tree. The portable profile replay checks
the same first completion and provider request as the Linux cold-start
preflight. Use the Linux timing and peak RSS runner for Q05 scoring. Point
`--frozen` on the Agent guide runner at an existing candidate to rerun against
its exact archives. Use `--group guides` to rerun just the bilingual AI and
Telemetry examples.

Pass the archived observer binaries to the existing [Q05](#faux-q05-performance),
[S04/S05](#s04s05-stream-and-resource-soak), [TLS](#pi-161-tls-migration),
[tool authority](#agent-tool-arguments-authorization-and-schema-projection), and
[OAuth](#pi-161-standalone-oauth-provider-and-browser-replay) runners. Use the
candidate's `minimum.stdout` and `full.stdout` Cargo logs for the five
[Schema and Telemetry entry points](#pi-161-schema-and-telemetry-source-conditions).
Keep the consumer and observer locks with the raw results. The runtime
fixtures use synthetic credentials and loopback. WSL timings and Linux
process-resource observations are scoped to WSL.
