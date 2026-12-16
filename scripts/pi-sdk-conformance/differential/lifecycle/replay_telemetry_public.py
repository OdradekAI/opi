"""Pair the Pi 1.6.1 Telemetry exports with an external Rust release consumer."""

from __future__ import annotations

import argparse
import json
import platform
import sys
from pathlib import Path
from urllib.parse import unquote

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from lifecycle import compare_lifecycle as lifecycle
from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, run_json
from sdk.replay_schema_corpus import build_probe, read, write
from lifecycle.replay_telemetry import (
    MODEL_ERROR_CASES, UPSTREAM_LIFECYCLE, UPSTREAM_MEMORY, compare_memory, require,
    validate_model_error, verify_baseline,
)


TOOLS = REPO_ROOT / DIFFERENTIAL_PATH / "tools"
PI = TOOLS / "lifecycle/observe_telemetry_public.mjs"
RUST = TOOLS / "lifecycle/observe_telemetry_public.rs"
INPUT = FIXTURE_DIR / "telemetry-public.json"
PUBLIC_MODULES = {"root": "index.js", "render": "render.js", "testing": "testing/index.js"}
ROOT_VALUES = [
    "InMemoryTelemetryContext", "NOOP_TELEMETRY_CONTEXT", "NOOP_TELEMETRY_METRICS",
    "NOOP_TELEMETRY_PROPAGATION", "createTypedMetrics", "createTypedSpanStarter",
    "defineTelemetrySchema", "telemetryNow",
]
SOURCES = ["packages/telemetry/" + name for name in (
    "package.json", "src/index.ts", "src/memory.ts", "src/metrics.ts", "src/noop.ts", "src/render.ts",
    "src/testing/index.ts", "src/testing/types.ts", "src/testing/conformance.ts", "test/store.test.ts",
    "test/render.test.ts", "test/conformance.test.ts",
)]
DIST = [("telemetry", name) for name in (
    *PUBLIC_MODULES.values(), "memory.js", "metrics.js", "noop.js", "testing/conformance.js",
)]
AUTO = {
    lifecycle.TERMINAL_AND_SPAN_BEFORE_EOF: None,
    lifecycle.HISTOGRAM_CREATION_FAILURE: "request-duration-histogram-creation-failure",
    lifecycle.REQUEST_SPAN_START_FAILURE: "request-span-start-failure",
    lifecycle.FIRST_CHUNK_WRITE_FAILURE: "first-chunk-event-write-failure",
    lifecycle.FIRST_CHUNK_DURATION_FAILURE: "first-chunk-duration-record-failure",
    lifecycle.RESULT_ATTRIBUTE_WRITE_FAILURE: "result-attribute-write-failure",
    lifecycle.REQUEST_DURATION_FAILURE: "request-duration-record-failure",
    lifecycle.DEFERRED_LOCAL_CANCEL_BEFORE_DONE: "deferred-local-cancel-before-done",
    lifecycle.DEFERRED_LOCAL_CANCEL_AFTER_DONE: "deferred-local-cancel-after-done",
    lifecycle.DEFERRED_STREAM_SOURCE_CLEANUP: None,
}
AI_PATHS = ("models", "telemetry", "api/lazy", "utils/event-stream")


def compare_render(left, right):
    require(set(left), {"empty", "round", "order", "forest", "host_values"}, "Pi render inventory")
    require(set(right), set(left), "Rust render inventory")
    common = {
        "empty": "",
        "round": "round (-0.001ms)\n  · round (+0ms)",
        "forest": "first (1ms)\n  child\\u000acontinued (0.5ms) error Error\\u007f: controlled\\u000amessage\nsecond (1ms)",
    }
    for key, value in common.items():
        require(left[key], value, f"Pi render {key}")
        require(right[key], value, f"Rust render {key}")
    order_tail = '  → link trace some\\u0085trace span some\\u001bspan'
    require(left["order"], (
        'keys 2=2 10=10 4294967294=4 z=2 4294967295=5 00=0 a=1 (1ms) error\n'
        '  · keys z=[true,false] a=["x","y"] (+0ms)\n' + order_tail + ' z="v\\n" a=1'
    ), "Pi span, event and link key order")
    require(right["order"], (
        'keys 00=0 10=10 2=2 4294967294=4 4294967295=5 a=1 z=2 (1ms) error\n'
        '  · keys a=["x","y"] z=[true,false] (+0ms)\n' + order_tail + ' a=1 z="v\\n"'
    ), "Rust span, event and link key order")
    fields = ["value=1473605851336156.2", "list=[1473605851336156.2,null,null]"]
    tail = " (Infinityms)\n  · nan (+NaNms)\n  · min (+-Infinityms)"
    require(left["host_values"], "host-values " + " ".join(fields) + tail, "Pi host values")
    require(right["host_values"], "host-values " + " ".join(reversed(fields)) + tail, "Rust host values")


