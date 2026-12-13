"""Run the Telemetry probes against the frozen Pi 1.6.1 release and a Rust candidate."""

from __future__ import annotations

import argparse
import json
import platform
import subprocess
import sys
import tarfile
from pathlib import Path

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, run_json, run_rust_trace

sys.path.insert(0, str(REPO_ROOT / DIFFERENTIAL_PATH.parent))
from run_agent_readme_examples import verify_pi_install


PI_REVISION = "ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe"
PI_SOURCE_SHA = "08f759f810cfb61cb7d6cdea12774272d3a567b79acb57cec47c2967634e5b8d"
PI_LOCK_SHA = "b135741259b166b6830e10a68afbc2e46d3fa7cd40149e4cdad324c126751d7c"
PI_SOURCE_LOCK_SHA = "f05391f49b31146692ff2ac76239d78a52fe72d0d694a1624e8580a6ea8fec41"
FIRST_CHUNK = "models-error-first-chunk-event-write-failure"
RESULT_ATTRIBUTES = "models-error-result-attribute-write-failure"
MODEL_ERROR_CASES = (FIRST_CHUNK, RESULT_ATTRIBUTES)
UPSTREAM_LIFECYCLE = DIFFERENTIAL_PATH / "tools/observe_upstream.mjs"
UPSTREAM_MEMORY = DIFFERENTIAL_PATH / "tools/observe_telemetry_memory.mjs"


def require(actual, expected, label):
    if type(actual) is not type(expected) or actual != expected:
        raise ValueError(f"{label}: expected {expected!r}, got {actual!r}")


def verify_baseline(snapshot, sources, dist):
    require(snapshot.name, "pi-1.6.1", "snapshot directory")
    install = snapshot.parent
    require(verify_pi_install(install), PI_LOCK_SHA, "published lock")
    require(file_hash(snapshot / "package-lock.json"), PI_SOURCE_LOCK_SHA, "source lock")
    source = install / "pi-1.6.1-source.tar.gz"
    require(file_hash(source), PI_SOURCE_SHA, "source archive")
    source_digests = {}
    with tarfile.open(source) as archive:
        for relative in sources:
            with archive.extractfile(f"pi-1.6.1/{relative}") as archived:
                expected = archived.read()
            for root in (snapshot, REPO_ROOT / ".pi/pi-1.6.1"):
                require((root / relative).read_bytes() == expected, True, f"source {root / relative}")
            source_digests[relative] = file_hash(snapshot / relative)
    dist_digests = {}
    for package, entry in dist:
        relative = f"packages/{package}/dist/{entry}"
        staged = snapshot / relative
        installed = install / "node_modules/@earendil-works" / f"pi-{package}/dist/{entry}"
        require(staged.read_bytes() == installed.read_bytes(), True, relative)
        dist_digests[relative] = file_hash(staged)
    return {
        "revision": PI_REVISION, "snapshot": str(snapshot), "source_archive_sha256": PI_SOURCE_SHA,
        "source_lock_sha256": PI_SOURCE_LOCK_SHA, "published_lock_sha256": PI_LOCK_SHA,
        "sources": source_digests, "dist": dist_digests,
        "node": subprocess.check_output(["node", "--version"], text=True).strip(),
    }


