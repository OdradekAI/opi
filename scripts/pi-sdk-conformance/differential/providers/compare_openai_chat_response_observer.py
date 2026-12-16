"""Pair the OpenAI Chat response-observer release trace with the selected Pi snapshot."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, run_trace
from pi_source import ai_runtime


PI_ENTRIES = (
    "packages/ai/dist/models.js",
    "packages/ai/dist/api/openai-completions.js",
)
FIXTURE = REPO_ROOT / "crates/opi-ai/tests/data/openai-chat-response-observer.json"
PROBE = REPO_ROOT / DIFFERENTIAL_PATH / "tools/providers/observe_openai_chat_response_observer.mjs"


def normalize(row: dict) -> dict:
    return {
        "observer_statuses": row["observer_statuses"],
        "first": {"stop": row["first"]["stop"], "event_types": row["first"]["event_types"]},
        "second": {"stop": row["second"]["stop"], "usage": row["second"]["usage"]},
        "requests": row["requests"],
    }


def compare_traces(fixture_value: dict, pi: dict, rust: dict) -> None:
    expected = {
        "observer_statuses": fixture_value["expected"]["observer_statuses"],
        "first": {"stop": fixture_value["expected"]["first_stop"], "event_types": fixture_value["expected"]["first_event_types"]},
        "second": {"stop": fixture_value["expected"]["second_stop"], "usage": fixture_value["expected"]["second_usage"]},
        "requests": fixture_value["expected"]["requests"],
    }
    for label, row in (("Pi", pi), ("Rust", rust)):
        if normalize(row) != expected:
            raise ValueError(f"{label} response observer contract")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--rust-exe", type=Path, required=True)
    parser.add_argument("--repetitions", type=int, default=3)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.repetitions < 1:
        parser.error("--repetitions must be positive")
    if args.output.exists():
        parser.error(f"refusing to overwrite evidence: {args.output}")
    fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
    snapshot = args.snapshot.resolve(strict=True)
    source = snapshot / "packages/ai/src/api/openai-completions.ts"
    source_sha = file_hash(source)
    runtime = ai_runtime(snapshot, PI_ENTRIES)
    pi_runs = []
    rust_runs = []
    for _ in range(args.repetitions):
        pi_runs.append(run_trace(["node", str(PROBE), str(snapshot), str(FIXTURE)], REPO_ROOT)["trace"])
        rust_runs.append(run_trace([str(args.rust_exe), "--nocapture"], REPO_ROOT)["trace"])
        compare_traces(fixture, pi_runs[-1], rust_runs[-1])
    if ai_runtime(snapshot, PI_ENTRIES) != runtime or file_hash(source) != source_sha:
        raise ValueError("Pi runtime changed during replay")
    receipt = {
        "status": "pass",
        "case": fixture["id"],
        "pi_revision": runtime["revision"],
        "pi_runtime": runtime,
        "pi_source": str(source),
        "pi_source_sha256": source_sha,
        "fixture_sha256": file_hash(FIXTURE),
        "probe_sha256": file_hash(PROBE),
        "rust_executable": str(args.rust_exe),
        "rust_executable_sha256": file_hash(args.rust_exe),
        "repetitions": args.repetitions,
        "pi_runs": pi_runs,
        "rust_runs": rust_runs,
        "normalized_match": True,
        "approved_differences": [
            "Pi emits an error AssistantMessage event and resolves result(); Rust exposes a typed CallbackPhase CallFailure.",
            "Pi's event stream includes no Rust-normalized partial message on the callback-failure path.",
        ],
    }
    with args.output.open("x", encoding="utf-8") as output:
        output.write(json.dumps(receipt, indent=2) + "\n")
    print(json.dumps({"status": "pass", "output": str(args.output), "repetitions": args.repetitions}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
