"""Replay the Bedrock and OAuth registration boundaries of Pi 1.6.1."""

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


TEST = "provider_dependencies::lazy_bedrock_oauth::bedrock_and_oauth_registration_cancel_failure_and_reuse"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/hosts/observe_lazy_bedrock_oauth.mjs"
UNITS = (
    "index", "models", "providers/all", "providers/radius", "providers/radius-config", "providers/meta",
    "api/lazy", "api/bedrock-converse-stream.lazy", "api/bedrock-converse-stream", "lazy-bedrock-provider",
    "lazy-oauth", "auth/helpers", "auth/oauth/load", "auth/oauth/radius", "auth/oauth/meta",
    "auth/oauth/callback-server", "auth/oauth/device-code", "auth/oauth/trusted-url",
    "auth/resolve", "auth/credential-store", "utils/abort",
)
SOURCE_TESTS = (
    "lazy-module-load", "bedrock-response-headers", "bedrock-stream-state", "radius-oauth", "oauth-auth",
)
SOURCES = tuple(f"packages/ai/src/{unit}.ts" for unit in UNITS) + tuple(
    f"packages/ai/test/{test}.test.ts" for test in SOURCE_TESTS
)
DIST = tuple(("ai", f"{unit}.js") for unit in UNITS)
DEPENDENCIES = {
    "@aws-sdk/client-bedrock-runtime": "3.1127.0", "@aws-sdk/credential-provider-node": "3.972.82",
    "@smithy/node-http-handler": "4.12.1", "http-proxy-agent": "9.1.0", "https-proxy-agent": "9.1.0",
}
DEPENDENCY_FILES = (
    "@aws-sdk/client-bedrock-runtime/dist-cjs/index.js", "@aws-sdk/credential-provider-node/dist-cjs/index.js",
    "@smithy/node-http-handler/dist-cjs/index.js", "@smithy/core/dist-cjs/submodules/protocols/index.js",
)
BEDROCK_CASES = ("pre-cancel", "first-503", "recover", "cancel-in-flight", "reuse", "direct")
OAUTH_CASES = ("pre-cancel", "first-discovery-failure", "cancel-discovery", "device-login", "refresh", "reuse")
BEDROCK_PATH = "/model/fixture.model-1/converse-stream"
DEVICE_GRANT = "urn:ietf:params:oauth:grant-type:device_code"


def freeze(snapshot: Path) -> dict:
    baseline = verify_baseline(snapshot, SOURCES, DIST)
    require(baseline["node"], "v24.13.0", "Node version")
    undici = subprocess.check_output(
        ["node", "-p", "process.versions.undici"], env=runtime_environment(), text=True,
    ).strip()
    require(undici, "7.18.2", "Node built-in Undici")
    lock = json.loads((snapshot.parent / "package-lock.json").read_bytes())["packages"]
    dependencies = {}
    for name, version in DEPENDENCIES.items():
        slot = f"node_modules/{name}"
        manifest = snapshot.parent / slot / "package.json"
        require(json.loads(manifest.read_bytes())["version"], version, name)
        require(lock[slot]["version"], version, f"locked {name}")
        dependencies[name] = {"version": version, "integrity": lock[slot]["integrity"],
                              "manifest_sha256": file_hash(manifest)}
    return baseline | {
        "undici": undici, "dependencies": dependencies,
        "dependency_files": {name: file_hash(snapshot.parent / "node_modules" / name) for name in DEPENDENCY_FILES},
    }


def expected_wire(pre_fix: bool) -> list[dict]:
    oauth = "/tenant/v1/oauth" if pre_fix else "/v1/oauth"
    rows = [
        ("POST", BEDROCK_PATH, case, None) for case in BEDROCK_CASES[1:]
    ] + [
        ("GET", oauth, None, None), ("GET", oauth, None, None),
        ("POST", f"{oauth}/device", None, None),
        ("POST", f"{oauth}/token", None, DEVICE_GRANT),
        ("POST", f"{oauth}/token", None, "refresh_token"),
    ]
    return [{"method": method, "path": path, "case": case, "query": None, "grant": grant, "valid": True}
            for method, path, case, grant in rows]


