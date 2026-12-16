"""Compare Pi 1.6.1 and the public Rust Pi Messages adapter on one loopback peer."""

from __future__ import annotations

import argparse
from collections import defaultdict
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import subprocess
import sys
from threading import Event

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from streaming.replay_overflow import Checks
from lifecycle.replay_telemetry import require, verify_baseline
from streaming.replay_transcript import ThreadContext, record

FIXTURE = FIXTURE_DIR / "pi-messages.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/providers/observe_pi_messages.mjs"
TEST = "paired_pi_messages::observe_pi_1_6_1_pi_messages"
ENTRIES = (
    "api/pi-messages", "api/pi-messages.lazy", "providers/radius", "providers/radius-config",
    "providers/radius.models", "index", "models", "types", "utils/sse", "utils/transcript",
    "utils/headers", "utils/identity", "utils/streaming-json",
)
SOURCES = tuple(f"packages/ai/src/{entry}.ts" for entry in ENTRIES) + (
    "packages/ai/test/pi-messages.test.ts", "packages/ai/test/radius-provider.test.ts",
)
DIST = tuple(("ai", f"{entry}.{ext}") for entry in ENTRIES
             for ext in (("d.ts",) if entry == "types" else ("js", "d.ts")))
ENV_KEY = "fixture-radius-env"
CALL_KEY = "fixture-radius-request"
HTTP_BODY = {"error": {"message": "fixture gateway failure", "code": "gateway_failure"}}
HTTP_ERRORS = {
    401: ("401 Unauthorized: fixture gateway failure (gateway_failure)", "Auth"),
    403: ('403 Forbidden: {"error":{"code":"denied"}} (denied)', "Auth"),
    429: ("429 Too Many Requests: fixture gateway failure (gateway_failure)", "RateLimit"),
    503: ("503 Service Unavailable: synthetic failure", "Provider"),
}


def compact(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False)


def frame(event, newline="\n"):
    return f"data: {compact(event)}{newline}{newline}"


def block(kind, index, **fields):
    return {"type": kind, "contentIndex": index, **fields}


TEXT = [
    {"type": "start"}, block("text_start", 0), block("text_delta", 0, delta="你好"),
    block("text_end", 0, content="你好，完成", contentSignature="sig-text"),
]
TEXT_CONTENT = [{"type": "text", "text": "你好，完成", "textSignature": "sig-text"}]
TOOL_CALL = {"type": "toolCall", "id": "call-final", "name": "lookup", "arguments": {"key": "authoritative"},
             "namespace": "fixture", "thoughtSignature": "sig-tool"}
TOOL_EVENTS = [
    block("thinking_start", 1), block("thinking_delta", 1, delta="plan"),
    block("thinking_end", 1, content="plan", contentSignature="sig-thinking"),
    block("thinking_start", 2),
    block("thinking_end", 2, content="", contentSignature="opaque", redacted=True),
    block("toolcall_start", 3, id="call-provisional", toolName="lookup"),
    block("toolcall_delta", 3, delta='{"key":"preview"}'),
    block("toolcall_end", 3, toolCall=TOOL_CALL),
]


def terminal(fixture, reason="stop"):
    return {
        "type": "error" if reason in {"error", "aborted"} else "done",
        "reason": reason, "usage": fixture["usage"], "responseId": "fixture-response",
        "responseModel": "upstream-physical", "providerThinkingLevel": "high", "rewrite": fixture["rewrite"],
        **({"errorMessage": f"fixture terminal {reason}"} if reason in {"error", "aborted"} else {}),
    }


def raw_events(fixture, row):
    if row.get("status", 200) != 200 or row.get("cancel") == "response" or row.get("hook") == "response":
        return []
    if row.get("cancel") == "delta" or row.get("hook") == "raw":
        return TEXT[:3]
    reply = row.get("reply")
    if reply in {"empty", "marker"}:
        return []
    if reply in {"early-eof", "malformed"}:
        return TEXT[:3]
    if reply == "sparse":
        return TEXT[:3] + [block("text_start", 2)]
    if reply == "unstarted-tool":
        return TEXT[:3] + [block("toolcall_end", 1, toolCall=TOOL_CALL)]
    if reply == "tools":
        return TEXT + TOOL_EVENTS + [terminal(fixture, "toolUse")]
    if reply == "missing-cost":
        done = terminal(fixture)
        done["usage"] = {key: value for key, value in done["usage"].items() if key != "cost"}
        return [done]
    if reply == "tail":
        return [terminal(fixture)]
    return TEXT + [terminal(fixture, reply if reply in {"length", "error", "aborted"} else "stop")]