def compare_query(pi, rust):
    shared = {
        "default_length": 20, "pages_cover_all": True, "ordered": True, "cursor_shape": True,
        "cursor_roundtrip": True, "pages_after_default": 2, "cursor_bounds": [1, 0],
        "zero_empty": [0, False],
    }
    require(pi, shared | {"zero_matched": "TypeError", "invalid_cursor": ["SyntaxError", 0]}, "Pi queries")
    require(rust, shared | {"zero_matched": [0, False], "invalid_cursor": [True, True]}, "Rust queries")


def verify_clock(clock, side):
    before, after = clock["before"], clock["after"]
    start, end, event = clock["start"], clock["end"], clock["event"]
    anchored_before, anchored_after = clock["anchoredBefore"], clock["anchoredAfter"]
    require(before - 11 <= anchored_before <= start <= end <= anchored_after <= after + 11,
            True, f"{side} public clock brackets the span")
    require(1 <= event <= end - start + 0.002, True, f"{side} relative event time")
    interval = clock["interval"]
    require(interval % 10_000 == 0 and before // 10_000 <= interval / 10_000 <= after // 10_000,
            True, f"{side} wall-clock metric interval")
    require(all(abs(n * 1000 - round(n * 1000)) <= 0.25 for n in (start, end, event, anchored_before, anchored_after)),
            True, f"{side} microsecond rounding")


def compare_direct(pi, rust):
    phases = ["none", "start", "attributes", "event", "status", "finish"]
    order = ["start", "body", "attributes", "event", "status", "finish"]
    for upstream, rows in ((True, pi), (False, rust)):
        require([row["phase"] for row in rows], phases, f"direct fault phases, Pi={upstream}")
        for phase, row in zip(phases, rows):
            if phase == "start":
                records = []
            else:
                records = [{
                    "settled": upstream or phase == "none",
                    "status": "error" if upstream and phase in ("attributes", "event", "status") else "ok",
                    "attributes": int(phase != "attributes"), "events": int(phase not in ("attributes", "event")),
                }]
            expected = {
                "phase": phase, "error": None if phase == "none" else f"host-{phase}", "source": True,
                "order": order if phase == "none" else order[:order.index(phase) + 1], "records": records,
            }
            require(row, expected, f"direct {phase}, Pi={upstream}")


def compare_exports(pi, rust):
    shared = ["none", "flush", "close", "both"]
    for upstream, rows in ((True, pi), (False, rust)):
        require([row["fault"] for row in rows], shared if upstream else shared + ["cancel-flush", "cancel-close"],
                f"host fixture inventory, Pi={upstream}")
        for row in rows:
            fault = row["fault"]
            flush_failed, close_failed = fault in ("flush", "both"), fault in ("close", "both")
            cancelled = fault.startswith("cancel-")
            committed = not (flush_failed or fault == "cancel-flush")
            order = ["flush:begin"]
            if fault != "cancel-flush":
                order += ["flush:commit" if committed else "flush:error"]
                if upstream and committed:
                    order += ["flush:begin", "flush:unchanged"]
                order.append("close:begin")
            require(row, {
                "fault": fault, "outcome": "cancelled" if cancelled else "failed" if fault != "none" else "passed",
                "order": order + ["release"], "before_commit": [],
                "committed": [{"name": "success", "status": "ok", "events": []}] if committed else [],
                "causes": (["flush-marker"] if flush_failed else []) + (["close-marker"] if close_failed else []),
            }, f"file export {fault}, Pi={upstream}")