def validate(trace: dict, pre_fix: bool) -> None:
    pi, rust = trace["pi"], trace["rust"]
    require(trace["pi_wire"], expected_wire(False), "Pi actual requests")
    require(rust["wire"], expected_wire(pre_fix), "Rust actual requests")
    for run in (pi, rust):
        require(tuple(row["case"] for row in run["bedrock"]), BEDROCK_CASES, "Bedrock cases")
        require(tuple(row["case"] for row in run["oauth"]), OAUTH_CASES, "OAuth cases")
    require([row["stop"] for row in pi["bedrock"]],
            ["aborted", "error", "stop", "aborted", "stop", "stop"], "Bedrock outcomes")
    require([row["statuses"] for row in pi["bedrock"]], [[], [503], [200], [], [200], [200]], "Bedrock callbacks")
    require([row["text"] for row in pi["bedrock"]], ["", "", "Hello", "", "Hello", "Hello"], "Bedrock text")
    text_events = ["start", "text_start", "text_delta", "text_end", "done"]
    require([row["events"] for row in pi["bedrock"]],
            [["error"], ["error"], text_events, ["error"], text_events, text_events], "Bedrock event order")
    require([row["case"] for row in pi["bedrock"] if row["body_detail"]], ["first-503"], "Pi Bedrock error detail")
    require([row["outcome"] for row in pi["oauth"]], ["aborted", "error", "aborted", "ok", "ok", "ok"],
            "Pi login outcomes")
    require([row["stored"] for row in pi["oauth"]], ["empty", "empty", "empty", "login", "rotated", "rotated"],
            "credential arrival and reuse")
    require([row["prompts"] for row in pi["oauth"]], [0, 1, 1, 1, 0, 0], "method prompts")
    require([row["devices"] for row in pi["oauth"]], [0, 0, 0, 1, 0, 0], "device notifications")
    require([row["case"] for row in pi["oauth"] if row["body_detail"]], ["first-discovery-failure"],
            "Pi OAuth error detail")
    for family in ("bedrock", "oauth"):
        for observed, upstream in zip(rust[family], pi[family], strict=True):
            expected = upstream | {"body_detail": False}
            if pre_fix and family == "oauth":
                if upstream["case"] == "pre-cancel":
                    expected |= {"prompts": 1}
                if upstream["case"] == "cancel-discovery":
                    expected |= {"outcome": "error"}
            require(observed, expected, f"{family} {upstream['case']}")
    empty = {"sdks": [], "bedrock": 0, "oauth": []}
    require(pi["imports"], {"beforeRegistration": empty, "afterRegistration": empty,
                           "final": {"sdks": ["@aws-sdk/client-bedrock-runtime"], "bedrock": 1,
                                     "oauth": ["radius", "meta"]}}, "published module loads")
    require(pi["loader"], {"bedrockCalls": 2, "bedrockPendingAfterAbort": True,
                           "bedrockAfterRelease": "aborted", "oauthResolutionFailures": 1,
                           "oauthSameWrapper": "error", "oauthFreshWrapper": "ok"}, "loader lifecycle")


def observe_log(stdout: str, pre_fix: bool) -> dict:
    require(stdout.count(f"test {TEST} ..."), 1, "named test emitted")
    summary = (r"^test result: FAILED\. 0 passed; 1 failed; 0 ignored;" if pre_fix else
               r"^test result: ok\. 1 passed; 0 failed; 0 ignored;")
    require(len(re.findall(summary, stdout, re.M)), 1, "executed test count")
    rows = re.findall(r"LAZY_REGISTRATION_PAIR (\{[^\r\n]+\})", stdout)
    require(len(rows), 1, "one paired observation")
    trace = json.loads(rows[0])
    validate(trace, pre_fix)
    return trace


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--cargo-log", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--expect-pre-fix", action="store_true")
    options = parser.parse_args()
    if options.rounds < 1:
        parser.error("--rounds must be positive")
    snapshot = options.snapshot.resolve(strict=True)
    baseline = freeze(snapshot)
    build = candidate(options.cargo_log, "external_sdk")
    options.output.mkdir()
    command = [build["test_executable"], "--exact", "--nocapture", "--test-threads=1", TEST]
    env = runtime_environment() | {"OPI_PI_LAZY_REGISTRATION_SNAPSHOT": str(snapshot)}
    rounds = []
    for index in range(1, options.rounds + 1):
        run = subprocess.run(command, cwd=REPO_ROOT, env=env, stdout=subprocess.PIPE,
                             stderr=subprocess.STDOUT, timeout=75)
        log = options.output / f"round-{index}.log"
        log.write_bytes(run.stdout)
        require(run.returncode, 101 if options.expect_pre_fix else 0, f"test exit in {log}")
        trace = observe_log(run.stdout.decode("utf-8"), options.expect_pre_fix)
        if rounds:
            require(trace, rounds[0]["trace"], "repeated observations")
        rounds.append({"command": command, "exit": run.returncode, "log_sha256": file_hash(log),
                       "named_tests": 1, "paired_cases": len(BEDROCK_CASES) + len(OAUTH_CASES),
                       "requests_per_runtime": len(trace["pi_wire"]), "trace": trace})
        print(f"round {index}: one named test, {rounds[-1]['paired_cases']} paired cases, "
              f"{rounds[-1]['requests_per_runtime']} requests per runtime", flush=True)
    require(candidate(options.cargo_log, "external_sdk"), build, "immutable Rust candidate")
    report = {"baseline": baseline, "candidate": build, "observer_sha256": file_hash(OBSERVER),
              "observer_dependency_sha256": file_hash(OBSERVER.with_name("radius_lazy_cases.mjs")),
              "runner_sha256": file_hash(Path(__file__)), "pre_fix": options.expect_pre_fix, "rounds": rounds}
    (options.output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
