"""Pair Pi Bedrock repeated-metadata handling with Opi."""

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
    "packages/ai/dist/api/bedrock-converse-stream.js",
)
PI_PROBE = DIFFERENTIAL_PATH / "tools/providers/observe_bedrock_repeated_metadata.mjs"
PI_LOADER = DIFFERENTIAL_PATH / "tools/providers/bedrock_mock_loader.mjs"
PI_MOCK = DIFFERENTIAL_PATH / "tools/providers/bedrock_mock_runtime.mjs"
PI_SOURCES = (
    "packages/ai/src/api/bedrock-converse-stream.ts",
    "packages/ai/src/utils/event-stream.ts",
)


def require(condition: bool, message: str) -> None:
    if not condition:
        raise ValueError(message)


def compare_traces(fixture_value: dict, pi: dict, rust: dict) -> None:
    expected = fixture_value["expected"]
    for label, trace in (("Pi", pi), ("Rust", rust)):
        require(trace["case"] == fixture_value["id"], f"{label} case identity")
        require(trace["stop"] == expected["stop"], f"{label} normalized stop")
        require(trace["raw_stop"] == expected["raw_stop"], f"{label} raw stop")
        require(trace["usage"]["input"] == expected["input_tokens"], f"{label} input usage")
        require(trace["usage"]["output"] == expected["output_tokens"], f"{label} output usage")
        require(trace["usage"]["cache_read"] == expected["cache_read_tokens"], f"{label} cache usage")
        require(trace["done_count"] == expected["done_count"], f"{label} done count")
        require(trace["events"] == ["start", "text_start", "text_delta", "text_end", "done"], f"{label} event order")
    require(pi == rust, "Pi and Rust traces differ")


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
        for path in (
            repo / PI_PROBE,
            repo / PI_LOADER,
            repo / PI_MOCK,
            fixture,
            Path(__file__),
            rust_executable,
            *(snapshot / name for name in PI_SOURCES),
        )
    }

    pi_command = [
        "node",
        "--experimental-loader",
        (repo / PI_LOADER).as_uri(),
        str(repo / PI_PROBE),
        str(snapshot),
        str(fixture),
    ]
    rust_command = [
        str(rust_executable),
        "--exact",
        "repeated_metadata_updates_pending_done_before_eof",
        "--nocapture",
    ]
    pi_runs = [run_trace(pi_command, repo, timeout=120) for _ in range(3)]
    rust_runs = [run_trace(rust_command, repo, timeout=120) for _ in range(3)]
    for row in pi_runs:
        row["trace"].pop("provider_events", None)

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
        "scope": "Bedrock messageStop pending terminal, repeated metadata authority, and provider-event ordering.",
        "inputs": inputs,
        "expected": expected,
        "pi_runs": pi_runs,
        "rust_runs": rust_runs,
        "differences": [],
    }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"status": result["status"], "runs": 3}))


if __name__ == "__main__":
    main()
