"""Replay the SDK getAuth fixture with the frozen Pi 1.6.1 release."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, runtime_environment
from lifecycle.replay_telemetry import require, verify_baseline


TEST = "get_auth::explicit_key_and_oauth_validity_follow_provider_lookup"
FIXTURE = REPO_ROOT / "crates/opi-ai/tests/data/pi-1.6.1-get-auth.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/auth/observe_get_auth.mjs"
UPSTREAM = (
    "index",
    "models",
    "auth/credential-store",
    "auth/helpers",
    "auth/resolve",
    "providers/anthropic",
    "providers/cloudflare-auth",
    "providers/cloudflare-workers-ai",
    "providers/openai",
    "providers/openai-codex",
    "utils/abort",
    "utils/headers",
)


def candidate(cargo_log: Path, test_target: str = "auth_contracts") -> dict:
    records = [
        json.loads(line)
        for line in cargo_log.read_text(encoding="utf-8-sig").splitlines()
        if line.startswith('{"reason":"compiler-artifact"')
    ]
    libraries = [
        row for row in records if row["target"]["name"] == "opi_ai" and not row["profile"]["test"]
    ]
    tests = [row for row in records if row["target"]["name"] == test_target and row.get("executable")]
    require(len(libraries), 1, "opi-ai library")
    require(len(tests), 1, f"{test_target} executable")
    require(tests[0]["features"], libraries[0]["features"], "feature profile")
    rlibs = [filename for filename in libraries[0]["filenames"] if filename.endswith(".rlib")]
    require(len(rlibs), 1, "opi-ai rlib")
    executable = tests[0]["executable"]
    return {
        "cargo_log": str(cargo_log),
        "cargo_log_sha256": file_hash(cargo_log),
        "test_executable": executable,
        "artifacts": {filename: file_hash(Path(filename)) for filename in [executable, *rlibs]},
        "features": libraries[0]["features"],
        "cargo_lock_sha256": file_hash(REPO_ROOT / "Cargo.lock"),
        "head": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=REPO_ROOT, text=True).strip(),
        "rustc": subprocess.check_output(["rustc", "-Vv"], cwd=REPO_ROOT, text=True).splitlines(),
        "cargo": subprocess.check_output(["cargo", "--version"], cwd=REPO_ROOT, text=True).strip(),
    }


def parse_pairings(stdout: str, fixture: list[dict]) -> list[dict]:
    require(stdout.count(f"test {TEST} ..."), 1, "exact named test")
    require(
        len(re.findall(r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", stdout, re.M)),
        1,
        "executed test",
    )
    rows = [
        json.loads(line.split("GET_AUTH_PAIR ", 1)[1])
        for line in stdout.splitlines()
        if "GET_AUTH_PAIR " in line
    ]
    require([row["case"] for row in rows], [spec["id"] for spec in fixture], "observed scenarios")
    for spec, row in zip(fixture, rows, strict=True):
        label = spec["id"]
        require(row["rust"]["lookup"], spec["expected"], label + " Rust lookup")
        require(row["pi"], row["rust"], label + " paired trace")
        wire = [{
            "method": "POST",
            "body": {"provider": spec["provider"], "refresh": "old-r"},
        }] * spec["expected"]["requests"]
        require(row["rust"]["wire"], wire, label + " actual exchanges")
    return rows


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--cargo-log", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    options = parser.parse_args()
    if options.rounds < 1:
        parser.error("--rounds must be positive")
    snapshot = options.snapshot.resolve(strict=True)
    baseline = verify_baseline(
        snapshot,
        [f"packages/ai/src/{name}.ts" for name in UPSTREAM],
        [("ai", f"{name}.js") for name in UPSTREAM],
    )
    require(baseline["node"], "v24.13.0", "Node version")
    baseline["undici"] = subprocess.check_output(
        ["node", "-p", "process.versions.undici"], env=runtime_environment(), text=True
    ).strip()
    require(baseline["undici"], "7.18.2", "Node built-in Undici")
    build = candidate(options.cargo_log)
    fixture = json.loads(FIXTURE.read_bytes())
    output = options.output
    output.mkdir()
    command = [build["test_executable"], "--exact", "--nocapture", "--test-threads=1", TEST]
    environment = runtime_environment() | {"OPI_PI_PROVIDER_SNAPSHOT": str(snapshot)}
    rounds = []
    for index in range(1, options.rounds + 1):
        run = subprocess.run(
            command, cwd=REPO_ROOT, env=environment, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, timeout=60,
        )
        log = output / f"round-{index}.log"
        log.write_bytes(run.stdout)
        if run.returncode:
            print(run.stdout.decode("utf-8", errors="replace")[-3000:], file=sys.stderr)
        run.check_returncode()
        rows = parse_pairings(run.stdout.decode("utf-8"), fixture)
        if rounds:
            require(rows, rounds[0]["traces"], "repeated observations")
        lookups = sum(len(row["rust"]["lookup"]["results"]) for row in rows)
        requests = sum(len(row["rust"]["wire"]) for row in rows)
        rounds.append({
            "command": command,
            "exit": run.returncode,
            "log_sha256": file_hash(log),
            "named_tests": 1,
            "scenarios": len(rows),
            "lookups": lookups,
            "requests_per_runtime": requests,
            "traces": rows,
        })
        print(f"round {index}: 1 named test, {lookups} paired lookups, {requests} refresh requests per runtime")
    for filename, digest in build["artifacts"].items():
        require(file_hash(Path(filename)), digest, "candidate " + filename)
    report = {
        "baseline": baseline,
        "candidate": build,
        "fixture_sha256": file_hash(FIXTURE),
        "observer_sha256": file_hash(OBSERVER),
        "rounds": rounds,
    }
    (output / "report.json").write_text(
        json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n"
    )


if __name__ == "__main__":
    main()
