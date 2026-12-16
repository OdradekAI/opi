"""Pair Pi OpenAI Responses terminal tails with Opi."""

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
    "packages/ai/src/api/openai-responses.ts",
    "packages/ai/src/utils/transcript.ts",
)
PI_PROBE = DIFFERENTIAL_PATH / "tools/providers/observe_responses_repeated_terminal.mjs"
PI_SOURCES = (
    "packages/ai/src/api/openai-responses.ts",
    "packages/ai/src/api/openai-responses-shared.ts",
)


def require(condition: bool, message: str) -> None:
    if not condition:
        raise ValueError(message)


def normalized(trace: dict) -> dict:
    return {key: value for key, value in trace.items() if key != "provider_events"}


def compare_traces(fixture_value: dict, pi: dict, rust: dict) -> None:
    expected = fixture_value["expected"]
    for label, trace in (("Pi", pi), ("Rust", rust)):
        require(trace["case"] == fixture_value["id"], f"{label} case identity")
        require(trace["stop"] == expected["stop"], f"{label} terminal stop")
        require(trace["raw_stop"] == expected["raw_stop"], f"{label} raw stop")
        require(trace["usage"] == {"input": expected["input"], "output": expected["output"], "total": expected["total"]}, f"{label} usage")
        require(trace["done_count"] == expected["done_count"], f"{label} Done count")
        require(trace["event_types"] == ["start", "done"], f"{label} event order")
    require(pi["provider_events"] == [event["type"] for event in fixture_value["events"]], "Pi tail observer order")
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

    repo = args.repo.resolve()
    snapshot = args.snapshot.resolve()
    fixture = args.fixture.resolve()
    rust_executable = args.rust_executable.resolve()
    fixture_value = json.loads(fixture.read_text(encoding="utf-8"))
    expected = fixture_value["expected"]
    for name in PI_SOURCES:
        require((snapshot / name).is_file(), f"missing Pi source: {name}")
    runtime = ai_runtime(snapshot, PI_ENTRIES)
    inputs = {
        str(path): file_hash(path)
        for path in (repo / PI_PROBE, fixture, Path(__file__), rust_executable, *(snapshot / name for name in PI_SOURCES))
    }

    pi_command = [
        "node",
        "--conditions=source",
        str(repo / PI_PROBE),
        str(snapshot),
        str(fixture),
    ]
    rust_command = [
        str(rust_executable),
        "--exact",
        "repeated_terminal_usage_is_deferred_until_eof",
        "--nocapture",
    ]
    pi_runs = [run_trace(pi_command, repo) for _ in range(3)]
    rust_runs = [run_trace(rust_command, repo) for _ in range(3)]
    require(all(row["trace"] == pi_runs[0]["trace"] for row in pi_runs), "Pi trace is unstable")
    require(all(row["trace"] == rust_runs[0]["trace"] for row in rust_runs), "Rust trace is unstable")
    pi = pi_runs[0]["trace"]
    rust = rust_runs[0]["trace"]
    compare_traces(fixture_value, pi, rust)
    require(ai_runtime(snapshot, PI_ENTRIES) == runtime, "Pi runtime changed during replay")
    result = {
        "schemaVersion": 1,
        "status": "PASS",
        "revision": runtime["revision"],
        "pi_runtime": runtime,
        "scope": "OpenAI Responses repeated terminal usage and tail observer ordering on the shared HTTP adapter",
        "inputs": inputs,
        "expected": expected,
        "pi_runs": pi_runs,
        "rust_runs": rust_runs,
        "differences": [
            "Pi exposes provider_events from every source item; Rust's direct fixture helper exposes normalized event_types only.",
        ],
    }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"status": result["status"], "runs": 3}))


if __name__ == "__main__":
    main()