def validate_model_error(trace, runtime, case):
    require(case in MODEL_ERROR_CASES, True, "scenario")
    require(trace["schemaVersion"], 1, "schema")
    require(trace["scenario"], case, "scenario identity")
    require(trace["runtime"], runtime, "runtime")
    require((trace["provider"], trace["model"]), ("lifecycle-differential", "mock-model"), "requested route")
    require(trace["model_error"], "authentication failed: controlled model failure", "fixture model error")
    upstream = runtime == "pi"
    first = case == FIRST_CHUNK
    replaced = upstream and first
    text = [] if replaced else ["controlled partial"]
    event_names = ["start", "error"] if replaced else ["start", "text_delta", "error"]
    marker = (
        "controlled-first-chunk-event-write-failure" if first else "controlled-result-attribute-write-failure"
    )
    fault = trace["fault"]
    require(fault["marker"], marker, "injected error")
    require(len(fault["attempts"]), 1, "write attempts")
    attempt = fault["attempts"][0]
    phase_key, phase_value = ("event", "pi.ai.first_chunk") if first else ("stop", "error")
    require(attempt[phase_key], phase_value, "write phase")
    require(attempt["observed"]["terminal_count"], int(not first), "source terminal at fault")
    warning = (
        "AI telemetry observer failed while recording an event" if first else "AI telemetry observer failed to finish"
    )
    require(fault["host_errors"], [] if upstream else [
        {"channel": "tracing", "level": "WARN", "target": "opi_ai::telemetry",
         "fields": {"error": marker, "message": warning}},
    ], "host diagnostics")
    expected_error = marker if replaced else trace["model_error"]
    require(trace["public"], {
        "events": event_names, "text_deltas": text, "eof": True,
        "result_delivery": "fulfilled-message" if upstream else "typed-err",
        "cause": None if upstream else "AuthFailed", "stop": "error",
        "error": expected_error, "partial_text": "".join(text),
    }, "public events and result")

    held, after = trace["source"]["held"], trace["source"]["after"]
    require(held["terminal_count"], 0, "terminal gate")
    require(after["source_started"], True, "source started")
    require(after["dispatch_calls"], 1, "dispatch count")
    require(after["terminal_count"], int(not replaced), "provider terminal delivered")
    require(after["source_eof"], upstream and not first, "natural source EOF")
    if upstream:
        require(after["source_finally_calls"], 1, "provider finally")
        require(after["source_return_calls"], int(first), "iterator return")
        require(after["source_return_completions"], int(first), "iterator return completes")
        require(after["source_result_calls"], int(not first), "source result")
    else:
        require(after["source_dropped"], True, "source released")
        require(trace["span_backend_dropped"], True, "request backend released")
        require(trace["span_finish_calls"], int(first), "request finish attempts")
        require(attempt["observed"]["source_dropped"], not first, "release at fault")
    require(trace["request_spans"], [{
        "name": "pi.ai.request", "provider": trace["provider"], "model": trace["model"],
        "settled": first, "stop": "error" if replaced else None,
        "events": [] if first else ["pi.ai.first_chunk"],
        "status": {"status": "error", "error": {"name": "provider_error", "message": marker}}
        if replaced else {"status": "ok"},
    }], "recorded request span")


def replay_model_errors(snapshot, build):
    results = []
    for case in MODEL_ERROR_CASES:
        cmd = ["node", str(REPO_ROOT / UPSTREAM_LIFECYCLE), "--snapshot", str(snapshot), "--case", case]
        pi = [run_json(cmd, REPO_ROOT) for _ in range(3)]
        rust = run_rust_trace(case, build)
        for run in pi:
            validate_model_error(run["trace"], "pi", case)
            require(run["trace"], pi[0]["trace"], f"{case} repeatability")
        validate_model_error(rust["trace"], "rust", case)
        results.append({"scenario": case, "pi_runs": pi, "rust_run": rust, "status": "observed-difference"})
    return results


def compare_memory(pi, rust):
    for field in ("propagation", "query"):
        require(rust[field], pi[field], field)
    for field in ("actual_timing", "merged", "receiver_only"):
        require(rust["render"][field], pi["render"][field], f"render.{field}")
    require(pi["render"]["actual_timing"], True, "actual timing")
    require(pi["propagation"]["foreign_parent"], True, "remote parent")
    require(pi["propagation"]["local_parent"], True, "local parent")
    require(pi["propagation"]["links"], [
        {"target": "cache", "attributes": {"reason": "reuse"}},
        {"target": "caller", "attributes": {"reason": "request"}},
    ], "initial and added links")
    require(pi["query"]["while_parent_open"], ["parse"], "only settled spans")
    require(pi["query"]["matched_span_names"], ["provider", "parse"], "complete trace")
    require(pi["query"]["paginated"], ["cache", "provider"], "page coverage")
    require(pi["query"]["page2_is_final"], True, "cursor exhaustion")
    require(pi["query"]["metric_exact_interval"], [2], "metric filter")
    require(pi["render"]["attribute_order"], "cache z=2 a=1 (1.125ms)", "Pi attribute order")
    require(rust["render"]["attribute_order"], "cache a=1 z=2 (1.125ms)", "Rust attribute order")


