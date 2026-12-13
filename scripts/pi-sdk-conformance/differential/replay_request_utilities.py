"""Pair Pi's published request utilities and Rust's public SDK over loopback."""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict
from copy import deepcopy
import csv
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import platform
import re
import subprocess
import time

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from replay_builtin_routes import chat_reply
from replay_telemetry import require, verify_baseline
from replay_transcript import ThreadContext, record


TEST = "paired_request_utilities::observe_pi_1_6_1_request_utilities"
FIXTURE = FIXTURE_DIR / "request-utilities.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/observe_request_utilities.mjs"
ENTRIES = ("api/simple-options", "utils/headers", "utils/hash", "utils/string-enum", "utils/uuid")
APIS = {"chat": "openai-completions", "responses": "openai-responses", "anthropic": "anthropic-messages"}
ADAPTERS = ("api/openai-completions", "api/openai-responses", "api/anthropic-messages")
MODULES = ("index", "types", "models", *ENTRIES, *ADAPTERS,
           *(f"{name}.lazy" for name in ADAPTERS), "utils/provider-retry")
SOURCE_TESTS = ("reasoning-options", "sampling-options", "clamp-max-tokens", "fetch-option", "identity", "uuid",
                "provider-retry", "openai-completions-retry")
SOURCES = (tuple(f"packages/ai/src/{name}.ts" for name in MODULES)
           + tuple(f"packages/ai/test/{name}.test.ts" for name in SOURCE_TESTS))
DIST = tuple(("ai", f"{name}.{ext}") for name in ("index", *ENTRIES, *ADAPTERS) for ext in ("js", "d.ts"))
RESPONSE_HEADERS = {"x-fixture-latin": "café ÿ", "x-fixture-repeat": "first, second", "set-cookie": "id=b"}
RAW_RESPONSE_HEADERS = {"x-fixture-latin": ["café ÿ"], "x-fixture-repeat": ["first", "second"],
                        "set-cookie": ["id=a; Expires=Wed, 21 Oct 2015 07:28:00 GMT", "id=b"]}
SECOND_SEND = {"chat-retry-once", "chat-retry-delay-unlimited"}
RETAINED_REJECTION = {"chat-unknown-window-zero": ("Config", []), "chat-protected-header": ("Request", ["auth"])}
SUCCESS = ["start", "text_start", "text_delta", "text_end", "done"]


def wire_path(test):
    suffix = {"chat": "/v1/chat/completions", "responses": "/v1/responses", "anthropic": "/v1/messages?beta=true"}[test["route"]]
    return f"/{test['id']}{suffix}"


def parallel_tool_reply(model):
    calls = [
        {"index": index, "id": f"call_{suffix}", "type": "function",
         "function": {"name": name, "arguments": json.dumps({"n": index + 1}, separators=(",", ":"))}}
        for index, (suffix, name) in enumerate((("a", "alpha"), ("b", "beta")))
    ]
    payloads = [
        {"delta": {"role": "assistant", "tool_calls": [call]}, "finish_reason": None}
        for call in calls
    ] + [{"delta": {}, "finish_reason": "tool_calls"}]
    frames = [{"id": "fixture-parallel", "object": "chat.completion.chunk", "created": 1,
               "model": model, "choices": [{"index": 0, **payload}]} for payload in payloads]
    return "".join(f"data: {json.dumps(frame)}\n\n" for frame in frames).encode() + b"data: [DONE]\n\n"