def wire_body(fixture, row):
    reply = row.get("reply")
    if row.get("status", 200) >= 400:
        return [compact(row.get("body", HTTP_BODY))]
    if row.get("cancel") == "response" or row.get("status") == 204:
        return [""]
    # The raw observer can refuse an event while the peer has already sent a complete response.
    events = raw_events(fixture, {key: value for key, value in row.items() if key != "hook"})
    frames = [frame(event) for event in events]
    if reply == "marker":
        return ["data: [DONE]\n\n"]
    if reply == "heartbeat":
        frames.insert(1, ": keepalive\n\nid: 7\n\ndata\n\ndata:  \n\ndata: null\n\ndata: false\n\n"
                      'data: 0\n\ndata: ""\n\ndata: [DONE]\n\n')
    if reply == "malformed":
        frames.append('data: {"type":')
    if reply == "repeat":
        frames += [frame(terminal(fixture, "error")), 'data: {"type":']
    if reply == "tail":
        return [frames[0].removesuffix("\n\n")]
    if reply == "framing":
        events = [frame(event, "\r") for event in events]
        left, right = compact(terminal(fixture)).split(',"usage"', 1)
        return ["\ufeff" + "".join(events[:-1]) + "\n: keepalive\r\nevent: message\r\n"
                + f'data: {left},\r\ndata: "usage"{right}']
    if reply == "tools":
        return ["".join(frames[:-2]), "".join(frames[-2:])]
    return ["".join(frames)]


class Peer(ThreadingHTTPServer):
    def __init__(self, fixture):
        super().__init__(("127.0.0.1", 0), Handler)
        self.fixture = fixture
        self.cases = {row["id"]: row for row in fixture["cases"]}
        self.requests = []
        self.closed = {}
        self.closure = {key: Event() for key, row in self.cases.items() if row.get("cancel") in {"delta", "response"}}
        self.preview = Event()

    def handle_error(self, request, client_address):
        if not isinstance(sys.exception(), ConnectionError):
            super().handle_error(request, client_address)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def capture(self, case, body):
        self.server.requests.append({
            "id": case, "method": self.command, "path": self.path, "body": body,
            "headers": {name.lower(): self.headers.get_all(name) for name in self.headers.keys()},
        })

    def respond(self, status, body, headers=()):
        self.send_response(status)
        for name, value in headers:
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/v1/config":
            self.capture("radius-refresh", None)
            base = f"http://127.0.0.1:{self.server.server_port}/radius-refresh"
            config = {"baseUrl": base, "models": [self.server.fixture["model"]], "classifiers": []}
            self.respond(200, compact(config).encode(), [("Content-Type", "application/json")])
        elif self.path == "/preview/tools":
            self.server.preview.set()
            self.respond(200, b"ok")
        elif self.path.startswith("/cleanup/"):
            name = self.path.removeprefix("/cleanup/")
            and_closed = self.server.closure[name].wait(3) and self.server.closed[name]
            self.respond(200, compact(and_closed).encode(), [("Content-Type", "application/json")])
        else:
            self.capture("unexpected", None)
            self.send_error(404)

    def do_POST(self):
        name = self.path.split("/")[1]
        row = self.server.cases.get(name)
        self.capture(name, json.loads(self.rfile.read(int(self.headers["content-length"]))))
        if row is None:
            self.send_error(404)
            return
        hold = name in self.server.closure
        parts = [part.encode() for part in wire_body(self.server.fixture, row)]
        status = row.get("status", 200)
        headers = [("X-Pi-Messages-Fixture", name),
                   ("Content-Type", "text/event-stream" if status == 200 else "application/json")]
        if status in {429, 503}:
            headers.append(("Retry-After", "0"))
        try:
            if not hold and row.get("reply") != "tools":
                self.respond(status, b"".join(parts), headers)
                return
            self.send_response(status)
            for header, value in headers:
                self.send_header(header, value)
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            for index, part in enumerate(parts):
                if part:
                    self.wfile.write(f"{len(part):X}\r\n".encode() + part + b"\r\n")
                    self.wfile.flush()
                if row.get("reply") == "tools" and index == 0 and not self.server.preview.wait(5):
                    self.close_connection = True
                    return
            if hold:
                # The body stays unfinished until the client closes its socket.
                self.connection.settimeout(4)
                self.server.closed[name] = self.connection.recv(1) == b""
            else:
                self.wfile.write(b"0\r\n\r\n")
        except ConnectionError:
            if hold:
                self.server.closed[name] = True
        except TimeoutError:
            if hold:
                self.server.closed[name] = False
        finally:
            if hold:
                self.close_connection = True
                self.server.closure[name].set()


