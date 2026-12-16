"""Compare Pi 1.6.1 and Rust Copilot account discovery against the same HTTPS peer."""

from __future__ import annotations

import argparse
import json
import platform
import re
import subprocess
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, runtime_environment
from lifecycle.replay_telemetry import require, verify_baseline


SOURCE = (
    "models.ts", "auth/credential-store.ts", "auth/resolve.ts", "auth/oauth/github-copilot.ts",
    "providers/all.ts", "providers/github-copilot.ts", "providers/github-copilot.models.ts",
)
DIST = tuple(("ai", path.replace(".ts", ".js")) for path in SOURCE)
TLS_FIXTURES = REPO_ROOT / "crates/opi-ai/tests/support/tls_fixtures.rs"
LUNA = "gpt-6-luna-decisions"
MICROSOFT = "microsoft-decision-1"
CHAT = "gpt-6-luna"
FRESH = "claude-haiku-4.5"
BOTH = sorted((LUNA, MICROSOFT))
ALL = object()

# Each row pins the HTTP exchange including host role and the order of retries.
DEVICE = ("auth", "POST", "/login/device/code", 200)
POLL = ("auth", "POST", "/login/oauth/access_token", 200)
EXCHANGE = ("auth", "GET", "/copilot_internal/v2/token", 200)
DISCOVER_A = ("account-a", "GET", "/models", 200)
DISCOVER_B = ("account-b", "GET", "/models", 200)
POLICY = ("account-a", "POST", "/models/gpt-6-luna/policy", 200)
DECISIONS_A = ("account-a", "POST", "/v1/decisions", 200)
DECISIONS_B = ("account-b", "POST", "/v1/decisions", 200)
SYSTEM_A = ("account-a", "POST", "/v1/systemone", 200)
SYSTEM_B = ("account-b", "POST", "/v1/systemone", 200)

WIRE = {
    "offline": [],
    "api-key": [],
    "stored-empty": [],
    "independent-lists": [SYSTEM_A],
    "login-discovery": [
        DEVICE, POLL, EXCHANGE, ("account-a", "GET", "/models", 429),
        DISCOVER_A, POLICY, DECISIONS_A, SYSTEM_A,
    ],
    "login-empty": [DEVICE, POLL, EXCHANGE, DISCOVER_A],
    "legacy-expired-refresh": [EXCHANGE, DISCOVER_B, SYSTEM_B, SYSTEM_B],
    "refresh-empty": [EXCHANGE, DISCOVER_B, ("account-b", "POST", "/v1/decisions", 403)],
    "refresh-rate-limited": [
        EXCHANGE, ("account-b", "GET", "/models", 429), EXCHANGE, DISCOVER_B, DECISIONS_B,
    ],
    "refresh-malformed": [EXCHANGE, DISCOVER_B, EXCHANGE, DISCOVER_B, DECISIONS_B],
}
# (selected source, visible chat, visible classifiers, stored classifier list)
NO_AUTH = (None, [], [], None)
LEGACY = ("oauth", [CHAT], BOTH, None)
EMPTY = ("oauth", [CHAT], [], [])
LOGIN = ("oauth", [CHAT], [LUNA], [LUNA, "fixture-private", LUNA, "fixture-picker-decision"])
REFRESHED = ("oauth", [FRESH], [LUNA], [LUNA])
STALE = ("oauth", [CHAT], [MICROSOFT], [MICROSOFT])
VISIBLE = {
    "offline": [NO_AUTH] * 2,
    "api-key": [("api_key", ALL, BOTH, None)] * 2,
    "stored-empty": [EMPTY] * 2,
    "independent-lists": [("oauth", [], [MICROSOFT], [MICROSOFT, "fixture-private"])] * 2,
    "login-discovery": [NO_AUTH, LOGIN, LOGIN],
    "login-empty": [EMPTY] * 2,
    "legacy-expired-refresh": [LEGACY] * 2 + [("oauth", [FRESH], [MICROSOFT], [MICROSOFT])] * 2,
    "refresh-empty": [("oauth", [CHAT], BOTH, [LUNA, MICROSOFT]), EMPTY],
    "refresh-rate-limited": [STALE] * 3 + [REFRESHED],
    "refresh-malformed": [STALE] * 3 + [REFRESHED],
}

