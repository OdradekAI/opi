"""Replay image generation and classifier APIs from Pi 1.6.1 and the Rust SDK."""

from __future__ import annotations

import argparse
import json
import math
import platform
import subprocess
import sys
from collections import Counter
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, runtime_environment
from lifecycle.replay_telemetry import require, verify_baseline

OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/catalog/observe_image_classifiers.mjs"
APIS = ("openrouter-images", "typesafe-system-one", "cloudflare-workers-ai-system-one",
        "openai-decisions", "pi-decision", "llama-cpp-classify")
WIRE_HEADERS = ("authorization", "content-type", "x-fixture-option", "typesafe-danger-zone-images")
SETUP = frozenset(("/tokenize", "/apply-template"))
PRIVATE = "upstream-private-fixture"
RETAINED = {
    "image-reject-on-success": "Rust keeps facts acquired before the success observer failed.",
    "image-partial-usage": "Rust exposes partial counts with unknown total and cost.",
}


def close(left, right):
    """Permit machine-level rounding of non-integer SDK accounting and scores."""
    if isinstance(left, dict) and isinstance(right, dict):
        return left.keys() == right.keys() and all(close(left[key], right[key]) for key in left)
    if isinstance(left, list) and isinstance(right, list):
        return len(left) == len(right) and all(close(a, b) for a, b in zip(left, right))
    if type(left) in (float, int) and type(right) in (float, int):
        if type(left) is float or type(right) is float:
            return math.isclose(left, right, rel_tol=1e-12, abs_tol=1e-14)
    return type(left) is type(right) and left == right


def canonical_result(result):
    result = {key: result.get(key) for key in (
        "api", "provider", "model", "stopReason", "output", "answers", "responseId", "usage")}
    if result["usage"] is not None:
        usage = dict(result["usage"])
        usage.setdefault("reported", True)
        if usage["cost"] is not None:
            usage["cost"] = {"totalFromProvider": False, **usage["cost"]}
        result["usage"] = usage
    return result


def shape_order(value):
    # Keep ordered declarations on the object-shaped System One and Pi wires.
    ordered = {}
    if isinstance(value, dict):
        for key, body in value.items():
            if key in {"questions", "criteria"} and isinstance(body, dict):
                ordered[key] = list(body)
                ordered.update((f"{key}.{id}", shape_order(item)) for id, item in body.items())
            elif key in {"input", "context"}:
                ordered[key] = shape_order(body)
    return ordered


def canonical_requests(trace):
    output, setup = [], []
    for request in trace["requests"]:
        body = request["body"]
        wire = (request["method"], request["path"],
                {header: request["headers"].get(header) for header in WIRE_HEADERS}, body, shape_order(body))
        if request["path"] in SETUP:
            setup.append(wire)
        else:
            # Pi schedules the independent llama tokenizations/template together.
            # Require their exact requests at the same dependency boundary.
            output.extend(sorted(setup, key=lambda wire: json.dumps(wire, sort_keys=True)))
            setup.clear()
            output.append(wire)
    output.extend(sorted(setup, key=lambda wire: json.dumps(wire, sort_keys=True)))
    return output


def check_retention(name, pi, rust, baseline, check):
    if name == "image-reject-on-success":
        check(pi["output"] == [] and pi["usage"] is None and pi["responseId"] is None,
              "Pi success observer rejects before projecting facts")
        for field in ("output", "responseId", "usage"):
            check(close(rust[field], baseline[field]), f"Rust retained {field}")
            rust[field] = pi[field]
    if name == "image-partial-usage":
        check(close(pi["usage"], {"input": 0, "output": 2, "cacheRead": 0, "cacheWrite": 0,
                                  "totalTokens": 2, "reported": True, "cost": {
                                      "input": 0, "output": 0.000016, "cacheRead": 0, "cacheWrite": 0,
                                      "total": 0.000016, "totalFromProvider": False,
                                  }}), "Pi completes partial usage")
        check(rust["usage"] == {"input": 0, "output": 2, "cacheRead": 0, "cacheWrite": 0,
                                "totalTokens": None, "reported": False, "cost": None},
              "Rust keeps partial usage unknown")
        rust["usage"] = pi["usage"]


