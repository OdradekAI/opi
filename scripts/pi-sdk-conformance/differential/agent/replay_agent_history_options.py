"""Compare shared AI and Agent history, call options, and parallel completion."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from streaming import replay_request_utilities as options
from streaming import replay_transcript as transcript
from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, require, runtime_environment, write_json
from pi_release import verify_baseline
from pi_source import verify_build
from rust_probe import build_probe


TOOLS = REPO_ROOT / DIFFERENTIAL_PATH / "tools"
RUST = TOOLS / "agent/observe_agent_history_options.rs"
PARALLEL = FIXTURE_DIR / "agent-history-options.json"
EXTERNS = frozenset({
    "opi_agent", "opi_ai", "serde_json", "futures_util", "tokio", "tokio_util",
    "http", "secrecy", "url",
})
AGENT_SOURCES = ("packages/agent/src/agent.ts", "packages/agent/src/agent-loop.ts", "packages/agent/src/types.ts")
CHAT_MODULES = ("index", "api/openai-completions", "api/openai-completions.lazy", "utils/transcript")
SOURCES = tuple(dict.fromkeys((*transcript.SOURCES, *options.SOURCES, *AGENT_SOURCES)))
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


def observe(side, suite, lane, command, case_path, cases, output, pi_args=()):
    with SUITES[suite].Peer(cases) as peer, transcript.ThreadContext(peer):
        origin = f"http://127.0.0.1:{peer.server_port}"
        arguments = [*command, str(case_path), origin]
        env = runtime_environment()
        if side == "rust":
            arguments.append(lane)
        else:
            arguments.extend(pi_args)
            if lane == "agent":
                env["OPI_AGENT_LANE"] = "1"
        child = subprocess.run(arguments, cwd=REPO_ROOT, env=env, capture_output=True, timeout=100)
        requests = peer.requests if suite == "transcript" else peer.posts
    prefix = output / f"{suite}-{lane}-{side}"
    prefix.with_suffix(".stdout").write_bytes(child.stdout)
    prefix.with_suffix(".stderr").write_bytes(child.stderr)
    write_json(prefix.with_suffix(".http.json"), requests)
    require(child.returncode, 0, str(prefix))
    return {"observed": json.loads(child.stdout), "requests": requests, "command": arguments,
            "stdout_sha256": file_hash(prefix.with_suffix(".stdout"))}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    target = parser.add_mutually_exclusive_group()
    target.add_argument("--snapshot", type=Path, help="frozen Pi 1.6.1 release")
    target.add_argument("--source-build", type=Path, help="prepared local Pi build")
    parser.add_argument("legacy_target", type=Path, nargs="?", help="old positional release or --parallel-only build")
    parser.add_argument("--case", choices=("parallel-chat",), help="run only the parallel Agent case")
    parser.add_argument("--parallel-only", action="store_true", help="legacy positional source build shorthand")
    parser.add_argument("cargo_log", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--observe-only", action="store_true")
    args = parser.parse_intermixed_args(argv)
    if sum(path is not None for path in (args.legacy_target, args.source_build, args.snapshot)) != 1:
        parser.error("select one --snapshot, --source-build or positional target")
    if args.repeat < (1 if args.observe_only else 3):
        parser.error("verification requires three or more paired rounds")
    if args.parallel_only:
        if not args.legacy_target or args.case:
            parser.error("--parallel-only requires a positional build and cannot be combined with --case")
        args.source_build = args.legacy_target
        args.case = "parallel-chat"
    parallel_only = args.case == "parallel-chat"
    if args.source_build:
        if not parallel_only:
            parser.error("--source-build currently supports only --case parallel-chat")
        snapshot = args.source_build.resolve(strict=True)
        install = snapshot
        baseline = verify_build(install)
    else:
        snapshot = (args.snapshot or args.legacy_target).resolve(strict=True)
        install = snapshot.parent
        if parallel_only:
            sources = (*AGENT_SOURCES, *(f"packages/ai/src/{entry}.ts" for entry in CHAT_MODULES))
            baseline = verify_baseline(snapshot, sources, [("ai", f"{entry}.js") for entry in CHAT_MODULES])
        else:
            baseline = verify_baseline(snapshot, SOURCES, DIST)
    parallel = json.loads(PARALLEL.read_bytes())
    require(parallel["id"], "parallel-chat", "parallel case")
    require(parallel["parallel"], True, "parallel fixture")
    output = args.output.resolve()
    output.mkdir()
    candidate = build_probe(args.cargo_log.resolve(strict=True), output, source=RUST, release=True,
                            externs=EXTERNS, stem="observe-agent-history-options")
    suites = {"options": options} if parallel_only else SUITES
    fixtures = {suite: json.loads(module.FIXTURE.read_bytes()) for suite, module in suites.items()}
    if parallel_only:
        fixtures["options"]["requests"] = []
    else:
        fixtures["options"] = with_supported_levels(fixtures["options"])
    option_path = output / "ai-option-fixture.json"
    if not parallel_only:
        write_json(option_path, fixtures["options"])
    expanded = {**fixtures["options"], "requests": [*fixtures["options"]["requests"], parallel]}
    expanded_path = output / "agent-option-fixture.json"
    write_json(expanded_path, expanded)
    materials = (
        *(item for module in suites.values() for item in (module.FIXTURE, module.OBSERVER)),
        PARALLEL, RUST, TOOLS / "pi_runtime.mjs",
        TOOLS / "agent/observe_agent_call.mjs", SUPPORT / "chat_requests.rs", SUPPORT / "paired_transcript.rs",
        SUPPORT / "paired_request_utilities.rs", REPO_ROOT / "crates/opi-agent/tests/common/mod.rs",
        *(REPO_ROOT / DIFFERENTIAL_PATH / file for file in (
            "agent/replay_agent_history_options.py", "agent/compare_agent_history_options.py", "streaming/replay_transcript.py",
            "streaming/replay_request_utilities.py", "common.py", "pi_source.py", "pi_release.py", "rust_probe.py",
        )),
    )
    rounds = []
    for index in range(1, args.repeat + 1):
        folder = output / f"round-{index}"
        folder.mkdir()
        round_ = {}
        for suite, module in suites.items():
            round_[suite] = {}
            pi_root = install if suite == "options" else snapshot
            commands = {
                "pi": ["node", "--experimental-import-meta-resolve", str(module.OBSERVER), str(pi_root)],
                "rust": [candidate["exe"], suite],
            }
            pi_args = (baseline["version"], args.case or "full") if suite == "options" else ()
            for lane in (("agent",) if parallel_only else ("ai", "agent")):
                use_expanded = suite == "options" and lane == "agent"
                path = expanded_path if use_expanded else (option_path if suite == "options" else module.FIXTURE)
                fixture = expanded if use_expanded else fixtures[suite]
                cases = fixture["cases" if suite == "transcript" else "requests"]
                round_[suite][lane] = {
                    side: observe(side, suite, lane, command, path, cases, folder, pi_args)
                    for side, command in commands.items()
                }
                if parallel_only:
                    for side, row in round_[suite][lane].items():
                        require([case["id"] for case in row["observed"]["rows"]], ["parallel-chat"],
                                f"{side} observed cases")
        rounds.append(round_)
        print(f"round {index}: {list(round_)} captured", flush=True)
    require(file_hash(Path(candidate["exe"])), candidate["sha256"], "immutable Rust consumer")
    if args.source_build:
        require(verify_build(install), baseline, "unchanged Pi source build")
    write_json(output / "report.json", {
        "mode": "observe-only" if args.observe_only else "verify", "selection": args.case or "full",
        "baseline": baseline, "candidate": candidate, "rounds": rounds,
        "materials": {str(path.relative_to(REPO_ROOT)): file_hash(path) for path in materials},
    })
    if not args.observe_only:
        from agent.compare_agent_history_options import verify

        verification = verify(fixtures, parallel, rounds, parallel_only=parallel_only)
        write_json(output / "verification.json", verification)
        print(json.dumps({"rounds": len(rounds), "differences": len(verification["differences"]),
                          "mutations": verification["mutations"]}), flush=True)
        if verification["differences"]:
            return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
