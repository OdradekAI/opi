"""Pair Pi Mistral repeated finish tails with Opi."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, file_hash, run_trace
from pi_source import ai_runtime


PI_ENTRIES = (
    "packages/ai/dist/models.js",
    "packages/ai/dist/api/mistral-conversations.js",
)
PI_PROBE = DIFFERENTIAL_PATH / "tools/providers/observe_mistral_repeated_finish.mjs"
PI_SOURCES = ("packages/ai/src/api/mistral-conversations.ts",)


def require(condition: bool, message: str) -> None:
    if not condition:
        raise ValueError(message)


def normalized(value: dict) -> dict:
    return {
        "case": value["case"],
        "cases": [
            {key: row[key] for key in ("route", "stop", "raw_stop", "usage", "done_count", "provider_events", "requests")}
            for row in value["cases"]
        ],
    }


def start_differences(pi: dict, rust: dict) -> list[str]:
    def starts(trace: dict) -> list[bool]:
        observed = []
        for row in trace["cases"]:
            events = row["event_types"]
            has_start = events[:1] == ["start"]
            require(events.count("start") == int(has_start), f"{row['route']} Start order")
            observed.append(has_start)
        return observed

    if starts(pi) == starts(rust):
        return []
    return ["The observed native Start event differs between the paired SDK traces."]


def compare_traces(fixture_value: dict, pi: dict, rust: dict) -> None:
    for label, value in (("Pi", pi), ("Rust", rust)):
        require(value["case"] == fixture_value["id"], f"{label} case identity")
        require({row["route"] for row in value["cases"]} == {"simple", "direct"}, f"{label} route coverage")
        for row in value["cases"]:
            require(row["stop"] == fixture_value["expected"]["stop"], f"{label} stop")
            require(row["raw_stop"] == fixture_value["expected"]["raw_stop"], f"{label} raw stop")
            require(row["usage"] == {"input": 10, "output": 9, "total": 19}, f"{label} usage")
            require(row["done_count"] == 1, f"{label} done count")
            require(row["requests"] == 1, f"{label} request count")
    expected_events = [
        {"finish": chunk.get("choices", [{}])[0].get("finish_reason") if chunk.get("choices") else None,
         "output": chunk.get("usage", {}).get("completion_tokens")}
        for chunk in fixture_value["chunks"]
    ]
    for label, value in (("Pi", pi), ("Rust", rust)):
        for row in value["cases"]:
            require(row["provider_events"] == expected_events, f"{label} raw observer order")
    require(normalized(pi) == normalized(rust), "Pi and Rust normalized traces differ")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, required=True)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.output.exists():
        parser.error(f"refusing to overwrite evidence: {args.output}")
    repo, snapshot, fixture, rust = (p.resolve() for p in (args.repo, args.snapshot, args.fixture, args.rust_executable))
    fixture_value = json.loads(fixture.read_text(encoding="utf-8"))
    for source in PI_SOURCES:
        require((snapshot / source).is_file(), f"missing Pi source: {source}")
    runtime = ai_runtime(snapshot, PI_ENTRIES)
    inputs = {
        str(path): file_hash(path)
        for path in (repo / PI_PROBE, fixture, Path(__file__), rust, *(snapshot / source for source in PI_SOURCES))
    }
    pi_command = ["node", "--conditions=source", str(repo / PI_PROBE), str(snapshot), str(fixture)]
    rust_command = [str(rust), "--exact", "repeated_finish_usage_is_deferred_until_eof", "--nocapture"]
    pi_runs = [run_trace(pi_command, repo) for _ in range(3)]
    rust_runs = [run_trace(rust_command, repo) for _ in range(3)]
    require(all(row["trace"] == pi_runs[0]["trace"] for row in pi_runs), "Pi trace is unstable")
    require(all(row["trace"] == rust_runs[0]["trace"] for row in rust_runs), "Rust trace is unstable")
    pi, rust_trace = pi_runs[0]["trace"], rust_runs[0]["trace"]
    compare_traces(fixture_value, pi, rust_trace)
    require(ai_runtime(snapshot, PI_ENTRIES) == runtime, "Pi runtime changed during replay")
    result = {
        "schemaVersion": 1,
        "status": "PASS",
        "revision": runtime["revision"],
        "pi_runtime": runtime,
        "scope": "Mistral repeated finish, usage-only tail and final terminal usage on simple and direct routes",
        "inputs": inputs,
        "expected": fixture_value["expected"],
        "pi_runs": pi_runs,
        "rust_runs": rust_runs,
        "differences": start_differences(pi, rust_trace),
    }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"status": result["status"], "runs": 3}))


if __name__ == "__main__":
    main()
