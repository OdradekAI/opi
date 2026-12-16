"""Replay GitHub Copilot header cases on the published Pi and Rust public SDKs."""

from __future__ import annotations

import argparse
from collections import defaultdict
from copy import deepcopy
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from providers.replay_builtin_routes import chat_reply
from lifecycle.replay_telemetry import require, verify_baseline
from streaming.replay_transcript import ThreadContext, record


FIXTURE = FIXTURE_DIR / "copilot-headers.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/auth/observe_copilot_headers.mjs"
TEST = "paired_copilot_headers::observe_pi_1_6_1_copilot_headers"
SOURCES = (
    "packages/ai/src/api/github-copilot-headers.ts",
    "packages/ai/src/api/openai-completions.ts",
    "packages/ai/src/api/openai-responses.ts",
    "packages/ai/src/api/anthropic-messages.ts",
    "packages/ai/src/providers/github-copilot.ts",
    "packages/ai/src/auth/oauth/github-copilot.ts",
    "packages/ai/src/utils/transcript.ts",
    "packages/ai/src/utils/identity.ts",
    "packages/ai/src/models.ts",
    "packages/ai/src/index.ts",
    "packages/ai/test/github-copilot-anthropic.test.ts",
    "packages/ai/test/github-copilot-oauth.test.ts",
    "packages/ai/test/github-copilot-request-size-overflow.test.ts",
    "packages/ai/test/transform-messages-copilot-openai-to-anthropic.test.ts",
)
DIST = tuple(("ai", name) for name in (
    "api/github-copilot-headers.js", "api/github-copilot-headers.d.ts",
    "api/openai-completions.js", "api/openai-responses.js", "api/anthropic-messages.js",
    "providers/github-copilot.js", "auth/oauth/github-copilot.js", "index.js",
))
TOKEN = "synthetic-copilot-env"
ACCESS = "tid=synthetic-headers;proxy-ep=proxy.copilot-fixture.invalid;"
PRIVATE = "SYNTHETIC_PRIVATE_AUTH_REJECTION"
EXPORTS = ["buildCopilotDynamicHeaders", "hasCopilotVisionInput", "inferCopilotInitiator"]
PROVIDER = "github-copilot"
CATALOG_BASE = "https://api.individual.githubcopilot.com"
CATALOG_HEADERS = {
    "user-agent": "GitHubCopilotChat/0.35.0", "editor-version": "vscode/1.107.0",
    "editor-plugin-version": "copilot-chat/0.35.0", "copilot-integration-id": "vscode-chat",
}
DYNAMIC = ("x-initiator", "openai-intent", "copilot-vision-request")
LOCAL_REJECTIONS = {
    "orphan-vision": "Config", "nonvision": "Capability", "manage-initiator": "Request",
    "manage-intent": "Request", "manage-vision": "Request", "manage-identity": "Request",
    "manage-transform": "Request", "manage-assembled": "Request", "model-intent": "Request",
}
PATH = {"openai-completions": "/chat/completions", "openai-responses": "/responses",
        "anthropic-messages": "/v1/messages?beta=true"}
EVENTS = [["event", key] for key in ("start", "text_start", "text_delta", "text_end", "done")]


def expand(fixture):
    cases = []
    for api, model in fixture["models"].items():
        for spec in fixture["calls"]:
            if api in spec.get("apis", fixture["models"]):
                cases.append({**spec, "case": spec["id"], "id": f"{api}-{spec['id']}", "api": api, "model": model})
    require(len({case["id"] for case in cases}), len(cases), "unique wire cases")
    return cases