def compare(rows):
    cases = {row["name"]: row for row in rows}
    require(len(cases), len(rows), "unique scenarios")
    require(set(APIS), {row["pi"]["model"]["api"] for row in rows}, "all operation APIs")
    baseline = canonical_result(cases["image-models"]["pi"]["result"])
    reports = {}
    for name, scenario in cases.items():
        expected = scenario["expected"]
        pi, rust = scenario["pi"], scenario["rust"]
        failures = []

        def check(condition, label):
            if not condition:
                failures.append(label)

        for runtime, trace in (("pi", pi), ("rust", rust)):
            result, attempts = trace["result"], trace["attempts"]
            check(result["stopReason"] == expected["terminal"], f"{runtime} terminal")
            check(bool(result.get("errorMessage")) == (expected["terminal"] != "stop"), f"{runtime} diagnostic")
            check(len(attempts) == expected["attempts"]
                  and [item["status"] for item in attempts] == expected["statuses"],
                  f"{runtime} script attempt sequence")
            check([data for event, data in trace["events"] if event == "response"] == expected["responseEvents"],
                  f"{runtime} expected callback statuses and attempts")
            if runtime == "rust":
                check(result["typedError"] == (expected["terminal"] != "stop"), "Rust typed error")
                check(PRIVATE not in (result.get("errorMessage") or ""), "Rust remote diagnostic redaction")
            if name.endswith("-cancel-body") or name == "image-timeout-retry":
                check(bool(attempts) and attempts[0]["disconnected"] is True, f"{runtime} released held response")
            if "minimumRetryMs" in expected:
                intervals = trace["retryIntervalsMs"]
                check(bool(intervals) and intervals[0] >= expected["minimumRetryMs"],
                      f"{runtime} timeout backoff")
            wire = [request for request in trace["requests"] if request["path"] not in SETUP]
            check(len(wire) == len(attempts), f"{runtime} wire attempt count")
            check(all(request["body"].get("fixture_hook") == "applied" for request in wire),
                  f"{runtime} sends the transformed payload")
            if name in {"image-retry", "image-timeout-retry", "typesafe-retry", "decisions-retry",
                        "llama-retry-readout"}:
                check(len(wire) >= 2 and wire[0]["bodyText"] == wire[1]["bodyText"],
                      f"{runtime} reuses frozen request bytes")
            check(all(attempt["observedBeforeBody"] is not False for attempt in attempts),
                  f"{runtime} called headers before body release")

        check(pi["model"] == rust["model"] and pi["context"] == rust["context"], "same SDK input")
        check(canonical_requests(pi) == canonical_requests(rust), "actual requests")
        check(pi["events"] == rust["events"], "ordered payload and response callbacks")
        left, right = canonical_result(pi["result"]), canonical_result(rust["result"])
        check_retention(name, left, right, baseline, check)
        for field in left:
            check(close(left[field], right[field]), f"result {field}")

        if name == "image-models":
            check(left["output"] == [{"type": "text", "text": "First choice"},
                                    {"type": "image", "mimeType": "image/png", "data": "QUJD"},
                                    {"type": "image", "mimeType": "image/webp", "data": "REVG"}],
                  "first choice exact ordered blocks")
        if name in {"decisions-retry", "typesafe-retry", "cloudflare-clef"}:
            check(left["usage"] is not None and all(left["usage"][key] == value for key, value in (
                ("input", 300), ("output", 40), ("cacheRead", 1600), ("cacheWrite", 100), ("totalTokens", 2040)
            )), "classifier cache split")
        if name == "openrouter-system-one":
            check(left["answers"] == {} and left["responseId"] == "gen-system-fixture"
                  and close(left["usage"]["cost"]["total"], 0.046)
                  and left["usage"]["cost"]["totalFromProvider"], "OpenRouter retains billed facts after answer error")
        if name.endswith("-slow-observer"):
            for side in (pi, rust):
                check(side["events"][-1:] == [["observer-settled", None]]
                      and "timed out" in side["result"].get("errorMessage", ""), "settles observer before timeout")
        if name in {"cloudflare-image-limit", "decisions-image-limit"}:
            limit = 4 if name == "cloudflare-image-limit" else 128
            for side in (pi, rust):
                check(f"at most {limit} images" in side["result"].get("errorMessage", ""), "declared image limit")
        if name == "llama-retry-readout":
            depths = tuple(item["body"]["n_probs"] for item in pi["requests"] if item["path"] == "/completion")
            check(depths == (256, 256, 4096), "readout depths and retry")

        reports[name] = {
            "api": pi["model"]["api"], "entry": pi["entry"],
            "requests": {side: len(scenario[side]["requests"]) for side in ("pi", "rust")},
            "callbacks": {side: len(scenario[side]["events"]) for side in ("pi", "rust")},
            "failures": failures, "retained": RETAINED.get(name),
        }
    return reports


def pi_sources():
    prefix = "packages/ai/src/"
    entries = ["models", "compat", "images", "images-api-registry", "providers/images/register-builtins",
               "api/classifier-shared", "api/system-one-shared", "utils/provider-retry",
               "utils/headers", "utils/openrouter-cost", "utils/identity"]
    entries.extend(f"api/{api}{suffix}" for api in APIS for suffix in ("", ".lazy"))
    return [prefix + entry + ".ts" for entry in entries], [("ai", entry + ".js") for entry in entries]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", required=True, type=Path)
    parser.add_argument("--rust-executable", required=True, type=Path)
    parser.add_argument("--output-dir", required=True, type=Path)
    args = parser.parse_args(argv)
    try:
        snapshot = args.snapshot.resolve(strict=True)
        executable = args.rust_executable.resolve(strict=True)
        baseline = verify_baseline(snapshot, *pi_sources())
        candidate = file_hash(executable)
        output = args.output_dir.resolve()
        output.mkdir(parents=True)
        command = ["node", "--experimental-import-meta-resolve", str(OBSERVER), str(snapshot.parent), str(executable)]
        completed = subprocess.run(command, capture_output=True, cwd=REPO_ROOT, env=runtime_environment(), timeout=120)
        trace = output / "trace.json"
        trace.write_bytes(completed.stdout)
        stderr = output / "node.stderr"
        stderr.write_bytes(completed.stderr)
        require(completed.returncode, 0, f"observer exit (see {stderr})")
        require(file_hash(executable), candidate, "candidate that executed")
        rows = json.loads(completed.stdout)
        cases = compare(rows)
        outcomes = Counter(case["api"] for case in cases.values())
        failed = [name for name, case in cases.items() if case["failures"]]
        report = {
            "status": "match" if not failed else "differences", "platform": platform.platform(),
            "command": command, "exit": completed.returncode,
            "node_stderr_sha256": file_hash(stderr), "trace_sha256": file_hash(trace),
            "observer_sha256": file_hash(OBSERVER), "pi": baseline, "rust_executable_sha256": candidate,
            "counts": outcomes, "cases": cases,
        }
        report_path = output / "report.json"
        report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")
        print(json.dumps({"status": report["status"], "cases": len(cases), "failed": failed, "report": str(report_path)}))
        return int(bool(failed))
    except (KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(2, f"image/classifier replay: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
