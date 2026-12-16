"""Replay the Pi 1.6.1 Bedrock embedding and OAuth first-use fixtures."""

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
from hosts.replay_lazy_bedrock_oauth import BEDROCK_CASES, DEPENDENCIES, DEPENDENCY_FILES, OAUTH_CASES, expected_wire
from lifecycle.replay_telemetry import PI_SOURCE_LOCK_SHA, require, verify_baseline


TOOLS = REPO_ROOT / DIFFERENTIAL_PATH / "tools/hosts"
HOSTS_TEST = "provider_dependencies::bedrock_hosts::static_bedrock_registration_and_worker_hosts"
WORKER_TEST = "provider_dependencies::bedrock_hosts::cloudflare_node_compat_lazy_registration"
OAUTH_TEST = "provider_dependencies::oauth_first_use::oauth_registration_pre_cancel_first_use_and_reuse"
FLOWS = (
    ("anthropic", "anthropic", 1), ("openai", "openai-chatgpt", 1), ("openai-codex", "openai-codex", 1),
    ("github-copilot", "github-copilot", 2), ("openrouter", "openrouter", 0), ("kimi-coding", "kimi-coding", 1),
    ("meta", "meta", 1), ("xai", "xai", 2),
)
OAUTH_WIRE = (
    ("POST", "/v1/oauth/token"), ("POST", "/api/accounts/oauth/token"), ("POST", "/oauth/token"),
    ("GET", "/copilot_internal/v2/token"), ("GET", "/models"), ("POST", "/api/oauth/token"),
    ("POST", "/muse-code/key"), ("POST", "/oauth2/token"), ("POST", "/oauth2/token"),
)
SOURCE_TESTS = (
    "lazy-module-load", "bedrock-response-headers", "bedrock-stream-state", "oauth-auth",
    "oauth-callback-server", "anthropic-oauth", "openai-chatgpt-oauth", "openai-codex-oauth",
    "github-copilot-oauth", "openrouter-oauth", "kimi-coding-oauth", "meta-oauth", "xai-oauth", "radius-oauth",
)
UNITS = (
    "index", "models", "compat", "bun-oauth", "lazy-oauth", "lazy-bedrock-provider", "bedrock-provider",
    "api/lazy", "api/bedrock-converse-stream", "api/bedrock-converse-stream.lazy", "auth/helpers", "auth/resolve",
    "auth/credential-store", "auth/oauth/load", "auth/oauth/callback-server", "auth/oauth/device-code",
    "auth/oauth/radius", "providers/all", *(f"auth/oauth/{module}" for _, module, _ in FLOWS),
    *(f"providers/{provider}" for provider, _, _ in FLOWS),
)
SOURCES = tuple(f"packages/ai/src/{unit}.ts" for unit in UNITS) + tuple(
    f"packages/ai/test/{test}.test.ts" for test in SOURCE_TESTS
) + (
    "packages/coding-agent/src/bun/runtime-setup.ts", "packages/chord/src/node/workers/base.ts",
    "scripts/check-browser-smoke.mjs", ".github/workflows/build-binaries.yml",
)
DIST = tuple(("ai", f"{unit}.js") for unit in UNITS)
WORKER_UNITS = ("providers/radius", "providers/radius-config", "auth/oauth/trusted-url",
                "auth/oauth/pkce", "utils/oauth-page")


def freeze(snapshot, node_compat=False):
    sources, dist = SOURCES, DIST
    if node_compat:
        sources += tuple(f"packages/ai/src/{unit}.ts" for unit in WORKER_UNITS)
        dist += tuple(("ai", f"{unit}.js") for unit in WORKER_UNITS)
    baseline = verify_baseline(snapshot, sources, dist)
    require(baseline["node"], "v24.13.0", "Node version")
    undici = subprocess.check_output(["node", "-p", "process.versions.undici"], text=True,
                                     env=runtime_environment()).strip()
    require(undici, "7.18.2", "Node Undici")
    install = snapshot.parent
    locked = json.loads((install / "package-lock.json").read_bytes())["packages"]
    dependencies = {}
    for name, version in DEPENDENCIES.items():
        slot = f"node_modules/{name}"
        manifest = install / slot / "package.json"
        require(json.loads(manifest.read_bytes())["version"], version, name)
        require(locked[slot]["version"], version, f"locked {name}")
        dependencies[name] = {"version": version, "integrity": locked[slot]["integrity"],
                              "manifest_sha256": file_hash(manifest)}
    files = (*DEPENDENCY_FILES, *(f"@aws-sdk/client-bedrock-runtime/dist-es/{name}"
                                  for name in ("runtimeConfig.js", "runtimeConfig.browser.js")))
    return baseline | {"undici": undici, "dependencies": dependencies,
                       "dependency_files": {name: file_hash(install / "node_modules" / name) for name in files}}


