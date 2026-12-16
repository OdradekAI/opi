"""Replay the builtin cloud auth lookup and dispatch against Pi 1.6.1."""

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


TEST = "lookup::builtin_cloud_options_select_auth_before_lookup_and_dispatch"
FIXTURE = REPO_ROOT / "crates/opi-ai/tests/data/pi-1.6.1-cloud-lookup.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/catalog/observe_cloud_lookup.mjs"
UNITS = (
    "index", "models", "auth/resolve", "utils/provider-env", "utils/provider-retry",
    "providers/amazon-bedrock", "providers/google-vertex",
    "providers/amazon-bedrock.models", "providers/google-vertex.models",
    "api/bedrock-converse-stream.lazy", "api/bedrock-converse-stream",
    "api/google-vertex.lazy", "api/google-vertex",
)
CATALOGS = ("amazon-bedrock", "google-vertex")
DEPENDENCIES = {
    "@aws-sdk/client-bedrock-runtime": ("3.1127.0", ("dist-cjs/index.js",)),
    "@aws-sdk/credential-provider-node": ("3.972.82", ("dist-cjs/index.js",)),
    "@smithy/node-http-handler": ("4.12.1", ("dist-cjs/index.js",)),
    "@google/genai": ("3.6.1", ("dist/node/index.mjs",)),
    "google-auth-library": ("10.9.1", (
        "build/src/auth/baseexternalclient.js", "build/src/auth/identitypoolclient.js",
        "build/src/auth/stscredentials.js",
    )),
    "gaxios": ("7.3.1", ("build/cjs/src/gaxios.js",)),
}


def freeze(snapshot: Path) -> dict:
    baseline = verify_baseline(
        snapshot, [f"packages/ai/src/{unit}.ts" for unit in UNITS],
        [("ai", f"{unit}.js") for unit in UNITS]
        + [("ai", f"providers/data/{provider}.json") for provider in CATALOGS],
    )
    require(baseline["node"], "v24.13.0", "Node version")
    undici = subprocess.check_output(
        ["node", "-p", "process.versions.undici"], env=runtime_environment(), text=True,
    ).strip()
    require(undici, "7.18.2", "Node built-in Undici")
    lock = json.loads((snapshot.parent / "package-lock.json").read_bytes())["packages"]
    dependencies = {}
    for name, (version, files) in DEPENDENCIES.items():
        package = snapshot.parent / "node_modules" / name
        manifest = json.loads((package / "package.json").read_bytes())
        entry = lock[f"node_modules/{name}"]
        require((manifest["name"], manifest["version"], entry["version"]), (name, version, version), name)
        dependencies[name] = {"version": version, "lock_integrity": entry["integrity"],
                              "files": {file: file_hash(package / file) for file in ("package.json", *files)}}
    return baseline | {"undici": undici, "dependencies": dependencies}


def parse_log(stdout: str, case_ids: list[str], red: bool) -> tuple[list[dict], list[str]]:
    require(stdout.count(f"test {TEST} ..."), 1, "named test")
    summary = r"^test result: FAILED\. 0 passed; 1 failed; 0 ignored;" if red else (
        r"^test result: ok\. 1 passed; 0 failed; 0 ignored;"
    )
    require(len(re.findall(summary, stdout, re.M)), 1, "executed test")
    traces = [json.loads(line.split("CLOUD_LOOKUP_PAIR ", 1)[1]) for line in stdout.splitlines()
              if "CLOUD_LOOKUP_PAIR " in line]
    require([value["case"] for value in traces], case_ids, "observed scenarios")
    require(all(value["pi"] is not None for value in traces), True, "paired observations")
    require(re.findall(r"^Pi (\S+): expected ", stdout, re.M), [], "pinned Pi expectation")
    differences = re.findall(r"^Rust (\S+): expected ", stdout, re.M)
    require(bool(differences), red, "Rust mismatches")
    return traces, differences


def counts(traces: list[dict], runtime: str) -> dict:
    return {
        "queries": sum(len(value[runtime]["queries"]) for value in traces),
        "store_reads": sum(sum(value[runtime]["reads"]) for value in traces),
        "lookup_exchanges": sum(len(value[runtime]["lookupWire"]) for value in traces),
        "call_exchanges": sum(len(value[runtime]["callWire"]) for value in traces),
        "model_requests": sum(sum(row["path"].endswith(("converse-stream", ":streamGenerateContent"))
                                  for row in value[runtime]["callWire"]) for value in traces),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--cargo-log", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--expect-difference", action="store_true", help="Require the named test to fail on Rust differences")
    options = parser.parse_args()
    if options.rounds < 1:
        parser.error("--rounds must be positive")
    snapshot = options.snapshot.resolve(strict=True)
    baseline = freeze(snapshot)
    build = candidate(options.cargo_log, "builtin_native_scoped")
    case_ids = [case["id"] for case in json.loads(FIXTURE.read_bytes())]
    output = options.output
    output.mkdir()
    command = [build["test_executable"], "--exact", "--nocapture", "--test-threads=1", TEST]
    environment = runtime_environment() | {"OPI_PI_PROVIDER_SNAPSHOT": str(snapshot)}
    rounds = []
    for index in range(1, options.rounds + 1):
        run = subprocess.run(command, cwd=REPO_ROOT, env=environment, stdout=subprocess.PIPE,
                             stderr=subprocess.STDOUT, timeout=180)
        log = output / f"round-{index}.log"
        log.write_bytes(run.stdout)
        require(run.returncode, 101 if options.expect_difference else 0, f"test exit in {log}")
        traces, differences = parse_log(run.stdout.decode("utf-8"), case_ids, options.expect_difference)
        if rounds:
            require(traces, rounds[0]["traces"], "repeated observations")
        summary = {runtime: counts(traces, runtime) for runtime in ("pi", "rust")}
        rounds.append({"command": command, "exit": run.returncode, "log_sha256": file_hash(log),
                       "named_tests": 1, "scenarios": len(traces), "counts": summary,
                       "differences": differences, "traces": traces})
        print(f"round {index}: one named test, {len(traces)} paired scenarios, {summary}", flush=True)
    require(candidate(options.cargo_log, "builtin_native_scoped"), build, "immutable Rust candidate")
    report = {"baseline": baseline, "candidate": build, "fixture_sha256": file_hash(FIXTURE),
              "observer_sha256": file_hash(OBSERVER), "rounds": rounds}
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
