"""Compare the public streaming JSON utility on the same interleaved inputs."""
from copy import deepcopy
from pathlib import Path
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import REPO_ROOT, file_hash, run_json
from agent.replay_agent_strict_cleanup import TOOLS, arguments, write
from sdk.replay_schema_corpus import build_probe, equal_json
from lifecycle.replay_telemetry import require, verify_baseline

PI = TOOLS / "streaming/observe_streaming_json_changes.mjs"
RUST = PI.with_suffix(".rs")


def fixture():
    return [
        {"id": "interleaved", "streams": 2, "fragments": [
            [0, '{"items":[{"text":"alpha'], [1, '{"items":[{"text":"beta'],
            [0, '\\'], [1, '-tail","active":fa'], [0, 'n-tail","active":tr'],
            [1, 'lse}]'], [0, 'ue},{"amount":1e'], [1, ',"items":[null]}'],
            [0, '2}],"ready":null}'], [1, 'ignored'], [0, ''],
        ]},
        {"id": "root-string", "streams": 1, "fragments": [
            [0, ' '], [0, '"one'], [0, '-two'], [0, '" and ignored'],
        ]},
        {"id": "root-null", "streams": 1, "fragments": [[0, "n"], [0, "ull"], [0, " "]]},
        {"id": "tolerant-structure", "streams": 1, "fragments": [
            [0, '{"without_colon" 42 "drop":invalid,'], [0, '"keep":["\\q", -7, true]}'],
        ]},
        {"id": "collapse-depth", "streams": 1, "fragments": [
            [0, "[" * 34 + '{"deep":'], [0, '"leaf"}' + "]" * 34],
        ]},
    ]


def compare(pi, rust):
    require([row["id"] for row in rust], [row["id"] for row in pi], "parser case IDs")
    for a, b in zip(pi, rust, strict=True):
        for index, (left, right) in enumerate(zip(a["fragments"], b["fragments"], strict=True)):
            require(equal_json(left, right), True, f"{a['id']} fragment {index + 1} paths, changes and snapshot")


def negative_controls(pi, rust):
    damaged = deepcopy(rust)
    damaged[0]["fragments"][0][1][-1]["path"][-1] = "other"
    for candidate, label in (
        (damaged, "wrong-path"),
        ([*rust[:-1], {**rust[-1], "fragments": rust[-1]["fragments"][:-1]}], "missing-close-change"),
    ):
        try:
            compare(pi, candidate)
        except ValueError:
            continue
        raise ValueError(f"comparison accepted {label}")
    return ["wrong-path", "missing-close-change"]


def replay(args):
    output = args.output.resolve()
    output.mkdir()
    cases = fixture()
    inputs = output / "cases.json"
    write(inputs, cases)
    snapshot = args.snapshot.resolve(strict=True)
    unit = "utils/streaming-json"
    baseline = verify_baseline(snapshot, [f"packages/ai/src/{unit}.ts"], [("ai", f"{unit}.js")])
    pi_command = ["node", str(PI), str(snapshot.parent), str(inputs)]
    if args.observe_only:
        for index in range(args.rounds):
            write(output / f"pi-{index + 1}.json", run_json(pi_command, REPO_ROOT)["trace"])
        try:
            build_probe(args.cargo_log, output, source=RUST, release=True, stem="observe-json-changes")
        except subprocess.CalledProcessError:
            # The caller checks the recorded compiler diagnostic for the missing API.
            write(output / "report.json", {"baseline": baseline, "rustBuild": "failed"})
            return
        raise ValueError("expected pre-change library to lack the public parser")
    candidate = build_probe(args.cargo_log, output, source=RUST, release=True, stem="observe-json-changes")
    rust_command = [candidate["exe"], str(inputs)]
    rounds = []
    reference = None
    for index in range(args.rounds):
        pi = run_json(pi_command, REPO_ROOT)["trace"]
        rust = run_json(rust_command, REPO_ROOT)["trace"]
        file = output / f"round-{index + 1}.json"
        write(file, {"pi": pi, "rust": rust})
        compare(pi, rust)
        if reference is None:
            reference = pi
        else:
            require(equal_json(pi, reference), True, "stable published path and snapshot observations")
        checks = {"fragments": sum(len(row["fragments"]) for row in pi),
                  "changes": sum(len(piece[1]) for row in pi for piece in row["fragments"])}
        rounds.append({"trace": file.name, "sha256": file_hash(file)} | checks)
        print(f"round {index + 1}: {checks}", flush=True)
    require(file_hash(Path(candidate["exe"])), candidate["sha256"], "unchanged release consumer")
    write(output / "report.json", {"baseline": baseline, "candidate": candidate,
          "commands": [pi_command, rust_command], "rounds": rounds, "controls": negative_controls(pi, rust),
          "sources": {str(source): file_hash(source) for source in (PI, RUST, Path(__file__), inputs)}})


if __name__ == "__main__":
    replay(arguments(__doc__))