def prepare_hosts(snapshot, tooling, bun, output, node_compat=False):
    require(file_hash(tooling / "package-lock.json"), PI_SOURCE_LOCK_SHA, "host tooling lock")
    host_lock = json.loads((tooling / "package-lock.json").read_bytes())["packages"]
    windows = bun.suffix.lower() == ".exe"
    platform = "windows" if windows else "linux"
    names = ("esbuild", "miniflare", "workerd", f"@cloudflare/workerd-{platform}-64",
             f"@esbuild/{'win32' if windows else 'linux'}-x64")
    if node_compat:
        names += ("wrangler", "unenv", "@cloudflare/unenv-preset")
    dependencies = {}
    for name in names:
        slot = f"node_modules/{name}"
        manifest = tooling / slot / "package.json"
        version = json.loads(manifest.read_bytes())["version"]
        require(version, host_lock[slot]["version"], name)
        dependencies[name] = {"version": version, "integrity": host_lock[slot]["integrity"],
                              "manifest_sha256": file_hash(manifest)}
    workerd = tooling / f"node_modules/{names[3]}/bin/{'workerd.exe' if windows else 'workerd'}"
    esbuild = tooling / f"node_modules/{names[4]}/{'esbuild.exe' if windows else 'bin/esbuild'}"
    tools = {str(path): file_hash(path) for path in (bun, workerd, esbuild)}
    directory = output / "hosts"
    command = ["node", str(TOOLS / "observe_bedrock_hosts.mjs"), "prepare", str(snapshot),
               str(tooling), str(bun), str(directory)]
    if node_compat:
        command.append("node-compat")
    run = subprocess.run(command, cwd=REPO_ROOT, env=runtime_environment(), capture_output=True, timeout=120)
    (output / "prepare-hosts.log").write_bytes(run.stdout + run.stderr)
    require(run.returncode, 0, f"prepare hosts ({output / 'prepare-hosts.log'})")
    programs = json.loads((directory / "programs.json").read_bytes())
    files = {str(path.relative_to(directory)): file_hash(path) for path in sorted(directory.rglob("*"))
             if path.is_file() and not {"logs", "AppData", ".wrangler"}.intersection(path.relative_to(directory).parts)}
    return {"command": command, "tooling_lock_sha256": PI_SOURCE_LOCK_SHA, "host_dependencies": dependencies,
            "tools_sha256": tools, "bun_revision": "1.4.4+38afee6c8", "programs": programs,
            "artifacts": files, "log_sha256": file_hash(output / "prepare-hosts.log")}


def bedrock_rows():
    return [
        {"case": case, "stop": stop, "statuses": statuses, "text": "Hello" if stop == "stop" else "",
         "events": ["start", "text_start", "text_delta", "text_end", "done"] if stop == "stop" else ["error"],
         "body_detail": False}
        for case, stop, statuses in zip(BEDROCK_CASES, ("aborted", "error", "stop", "aborted", "stop", "stop"),
                                       ([], [503], [200], [], [200], [200]), strict=True)
    ]


def opaque_worker():
    first = bedrock_rows()[0]
    rows = [first] + [first | {"case": case, "stop": "error"}
                      for case in ("first-unsupported", "reuse-unsupported", "direct")]
    return {"run": {"bedrock": rows, "oauth": ["import-error", "import-error"],
                    "load_failure": "missing-import-meta-url", "loads": {
                        "beforeRegistration": [], "afterRegistration": [],
                        "bedrock": [[], [], [], []], "final": [],
                    }}, "wire": []}