def compare_public(data, baseline, input):
    pi, rust = (data[side]["trace"] for side in ("pi", "rust"))
    install = Path(baseline["snapshot"]).parent / "node_modules/@earendil-works/pi-telemetry/dist"
    require({key: unquote(url) for key, url in pi["modules"].items()},
            {key: unquote((install / name).resolve().as_uri()) for key, name in PUBLIC_MODULES.items()},
            "resolved published Telemetry entry points")
    require(pi["exports"], {
        "root": ROOT_VALUES, "render": ["renderTrace"], "testing": ["createTelemetryAdapterConformance"],
        "memory_lifecycle": ["undefined"] * 3,
    }, "Telemetry exports and memory lifecycle")
    require(data["source"]["trace"], {key: "ERR_MODULE_NOT_FOUND" for key in PUBLIC_MODULES}, "npm source condition")
    compare_render(pi["render"], rust["render"])
    compare_query(pi["query"], rust["query"])
    compare_direct(pi["direct"], rust["direct"])
    compare_exports(pi["export"], rust["export"])
    require(rust["status_wire"], pi["status_wire"], "status-only span JSON")
    for name in ("pi_render_rust_wire", "rust_render_pi_wire"):
        require(data[name]["trace"], {"text": "status-only (1ms) error"}, name)
    verify_clock(pi["clock"], "Pi")
    verify_clock(rust["clock"], "Rust")
    require(data["clock_step"]["trace"], {
        "anchored": input["clock"]["expected"], "spans": [["parent", 2, 7], ["child", 30002, 0]],
        "event": 3, "metric": 30000,
    }, "simulated Pi wall step")
    shared = [
        "npm-default-resolution", "render-empty", "render-negative-half", "render-forest",
        "render-number-values", "render-status-wire", "query-default-page-and-continuation",
        "query-utf16-cursor", "query-empty-zero-limit", "clock-epoch-elapsed-and-metric",
        "direct-none", "direct-start-error", "file-export-flush-error", "file-export-both-errors",
    ]
    retained = [
        "render-attribute-key-order", "query-zero-limit-with-matches", "query-invalid-cursor",
        "direct-attributes-error", "direct-event-error", "direct-status-error", "direct-finish-error",
        "file-export-success-second-read", "file-export-close-error-second-read",
    ]
    return {
        "shared": shared, "retained": retained, "host_specific": [
            "npm-source-condition", "simulated-pi-wall-step", "rust-cancel-flush", "rust-cancel-close",
        ],
    }


def read_examples(cargo_json: Path):
    examples = {}
    for line in cargo_json.read_text(encoding="utf-8-sig").splitlines():
        if not line.startswith('{"reason":"compiler-artifact"'):
            continue
        row = json.loads(line)
        name = row["target"]["name"]
        if row["executable"] and name in ("memory_differential", "lifecycle_differential"):
            require(row["profile"]["opt_level"], "3", f"release {name}")
            require(row["profile"]["test"], False, f"non-test {name}")
            if name in examples:
                raise ValueError(f"duplicate Cargo artifact for {name}")
            path = Path(row["executable"])
            examples[name] = {"path": str(path), "sha256": file_hash(path)}
    require(set(examples), {"memory_differential", "lifecycle_differential"}, "release examples")
    return examples