FAILURES = {
    "refresh-empty": [("error", [403], None)],
    "refresh-rate-limited": [("error", [], None), ("stop", [200], .8)],
    "refresh-malformed": [("error", [], None), ("stop", [200], .8)],
}


def canonical_step(step, runtime, normalize_chat_order=False):
    value = dict(step)
    if step["op"] == "observe":
        if normalize_chat_order:
            value["chat"] = sorted(step["chat"])
            value["combined"] = sorted(step["combined"])
        stored = step["stored"]
        if stored and stored["expires"] in (2_000_000_000, 1_999_999_700):
            require(stored["expires"], 1_999_999_700 if runtime == "pi" else 2_000_000_000,
                    "service expiry representation")
            value["stored"] = {**stored, "expires": 2_000_000_000}
    elif step["op"] == "classify":
        require(bool(step["error"]), step["terminal"] != "stop", "public failure diagnostic")
        require(step["typedError"], runtime == "rust" and step["terminal"] != "stop", "typed failure")
        value.pop("typedError")
        value["error"] = bool(step["error"])
    return value


def wire_key(request):
    return tuple(request[key] for key in ("role", "method", "path", "status"))


def wire_contract(request):
    observed = ("accept", "authorization", "content-type", "editor-version", "editor-plugin-version",
                "copilot-integration-id", "x-github-api-version", "openai-intent", "x-interaction-type")
    headers = request["headers"]
    selected = {name: headers.get(name) for name in observed}
    if not request["path"].startswith("/v1/"):
        selected["user-agent"] = headers.get("user-agent")
    body = request["body"]
    if body and str(headers.get("content-type")).startswith("application/json"):
        body = json.loads(body)
    return wire_key(request), selected, body


def compare_case(case, origins):
    name = case["name"]
    pi, rust = case["pi"], case["rust"]
    for runtime, trace in (("pi", pi), ("rust", rust)):
        require(trace["serverErrors"], [], f"{runtime} fixture")
        require(trace["catalogsPending"], 0, f"{runtime} fixture catalogs consumed")
        require([wire_key(request) for request in trace["wire"]], WIRE[name], f"{runtime} request order")
        observations = [step for step in trace["steps"] if step["op"] == "observe"]
        require(len(observations), len(VISIBLE[name]), f"{runtime} observation count")
        for step, (source, chat, classifiers, stored_ids) in zip(observations, VISIBLE[name], strict=True):
            require(step["source"], source, f"{runtime} auth source")
            if chat is ALL:
                require(CHAT in step["chat"] and FRESH in step["chat"], True, "registered chat remains visible")
            else:
                require(sorted(step["chat"]), chat, f"{runtime} visible chat")
            require(sorted(step["classifiers"]), ["classifier:" + id for id in classifiers],
                    f"{runtime} visible classifiers")
            require(step["direct"], [True, True], f"{runtime} operation-qualified direct lookup")
            require(sorted(step["combined"]), sorted([
                *("chat:" + id for id in step["chat"]), *step["classifiers"],
            ]), f"{runtime} aggregate availability")
            stored = step["stored"]
            require(stored["classifiers"] if stored else None, stored_ids, f"{runtime} persisted classifiers")
            if name == "login-discovery" and stored:
                require(stored["chat"], [CHAT, "fixture-picker-decision"], "login picker ids deduplicate in order")
                require(stored["enterprise"], "example.ghe.com", "enterprise host")
        model_calls = [step for step in trace["steps"] if step["op"] == "classify"]
        expected_model_calls = sum(path.startswith("/v1/") for _, _, path, _ in WIRE[name])
        results = FAILURES.get(name, [("stop", [200], .8)] * expected_model_calls)
        require([(step["terminal"], step["heads"], step["probability"]) for step in model_calls],
                results, f"{runtime} classifying and response order")
        for step in model_calls:
            api = "typesafe-system-one" if step["id"] == MICROSOFT else "openai-decisions"
            require(step["api"], api, f"{runtime} classifier API")
            require(step["responseId"], "systemone-id" if api == "typesafe-system-one" else None,
                    f"{runtime} response id")
        for request in trace["wire"]:
            if request["role"] == "auth":
                expected = "Bearer synthetic-github-grant" if request["method"] == "GET" else None
            else:
                origin = origins[1 if request["role"] == "account-a" else 2]
                token = "tid=synthetic;proxy-ep=" + origin.removeprefix("https://") + ";"
                expected = f"Bearer {token}"
            require(request["headers"].get("authorization"), expected, f"{runtime} bearer")
        if name.startswith("login-"):
            events = [step for step in trace["steps"] if step["op"] == "login"]
            progress = ["Enabling models..."] if name == "login-discovery" else []
            require(events, [{"op": "login", "device": [["OPI-0616", origins[0] + "/approve"]],
                              "progress": progress, "ack": True}], f"{runtime} device flow and store ACK")

    domain = "example.ghe.com" if name == "login-discovery" else "github.com"
    auth_requests = []
    for role, _, path, _ in WIRE[name]:
        if role == "auth":
            host = "api." + domain if path == EXCHANGE[2] else domain
            auth_requests.append(f"https://{host}{path}")
    require(pi["upstreamUrls"], auth_requests, "Pi derived auth endpoints before loopback mapping")
    for index, (rust_request, pi_request) in enumerate(zip(rust["wire"], pi["wire"], strict=True), 1):
        require(wire_contract(rust_request), wire_contract(pi_request),
                f"request {index} method, endpoint, status, business headers and body")
    sorted_chat = name == "api-key"
    require([canonical_step(step, "rust", sorted_chat) for step in rust["steps"]],
            [canonical_step(step, "pi", sorted_chat) for step in pi["steps"]],
            "public outcomes and store transitions")