class Peer(ThreadingHTTPServer):
    def __init__(self, cases):
        super().__init__(("127.0.0.1", 0), Handler)
        self.cases = {wire_path(case): case for case in cases}
        self.posts = []
        self.attempts = Counter()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        case = self.server.cases.get(self.path)
        self.server.attempts[self.path] += 1
        attempt = self.server.attempts[self.path]
        self.server.posts.append({
            "id": self.path.split("/")[1], "method": self.command, "path": self.path, "attempt": attempt,
            "headers": {name.lower(): self.headers.get_all(name) for name in self.headers}, "body": body,
        })
        if case is None:
            self.send_error(404)
            return
        route, reply = case["route"], case.get("reply")
        if reply == "delay":
            time.sleep(0.5)
        model = {"chat": "gpt-4o-mini", "responses": "gpt-4o-mini", "anthropic": "claude-sonnet-4-5"}[route]
        status, media, reply_body = 200, *chat_reply(APIS[route], model)
        if case.get("parallel") and attempt == 1:
            reply_body = parallel_tool_reply(model)
        hint = None
        if reply == "bad-request" or (reply in {"retry", "long-retry"} and attempt == 1):
            status = 400 if reply == "bad-request" else 429
            hint = None if status == 400 else ("40" if reply == "long-retry" else "1")
            media = "application/json"
            reply_body = b'{"error":{"message":"synthetic rejection","type":"fixture_error"}}'
        try:
            self.send_response(status)
            self.send_header("Content-Type", media)
            self.send_header("Content-Length", str(len(reply_body)))
            for name, values in RAW_RESPONSE_HEADERS.items():
                for value in values:
                    self.send_header(name, value)
            if hint:
                self.send_header("Retry-After-Ms", hint)
            self.end_headers()
            self.wfile.write(reply_body)
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            if reply != "delay" and case.get("fail") not in {"response", "raw"}:
                raise


def observe(fixture, command, output, runtime):
    with Peer(fixture["requests"]) as peer, ThreadContext(peer):
        origin = f"http://127.0.0.1:{peer.server_port}"
        env = dict(runtime_environment(), OPI_REQUEST_UTILITIES_FIXTURE=str(FIXTURE), OPI_REQUEST_UTILITIES_PEER=origin)
        arguments = [*command, origin] if runtime == "pi" else command
        result = subprocess.run(arguments, cwd=REPO_ROOT, env=env, capture_output=True, timeout=90)
    (output / f"{runtime}.stdout").write_bytes(result.stdout)
    (output / f"{runtime}.stderr").write_bytes(result.stderr)
    record(output / f"{runtime}-http.json", peer.posts)
    require(result.returncode, 0, f"{runtime} exit (see {output})")
    stdout = result.stdout.decode("utf-8")
    if runtime == "rust":
        require(len(re.findall(r"^test result: ok\. 1 passed;", stdout, re.M)), 1, "executed Rust driver")
        stdout, = re.findall(r"REQUEST_UTILITIES (\{[^\r\n]+\})", stdout)
    observation = json.loads(stdout)
    record(output / f"{runtime}-public.json", observation)
    return observation, peer.posts


def normalize_ids(observations):
    results = []
    sequences = []
    for entry in observations:
        identifier = entry.get("value")
        if identifier is None:
            results.append({"error": entry["error"], "detail": entry["detail"]})
            continue
        require(bool(re.fullmatch(r"[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}", identifier)), True, "UUID spelling")
        data = bytes.fromhex(identifier.replace("-", ""))
        require((data[6] >> 4, data[8] >> 6), (7, 2), "UUID version/variant")
        sequence = ((data[6] & 15) << 37 | data[7] << 29 | (data[8] & 63) << 23
                    | data[9] << 15 | data[10] << 7 | data[11] >> 1)
        sequences.append(sequence)
        results.append({"ms": int.from_bytes(data[:6], "big")})
    require([b - a for a, b in zip(sequences, sequences[1:])], [1] * (len(sequences) - 1), "UUID sequence increments")
    return results


def published_exports():
    evidence = REPO_ROOT / "docs/iterations/opi-agent-pi-1-6-1/evidence/pi-1.6.1-entry-map-verified.tsv"
    with evidence.open(encoding="utf-8", newline="") as source:
        return {row["export"][2:]: sorted(row["observed_npm_runtime_symbols"].split(", "))
                for row in csv.DictReader(source, delimiter="\t")
                if row["package"] == "@earendil-works/pi-ai" and row["export"][2:] in ENTRIES}


