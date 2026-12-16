# Choosing evidence

Start with the caller's observable result. Read only the relevant guide or
owning test. Use the [script index](../../../../scripts/README.md) for other
repository commands.

| Question | Where to start |
|---|---|
| What did the Agent receive, authorize, execute or send next? | [Agent source replays](../../../../scripts/pi-sdk-conformance/differential/README.md#agent-source-replays) |
| What did the SDK, provider or transport do? | [Differential checks by behavior](../../../../scripts/pi-sdk-conformance/differential/README.md#directories) |
| Which Opi AI tests cover a known path? | [Test selection](../../../../crates/opi-ai/tests/README.md) for reviewed Opi AI paths and targets only |
| Which models and capabilities are bundled? | [Catalog comparison](../../../../crates/opi-ai/resources/catalog/README.md#compare-or-follow-a-pi-release) |
| What can an external Rust consumer use? | [Cargo package checks](../../../../scripts/pi-sdk-conformance/README.md#run) |
| What reaches a user or automation client? | [CLI, RPC and session tests](../../../../crates/opi-coding-agent/tests/) and [terminal tests](../../../../crates/opi-tui/tests/) |

## Match the check to the claim

Use the target source or its matching build for implementation behavior.
Reuse a verified build while its inputs remain valid. Exports, installation
and package contents require matching published materials. A pinned older
replay can supply a useful input but cannot verify a newer target. Confirm
which material the runner accepts before interpreting failures.

For streaming arguments or tool authorization, use `--list-cases` on the
corresponding replay to find exact IDs and direct SDK or Agent entry points.
Check the actual selected cases, inputs, traces, verdict and exceptions.
For example, the same value can reach execution while Opi redacts its
public preview. Compare each observation at the boundary the caller uses.
An Opi-only test checks Opi. A comparator test checks its assertions.
An observation-only capture has no verdict. A zero exit can include differences.

## Isolate a mismatch

Use the fewest observations that distinguish plausible causes. For parallel
tools, force B to finish before A and compare completion events, history and
the next request. For recovery, check whether classification led to another
request. If an upstream mismatch hides downstream behavior, inject the same
input at the next boundary and label that result as isolated.

When coverage is missing, try a small experiment with synthetic inputs,
controlled callbacks or local peers. Keep private data out of prompts, logs and
reports. Separate probe incompatibility from product differences. Keep stable
inputs and independent assertions across upgrades. Never regenerate expected
values from the run under review.

Keep lasting Opi regressions in the owning Rust suite with a minimal example
and its origin. Extend an existing fixture for repeated Pi comparisons or
precise timing, cancellation and concurrency checks. Add a runner only when
existing checks cannot exercise a recurring need. Keep temporary experiments
and generated reports outside the repository. Confirm coverage and remaining
consumers before retiring a fixture or runner.