def compare(trace):
    cases = trace["cases"]
    require([case["name"] for case in cases], list(WIRE), "scenario inventory")
    origins = trace["origins"]
    require(len(set(origins)), 3, "distinct loopback peers")
    results = {}
    for case in cases:
        try:
            compare_case(case, origins)
        except ValueError as error:
            results[case["name"]] = {"status": "different", "error": str(error)}
        else:
            results[case["name"]] = {"status": "matched", "requests_per_runtime": len(WIRE[case["name"]])}
    return results


def pem_fixture(source, name):
    body = re.search(rf"pub const {name}: &str = concat!\((.*?)\);", source, re.DOTALL)
    if body is None:
        raise ValueError(f"missing synthetic TLS fixture {name}")
    pem = "".join(json.loads(value) for value in re.findall(r'"[^"]+"', body.group(1)))
    if not pem.startswith("-----BEGIN ") or not pem.endswith("-----\n"):
        raise ValueError(f"malformed synthetic TLS fixture {name}")
    return pem


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    args = parser.parse_args()
    try:
        snapshot = args.snapshot.resolve(strict=True)
        executable = args.rust_executable.resolve(strict=True)
        baseline = verify_baseline(snapshot, tuple(f"packages/ai/src/{p}" for p in SOURCE), DIST)
        digest = file_hash(executable)
        output = args.output_dir.resolve()
        output.mkdir(parents=True, exist_ok=False)
        source = TLS_FIXTURES.read_text(encoding="utf-8")
        ca, cert, key = (output / name for name in ("ca.pem", "server.pem", "key.pem"))
        for path, name in ((ca, "CERT_CA"), (cert, "CERT_SERVER_RSA"), (key, "KEY_SERVER_RSA")):
            path.write_text(pem_fixture(source, name), encoding="ascii", newline="\n")
        script = REPO_ROOT / DIFFERENTIAL_PATH / "tools/catalog/observe_copilot_catalog.mjs"
        command = ["node", str(script), str(snapshot), str(executable), str(cert), str(key)]
        process = subprocess.run(command, cwd=REPO_ROOT, capture_output=True, timeout=90,
                                 env={**runtime_environment(), "NODE_EXTRA_CA_CERTS": str(ca)})
        raw = output / "trace.json"
        raw.write_bytes(process.stdout)
        (output / "driver.stderr").write_bytes(process.stderr)
        require(process.returncode, 0, "Node and Rust probes, see driver.stderr")
        require(file_hash(executable), digest, "Rust artifact unchanged")
        results = compare(json.loads(process.stdout))
        report = {
            "schema": 1, "host": platform.system(), "baseline": baseline,
            "rust_executable": str(executable), "rust_sha256": digest, "command": command,
            "trace_sha256": file_hash(raw), "cases": results,
        }
        path = output / "report.json"
        path.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        matched = sum(case["status"] == "matched" for case in results.values())
        print(f"{matched}/{len(results)} Copilot account scenarios matched. {path}")
        return int(matched != len(results))
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(str(error), file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
