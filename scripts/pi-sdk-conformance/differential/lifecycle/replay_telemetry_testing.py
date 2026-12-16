"""Pair the released Pi adapter suite with the public opi-telemetry testing API."""

from __future__ import annotations

import argparse
import copy
import json
import platform
import subprocess
import sys
import uuid
from pathlib import Path
from urllib.parse import unquote

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, run_json, runtime_environment
from lifecycle.replay_telemetry import require, verify_baseline

INPUT = FIXTURE_DIR / "telemetry-testing.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/lifecycle/observe_telemetry_testing.mjs"
SELECTOR = "paired::observe_pi_1_6_1_telemetry_testing"
MARKER = "OPI_TELEMETRY_TESTING "
SOURCES = tuple(f"packages/telemetry/{entry}" for entry in (
    "package.json", "src/index.ts", "src/memory.ts", "src/metrics.ts", "src/noop.ts",
    "src/testing/index.ts", "src/testing/conformance.ts", "src/testing/types.ts",
    "test/conformance.test.ts",
))
DIST = tuple(("telemetry", f"{name}.{suffix}") for name in (
    "index", "memory", "metrics", "noop", "testing/index", "testing/types", "testing/conformance",
) for suffix in ("js", "d.ts"))
SCOPE = "pi-memory-scope"
SPAN = "pi-memory-span"
TRACE = "pi-memory-trace"


def rust_run(driver, repo):
    command = [str(driver), SELECTOR, "--ignored", "--exact", "--nocapture"]
    env = {**runtime_environment(), "OPI_TELEMETRY_TESTING_INPUT": str(INPUT)}
    result = subprocess.run(command, cwd=repo, check=True, capture_output=True, env=env, timeout=30)
    stdout = result.stdout.decode("utf-8")
    lines = [line.removeprefix(MARKER) for line in stdout.splitlines() if line.startswith(MARKER)]
    require(len(lines), 1, "exact Rust observer record")
    require("test result: ok. 1 passed; 0 failed; 0 ignored;" in stdout, True, "observer execution")
    return {
        "command": command, "exit_code": result.returncode, "trace": json.loads(lines[0]),
        "stdout": stdout, "stderr": result.stderr.decode("utf-8"),
    }


def normalize(observation, offset):
    """Align generated recorder IDs, preserving raw graph relationships and opaque carriers."""
    result = copy.deepcopy(observation)
    scopes = {}
    fixture_scopes = {}
    for fixture in result["fixtures"]:
        rows = fixture["spans"]
        require([s["id"] for s in rows], list(range(offset, len(rows) + offset)), "span start order")
        own = {s["context"][SCOPE] for s in rows}
        require(len(own), int(bool(rows)), "one scope per fixture")
        if rows:
            raw_scope = own.pop()
            uuid.UUID(raw_scope)
            require(raw_scope in scopes, False, "fixture scopes are isolated")
            scopes[raw_scope] = f'fixture-{fixture["id"]}'
            fixture_scopes[fixture["id"]] = raw_scope
        end = sorted(row["endSequence"] for row in rows if row.get("endSequence") is not None)
        require(end, list(range(offset, len(end) + offset)), "settlement sequence")

    def carrier(raw):
        if raw is None:
            return None
        require(set(raw), {SCOPE, SPAN, TRACE}, "memory carrier fields")
        scope, span, trace = raw[SCOPE], raw[SPAN], raw[TRACE]
        if scope in scopes:
            span = str(int(span) - offset)
        trace_scope, separator, trace_span = trace.partition(":")
        if trace_scope in scopes:
            trace = f"{scopes[trace_scope]}{separator}{int(trace_span) - offset}"
        return {SCOPE: scopes.get(scope, scope), SPAN: span, TRACE: trace}

    def normalize_span(row):
        require(row["context"][SPAN], str(row["id"]), "local ID and carrier agreement")
        row["id"] -= offset
        if row["parentId"] is not None:
            row["parentId"] -= offset
        row["context"] = carrier(row["context"])
        row["parentContext"] = carrier(row["parentContext"])
        for link in row["links"]:
            link["context"] = carrier(link["context"])
        if row["status"].get("error") is None:
            row["status"].pop("error", None)
        sequence = row.get("endSequence")
        require(row["settled"], sequence is not None, "settlement and sequence agreement")
        row["endSequence"] = None if sequence is None else sequence - offset

    for fixture in result["fixtures"]:
        for row in fixture["spans"]:
            normalize_span(row)
        for sample in fixture["measurements"]:
            context = sample["context"]
            if offset == 0:
                own = context and context[SCOPE] == fixture_scopes.get(fixture["id"])
                require(sample.pop("localSpanId"), int(context[SPAN]) if own else None, "local exemplar")
            sample["context"] = carrier(context)
            for field in ("description", "unit", "boundaries"):
                sample.setdefault(field, None)
    for row in result.get("open", []):
        normalize_span(row)
    return result


