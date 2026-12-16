"""Replay Responses activation and setup at the Pi 1.6.1 published entry points."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, runtime_environment
from auth.replay_get_auth import candidate
from lifecycle.replay_telemetry import require, verify_baseline


TEST = "provider_dependencies::lazy_responses::public_responses_defers_first_send_and_preserves_requested_reasoning"
CASES = ("pre-cancel", "missing-auth", "cancel-auth", "first-http-failure", "recover", "reuse", "direct")
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/hosts/observe_lazy_responses.mjs"
FIXTURE = REPO_ROOT / "crates/opi-ai/tests/data/pi-1.6.1-provider-wire.json"
UNITS = (
    "index", "compat", "providers/all", "models", "auth/resolve", "api/lazy",
    "api/openai-responses.lazy", "api/openai-responses", "utils/event-stream", "telemetry",
)


def freeze(snapshot: Path) -> dict:
    baseline = verify_baseline(
        snapshot, [f"packages/ai/src/{unit}.ts" for unit in UNITS]
        + ["packages/telemetry/src/memory.ts", "packages/ai/test/lazy-module-load.test.ts"],
        [("ai", f"{unit}.js") for unit in UNITS] + [("telemetry", "index.js"), ("telemetry", "memory.js")],
    )
    require(baseline["node"], "v24.13.0", "Node version")
    undici = subprocess.check_output(
        ["node", "-p", "process.versions.undici"], env=runtime_environment(), text=True,
    ).strip()
    require(undici, "7.18.2", "Node built-in Undici")
    install = snapshot.parent
    lock = json.loads((install / "package-lock.json").read_bytes())["packages"]["node_modules/openai"]
    package = install / "node_modules/openai"
    manifest = json.loads((package / "package.json").read_bytes())
    require((manifest["version"], lock["version"]), ("7.59.0", "7.59.0"), "OpenAI SDK")
    return baseline | {"undici": undici, "openai": {
        "version": manifest["version"], "lock_integrity": lock["integrity"],
        "files": {file: file_hash(package / file) for file in ("package.json", "resources/responses/responses.mjs")},
    }}


def observe_log(stdout: str, red: bool) -> dict:
    require(stdout.count(f"test {TEST} ..."), 1, "named test")
    summary = r"^test result: FAILED\. 0 passed; 1 failed; 0 ignored;" if red else (
        r"^test result: ok\. 1 passed; 0 failed; 0 ignored;"
    )
    require(len(re.findall(summary, stdout, re.M)), 1, "executed test count")
    lines = re.findall(r"LAZY_RESPONSES_PAIR (\{[^\r\n]+\})", stdout)
    require(len(lines), 1, "paired trace count")
    trace = json.loads(lines[0])
    require(tuple(row["case"] for row in trace["pi"]["cases"]), CASES, "Pi cases")
    require(tuple(row["case"] for row in trace["rust"]), CASES, "Rust cases")
    require(tuple(row["case"] for row in trace["wire"]), CASES[3:], "actual model requests")
    for rust, pi in zip(trace["rust"], trace["pi"]["cases"], strict=True):
        label = rust["case"]
        managed = label != "direct"
        require(pi["reasoning"], "medium" if managed else None, f"{label} requested level")
        require(rust["reasoning"], ("high" if red else "medium") if managed else None, f"{label} Rust level")
        require(rust | {"reasoning": pi["reasoning"]}, pi, f"{label} remaining observations")
    return trace


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--cargo-log", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--expect-difference", action="store_true")
    options = parser.parse_args()
    if options.rounds < 1:
        parser.error("--rounds must be positive")
    snapshot = options.snapshot.resolve(strict=True)
    baseline = freeze(snapshot)
    build = candidate(options.cargo_log, "external_sdk")
    options.output.mkdir()
    command = [build["test_executable"], "--exact", "--nocapture", "--test-threads=1", TEST]
    environment = runtime_environment() | {"OPI_PI_PROVIDER_SNAPSHOT": str(snapshot)}
    rounds = []
    for index in range(1, options.rounds + 1):
        run = subprocess.run(command, cwd=REPO_ROOT, env=environment, stdout=subprocess.PIPE,
                             stderr=subprocess.STDOUT, timeout=120)
        log = options.output / f"round-{index}.log"
        log.write_bytes(run.stdout)
        require(run.returncode, 101 if options.expect_difference else 0, f"test exit in {log}")
        trace = observe_log(run.stdout.decode("utf-8"), options.expect_difference)
        if rounds:
            require(trace, rounds[0]["trace"], "repeated observations")
        rounds.append({"command": command, "exit": run.returncode, "log_sha256": file_hash(log),
                       "named_tests": 1, "paired_cases": len(CASES), "requests_per_runtime": len(trace["wire"]),
                       "trace": trace})
        print(f"round {index}: one named test, {len(CASES)} paired cases, {len(trace['wire'])} requests per runtime",
              flush=True)
    require(candidate(options.cargo_log, "external_sdk"), build, "immutable Rust candidate")
    report = {"baseline": baseline, "candidate": build, "observer_sha256": file_hash(OBSERVER),
              "fixture_sha256": file_hash(FIXTURE), "expected_difference": options.expect_difference, "rounds": rounds}
    report_path = options.output / "report.json"
    report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