def validate_hosts(trace):
    rows = bedrock_rows()
    requests = expected_wire(False)[:5]
    require(trace["rust"], {"bedrock": rows, "wire": requests}, "Rust Bedrock cases and requests")
    require(tuple(trace["pi"]), ("node-static", "bun-standalone", "node-worker", "workerd"), "required hosts")
    pi_rows = [row | {"body_detail": row["case"] == "first-503"} for row in rows]
    dispatch = [{"oldLoader": 0, "stream": native, "streamSimple": simple}
                for native, simple in [(0, 0), (0, 1), (0, 2), (0, 3), (1, 3), (2, 3)]]
    for host in ("node-static", "bun-standalone", "node-worker"):
        if host == "node-worker":
            bedrock = ["bedrock-converse-stream"]
            loads = {"beforeRegistration": [], "afterRegistration": [], "bedrock": [[]] + [bedrock] * 5,
                     "final": bedrock + ["anthropic"]}
        else:
            loads = {"beforeRegistration": dispatch[0], "afterRegistration": dispatch[0], "bedrock": dispatch,
                     "final": dispatch[-1]}
        require(trace["pi"][host], {"run": {"bedrock": pi_rows, "oauth": ["ready", "ready"],
                                            "loads": loads, "load_failure": None}, "wire": requests}, host)
    require(trace["pi"]["workerd"], opaque_worker(), "workerd import boundary")


def validate_worker_node(trace):
    rows = bedrock_rows()
    requests = expected_wire(False)
    oauth = [
        {"case": case, "outcome": outcome, "stored": stored, "prompts": prompts, "devices": devices,
         "body_detail": False}
        for case, outcome, stored, prompts, devices in zip(
            OAUTH_CASES, ("aborted", "error", "aborted", "ok", "ok", "ok"),
            ("empty", "empty", "empty", "login", "rotated", "rotated"), (0, 1, 1, 1, 0, 0),
            (0, 0, 0, 1, 0, 0), strict=True)
    ]
    require(trace["rust"], {"bedrock": rows, "oauth": oauth, "wire": requests}, "Rust registered provider requests")
    require(tuple(trace["pi"]), ("workerd-node-opaque", "workerd-node-browser", "workerd-node"),
            "Worker Node-compatible profiles")
    require(trace["pi"]["workerd-node-opaque"], opaque_worker(), "Node flag with the unchanged browser bundle")
    loaded = ["bedrock", "anthropic"]
    initial = {"beforeRegistration": [], "afterRegistration": [], "final": loaded}
    browser_rows = [rows[0], rows[1] | {"statuses": [503] * 3, "transport_error": "non-web-readable-body"}]
    require(trace["pi"]["workerd-node-browser"], {
        "run": {"bedrock": browser_rows, "oauth": ["ready", "ready"], "load_failure": None,
                "loads": initial | {"bedrock": [[], ["bedrock"]]}, "radius": [], "radius_loads": []},
        "wire": [requests[0]] * 3,
    }, "default Wrangler browser build")
    require(trace["pi"]["workerd-node"], {
        "run": {"bedrock": [row | {"body_detail": row["case"] == "first-503"} for row in rows],
                "oauth": ["ready", "ready"], "load_failure": None,
                "loads": initial | {"bedrock": [[]] + [["bedrock"]] * 5},
                "radius": [row | {"body_detail": row["case"] == "first-discovery-failure"} for row in oauth],
                "radius_loads": [loaded] + [loaded + ["radius"]] * 5}, "wire": requests,
    }, "explicit Wrangler Node build")


def validate_oauth(trace, pre_fix):
    wire = [{"method": method, "path": path, "valid": True} for method, path in OAUTH_WIRE]
    for runtime in ("pi", "rust"):
        require(trace[f"{runtime}_wire"], wire, f"{runtime} OAuth actual requests")
        before_cancel = {"anthropic": (1, 0), "openai": (0, 1), "openai-codex": (1, 0),
                         "github-copilot": (1, 0), "openrouter": (0, 2)}
        cancelled, first_use = [], []
        for provider, _, count in FLOWS:
            prompts, notices = before_cancel.get(provider, (0, 0)) if pre_fix and runtime == "rust" else (0, 0)
            cancelled.append({"provider": provider, "stop": "aborted", "prompts": prompts, "notices": notices})
            special = {"openai-codex": "fixture-account", "github-copilot": "https://api.individual.githubcopilot.com"}
            failure = {"retained": True, "body_detail": runtime == "pi"} if provider == "xai" else None
            first_use.append({"provider": provider, "stored": "rotated" if count else "reused", "failure": failure,
                              "special": special.get(provider), "sends": count})
        require(trace[runtime]["cancelled"], cancelled, f"{runtime} pre-cancel")
        require(trace[runtime]["first_use"], first_use, f"{runtime} credential reuse and failure")
    require(trace["pi"]["loaded"], [module for _, module, _ in FLOWS], "one selected module per first use")