def observe(fixture, command, output, runtime):
    with Peer(fixture) as peer, ThreadContext(peer):
        origin = f"http://127.0.0.1:{peer.server_port}"
        env = dict(runtime_environment(), OPI_PI_MESSAGES_FIXTURE=str(FIXTURE), OPI_PI_MESSAGES_PEER=origin)
        child = subprocess.run([*command, origin] if runtime == "pi" else command,
                               cwd=REPO_ROOT, env=env, capture_output=True, timeout=90)
    (output / f"{runtime}.stdout").write_bytes(child.stdout)
    (output / f"{runtime}.stderr").write_bytes(child.stderr)
    record(output / f"{runtime}-http.json", peer.requests)
    record(output / f"{runtime}-close.json", peer.closed)
    require(child.returncode, 0, f"{runtime} exit (see {output})")
    line = child.stdout.decode("utf-8")
    if runtime == "rust":
        require(len(re.findall(r"^test result: ok\. 1 passed;", line, re.M)), 1, "executed Rust test")
        line, = re.findall(r"PI_MESSAGES (\{[^\r\n]+\})", line)
    observation = json.loads(line)
    record(output / f"{runtime}-sdk.json", observation)
    return observation, peer.requests, peer.closed


def payload(fixture, row):
    allowed = ("temperature", "maxTokens", "reasoning", "cacheRetention", "sessionId", "toolChoice")
    options = {key: value for key, value in row.get("options", {}).items() if key in allowed}
    if "cacheRetention" not in options and row.get("envRetention") == "long":
        options["cacheRetention"] = "long"
    if row.get("history"):
        source = fixture["history"]
        messages = [{"role": "system", "content": source["systemPrompt"], "timestamp": 0,
                     "toolsAdded": [fixture["tools"][key] for key in source["tools"]]}]
        for index, data in enumerate(source["messages"], 1):
            message = {"timestamp": index, **data}
            if "remove" in message:
                message["toolsRemoved"] = [{"name": tool} for tool in message.pop("remove")]
            if message["role"] == "assistant":
                message["usage"] = fixture["usage"]
            messages.append(message)
    else:
        messages = [{"role": "user", "content": "Continue", "timestamp": 0}]
    return {"model": fixture["model"]["id"], "options": options, "context": {"messages": messages}}


