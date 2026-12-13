"""Compare shared AI and Agent history, call options, and parallel completion."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import subprocess

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
import replay_request_utilities as options
from replay_schema_corpus import build_probe, write
from replay_telemetry import require, verify_baseline
import replay_transcript as transcript

TOOLS = REPO_ROOT / DIFFERENTIAL_PATH / "tools"
RUST = TOOLS / "observe_agent_history_options.rs"
PARALLEL = FIXTURE_DIR / "agent-history-options.json"
EXTERNS = frozenset({
    "opi_agent", "opi_ai", "serde_json", "futures_util", "tokio", "tokio_util",
    "http", "secrecy", "url",
})
SOURCES = tuple(dict.fromkeys((*transcript.SOURCES, *options.SOURCES,
    "packages/agent/src/agent.ts", "packages/agent/src/agent-loop.ts", "packages/agent/src/types.ts",
)))
DIST = tuple(dict.fromkeys((*transcript.DIST, *options.DIST)))
SUPPORT = REPO_ROOT / "crates/opi-ai/tests/external_sdk"
SUITES = {"transcript": transcript, "options": options}


def with_supported_levels(fixture):
    by_id = {test["id"]: test for test in fixture["requests"]}
    compatible = [
        by_id[f"{route}-sampling-stack"] | {"id": f"{route}-sampling-supported", "level": "medium"}
        for route in ("chat", "responses")
    ]
    compatible.append(by_id["anthropic-budget-unsupported-level"] | {
        "id": "anthropic-budget-explicit-supported", "level": "minimal", "budget": 2048,
    })
    return {**fixture, "requests": [*fixture["requests"], *compatible]}


def observe(side, suite, lane, command, case_path, cases, output):
    with SUITES[suite].Peer(cases) as peer, transcript.ThreadContext(peer):
        origin = f"http://127.0.0.1:{peer.server_port}"
        arguments = [*command, str(case_path), origin]
        env = runtime_environment()
        if side == "rust":
            arguments.append(lane)
        elif lane == "agent":
            env["OPI_AGENT_LANE"] = "1"
        child = subprocess.run(arguments, cwd=REPO_ROOT, env=env, capture_output=True, timeout=100)
        requests = peer.requests if suite == "transcript" else peer.posts
    prefix = output / f"{suite}-{lane}-{side}"
    prefix.with_suffix(".stdout").write_bytes(child.stdout)
    prefix.with_suffix(".stderr").write_bytes(child.stderr)
    write(prefix.with_suffix(".http.json"), requests)
    require(child.returncode, 0, str(prefix))
    return {"observed": json.loads(child.stdout), "requests": requests, "command": arguments,
            "stdout_sha256": file_hash(prefix.with_suffix(".stdout"))}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("snapshot", type=Path)
    parser.add_argument("cargo_log", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--observe-only", action="store_true")
    args = parser.parse_args(argv)
    if args.repeat < (1 if args.observe_only else 3):
        parser.error("verification requires three or more paired rounds")
    snapshot = args.snapshot.resolve(strict=True)
    baseline = verify_baseline(snapshot, SOURCES, DIST)
    output = args.output.resolve()
    output.mkdir()
    candidate = build_probe(args.cargo_log.resolve(strict=True), output, source=RUST, release=True,
                            externs=EXTERNS, stem="observe-agent-history-options")
    fixtures = {suite: json.loads(module.FIXTURE.read_bytes()) for suite, module in SUITES.items()}
    fixtures["options"] = with_supported_levels(fixtures["options"])
    option_path = output / "ai-option-fixture.json"
    write(option_path, fixtures["options"])
    parallel = json.loads(PARALLEL.read_bytes())
    expanded = {**fixtures["options"], "requests": [*fixtures["options"]["requests"], parallel]}
    expanded_path = output / "agent-option-fixture.json"
    write(expanded_path, expanded)
    materials = (
        transcript.FIXTURE, options.FIXTURE, PARALLEL, transcript.OBSERVER, options.OBSERVER, RUST,
        TOOLS / "observe_agent_call.mjs", SUPPORT / "chat_requests.rs", SUPPORT / "paired_transcript.rs",
        SUPPORT / "paired_request_utilities.rs", REPO_ROOT / "crates/opi-agent/tests/common/mod.rs",
        *(REPO_ROOT / DIFFERENTIAL_PATH / file for file in (
            "replay_agent_history_options.py", "compare_agent_history_options.py", "replay_transcript.py",
            "replay_request_utilities.py", "common.py", "replay_telemetry.py", "replay_schema_corpus.py",
        )),
    )
    rounds = []
    for index in range(1, args.repeat + 1):
        folder = output / f"round-{index}"
        folder.mkdir()
        round_ = {}
        for suite, module in SUITES.items():
            round_[suite] = {}
            commands = {
                "pi": ["node", "--experimental-import-meta-resolve", str(module.OBSERVER), str(snapshot)],
                "rust": [candidate["exe"], suite],
            }
            for lane in ("ai", "agent"):
                use_expanded = suite == "options" and lane == "agent"
                path = expanded_path if use_expanded else (option_path if suite == "options" else module.FIXTURE)
                fixture = expanded if use_expanded else fixtures[suite]
                cases = fixture["cases" if suite == "transcript" else "requests"]
                round_[suite][lane] = {
                    side: observe(side, suite, lane, command, path, cases, folder)
                    for side, command in commands.items()
                }
        rounds.append(round_)
        print(f"round {index}: both SDK and Agent lanes captured", flush=True)
    require(file_hash(Path(candidate["exe"])), candidate["sha256"], "immutable Rust consumer")
    write(output / "report.json", {"baseline": baseline, "candidate": candidate, "rounds": rounds,
                                   "materials": {str(path.relative_to(REPO_ROOT)): file_hash(path)
                                                 for path in materials}})
    if not args.observe_only:
        from compare_agent_history_options import verify

        verification = verify(fixtures, parallel, rounds)
        write(output / "verification.json", verification)
        print(json.dumps({"rounds": len(rounds), "differences": len(verification["differences"]),
                          "mutations": verification["mutations"]}), flush=True)
        if verification["differences"]:
            return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