def comparable_body(test, body, runtime, check):
    body = deepcopy(body)
    name, route = test["id"], test["route"]
    if route == "responses":
        content = body["input"][0]["content"]
        expected = [{"type": "input_text", "text": "hello"}] if runtime == "Pi" else "hello"
        check(name, f"{runtime} Responses text representation", content, expected)
        body["input"][0]["content"] = "hello"
    if route == "anthropic":
        content = body["messages"][0]["content"]
        if name == "anthropic-default":
            check(name, f"{runtime} default cache", content,
                  [{"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}])
        else:
            if isinstance(content, list):
                check(name, f"{runtime} Anthropic text block without cache", content, [{"type": "text", "text": "hello"}])
            else:
                check(name, f"{runtime} Anthropic text without cache", content, "hello")
            body["messages"][0]["content"] = "hello"
    if name == "chat-native-extended-budget-override":
        check(name, f"{runtime} native extended budget", body.get("thinking_token_budget"), 1234 if runtime == "Pi" else 1777)
        body["thinking_token_budget"] = 1234
    return body


def expected_boundary(test, runtime):
    name, failure, reply = test["id"], test.get("fail"), test.get("reply")
    if runtime == "Rust" and name in RETAINED_REJECTION:
        return 0, [], ["error"], "error"
    if failure in {"auth", "abort", "headers", "invalid-header", "payload"}:
        return 0, [], ["error"], "aborted" if failure == "abort" else "error"
    if reply == "delay":
        return 1, [], ["error"], "error"
    if reply == "bad-request":
        return 1, [400], ["error"], "error"
    if name in SECOND_SEND:
        return 2, [429, 200], SUCCESS, "stop"
    if reply in {"retry", "long-retry"}:
        return 1, [429], ["error"], "error"
    if failure == "response":
        return 1, [200], ["error"], "error"
    if failure == "raw":
        return 1, [200], ["start", "error"], "error"
    return 1, [200], SUCCESS, "stop"


def causal_order(runtime, test, row, check):
    name, timeline = test["id"], row["timeline"]

    def before(prior, after):
        check(name, f"{runtime} {prior} before {after}",
              prior in timeline and after in timeline and timeline.index(prior) < timeline.index(after), True)

    if "payload:enter" in timeline:
        before("auth", "payload:enter")
    if "headers:exit" in timeline:
        before("headers:exit", "payload:enter")
    if runtime == "Pi" and test.get("customFetch"):
        before("payload:exit", "fetch:POST")
        before("fetch:POST", "response:200:enter")
    if "response:200:enter" in timeline:
        before("payload:exit", "response:200:enter")
    if "event:start" in timeline:
        before("response:200:exit", "event:start")
    if "event:text_delta" in timeline:
        raw_delta = {"chat": "chat:text", "anthropic": "content_block_delta", "responses": "response.output_text.delta"}[test["route"]]
        before(f"raw:{raw_delta}:exit", "event:text_delta")
    if "response:429:exit" in timeline and "response:200:enter" in timeline:
        before("response:429:exit", "response:200:enter")
    if row["stop"] in {"error", "aborted"}:
        check(name, f"{runtime} error is the final observation", timeline[-1], "event:error")


def compare(fixture, pi, rust, pi_posts, rust_posts):
    checks, changes = Counter(), []

    def check(case, field, actual, expected):
        checks[case] += 1
        if type(actual) is not type(expected) or actual != expected:
            changes.append({"id": case, "check": field, "actual": actual, "expected": expected})

    pi_util, rust_util = pi["utility"], rust["utility"]
    for key in ("hashes", "entries", "merges", "enums", "sampling", "constants", "clamps", "budgets"):
        check("utility", key, rust_util[key], pi_util[key])
    check("utility", "Pi base output defaults", pi_util["baseOptions"]["defaults"], {"maxTokens": 16000})
    check("utility", "Rust input defaults", rust_util["baseDefaults"],
          {"maxTokens": None, "temperature": None, "timeout": None, "toolChoice": None, "stopSequences": []})
    check("utility", "Pi base passthrough options", pi_util["baseOptions"]["full"],
          {"temperature": 0, "samplingParams": {"top_k": 0, "top_p": None}, "maxTokens": 7,
           "apiKey": "synthetic-explicit", "transport": "sse", "cacheRetention": "none", "sessionId": "fixture-session",
           "disableContinuation": True, "timeoutMs": 0, "websocketConnectTimeoutMs": 4321, "maxRetries": 0, "maxRetryDelayMs": 0})
    check("utility", "Pi base references", pi_util["baseOptions"]["references"], dict.fromkeys(
        ("signal", "telemetry", "fetch", "headers", "identity", "onPayload", "onResponse", "onProviderStreamEvent", "metadata", "env"), True))
    check("utility", "Pi base fields handled elsewhere", pi_util["baseOptions"]["missing"],
          ["reasoning", "thinkingBudgets", "toolChoice", "transformHeaders"])
    check("utility", "Pi empty explicit key falls through", pi_util["baseOptions"]["keyFallback"], "synthetic-base")
    check("utility", "empty reasoning and off budget", [pi_util["undefinedReasoning"], rust_util["offBudget"]], [None, None])
    pi_ids = normalize_ids(pi_util["ids"])
    rust_ids = normalize_ids(rust_util["ids"])
    for row in pi_ids:
        if row.get("error") == "RangeError":
            row["error"] = "InvalidTimestamp"
    check("utility", "UUID time, error and sequence", rust_ids, pi_ids)
    check("utility", "UUID timestamp ordering", [row["ms"] for row in rust_ids if "ms" in row],
          [1700000000000, 1700000000000, 281474976710655, 1700000000000, 0, 1700000000001])
    check("utility", "JS numeric domain", pi_util["uuidNumberFailures"], ["RangeError"] * 4)
    check("exports", "root re-exports", pi["rootReexports"], {"StringEnum": True, "uuidv7": True})
    check("exports", "published named exports", pi["exports"], published_exports())

    request_names = [case["id"] for case in fixture["requests"]]
    for runtime, observation in (("Pi", pi), ("Rust", rust)):
        check("driver", f"{runtime} case order", [row["id"] for row in observation["rows"]], request_names)
    pi_by_case, rust_by_case = ({row["id"]: row for row in item["rows"]} for item in (pi, rust))
    posts = ({name: [post for post in received if post["id"] == name] for name in request_names}
             for received in (pi_posts, rust_posts))
    pi_wires, rust_wires = posts
    for test in fixture["requests"]:
        name = test["id"]
        a, b = pi_by_case[name], rust_by_case[name]
        p, r = pi_wires[name], rust_wires[name]
        for runtime, row, requests in (("Pi", a, p), ("Rust", b, r)):
            count, statuses, events, stop = expected_boundary(test, runtime)
            check(name, f"{runtime} POST count", len(requests), count)
            check(name, f"{runtime} observer statuses", [item["status"] for item in row["http"]], statuses)
            check(name, f"{runtime} events", row["events"], events)
            check(name, f"{runtime} stop", row["stop"], stop)
            check(name, f"{runtime} exact HTTP requests", [(x["method"], x["path"], x["attempt"]) for x in requests],
                  [("POST", wire_path(test), index + 1) for index in range(count)])
            causal_order(runtime, test, row, check)
        if name in RETAINED_REJECTION:
            category, stages = RETAINED_REJECTION[name]
            check(name, "Rust retained preflight", [b["category"], b["stages"], len(b["payload"])], [category, stages, 0])
        else:
            check(name, "callback stages", b["stages"], [step for step in a["stages"] if not step.startswith("fetch:")])
            check(name, "text", b["text"], a["text"])
            check(name, "payload callback count", len(b["payload"]), len(a["payload"]))
            for reference, actual in zip(a["payload"], b["payload"]):
                check(name, "payload before callback replacement", comparable_body(test, actual, "Rust", check),
                      comparable_body(test, reference, "Pi", check))
        for response in a["http"]:
            check(name, "Pi response headers", {key: response["headers"].get(key) for key in RESPONSE_HEADERS}, RESPONSE_HEADERS)
            wanted_hint = ("40" if test.get("reply") == "long-retry" else "1") if response["status"] == 429 else None
            check(name, "Pi advisory retry header", response["headers"].get("retry-after-ms"), wanted_hint)
        for response in b["http"]:
            headers = defaultdict(list)
            for key, value in response["headers"]:
                headers[key].append(value)
            check(name, "Rust response headers", {key: headers[key] for key in RAW_RESPONSE_HEADERS}, RAW_RESPONSE_HEADERS)
            wanted_hint = (["40"] if test.get("reply") == "long-retry" else ["1"]) if response["status"] == 429 else []
            check(name, "Rust advisory retry header", headers["retry-after-ms"], wanted_hint)
        if test.get("reply") in {"retry", "long-retry"} and "maxRetries" in test:
            check(name, "Rust prepared attempt admission", b["admissions"], [1] if name in SECOND_SEND else [])
            check(name, "Rust prepared attempt events", b["attempts"], [["error"], SUCCESS] if name in SECOND_SEND else [["error"]])
        if name == "anthropic-budget-model-cap":
            check(name, "Rust advanced preflight reason", "below the resolved model's default output limit" in b["advancedPreflight"], True)
        for reference, actual in zip(p, r):
            check(name, "wire payload", comparable_body(test, actual["body"], "Rust", check),
                  comparable_body(test, reference["body"], "Pi", check))
            check(name, "wire headers", selected_headers(actual), selected_headers(reference))
        for runtime, requests in (("Pi", p), ("Rust", r)):
            for post in requests:
                check(name, f"{runtime} callback replacement reached transport", post["body"].get("fixture_marker"),
                      "replaced" if test.get("payloadReplace") else None)
            if len(requests) == 2:
                check(name, f"{runtime} retry reuses frozen body", requests[0]["body"], requests[1]["body"])
    check("driver", "total POSTs assigned to known cases", [len(pi_posts), len(rust_posts)],
          [sum(len(value) for value in pi_wires.values()), sum(len(value) for value in rust_wires.values())])
    return {"cases": len(fixture["requests"]), "piPosts": len(pi_posts), "rustPosts": len(rust_posts),
            "checks": checks.total(), "checksByCase": checks, "members": pi["exports"], "differences": changes}


def selected_headers(post):
    fixed = {"authorization", "x-api-key", "content-type", "anthropic-version", "anthropic-beta"}
    return {key: value for key, value in post["headers"].items() if key.startswith("x-fixture-") or key in fixed}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", required=True, type=Path)
    parser.add_argument("--rust-executable", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args(argv)
    try:
        fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
        snapshot, binary, output = args.snapshot.resolve(), args.rust_executable.resolve(), args.output.resolve()
        baseline = verify_baseline(snapshot, SOURCES, DIST)
        output.mkdir(parents=True, exist_ok=False)
        record(output / "baseline.json", {**baseline, "fixture_sha256": file_hash(FIXTURE),
                                            "rust_executable": str(binary), "rust_executable_sha256": file_hash(binary),
                                            "platform": platform.platform()})
        pi, pi_posts = observe(fixture, ["node", "--experimental-import-meta-resolve", str(OBSERVER), str(snapshot), str(FIXTURE)], output, "pi")
        rust, rust_posts = observe(fixture, [str(binary), TEST, "--ignored", "--exact", "--nocapture"], output, "rust")
        report = compare(fixture, pi, rust, pi_posts, rust_posts)
        record(output / "report.json", report)
        print(json.dumps({key: value for key, value in report.items() if key != "differences"}, ensure_ascii=True))
        require(len(report["differences"]), 0, f"comparison differences (see {output / 'report.json'})")
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(2, f"request-utilities comparison: {error}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