def observe_log(stdout, name, marker, pre_fix=False):
    require(stdout.count(f"test {name} ..."), 1, "one named test")
    summary = (r"^test result: FAILED\. 0 passed; 1 failed; 0 ignored;" if pre_fix else
               r"^test result: ok\. 1 passed; 0 failed; 0 ignored;")
    require(len(re.findall(summary, stdout, re.M)), 1, "executed test count")
    records = re.findall(rf"{marker} (\{{[^\r\n]+\}})", stdout)
    require(len(records), 1, "exactly one paired observation")
    trace = json.loads(records[0])
    if name == HOSTS_TEST:
        validate_hosts(trace)
    elif name == WORKER_TEST:
        validate_worker_node(trace)
    else:
        validate_oauth(trace, pre_fix)
    return trace


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", required=True, type=Path)
    parser.add_argument("--cargo-log", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--tooling", type=Path)
    parser.add_argument("--bun", type=Path)
    parser.add_argument("--worker-node-compat", action="store_true", help="Exercise three Node-compatible Worker builds")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--expect-pre-fix", action="store_true", help="Verify just the reproduced OAuth pre-cancel difference")
    args = parser.parse_args()
    if args.snapshot.name != "pi-1.6.1" or args.rounds < 1:
        parser.error("expected pi-1.6.1 and a positive round count")
    if not args.expect_pre_fix and not (args.tooling and args.bun):
        parser.error("host verification requires --tooling and --bun")
    if args.expect_pre_fix and args.worker_node_compat:
        parser.error("historical OAuth pre-fix replay does not run Worker builds")
    snapshot = args.snapshot.resolve(strict=True)
    baseline = freeze(snapshot, args.worker_node_compat)
    build = candidate(args.cargo_log, "external_sdk")
    output = args.output.resolve()
    output.mkdir()
    jobs = [(OAUTH_TEST, "OAUTH_FIRST_USE_PAIR", "OPI_PI_OAUTH_FIRST_USE", str(snapshot))]
    hosts = None
    if not args.expect_pre_fix:
        hosts = prepare_hosts(snapshot, args.tooling.resolve(strict=True), args.bun.resolve(strict=True), output,
                              args.worker_node_compat)
        jobs.insert(0, (HOSTS_TEST, "BEDROCK_HOSTS_PAIR", "OPI_PI_BEDROCK_HOSTS", str(output / "hosts")))
        if args.worker_node_compat:
            jobs.insert(1, (WORKER_TEST, "WORKER_NODE_COMPAT_PAIR", "OPI_PI_WORKER_NODE_COMPAT", str(output / "hosts")))
    rounds = []
    for index in range(1, args.rounds + 1):
        reports = []
        for name, marker, setting, path in jobs:
            command = [build["test_executable"], "--exact", "--nocapture", "--test-threads=1", name]
            run = subprocess.run(command, cwd=REPO_ROOT, env=runtime_environment() | {setting: path},
                                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=110)
            log = output / f"{marker.lower()}-{index}.log"
            log.write_bytes(run.stdout)
            require(run.returncode, 101 if args.expect_pre_fix else 0, f"test exit in {log}")
            trace = observe_log(run.stdout.decode("utf-8"), name, marker, args.expect_pre_fix)
            reports.append({"named_tests": 1, "command": command, "environment": {setting: path},
                            "log_sha256": file_hash(log), "exit": run.returncode, "trace": trace})
        if rounds:
            require([job["trace"] for job in reports], [job["trace"] for job in rounds[0]], "repeated observations")
        rounds.append(reports)
        print(f"round {index}: {len(reports)} named tests executed", flush=True)
    require(candidate(args.cargo_log, "external_sdk"), build, "immutable candidate")
    scripts = [Path(__file__), *(TOOLS / name for name in (
        "bedrock_host_cases.mjs", "observe_bedrock_hosts.mjs", "observe_oauth_first_use.mjs"))]
    if args.worker_node_compat:
        scripts.extend(TOOLS / name for name in ("radius_lazy_cases.mjs", "workerd_node_entry.mjs"))
    report = {"baseline": baseline, "candidate": build, "hosts": hosts, "pre_fix": args.expect_pre_fix,
              "scripts": {path.name: file_hash(path) for path in scripts}, "rounds": rounds}
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