def compare_request(check, fixture, row, state, exchanges, closed, runtime):
    name = row["id"]
    label = f"{runtime} {name}"
    posts = [exchange for exchange in exchanges if exchange["method"] == "POST"]
    gets = [exchange for exchange in exchanges if exchange["method"] == "GET"]
    local = row.get("auth") == "absent" or row.get("cancel") == "before" or row.get("hook") == "payload"
    protected = row.get("headers") == "protected" and runtime == "rust"
    check(len(posts), int(not (local or protected)), f"{label} POST count")
    check(len(gets), int(row.get("entry") == "radius"), f"{label} discovery count")
    if gets:
        check(gets[0]["path"], "/v1/config", f"{label} discovery path")
        check(gets[0]["headers"].get("authorization"), [f"Bearer {ENV_KEY}"], f"{label} discovery auth")
        check(state["refresh"], [[], [[fixture["model"]["id"], "pi-messages"]]], f"{label} refreshed model")
        check(exchanges[0]["method"], "GET", f"{label} discovery precedes chat")
    body = payload(fixture, row)
    callback_input = [] if protected or (local and row.get("hook") != "payload") else [body]
    check(state["payloads"], callback_input, f"{label} payload callback input")
    if posts:
        request = posts[0]
        endpoint = "/messages?debug=1" if row.get("options", {}).get("debug") else "/messages"
        check(request["path"], "/" + name + endpoint, f"{label} URL")
        entry = row.get("entry", "simple")
        key = CALL_KEY if row.get("auth") == "request" or entry in {"direct", "direct-simple", "lazy"} else ENV_KEY
        if row.get("headers") == "protected":
            key = "fixture-radius-header"
        check(request["headers"].get("authorization"), [f"Bearer {key}"], f"{label} Bearer")
        check(request["headers"].get("accept"), ["text/event-stream"], f"{label} accept")
        check(request["headers"].get("content-type"), ["application/json"], f"{label} content-type")
        if row.get("headers") in {"overlay", "transform"}:
            check(request["headers"].get("user-agent"), ["fixture-radius-client/1"], f"{label} client identity")
            transformed = row["headers"] == "transform"
            check(request["headers"].get("x-fixture-mark"), ["transformed" if transformed else "last"], f"{label} case-folded overlay")
            check(request["headers"].get("x-fixture-drop"), None, f"{label} tombstone")
            check(request["headers"].get("x-fixture-keep"), ["keep"] if entry == "simple" and not transformed else None, f"{label} model header")
        else:
            agent = (request["headers"].get("user-agent") or [""])[0]
            check(agent.startswith("pi/1.6.1 " if runtime == "pi" else "opi-ai/"), True, f"{label} SDK default identity")
        if row.get("hook") == "replace":
            body["options"]["temperature"] = 0.5
        check(request["body"], body, f"{label} actual request")
    call_phases = state["phases"]
    expected_prefix = [["headers"]] if row.get("headers") == "transform" else []
    expected_prefix += ([["payload"]] if callback_input else []) + ([["response", row.get("status", 200), name]] if posts else [])
    check(call_phases[:len(expected_prefix)], expected_prefix, f"{label} payload/response order")
    check([phase for phase in call_phases if phase[0] in {"headers", "payload", "response"}], expected_prefix, f"{label} callback count")
    events = raw_events(fixture, row) if posts else []
    check(state["raw"], events, f"{label} raw callback wire frames and order")
    check([phase[1] for phase in call_phases if phase[0] == "raw"],
          [event["type"] for event in events], f"{label} raw callback order")
    check([phase[1] for phase in call_phases if phase[0] == "event"],
          [event[0] for event in state["events"]], f"{label} consumer event order")
    for event in state["events"]:
        if event[0] not in {"done", "error"} and ["raw", event[0]] in call_phases:
            check(call_phases.index(["raw", event[0]]) < call_phases.index(["event", event[0]]),
                  True, f"{label} {event[0]} observed before mapping")
    cleanup = row.get("cancel") in {"delta", "response"}
    check(state["cleanup"], True if cleanup else None, f"{label} caller saw socket close")
    check(closed.get(name), True if cleanup else None, f"{label} peer saw socket close")


def canonical_event(event):
    return [event["type"], event.get("contentIndex"),
            event.get("toolCall", event.get("delta", event.get("content", event.get("reason"))))]


