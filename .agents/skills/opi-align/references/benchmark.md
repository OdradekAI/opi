# Independent benchmarks

The [Companion](../../../../crates/opi-eval/README.md#operator-and-external-storage)
owns execution, scoring, evidence verification, reports and retention.
Use its operator at `crates/opi-eval/operator/evaluate.py` or a supplied
entry point. Check its help for the installed capabilities. Keep raw
results in the external evaluation workspace.

## Run one product

Resolve the product and build, benchmark, tasks, model and controls,
repetitions, concurrency, retries and budget from the request and supplied
configuration. Use an explicit private profile path, prefer credential
environment references and let the operator resolve the profile. Do not
print private files or credential values. Check endpoint and model limits
against the [client proofs](../../../../crates/opi-eval/README.md#model-controls-and-client-proofs).

Use `candidate` for current-worktree Opi or `baseline` for the Pi release
admitted by the benchmark lock. This lock is independent of the Pi target
for source replays. Prepare and check the frozen plan before dispatch.
Reuse explicit authorization covering its exact scope and spend. A request
to prepare alone authorizes no live trials. Execute the approved operation
with `--prepared <operation> --execute`. Monitor that operation and report
interrupted, invalid or missing trials. Never start the other product to
complete a comparison.

## Verify or compare

Use the Companion's [offline verification](../../../../crates/opi-eval/README.md#verify-report-and-regrade-offline)
and report commands for existing native roots. Use `compare` with two
explicit verified family snapshots and a fresh output for cross-run analysis.
Identify both builds, grader, model controls, task revision, repetition and
seed. Keep missing, invalid and incomparable results visible. A valid zero
is a score. Missing timing, token or cost metrics remain unknown. State
coverage and the direction of the difference. Distinguish score validity
from diagnostic completeness.

For either an earlier Opi build or a matching Pi baseline, use the same
[operator commands](../../../../crates/opi-eval/README.md#compare-or-export-saved-results).

```text
python3 crates/opi-eval/operator/evaluate.py compare --candidate <opi-snapshot> --baseline <prior-snapshot> --out <fresh-directory>
python3 crates/opi-eval/operator/evaluate.py export --config <profile> --id <evaluation-id>
```

Report the external paths by default. Use `export` only on request for
one run or comparison. Keep subset runs separate.
Keep original trials, sealed evidence and prior reports intact. Share only
sanitized results. Publication, rerunning paid tasks and destructive cleanup
need their own scope. For specialized local acceptance use the
[crate walkthrough](../../../../crates/opi-eval/examples/local-evaluation/README.md).