def replay_extra(snapshot, examples):
    mem = {}
    for side, command in (
        ("pi", ["node", str(REPO_ROOT / UPSTREAM_MEMORY), str(snapshot)]),
        ("rust", [examples["memory_differential"]["path"]]),
    ):
        mem[side] = run_json([*command, "observations"], REPO_ROOT)
    compare_memory(mem["pi"]["trace"], mem["rust"]["trace"])
    auto = {}
    for case in (*AUTO, *MODEL_ERROR_CASES):
        pair = {
            "pi": run_json([
                "node", "--experimental-import-meta-resolve", str(REPO_ROOT / UPSTREAM_LIFECYCLE),
                "--published", "--snapshot", str(snapshot), "--case", case,
            ], REPO_ROOT),
            "rust": run_json([examples["lifecycle_differential"]["path"], case], REPO_ROOT),
        }
        pi, rust = (pair[side]["trace"] for side in ("pi", "rust"))
        if case in MODEL_ERROR_CASES:
            validate_model_error(pi, "pi", case)
            validate_model_error(rust, "rust", case)
            pair["comparison"] = {"status": "difference", "difference": {"id": case}}
        else:
            result = lifecycle.compare_traces(pi, rust, case)
            expected_id = AUTO[case]
            require(result["status"], "difference" if expected_id else "pass", f"automatic {case}: {result}")
            require((result.get("difference") or {}).get("id"), expected_id, f"automatic difference ID for {case}")
            pair["comparison"] = result
        auto[case] = pair
    return {"memory": mem, "automatic": auto}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", required=True, type=Path)
    parser.add_argument("--cargo-json", required=True, type=Path)
    parser.add_argument("--profile", required=True, choices=("core", "tracing"))
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if args.rounds < 3:
        parser.error("--rounds must be >= 3")
    snapshot = args.snapshot.resolve(strict=True)
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    sources = SOURCES + ([f"packages/ai/src/{path}.ts" for path in AI_PATHS] if args.profile == "tracing" else [])
    dist = DIST + ([("ai", f"{path}.js") for path in AI_PATHS] if args.profile == "tracing" else [])
    baseline = verify_baseline(snapshot, sources, dist)
    rust = build_probe(args.cargo_json.resolve(strict=True), output, source=RUST, release=True,
                       externs=frozenset({"opi_telemetry", "serde_json"}), stem="observe-telemetry-public")
    actual_features = rust["libraries"]["opi_telemetry"]["features"]
    require("tracing" in actual_features, args.profile == "tracing", "release Telemetry feature profile")
    examples = read_examples(args.cargo_json) if args.profile == "tracing" else {}
    inputs = [INPUT, PI, RUST, Path(__file__).resolve()]
    if examples:
        inputs += [REPO_ROOT / path for path in (UPSTREAM_MEMORY, UPSTREAM_LIFECYCLE)]
        inputs += [Path(lifecycle.__file__), Path(sys.modules["replay_telemetry"].__file__)]
    inputs = {str(path.relative_to(REPO_ROOT)): file_hash(path) for path in inputs}
    fixture = read(INPUT)
    round_files = []
    first = None
    for count in range(1, args.rounds + 1):
        directory = output / f"round-{count:02}"
        directory.mkdir()
        node = ["node", "--experimental-import-meta-resolve", str(PI), str(snapshot), str(INPUT), str(directory)]
        child = [rust["exe"], str(INPUT), str(directory)]
        data = {"pi": run_json(node, REPO_ROOT), "rust": run_json(child, REPO_ROOT)}
        for side in ("pi", "rust"):
            write(directory / f"{side}-wire.json", data[side]["trace"]["status_wire"])
        data["pi_render_rust_wire"] = run_json([*node, "wire", str(directory / "rust-wire.json")], REPO_ROOT)
        data["rust_render_pi_wire"] = run_json([*child, str(directory / "pi-wire.json")], REPO_ROOT)
        data["clock_step"] = run_json([*node, "clock-step"], REPO_ROOT)
        data["source"] = run_json([node[0], "--conditions=source", *node[1:], "resolve"], REPO_ROOT)
        record = directory / "replay.json"
        write(record, data)
        projection = compare_public(data, baseline, fixture)
        if examples:
            extra = replay_extra(snapshot, examples)
            write(directory / "existing-scenarios.json", extra)
            projection["legacy_memory"] = "passed-with-documented-key-order"
            projection["automatic"] = {key: sample["comparison"] for key, sample in extra["automatic"].items()}
        if first is None:
            first = projection
        else:
            require(projection, first, "repeatable comparison")
        round_files.append({
            str(path.relative_to(output)): file_hash(path) for path in sorted(directory.iterdir())
        })
    require(file_hash(Path(rust["exe"])), rust["sha256"], "unchanged optimized Rust driver")
    for row in examples.values():
        require(file_hash(Path(row["path"])), row["sha256"], "unchanged release example")
    for path, digest in inputs.items():
        require(file_hash(REPO_ROOT / path), digest, f"unchanged replay input {path}")
    summary = {
        "baseline": baseline, "platform": platform.platform(), "profile": args.profile,
        "build": rust, "release_examples": examples, "inputs": inputs, "rounds": round_files,
        "projection": first, "status": "paired-partial",
    }
    write(output / "summary.json", summary)
    print(f"{args.profile}: {args.rounds} rounds, {len(first['shared']) + len(first['retained'])} paired public scenarios per round")
    if examples:
        print(f"{len(first['automatic'])} automatic observations and the §15 memory scenario per round")


if __name__ == "__main__":
    main()