def expected_faults():
    """Match the exact marker identity chains and cleanup orders in both drivers."""
    def failure(marker):
        return {"failure": marker}

    def both(body, *ids):
        for ident in ids:
            body = {"cleanup": f"close:{ident}", "body": body}
        return body

    root_close = ["factory:1", "close:1"]
    reader = ["factory:1", "spans:1", "close:1"]
    multi = ["factory:1", "factory:2", "factory:3"]
    return {
        "factory-root": (failure("factory:1"), ["factory:1"]),
        "span-reader": (failure("spans:1"), reader),
        "cleanup-only": (failure("close:1"), reader),
        "reader-and-cleanup": (both(failure("spans:1"), 1), reader),
        "measurement-reader": (failure("metrics:1"), ["factory:1", "metrics:1", "close:1"]),
        "receiver-factory": (failure("factory:2"), [*multi[:2], "close:1"]),
        "worker-factory": (failure("factory:3"), [*multi, "close:2", "close:1"]),
        "worker-reader-and-cleanup": (
            both(failure("spans:3"), 3, 2, 1), [*multi, "spans:2", "spans:3", "close:3", "close:2", "close:1"],
        ),
        "metrics-absent": ("passed", root_close),
        "propagation-absent": ("passed", root_close),
        "fallback-reader-omits-roots": ("passed", reader),
        "event-write": (failure("event:1"), ["factory:1", "event:first", "close:1"]),
    }