def replay_memory(snapshot, build):
    pi_command = ["node", str(REPO_ROOT / UPSTREAM_MEMORY), str(snapshot)]
    rust_command = [build["executable"]]
    pi = [run_json([*pi_command, "observations"], REPO_ROOT) for _ in range(3)]
    rust = run_rust_trace("observations", build)
    for run in pi:
        require(run["trace"], pi[0]["trace"], "memory repeatability")
    compare_memory(pi[0]["trace"], rust["trace"])
    results = [
        {"scenario": "memory-propagation-links-query-render", "status": "observed-difference",
         "pi_runs": pi, "rust_run": rust},
    ]
    for direction, sender, receiver in (
        ("pi-to-rust", pi_command, rust_command),
        ("rust-to-pi", rust_command, pi_command),
    ):
        emitted = run_json([*sender, "carrier"], REPO_ROOT)
        carrier = emitted["trace"]
        require(sorted(carrier), ["pi-memory-scope", "pi-memory-span", "pi-memory-trace"], "wire keys")
        received = run_json([*receiver, "extract", json.dumps(carrier)], REPO_ROOT)
        require(received["trace"], {
            "carrier_retained": True, "trace_retained": True, "parent_retained": True,
            "foreign_parent_not_local": True, "child_scope_is_local": True,
        }, direction)
        results.append({"scenario": direction, "status": "match", "emitted": emitted, "received": received})
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("batch", choices=["model-error", "memory"])
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--rust-driver", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.output.exists():
        parser.error("replay output already exists")
    snapshot = args.snapshot.resolve(strict=True)
    executable = args.rust_driver.resolve(strict=True)
    build = {
        "executable": str(executable), "executable_sha256": file_hash(executable),
        "rustc": subprocess.check_output(["rustc", "-vV"], text=True).strip(),
        "cargo": subprocess.check_output(["cargo", "-V"], text=True).strip(),
        "cargo_lock_sha256": file_hash(REPO_ROOT / "Cargo.lock"),
        "repository_head": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=REPO_ROOT, text=True).strip(),
    }
    if args.batch == "model-error":
        sources = [
            "packages/ai/src/models.ts", "packages/ai/src/api/lazy.ts", "packages/ai/src/telemetry.ts",
            "packages/ai/src/utils/event-stream.ts", "packages/telemetry/src/memory.ts",
        ]
        dist = [
            ("ai", "models.js"), ("ai", "api/lazy.js"), ("ai", "telemetry.js"),
            ("ai", "utils/event-stream.js"), ("telemetry", "index.js"), ("telemetry", "memory.js"),
        ]
        driver_paths = [
            UPSTREAM_LIFECYCLE, Path("crates/opi-ai/examples/lifecycle_differential.rs"),
            Path("crates/opi-ai/examples/lifecycle_differential/model_error.rs"),
        ]
        replay = replay_model_errors
    else:
        sources = [f"packages/telemetry/src/{name}.ts" for name in ("index", "memory", "render", "noop")]
        sources += [f"packages/telemetry/test/{name}.ts" for name in (
            "propagation.test", "propagation-worker", "store.test", "store-conformance", "render.test",
        )]
        dist = [("telemetry", f"{name}.js") for name in ("index", "memory", "render", "noop")]
        driver_paths = [UPSTREAM_MEMORY, Path("crates/opi-telemetry/examples/memory_differential.rs")]
        replay = replay_memory
    baseline = verify_baseline(snapshot, sources, dist)
    report = {
        "schema_version": 1, "batch": args.batch, "platform": platform.system(), "machine": platform.machine(),
        "pi": baseline, "rust": build, "driver_sources": {
            rel.as_posix(): file_hash(REPO_ROOT / rel)
            for rel in [*driver_paths, Path(__file__).resolve().relative_to(REPO_ROOT)]
        },
        "cases": replay(snapshot, build),
    }
    with args.output.open("x", encoding="utf-8", newline="\n") as stream:
        json.dump(report, stream, ensure_ascii=False, indent=2)
        stream.write("\n")
    for row in report["cases"]:
        print(row["scenario"], row["status"])
    print(file_hash(args.output))


if __name__ == "__main__":
    main()
