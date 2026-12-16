"""Replay product-configured chat auth against the frozen Pi 1.6.1 runtime."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import tarfile
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, runtime_environment
from lifecycle.replay_telemetry import require, verify_baseline


KEY_TEST = "configured_auth::explicit_key::explicit_api_key_resolves_before_store_for_queries_and_calls"
HEADER_TEST = "configured_auth::configured_header_templates_are_resolved_for_each_call"
WIRES = ("openai-responses", "openai-completions", "anthropic-messages")
FIXTURE = REPO_ROOT / "crates/opi-coding-agent/tests/custom_provider_map/pi-1.6.1-configured-auth.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/auth/observe_configured_auth.mjs"
AI = ("models", "auth/resolve", "auth/types", "utils/headers", "utils/provider-retry",
      "api/openai-responses", "api/openai-completions", "api/anthropic-messages")
PRODUCT = ("model-runtime", "provider-composer", "model-config", "resolve-config-value", "runtime-credentials")


def baseline(snapshot: Path, source: Path) -> dict:
    ai_paths = [f"packages/ai/src/{unit}.ts" for unit in AI]
    evidence = verify_baseline(snapshot, ai_paths, [("ai", f"{unit}.js") for unit in AI if unit != "auth/types"])
    require(evidence["node"], "v24.13.0", "Node version")
    require(file_hash(source / "package-lock.json"), evidence["source_lock_sha256"], "product source lock")
    with tarfile.open(snapshot.parent / "pi-1.6.1-source.tar.gz") as archive:
        for unit in PRODUCT:
            relative = f"packages/coding-agent/src/core/{unit}.ts"
            with archive.extractfile(f"pi-1.6.1/{relative}") as stream:
                expected = stream.read()
            for root in (source, REPO_ROOT / ".pi/pi-1.6.1"):
                require((root / relative).read_bytes() == expected, True, f"product source {root / relative}")
            evidence["sources"][relative] = file_hash(source / relative)
    modules = snapshot.parent / "node_modules"
    dependencies = {}
    for name, version in (("openai", "7.59.0"), ("@anthropic-ai/sdk", "0.129.0")):
        manifest = modules / name / "package.json"
        require(json.loads(manifest.read_bytes())["version"], version, name)
        dependencies[name] = {"version": version, "manifest_sha256": file_hash(manifest)}
    undici = subprocess.check_output(["node", "-p", "process.versions.undici"], text=True).strip()
    require(undici, "7.18.2", "Node built-in Undici")
    return evidence | {"product_source": str(source), "dependencies": dependencies, "undici": undici}


def candidate(log: Path) -> dict:
    artifacts = [json.loads(line) for line in log.read_text(encoding="utf-8-sig").splitlines()
                 if line.startswith('{"reason":"compiler-artifact"')]
    tests = [row for row in artifacts if row["target"]["name"] == "custom_provider_map" and row.get("executable")]
    require(len(tests), 1, "custom_provider_map executable")
    libraries = {}
    for name in ("opi_ai", "opi_coding_agent"):
        rows = [row for row in artifacts if row["target"]["name"] == name and not row["profile"]["test"]]
        require(len(rows), 1, name)
        rlibs = [Path(path) for path in rows[0]["filenames"] if path.endswith(".rlib")]
        require(len(rlibs), 1, name + " rlib")
        libraries[name] = {"path": str(rlibs[0]), "sha256": file_hash(rlibs[0]), "features": rows[0]["features"]}
    binary = Path(tests[0]["executable"])
    return {
        "executable": str(binary), "sha256": file_hash(binary), "libraries": libraries,
        "cargo_log": str(log), "cargo_log_sha256": file_hash(log),
        "cargo_lock_sha256": file_hash(REPO_ROOT / "Cargo.lock"),
        "head": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=REPO_ROOT, text=True).strip(),
        "rustc": subprocess.check_output(["rustc", "-Vv"], text=True).splitlines(),
        "cargo": subprocess.check_output(["cargo", "--version"], text=True).strip(),
    }


def parse_pairing(stdout: str, test: str, label: str, cases: list[dict]) -> tuple[list[dict], int]:
    require(stdout.count(f"test {test} ..."), 1, "exact named test")
    require(len(re.findall(r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", stdout, re.M)), 1, "executed test")
    traces = [json.loads(line.split(label, 1)[1]) for line in stdout.splitlines() if label in line]
    require(tuple(row["api"] for row in traces), WIRES, "paired wires")
    requests = 0
    for row in traces:
        require(row["rust"], row["pi"], row["api"])
        is_key_test = test == KEY_TEST
        calls = row["rust"] if is_key_test else row["rust"]["calls"]
        require([call["id"] for call in calls], [case["id"] for case in cases], "paired cases")
        wire = [request for call in calls for request in call["requests"]] if is_key_test else row["rust"]["wire"]
        require(len(wire), sum(case["expected"]["requests"] for case in cases), "peer requests per wire")
        requests += len(wire)
    return traces, requests


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--cargo-log", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    snapshot = args.snapshot.resolve(strict=True)
    source = args.source.resolve(strict=True)
    frozen = baseline(snapshot, source)
    build = candidate(args.cargo_log)
    env = runtime_environment() | {
        "OPI_PI_PROVIDER_SNAPSHOT": str(snapshot),
        "OPI_PI_CONFIGURED_AUTH_SOURCE": str(source),
    }
    fixture = json.loads(FIXTURE.read_bytes())
    args.output.mkdir()
    tables = {}
    for label, test, sample, case_key in (
        ("CONFIGURED_KEY_PAIR ", KEY_TEST, "keys", "keyCases"),
        ("CONFIGURED_AUTH_PAIR ", HEADER_TEST, "headers", "cases"),
    ):
        rounds = []
        for index in range(1, args.rounds + 1):
            command = [build["executable"], "--exact", "--nocapture", "--test-threads=1", test]
            result = subprocess.run(command, cwd=REPO_ROOT, env=env, stdout=subprocess.PIPE,
                                    stderr=subprocess.STDOUT, timeout=90, check=False)
            log = args.output / f"{sample}-{index}.log"
            log.write_bytes(result.stdout)
            result.check_returncode()
            traces, requests = parse_pairing(result.stdout.decode("utf-8"), test, label, fixture[case_key])
            if rounds:
                require(traces, rounds[0]["traces"], "stable paired traces")
            calls = len(traces) * len(fixture[case_key])
            rounds.append({"command": command, "exit": result.returncode, "log_sha256": file_hash(log),
                           "named_tests": 1, "paired_calls": calls, "paired_queries": 2 * calls,
                           "requests_per_runtime": requests, "traces": traces})
            print(f"{sample} round {index}: 1 named test, {calls} call pairs, {requests} requests per runtime")
        tables[sample] = rounds
    require(candidate(args.cargo_log), build, "immutable tested candidate")
    report = {"baseline": frozen, "candidate": build, "rounds": tables,
              "fixture_sha256": file_hash(FIXTURE), "observer_sha256": file_hash(OBSERVER)}
    (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