class Peer(ThreadingHTTPServer):
    def __init__(self, cases):
        super().__init__(("127.0.0.1", 0), Handler)
        self.cases = {case["id"]: case for case in cases}
        self.requests = []


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        case_id = self.path.split("/")[1]
        payload = json.loads(self.rfile.read(int(self.headers["content-length"])))
        headers = {key.lower(): self.headers.get_all(key) for key in self.headers.keys()}
        self.server.requests.append({"id": case_id, "method": "POST", "path": self.path,
                                     "body": payload, "headers": headers})
        case = self.server.cases.get(case_id)
        if case is None:
            self.send_error(404)
            return
        status = case.get("status", 200)
        if status == 200:
            media_type, body = chat_reply(case["api"], case["model"])
        else:
            media_type = "application/json"
            error = {"type": "authentication_error", "message": PRIVATE, "code": "invalid_token"}
            body = json.dumps({"type": "error", "error": error}).encode()
        self.send_response(status)
        self.send_header("Content-Type", media_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("X-Fixture-Response", case_id)
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            if not case.get("cancel"):
                raise

    def do_GET(self):
        self.server.requests.append({"id": self.path.split("/")[1], "method": "GET", "path": self.path})
        self.send_error(405)


def observe(cases, command, output, name):
    with Peer(cases) as peer, ThreadContext(peer):
        origin = f"http://127.0.0.1:{peer.server_port}"
        env = dict(runtime_environment(), OPI_COPILOT_FIXTURE=str(FIXTURE),
                   OPI_COPILOT_CASES=str(output / "cases.json"), OPI_COPILOT_PEER=origin)
        child = subprocess.run([*command, origin] if name == "pi" else command, cwd=REPO_ROOT,
                               env=env, capture_output=True, timeout=140)
    (output / f"{name}.stdout").write_bytes(child.stdout)
    (output / f"{name}.stderr").write_bytes(child.stderr)
    record(output / f"{name}-http.json", peer.requests)
    require(child.returncode, 0, f"{name} exit (see {output})")
    raw = child.stdout.decode("utf-8")
    if name == "rust":
        require(len(re.findall(r"^test result: ok\. 1 passed;", raw, re.M)), 1, "executed exact Rust test")
        raw, = re.findall(r"COPILOT_HEADERS (\{[^\r\n]+\})", raw)
    result = json.loads(raw)
    record(output / f"{name}-sdk.json", result)
    return result, peer.requests


def canonical_body(api, payload):
    """Normalize only published representations already accepted by these wire contracts."""
    body = deepcopy(payload)
    if api == "openai-responses":
        for item in body.get("input", []):
            if item.get("role") == "user" and isinstance(item["content"], str):
                item["content"] = [{"type": "input_text", "text": item["content"]}]
            if (item.get("role") == "assistant" and item.get("type") == "message"
                    and re.fullmatch(r"msg_pi_\d+(?:_\d+)?", item.get("id", ""))):
                del item["id"]
    if api == "anthropic-messages":
        for item in body.get("messages", []):
            if item.get("role") == "user" and isinstance(item["content"], str):
                item["content"] = [{"type": "text", "text": item["content"]}]
        for tool in body.get("tools", []):
            schema = tool.get("input_schema", {})
            if schema.get("required") == []:
                del schema["required"]
    return body


def trace_shape(case, runtime, dispatched):
    phases = []
    transform = case.get("transform")
    if transform:
        phases.append(["assembled" if transform == "assembled" and runtime == "rust" else "transform"])
    if dispatched:
        phases.extend((["payload"], ["response", case.get("status", 200)]))
    failed = case.get("status", 200) != 200 or not dispatched or case.get("cancel")
    if not failed:
        return phases + EVENTS
    if case.get("cancel") == "response" and runtime == "pi":
        phases.append(["event", "start"])
    return phases + [["event", "error"]]


def has_vision(messages):
    return any(msg["role"] in {"user", "toolResult"} and isinstance(msg["content"], list)
               and any(item["type"] == "image" for item in msg["content"]) for msg in messages)


def expected_headers(fixture, case, runtime):
    messages = [fixture["messages"][name] for name in fixture["histories"][case["history"]]]
    roles = [msg["role"] for msg in messages]
    if case.get("native") is False:
        roles = [role for role in roles if role != "system"] or roles
    headers = (dict.fromkeys(name for name in CATALOG_HEADERS if name != "user-agent")
               if case.get("dropStatic") else CATALOG_HEADERS.copy())
    if case["case"] == "custom-identity":
        headers["user-agent"] = "fixture-call/2"
    headers.update({
        "authorization": "Bearer " + (ACCESS if case.get("auth") == "oauth" else TOKEN),
        "x-initiator": "user" if not roles or roles[-1] == "user" else "agent",
        "openai-intent": "conversation-edits", "copilot-vision-request": "true" if has_vision(messages) else None,
    })
    if case["case"] == "identity":
        headers.update({"x-flavor": "call", "x-remove": None, "x-transform": "callback"})
    if runtime == "pi":
        headers.update({key.lower(): value for key, value in case.get("modelHeaders", {}).items()})
        headers.update({key.lower(): value for key, value in case.get("headers", {}).items()})
        if case.get("transform") == "managed":
            headers["openai-intent"] = "transform-intent"
        if case.get("transform") == "assembled":
            headers.update({"openai-intent": None, "copilot-vision-request": "true"})
    messages_wire = case["api"] == "anthropic-messages"
    session = "fixture-session" if case["api"] == "openai-responses" and case.get("session") == "short" else None
    headers.update({
        "session-id": session, "x-client-request-id": session, "x-session-affinity": None, "session_id": None,
        "anthropic-version": "2023-06-01" if messages_wire else None,
        "anthropic-dangerous-direct-browser-access": "true" if messages_wire else None,
        "anthropic-beta": None, "x-app": None, "x-api-key": None, "api-key": None,
        "content-type": "application/json", "x-stainless-lang": "js" if runtime == "pi" else None,
        "accept": "application/json" if messages_wire or runtime == "pi" else "*/*",
    })
    return {name: [value] if value is not None else None for name, value in headers.items()}


def compare(fixture, cases, pi, rust):
    errors = []
    checks = 0

    def check(actual, expected, label):
        nonlocal checks
        checks += 1
        if type(actual) is not type(expected) or actual != expected:
            errors.append({"check": label, "expected": expected, "actual": actual})

    check(pi[0]["exports"], EXPORTS, "published subpath exports")
    check(pi[0]["rootExports"], [], "published root exports")
    for key, names in fixture["histories"].items():
        messages = [fixture["messages"][name] for name in names]
        roles = [message["role"] for message in messages]
        initiator = "user" if not roles or roles[-1] == "user" else "agent"
        with_vision = [["X-Initiator", initiator], ["Openai-Intent", "conversation-edits"]]
        expected = {
            "initiator": initiator, "vision": has_vision(messages),
            "withoutVision": with_vision, "withVision": [*with_vision, ["Copilot-Vision-Request", "true"]],
        }
        for runtime, sdk in (("pi", pi[0]), ("rust", rust[0])):
            check(sdk.get("pure", {}).get(key), expected, f"{runtime} pure {key}")

    records = {}
    for runtime, (sdk, requests) in (("pi", pi), ("rust", rust)):
        check([row["id"] for row in sdk["rows"]], [case["id"] for case in cases], f"{runtime} cases in fixture order")
        rows = {row["id"]: row for row in sdk["rows"]}
        by_case = defaultdict(list)
        for request in requests:
            by_case[request["id"]].append(request)
        check(sorted(set(by_case) - set(rows)), [], f"{runtime} unrecognized HTTP requests")
        for case in cases:
            label = f"{runtime} {case['id']}"
            row = rows[case["id"]]
            blocked = runtime == "rust" and case["case"] in LOCAL_REJECTIONS
            dispatched = not (blocked or case.get("auth") == "missing" or case.get("cancel") == "before")
            stop = "aborted" if case.get("cancel") else "error" if not dispatched or case.get("status") else "stop"
            trace = [[name] if name in {"payload", "transform", "assembled"} else [name, value]
                     for name, value in row["trace"]]
            check(trace, trace_shape(case, runtime, dispatched), f"{label} callback/event order")
            check(row["stop"], stop, f"{label} terminal reason")
            check(row["usage"], [12, 3] if stop == "stop" else [0, 0], f"{label} usage")
            check(row["text"], "fixture answer" if stop == "stop" else "", f"{label} terminal text")
            check([row["provider"], row["model"]], [PROVIDER, case["model"]], f"{label} model identity")
            check(row["saved"], case.get("auth") == "oauth", f"{label} OAuth store retained")
            check(row["catalogBase"], CATALOG_BASE, f"{label} catalog base")
            check({key.lower(): value for key, value in row["catalogHeaders"]}, CATALOG_HEADERS, f"{label} catalog identity")
            check(PRIVATE in (row["error"] or ""), bool(runtime == "pi" and case.get("status")), f"{label} rejected body disclosure")
            if runtime == "rust":
                failure = LOCAL_REJECTIONS.get(case["case"])
                if case.get("status"):
                    failure = "CredentialRevoked" if case.get("auth") == "oauth" else "AuthFailed"
                if case.get("auth") == "missing":
                    failure = "Auth"
                if case.get("cancel"):
                    failure = "Cancelled"
                check(row["failure"], failure, f"{label} typed failure")
            if case["case"] == "identity":
                inputs = [dict(value) for name, value in row["trace"] if name == "transform"]
                pairs = {key.lower(): value for key, value in (inputs[0] if inputs else {}).items()}
                check({name: pairs.get(name) for name in CATALOG_HEADERS},
                      CATALOG_HEADERS if runtime == "pi" else dict.fromkeys(CATALOG_HEADERS), f"{label} transform identity scope")
                check(sorted(set(pairs) & set(DYNAMIC)), [], f"{label} transform before generated headers")
                check([pairs.get("x-flavor"), pairs.get("x-remove", "absent")], ["call", None], f"{label} ordinary option precedence and removal")

            hits = by_case[case["id"]]
            check(len(hits), int(dispatched), f"{label} request count")
            if not dispatched or len(hits) != 1:
                continue
            request = hits[0]
            base = "/" + case["id"] + ("/account" if case.get("auth") == "oauth" else "")
            check([request["method"], request["path"]], ["POST", base + PATH[case["api"]]], f"{label} wire path")
            h = request["headers"]
            expected = expected_headers(fixture, case, runtime)
            for name, value in expected.items():
                check(h.get(name), value, f"{label} header {name}")
            if case["case"] == "default-identity":
                pattern = (r"pi/1\.6\.1 \([^;]+; node/v[0-9.]+; [^)]+\)" if runtime == "pi"
                           else r"opi-ai/[\w.+-]+ \([^;]+; [^)]+\)")
                check(bool(re.fullmatch(pattern, (h.get("user-agent") or [""])[0])), True, f"{label} native SDK identity")
            if runtime == "pi":
                destinations = row["destinations"]
                check(len(destinations), 1, f"{label} destination count")
                valid = (destinations == ["https://api.copilot-fixture.invalid"] if case.get("auth") == "oauth"
                         else bool(destinations and re.fullmatch(r"http://127\.0\.0\.1:\d+", destinations[0])))
                check(valid, True, f"{label} original destination before loopback mapping")
            body = request["body"]
            check([body["model"], body["stream"]], [case["model"], True], f"{label} posted model and stream")
            budget = {"openai-completions": "max_completion_tokens", "openai-responses": "max_output_tokens", "anthropic-messages": "max_tokens"}
            check(body.get(budget[case["api"]]), 96, f"{label} output budget")
            check([value for name, value in row["trace"] if name == "payload"], [body], f"{label} payload matches wire")
            if case["case"] in {"error-history", "abort-history"}:
                check("Discard the" in json.dumps(body), False, f"{label} failed assistant excluded from replay")
            if case["case"] == "nonvision":
                check("data:image" in json.dumps(body), False, f"{label} Pi non-vision input uses text")
            if (case["api"] == "openai-responses" and expected["copilot-vision-request"] == ["true"]
                    and case["case"] not in {"manage-assembled", "nonvision", "orphan-vision"}):
                check('"detail": "auto"' in json.dumps(body), True, f"{label} explicit image detail")
            records[runtime, case["id"]] = body

    for case in cases:
        key, api = case["id"], case["api"]
        if ("pi", key) not in records or ("rust", key) not in records:
            continue
        left = canonical_body(api, records["pi", key])
        right = canonical_body(api, records["rust", key])
        if case["case"] == "tool-vision-error":
            result = next(item for item in left["input"] if item.get("type") == "function_call_output")
            result["output"][0]["text"] = "[tool_error] " + result["output"][0]["text"]
        check(right, left, f"{key} full body after recorded representations")

    return {"helper_cases": len(fixture["histories"]), "wire_cases": len(cases), "pi_posts": len(pi[1]),
            "rust_posts": len(rust[1]), "assertions": checks, "failures": errors}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", required=True, type=Path)
    parser.add_argument("--rust-executable", type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args(argv)
    try:
        snapshot, output = args.snapshot.resolve(), args.output.resolve()
        baseline = verify_baseline(snapshot, SOURCES, DIST)
        if args.rust_executable:
            executable = args.rust_executable.resolve(strict=True)
            baseline["rust_executable_sha256"] = file_hash(executable)
        fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
        cases = expand(fixture)
        output.mkdir(parents=True, exist_ok=False)
        record(output / "baseline.json", {**baseline, "fixture_sha256": file_hash(FIXTURE)})
        record(output / "cases.json", cases)
        pi = observe(cases, ["node", "--experimental-import-meta-resolve", str(OBSERVER),
                             str(snapshot), str(FIXTURE), str(output / "cases.json")], output, "pi")
        print(f"Pi: {len(pi[0]['pure'])} helper cases, {len(pi[0]['rows'])} SDK cases, {len(pi[1])} POSTs")
        if args.rust_executable:
            rust = observe(cases, [str(executable), TEST, "--exact", "--ignored", "--nocapture"], output, "rust")
            summary = compare(fixture, cases, pi, rust)
            record(output / "comparison.json", summary)
            print(f"Rust: {len(rust[0]['rows'])} SDK cases, {len(rust[1])} POSTs")
            failures = len(summary["failures"])
            print(f"{summary['assertions']} checks, {failures} differences outside the recorded contract")
            return int(failures != 0)
        return 0
    except (OSError, subprocess.SubprocessError, ValueError) as error:
        parser.exit(2, f"{error}\n")


if __name__ == "__main__":
    raise SystemExit(main())