def compare_failure(check, row, state, label, runtime):
    result = state["result"]
    reply = row.get("reply")
    status = row.get("status")
    checked_http = status in HTTP_ERRORS and not row.get("cancel")
    if checked_http:
        message, cause = HTTP_ERRORS[status]
        if runtime == "pi":
            check(result["error"], message, f"{label} HTTP error text")
            diagnostic = result["httpDiagnostic"]
            check(diagnostic["status"], status, f"{label} HTTP diagnostic status")
            check(diagnostic["error"], row.get("body", HTTP_BODY)["error"], f"{label} HTTP diagnostic body")
        else:
            check(state["cause"], cause, f"{label} typed HTTP error")
            end = "rate limited" if status == 429 else message
            check((result["error"] or "").endswith(end), True, f"{label} HTTP summary")
        return
    if row.get("hook") in {"payload", "response", "raw"}:
        check((result["error"] or "").endswith("fixture " + row["hook"] + " callback"), True, f"{label} callback failure")
        cause = "Request"
    elif row.get("auth") == "absent":
        missing = "No API key" if row.get("entry") == "direct" else "Provider is not configured"
        if runtime == "rust":
            missing = "credential needed"
        check(missing in (result["error"] or ""), True, f"{label} missing key detail")
        cause = "Auth"
    elif row.get("cancel") or reply == "aborted":
        cause = "Cancelled"
    elif row.get("headers") == "protected":
        check("reserved" in (result["error"] or ""), True, f"{label} protected header failure")
        cause = "Request"
    elif status == 204:
        check((result["error"] or "").endswith("response has no body"), True, f"{label} bodyless response")
        cause = "Stream"
    elif reply in {"empty", "marker", "early-eof"}:
        check((result["error"] or "").endswith("stream ended without a terminal event"), True, f"{label} unterminated response")
        cause = "Stream"
    else:
        if reply in {"malformed", "sparse", "unstarted-tool"}:
            expected = "Invalid pi-messages streaming event" if runtime == "rust" else (
                "JSON" if reply == "malformed" else "Invalid contentIndex")
            check(expected in (result["error"] or ""), True, f"{label} malformed stream diagnostic")
        cause = "Stream"
    if runtime == "rust":
        check(state["cause"], cause, f"{label} failure category")
    if reply in {"error", "aborted"}:
        check(result["error"], f"fixture terminal {reply}", f"{label} gateway terminal detail")


def compare_result(check, fixture, row, pi, rust):
    name = row["id"]
    for runtime, state in (("pi", pi), ("rust", rust)):
        result = state["result"]
        label = f"{runtime} {name}"
        events = state["raw"]
        if row.get("hook") == "raw" or row.get("reply") in {"sparse", "unstarted-tool"}:
            events = events[:-1]
        stop = ("aborted" if row.get("cancel") else "error") if not events or events[-1]["type"] not in {"done", "error"} else events[-1]["reason"]
        expected = [canonical_event(event) for event in events]
        if not expected or expected[-1][0] not in {"done", "error"}:
            expected.append(["error", None, stop])
        actual_events = [event if event != ["done", None, "tool_use"] else ["done", None, "toolUse"] for event in state["events"]]
        check(actual_events, expected, f"{label} projected events")
        check([result["api"], result["provider"], result["model"]],
              ["pi-messages", "radius", fixture["model"]["id"]], f"{label} terminal route")
        check(result["stop"].replace("tool_use", "toolUse"), stop, f"{label} terminal stop")
        reported = bool(events and events[-1]["type"] in {"done", "error"})
        if runtime == "rust":
            check(result["usageReported"], reported, f"{label} usage presence")
            check(state["cause"] is None, stop not in {"error", "aborted"}, f"{label} typed failure")
        if stop in {"error", "aborted"}:
            compare_failure(check, row, state, label, runtime)
        else:
            check(result["error"], None, f"{label} successful terminal has no error")
        if reported:
            fields = events[-1]
            usage = fields["usage"]
            cost = usage.get("cost")
            expected_cost = [cost[key] for key in ("input", "output", "cacheRead", "cacheWrite", "total", "totalFromProvider")] if cost else (
                [0, 0, 0, 0, 0, False] if runtime == "rust" else None)
            check(result["cost"], expected_cost, f"{label} terminal cost")
            check(result["usage"], [usage[key] for key in ("input", "output", "cacheRead", "cacheWrite", "cacheWrite1h", "reasoning", "totalTokens")],
                  f"{label} terminal token buckets")
            for key, field in (("responseId", "responseId"), ("responseModel", "responseModel"),
                               ("thinking", "providerThinkingLevel"), ("rewrite", "rewrite")):
                check(result[key], fields[field], f"{label} terminal {key}")
            content = TEXT_CONTENT if any(event["type"] == "text_end" for event in events) else []
            if row.get("reply") == "tools":
                content = content + [
                    {"type": "thinking", "thinking": "plan", "thinkingSignature": "sig-thinking"},
                    {"type": "thinking", "thinking": "", "thinkingSignature": "opaque", "redacted": True},
                    TOOL_CALL,
                ]
            check(result["content"], content, f"{label} terminal content")
        else:
            # Pi synthesizes a fresh assistant on local failures. Rust keeps the known partial.
            content = []
            if runtime == "rust" and any(event["type"] == "text_start" for event in events):
                content = [{"type": "text", "text": "你好" if any(event["type"] == "text_delta" for event in events) else ""}]
            check(result["content"], content, f"{label} local failure partial")
            check(result["usage"], [0, 0, 0, 0, None, None, None if runtime == "rust" else 0], f"{label} local failure usage")
        check(state["preview"], {"key": "preview"} if row.get("reply") == "tools" else None, f"{label} partial tool arguments")