def compare(pi, rust):
    comparisons = []

    def match(actual, expected, label):
        require(actual, expected, label)
        comparisons.append(label)

    match((pi["schema"], rust["schema"], pi["runtime"], rust["runtime"]), (1, 1, "pi", "rust"), "drivers")
    match(rust["cases"], pi["cases"], "public descriptors")
    match(len(pi["cases"]), 14, "case count")
    match(len({c["group"] for c in pi["cases"]}), 8, "group count")
    match((len(pi["normal"]), len(rust["normal"])), (14, 14), "normal runs")
    normal = []
    for case, p_raw, r_raw in zip(pi["cases"], pi["normal"], rust["normal"], strict=True):
        label = case["name"]
        left, right = normalize(p_raw, 1), normalize(r_raw, 0)
        match((left["outcome"], right["outcome"]), ("passed", "passed"), f"{label} passes")
        if case["group"] == "capabilities":
            match(left["order"], ["factory:1", "close:1"], "Pi checks capability identity")
            match(right["order"], ["factory:1", "metrics:1", "close:1"], "Rust checks observable metric routing")
            match(left["fixtures"][0]["measurements"], [], "Pi identity check emits no measurements")
            routed = right["fixtures"][0]["measurements"]
            match([(m["kind"], m["name"], m["value"], m["attributes"], m["context"]) for m in routed],
                  [("counter", "capabilities", 1.0, {"scope": scope}, None)
                   for scope in ("root", "span", "child", "extracted", "inert")],
                  "root, child, extracted and inert metric routing")
            right["fixtures"][0]["measurements"] = []
            right["order"] = left["order"]
        if label == "admits once synchronously and preserves the result":
            match(left["order"], ["factory:1", "spans:1", "spans:1", "close:1"], "Pi reads the admitted span twice")
            match(right["order"], ["factory:1", "spans:1", "close:1"], "Rust reads the admitted span once")
            left["order"] = right["order"]
        match(right["order"], left["order"], f"{label} lifecycle")
        match(right["fixtures"], left["fixtures"], f"{label} snapshots")
        normal.append(left)

    expected = expected_faults()
    match(set(pi["faults"]), set(expected), "Pi supplemental cases")
    match(set(rust["faults"]), set(expected), "Rust supplemental cases")
    faults = {}
    for name, (outcome, order) in expected.items():
        left, right = normalize(pi["faults"][name], 1), normalize(rust["faults"][name], 0)
        match(left["outcome"], outcome, f"{name} Pi outcome")
        rust_outcome = outcome
        if name in ("metrics-absent", "propagation-absent"):
            rust_outcome = "skipped"
        if name == "fallback-reader-omits-roots":
            rust_outcome = {"check": "fallback root count: expected 3, got 0"}
        match(right["outcome"], rust_outcome, f"{name} Rust outcome")
        match(left["order"], order, f"{name} Pi lifecycle")
        match(right["order"], order, f"{name} Rust lifecycle")
        if name == "event-write":
            p, = left["fixtures"][0]["spans"]
            r, = right["fixtures"][0]["spans"]
            match((p["settled"], p["endSequence"], p["status"]),
                  (True, 0, {"status": "error", "error": {"name": "Error", "message": "event:1"}}),
                  "Pi settles when the write throws")
            match((r["settled"], r["endSequence"], r["status"]),
                  (False, None, {"status": "ok"}), "Rust requires an explicit finish after a failed write")
            match((p["events"], r["events"]), ([], []), "failed event leaves no record")
            left["fixtures"][0]["spans"][0] = {k: v for k, v in p.items() if k not in ("settled", "endSequence", "status")}
            right["fixtures"][0]["spans"][0] = {k: v for k, v in r.items() if k not in ("settled", "endSequence", "status")}
        match(right["fixtures"], left["fixtures"], f"{name} snapshots")
        faults[name] = left

    left, right = normalize(pi["snapshot"], 1), normalize(rust["snapshot"], 0)
    match(right, left, "open and settled detached snapshots with foreign measurement exemplars")
    opened, = left["open"]
    finished, = left["fixtures"][0]["spans"]
    measurements = left["fixtures"][0]["measurements"]
    target, = left["fixtures"][1]["spans"]
    match((opened["settled"], finished["settled"]), (False, True), "observed open and final phases")
    match(finished, {**opened, "settled": True, "endSequence": 0}, "mutation leaves records unchanged")
    match(opened["attributes"], {"tags": ["initial"]}, "attributes are detached")
    match([event["name"] for event in opened["events"]], ["first", "second"], "span event order")
    match(opened["events"][0]["attributes"], {"tags": ["initial"]}, "event attributes are detached")
    match(opened["parentContext"], opened["links"][0]["context"], "opaque parent as link")
    match(opened["links"][1]["context"], target["context"], "foreign target link")
    match([m["value"] for m in measurements], [5.0, 6.0, 7.0, -1.0], "measurement order")
    match([m["context"] for m in measurements],
          [opened["context"], target["context"], opened["parentContext"], None], "measurement context order")
    return {"normal": normal, "faults": faults, "snapshot": left, "assertions": comparisons}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", required=True, type=Path)
    parser.add_argument("--rust-driver", required=True, type=Path)
    parser.add_argument("--profile", required=True, choices=("core", "tracing"))
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if args.rounds < 3:
        parser.error("--rounds must be at least three")
    try:
        snapshot = args.snapshot.resolve(strict=True)
        driver = args.rust_driver.resolve(strict=True)
        baseline = verify_baseline(snapshot, SOURCES, DIST)
        binary_hash = file_hash(driver)
        inputs = {str(p.relative_to(REPO_ROOT)): file_hash(p) for p in (INPUT, OBSERVER, Path(__file__).resolve())}
        args.output.mkdir(parents=True, exist_ok=False)
        install = snapshot.parent / "node_modules/@earendil-works/pi-telemetry/dist"
        urls = {name: unquote((install / path).resolve().as_uri()) for name, path in (
            ("root", "index.js"), ("testing", "testing/index.js"),
        )}
        results = []
        command = ["node", "--experimental-import-meta-resolve", str(OBSERVER), str(snapshot), str(INPUT)]
        for count in range(1, args.rounds + 1):
            pi, rust = run_json(command, REPO_ROOT), rust_run(driver, REPO_ROOT)
            round_path = args.output / f"round-{count:02}.json"
            collected = {"pi": pi, "rust": rust}
            round_path.write_text(json.dumps(collected, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
            require({name: unquote(url) for name, url in pi["trace"]["modules"].items()},
                    urls, "resolved published module URLs")
            projection = compare(pi["trace"], rust["trace"])
            if count == 1:
                first = projection
            else:
                require(projection, first, "pairwise repeatability")
            results.append({"file": round_path.name, "sha256": file_hash(round_path)})
        require(file_hash(driver), binary_hash, "Rust executable unchanged during replay")
        for path, digest in inputs.items():
            require(file_hash(REPO_ROOT / path), digest, f"replay input unchanged: {path}")
        cases = len(first["normal"]) + len(first["faults"]) + 1
        summary = {
            "baseline": baseline, "platform": platform.platform(), "profile": args.profile,
            "rustc": subprocess.check_output(["rustc", "--version"], text=True).strip(),
            "driver": str(driver), "driver_sha256": binary_hash, "inputs": inputs, "rounds": results,
            "paired_scenarios": cases * args.rounds, "assertions": len(first["assertions"]) * args.rounds,
            "projection": first, "status": "paired-partial",
        }
        (args.output / "summary.json").write_text(json.dumps(summary, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        print(f'{summary["paired_scenarios"]} paired scenarios, {summary["assertions"]} comparison assertions')
        return 0
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as error:
        print(f"telemetry testing replay failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
