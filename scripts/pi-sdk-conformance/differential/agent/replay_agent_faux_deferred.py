"""Pair the selected Pi Agent and AI Faux paths with a Rust release consumer."""

from __future__ import annotations

import argparse
import json
import platform
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, require, run_json
from agent.compare_agent_faux_deferred import controls, grade
from pi_source import agent_arguments, agent_target, check_agent_target
from rust_probe import build_probe


FIXTURE = FIXTURE_DIR / "agent-faux-deferred.json"
TOOLS = DIFFERENTIAL_PATH / "tools"
PI = TOOLS / "agent/observe_agent_faux_deferred.mjs"
RUST = TOOLS / "agent/observe_agent_faux_deferred.rs"
EXTERNS = frozenset({"opi_ai", "opi_agent", "serde_json", "futures_util", "tokio", "tokio_util"})


def write(path, value):
    with path.open("x", encoding="utf-8", newline="\n") as output:
        json.dump(value, output, indent=2, ensure_ascii=False, sort_keys=True)
        output.write("\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rounds", default=3, type=int)
    parser.add_argument("--observe-only", action="store_true", help="capture the lifecycle without a verdict")
    args = agent_arguments(parser)
    if args.rounds < (1 if args.observe_only else 3):
        parser.error("verification needs at least three paired rounds")

    output = args.output.resolve()
    install, baseline = agent_target(args, [
        "packages/ai/src/index.ts", "packages/ai/src/models.ts", "packages/ai/src/providers/faux.ts",
        "packages/ai/test/faux-provider.test.ts", "packages/agent/src/agent-loop.ts",
        "packages/agent/src/agent.ts",
    ], [("ai", entry) for entry in ("index.js", "models.js", "providers/faux.js")])
    output.mkdir()
    candidate = build_probe(args.cargo_log, output, source=RUST, release=True,
                            externs=EXTERNS, stem="observe-agent-faux-deferred")
    pi_command = ["node", "--expose-gc", "--experimental-import-meta-resolve", str(PI), str(install), str(FIXTURE), baseline["version"]]
    rust_command = [candidate["exe"], str(FIXTURE)]
    fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
    reference = None
    rounds = []
    for index in range(args.rounds):
        pi = run_json(pi_command, REPO_ROOT)
        rust = run_json(rust_command, REPO_ROOT)
        pair = output / f"round-{index + 1}.json"
        write(pair, {"pi": pi, "rust": rust})
        proofs = {side: value["trace"] for side, value in (("pi", pi), ("rust", rust))}
        if args.observe_only:
            rounds.append({"trace": pair.name, "sha256": file_hash(pair)})
            print(f"round {index + 1}: captured paired observations", flush=True)
            continue
        assertions = grade(proofs["pi"], proofs["rust"], fixture)
        if reference is not None:
            require(proofs, reference, "stable paired observations")
        reference = proofs
        scenarios = len(proofs["pi"]) - 1 + len(proofs["pi"]["agentCancellation"])
        rounds.append({"scenarios": scenarios, "assertions": assertions, "trace": pair.name,
                       "sha256": file_hash(pair)})
        print(f"round {index + 1}: {scenarios} paired scenarios, {assertions} assertions", flush=True)
    check_agent_target(install, baseline)
    require(file_hash(Path(candidate["exe"])), candidate["sha256"], "unchanged release consumer")
    control_checks = []
    if not args.observe_only:
        control_checks = controls(reference["pi"], reference["rust"], fixture)
        write(output / "observations.json", reference)
    sources = [PI, TOOLS / "pi_runtime.mjs", RUST, FIXTURE, DIFFERENTIAL_PATH / "agent/compare_agent_faux_deferred.py",
               Path(__file__).resolve().relative_to(REPO_ROOT),
               Path("crates/opi-agent/tests/common/mod.rs"), Path("Cargo.lock")]
    write(output / "report.json", {
        "baseline": baseline, "candidate": candidate, "platform": platform.platform(),
        "rounds": rounds, "controls": control_checks,
        "mode": "observe-only" if args.observe_only else "verify",
        "observations_sha256": None if args.observe_only else file_hash(output / "observations.json"),
        "sources": {source.relative_to(REPO_ROOT).as_posix() if source.is_absolute()
                    else source.as_posix(): file_hash(source) for source in sources},
    })
    if not args.observe_only:
        print(f"{len(control_checks)} deliberate mutations rejected", flush=True)


if __name__ == "__main__":
    main()