def compare(fixture, pi_data, rust_data):
    check = Checks()
    pi, pi_http, pi_closed = pi_data
    rust, rust_http, rust_closed = rust_data
    check(pi["public"]["direct"], ["PiMessagesResponseError", "stream", "streamSimple"], "Pi direct runtime exports")
    check(pi["public"]["lazy"], ["piMessagesApi"], "Pi lazy runtime exports")
    check(pi["public"]["factory"], ["radiusProvider"], "Pi Radius runtime exports")
    check(pi["public"]["rootRuntime"], [], "Pi root has type-only reexports")
    check(pi["public"]["alias"], ["fixture-radius", "Fixture Radius", True], "Pi Radius alias")
    check(pi["public"]["catalog"], rust["public"]["catalog"], "Radius default Chat catalog and protocol")
    check(len(pi["public"]["catalog"]), 39, "Pi Radius default Chat catalog count")
    for data, http, closed, runtime in ((pi, pi_http, pi_closed, "pi"), (rust, rust_http, rust_closed, "rust")):
        check([state["id"] for state in data["cases"]], [row["id"] for row in fixture["cases"]], f"{runtime} fixture order")
        calls = defaultdict(list)
        for exchange in http:
            calls[exchange["id"]].append(exchange)
        check(sorted(set(calls) - {row["id"] for row in fixture["cases"]}), [], f"{runtime} extra requests")
        for row, state in zip(fixture["cases"], data["cases"], strict=True):
            compare_request(check, fixture, row, state, calls[row["id"]], closed, runtime)
    for row, left, right in zip(fixture["cases"], pi["cases"], rust["cases"], strict=True):
        compare_result(check, fixture, row, left, right)
    return check


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--node", default="node")
    parser.add_argument("--rounds", type=int, default=1)
    args = parser.parse_args(argv)
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    try:
        snapshot = args.snapshot.resolve()
        pin = verify_baseline(snapshot, SOURCES, DIST)
        require(args.rust_executable.is_file(), True, "Rust executable exists")
        args.output.mkdir(parents=True, exist_ok=False)
        fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
        record(args.output / "inputs.json", {
            "pi": pin, "fixture": file_hash(FIXTURE), "driver": file_hash(Path(__file__)), "observer": file_hash(OBSERVER),
            "rust": {"path": str(args.rust_executable.resolve()), "sha256": file_hash(args.rust_executable)},
        })
        for index in range(1, args.rounds + 1):
            output = args.output / f"round-{index}"
            output.mkdir()
            pi = observe(fixture, [args.node, "--experimental-import-meta-resolve", str(OBSERVER), str(snapshot), str(FIXTURE)], output, "pi")
            rust = observe(fixture, [str(args.rust_executable.resolve()), TEST, "--ignored", "--exact", "--nocapture"], output, "rust")
            check = compare(fixture, pi, rust)
            report = {"cases": len(fixture["cases"]), "assertions": check.count, "mismatches": check.differences,
                      "requests": {name: {method: sum(exchange["method"] == method for exchange in data[1])
                                          for method in ("GET", "POST")} for name, data in (("pi", pi), ("rust", rust))}}
            record(output / "comparison.json", report)
            print(compact({**report, "mismatches": len(check.differences), "round": index}))
            if check.differences:
                return 1
    except (AssertionError, OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(2, f"{parser.prog}: {error}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
