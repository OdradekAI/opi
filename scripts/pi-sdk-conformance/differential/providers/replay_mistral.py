"""Drive the published Pi Mistral routes and the Rust public SDK against one fixture."""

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
from threading import Event
import time

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from streaming.replay_overflow import Checks
from lifecycle.replay_telemetry import require, verify_baseline
from streaming.replay_transcript import ThreadContext, record


FIXTURE = FIXTURE_DIR / "mistral.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/providers/observe_mistral.mjs"
TEST = "paired_mistral::observe_pi_1_6_1_mistral"
BASE_INPUTS = (
    "api/mistral-conversations", "api/mistral-conversations.lazy", "providers/mistral",
    "providers/mistral.models", "api/openai-completions", "utils/sse", "utils/identity", "utils/transcript",
    "api/transform-messages", "api/constrained-sampling", "api/simple-options", "models",
)
SOURCES = tuple(f"packages/ai/src/{name}.ts" for name in BASE_INPUTS) + tuple(
    f"packages/ai/test/mistral-{name}.test.ts"
    for name in ("http-transport", "reasoning-mode", "raw-stop-reason", "tool-schema")
)
DIST = tuple(("ai", f"{name}.{suffix}") for name in BASE_INPUTS for suffix in ("js", "d.ts"))
ENV = "fixture-mistral-env"
PRIVATE = "SYNTHETIC_PRIVATE_MISTRAL_HTTP"
PI_ONLY = {"protected-auth", "history-strict-cross-model"}
LOCAL_FAILURE = {
    "builtin-no-key": ("Auth", "credential needed"),
    "direct-no-key": ("Auth", "credential needed"),
    "direct-simple-no-key": ("Auth", "credential needed"),
    "chat-no-key": ("Auth", "credential needed"),
    "protected-auth": ("Request", "reserved"),
    "history-strict-cross-model": ("Config", "strict replay"),
    "payload-rejected": ("Request", "synthetic payload rejection"),
    "strict-default-require": ("Config", "strict tools are unsupported"),
    "precancel": ("Cancelled", "cancelled"),
}
WIRE_FAILURE = {
    "malformed-first": ("Stream", "Invalid Mistral streaming event"),
    "malformed-after-delta": ("Stream", "Invalid Mistral streaming event"),
    "missing-finish": ("Stream", "without a finish reason"),
    "no-body": ("Stream", "has no body"),
    "unknown-finish": ("Stream", "Provider stopped with: error"),
    "observer-failure": ("Request", "synthetic raw rejection"),
    "auth-refused": ("Auth", "Mistral API error (401)"),
    "chat-auth-refused": ("Auth", "provider rejected credentials"),
    "limited": ("RateLimit", "rate limited"),
    "unavailable": ("Provider", "Mistral API error (503)"),
    "header-timeout": ("Network", "timed out"),
    "cancel-start": ("Cancelled", "cancelled"),
    "cancel-response": ("Cancelled", "cancelled"),
    "cancel-delta": ("Cancelled", "cancelled"),
    "chat-cancel-delta": ("Cancelled", "cancelled"),
}


def as_json(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def event(model, delta=None, reason=None, usage=None, ident="mistral-first"):
    value = {"id": ident, "object": "chat.completion.chunk", "created": 1, "model": model,
             "choices": [] if delta is None else [{"index": 0, "delta": delta, "finish_reason": reason}]}
    if usage is not None:
        value["usage"] = usage
    return value


def frame(value, newline="\n"):
    return f"data: {as_json(value)}{newline}{newline}"


def replies(row, model):
    reply = row.get("reply")
    seen = event(model, {"content": "Mistral 好"}, usage={"prompt_tokens": 12, "completion_tokens": 1})
    usage = {"prompt_tokens": 12, "completion_tokens": 5, "total_tokens": 17,
             "prompt_tokens_details": {"cached_tokens": 3}}
    final = event(model, {}, "stop", usage, "mistral-last")
    done = "data: [DONE]\n\n"
    if row.get("cancel") == "delta":
        return [frame(seen)]
    if reply == "malformed-first":
        return ["data: {}\n\n"]
    if reply == "malformed-after-delta":
        return [frame(seen) + "data: {}"]
    if reply == "missing-finish":
        return [frame(seen) + done]
    if reply == "empty-finish":
        return [frame(seen) + frame(final) + frame(event(model, {}, "")) + done]
    if reply == "length":
        return [frame(seen) + frame(event(model, {}, "model_length", usage)) + done]
    if reply == "unknown-finish":
        return [frame(seen) + frame(event(model, {}, "error", usage)) + done]
    if reply == "late-usage":
        final_usage = event(model, usage={**usage, "promptTokensDetails": {"cachedTokens": 2}},
                            ident="mistral-late")
        return [frame(seen) + frame(event(model, {}, "error")) + frame(final) + frame(final_usage) + done]
    if reply == "multiline-eof":
        # Keep the final frame's stop reason and usage in an unterminated, multi-data event.
        text = frame(seen, "\r\n") + ": keep-alive\r\n"
        first, second = as_json(final).split(',"choices"', 1)
        return [text + "event: message\r\ndata: " + first + ",\r\n" + 'data: "choices"' + second]
    if reply == "mixed-newlines":
        return [frame(seen).removesuffix("\n") + "\r" + frame(final, "\r") + done]
    if reply == "bom":
        return ["\ufeff" + frame(seen) + frame(final) + done]
    if reply == "multiblock":
        thinking = {"type": "thinking", "thinking": [{"text": "A"}]}
        first = {"content": [thinking, {"type": "text", "text": ""}, "B", {"type": "text", "text": "C"}]}
        second = {"content": [thinking], "tool_calls": [
            {"index": 1, "id": "native002", "type": "function",
             "function": {"name": "lookup", "arguments": '{"key":'}},
            {"index": 0, "type": "function", "function": {"name": "lookup", "arguments": {"key": "Y"}}},
        ]}
        tail = {"tool_calls": [{"index": 1, "function": {"name": "lookup", "arguments": '"X"}'}}]}
        return [frame(event(model, first)) + frame(event(model, second)) +
                frame(event(model, tail, "tool_calls")) + frame(event(model, usage=usage)) + done]
    if reply in {"empty-arguments", "invalid-arguments", "chat-tool"}:
        function = {"name": "lookup"}
        if reply == "invalid-arguments":
            function["arguments"] = '{"key":'
        elif reply == "chat-tool":
            function["arguments"] = '{"key":"chat"}'
        delta = {"tool_calls": [{"index": 0, "id": "fixture01", "type": "function", "function": function}]}
        return [frame(event(model, delta)) + frame(event(model, {}, "tool_calls", usage)) + done]
    return [frame(seen) + frame(final, "\r\n") + done]


class Peer(ThreadingHTTPServer):
    def __init__(self, fixture):
        super().__init__(("127.0.0.1", 0), Handler)
        self.models = fixture["models"]
        self.cases = {case["id"]: case for case in fixture["cases"]}
        self.requests = []
        self.closed = {}
        self.closure = {name: Event() for name, row in self.cases.items()
                        if row.get("cancel") in {"response", "delta", "start"}}

    def handle_error(self, request, client_address):
        if not isinstance(sys.exception(), ConnectionError):
            super().handle_error(request, client_address)

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def do_POST(self):
        name = self.path.split("/")[1]
        self.server.requests.append({
            "id": name, "method": self.command, "path": self.path,
            "headers": {key.lower(): self.headers.get_all(key) for key in self.headers.keys()},
            "body": json.loads(self.rfile.read(int(self.headers["content-length"]))),
        })
        row = self.server.cases.get(name)
        if row is None:
            self.send_error(404)
            return
        model = self.server.models[row.get("model", "chat" if row.get("entry") == "chat" else "mapped")]
        status = row.get("status", 200)
        hold = name in self.server.closure
        body = ("".join(replies(row, model)) if status == 200 else "" if status == 204 else
                as_json({"error": {"message": PRIVATE, "type": "fixture"}})).encode("utf-8")
        if row.get("timeout") == "headers":
            time.sleep(0.45)
        try:
            self.send_response(status)
            self.send_header("Content-Type", "text/event-stream" if status == 200 else "application/json")
            self.send_header("X-Mistral-Fixture", name)
            if status in {429, 503}:
                self.send_header("Retry-After", "0")
            if hold:
                self.send_header("Transfer-Encoding", "chunked")
            else:
                self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if row.get("timeout") == "body":
                time.sleep(0.45)
            if not hold:
                self.wfile.write(body)
                return
            if row["cancel"] == "delta":
                self.wfile.write(f"{len(body):X}\r\n".encode() + body + b"\r\n")
            self.wfile.flush()
            # With a deliberately unfinished response, only a client close or reset passes.
            self.connection.settimeout(3)
            self.server.closed[name] = self.connection.recv(1) == b""
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            if hold:
                self.server.closed[name] = True
        except TimeoutError:
            if hold:
                self.server.closed[name] = False
        finally:
            if hold:
                self.close_connection = True
                self.server.closure[name].set()

    def do_GET(self):
        prefix = "/cleanup/"
        if self.path.startswith(prefix):
            name = self.path.removeprefix(prefix)
            signal = self.server.closure.get(name)
            if signal is not None:
                closed = signal.wait(2) and self.server.closed.get(name) is True
                body = as_json(closed).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
        self.server.requests.append({"id": self.path.split("/")[1], "method": "GET", "path": self.path})
        self.send_error(405)


def observe(fixture, command, output, runtime):
    with Peer(fixture) as peer, ThreadContext(peer):
        origin = f"http://127.0.0.1:{peer.server_port}"
        env = dict(runtime_environment(), OPI_MISTRAL_FIXTURE=str(FIXTURE), OPI_MISTRAL_PEER=origin)
        child = subprocess.run([*command, origin] if runtime == "pi" else command,
                               cwd=REPO_ROOT, env=env, capture_output=True, timeout=85)
        for signal in peer.closure.values():
            signal.wait(3)
    (output / f"{runtime}.stdout").write_bytes(child.stdout)
    (output / f"{runtime}.stderr").write_bytes(child.stderr)
    record(output / f"{runtime}-http.json", peer.requests)
    record(output / f"{runtime}-close.json", peer.closed)
    require(child.returncode, 0, f"{runtime} exit (see {output})")
    raw = child.stdout.decode("utf-8")
    if runtime == "rust":
        require(len(re.findall(r"^test result: ok\. 1 passed;", raw, re.M)), 1, "executed exact Rust test")
        raw, = re.findall(r"MISTRAL (\{[^\r\n]+\})", raw)
    result = json.loads(raw)
    record(output / f"{runtime}-sdk.json", result)
    return result, peer.requests, peer.closed


def callback_wire(payload, chat):
    result = deepcopy(payload)
    if chat:
        return result
    for before, after in (
        ("maxTokens", "max_tokens"), ("toolChoice", "tool_choice"), ("reasoningEffort", "reasoning_effort"),
        ("promptMode", "prompt_mode"), ("promptCacheKey", "prompt_cache_key"),
    ):
        if before in result:
            result[after] = result.pop(before)
    for message in result.get("messages", []):
        for before, after in (("toolCalls", "tool_calls"), ("toolCallId", "tool_call_id")):
            if before in message:
                message[after] = message.pop(before)
        if isinstance(message.get("content"), list):
            for part in message["content"]:
                if "imageUrl" in part:
                    part["image_url"] = part.pop("imageUrl")
    return result


def wire_history(body, row, runtime, checks):
    if not row.get("history"):
        return body
    body = deepcopy(body)
    messages = body["messages"]
    calls = [call for msg in messages for call in msg.get("tool_calls", [])]
    tools = [msg for msg in messages if msg["role"] == "tool"]
    ids = [call["id"] for call in calls]
    name = row["id"] + " " + runtime
    checks(len(ids), 2, name + " replay calls")
    checks(len(set(ids)), 2, name + " replay IDs stay distinct")
    checks([tool["tool_call_id"] for tool in tools], ids, name + " paired result IDs")
    if runtime == "rust" or row.get("model") == "mapless":
        checks(all(re.fullmatch(r"[a-zA-Z0-9]{9}", ident) for ident in ids), True, name + " legal IDs")
    else:
        checks(ids, ["abcdefgh-i", "abcdefghi"], name + " same-model source IDs")
    system = [msg["content"] for msg in messages if msg["role"] == "system"]
    checks(system, ["Initial instructions", "Revised instructions"] if row.get("nativeSystem") else
           ["Initial instructions\n\nRevised instructions"], name + " system replay")
    for index, (call, tool) in enumerate(zip(calls, tools, strict=True)):
        call["id"] = tool["tool_call_id"] = f"paired-id-{index}"
    return body


def requests_and_phases(fixture, row, observation, posts, runtime, checks):
    name = row["id"]
    chat = row.get("entry") == "chat"
    model = fixture["models"][row.get("model", "chat" if chat else "mapped")]
    api = "openai-completions" if chat else "mistral-conversations"
    sent = name not in LOCAL_FAILURE or (runtime == "pi" and name in PI_ONLY)
    observes_payload = sent or name == "payload-rejected"
    observes_response = sent and name != "header-timeout"
    prefix = name + " " + runtime
    checks(len(posts), int(sent), prefix + " POST count")
    phases = observation["phases"]
    calls = [item for item in phases if item[0] not in {"event", "raw"}]
    expected_phases = ([["payload"]] if observes_payload else []) + (
        [["response", row.get("status", 200), name]] if observes_response else [])
    checks(calls, expected_phases, prefix + " callback phase order")
    checks(len(observation["payloads"]), int(observes_payload), prefix + " payload callback count")
    checks([item[1] for item in phases if item[0] == "event"], [item[0] for item in observation["events"]],
           prefix + " stream cursor order")
    checks(len([stage for stage in phases if stage[0] == "raw"]), len(observation["chunks"]),
           prefix + " provider observer count")
    if observes_response:
        pos = phases.index(expected_phases[-1]) if expected_phases[-1] in phases else len(phases)
        checks(any(item[0] in {"raw", "event"} for item in phases[:pos]), False,
               prefix + " response callback before stream delivery")
    body = None
    if posts:
        post = posts[0]
        target = f"/{name}" + ("/sub" if row.get("baseSuffix") else "") + "/v1/chat/completions"
        if name == "query-url" and runtime == "rust":
            target += "?gateway=fixture"
        checks(post["method"], "POST", prefix + " request method")
        checks(post["path"], target, prefix + " gateway path")
        headers = post["headers"]
        token = "fixture-mistral-request" if row.get("auth") == "request" else ENV
        if name == "protected-auth" and runtime == "pi":
            token = "fixture-mistral-header"
        affinity = row.get("session") or None
        if name in {"affinity-disabled", "affinity-removal", "direct-affinity-remove"}:
            affinity = None
        elif name == "headers":
            affinity = "call-affinity"
        elif name == "direct-affinity-last":
            affinity = "model-last"
        for field, value in {
            "authorization": "Bearer " + token, "content-type": "application/json",
            "accept": ("*/*" if runtime == "rust" else "application/json") if chat else "text/event-stream",
            "x-affinity": affinity, "x-fixture-keep": "model-keep" if row.get("headers") in {"overrides", "remove"} else None,
            "x-fixture-drop": "remove-me" if name == "affinity-removal" else None,
            "x-stainless-lang": "js" if chat and runtime == "pi" else None,
        }.items():
            checks(headers.get(field), [value] if value is not None else None, f"{prefix} header {field}")
        agent = headers.get("user-agent", [""])[0]
        if name == "headers":
            checks(agent, "fixture-mistral-client/1", prefix + " explicit identity")
        elif runtime == "pi" or not chat:
            checks(agent.startswith("pi/1.6.1 " if runtime == "pi" else "opi-ai/"), True, prefix + " SDK identity")
        body = post["body"]
        checks(body.get("model"), model, prefix + " wire model")
        checks(body.get("stream"), True, prefix + " wire streaming flag")
        checks(body.get("prompt_cache_key"), None if row.get("cacheRetention") == "none" else row.get("session") or None,
               prefix + " wire cache key")
        payload = observation["payloads"][0] if observation["payloads"] else {}
        projected = callback_wire(payload, chat)
        if row.get("payload") == "replace":
            projected["temperature"] = 0.5
            checks(payload.get("temperature"), 0.25, prefix + " original callback temperature")
        checks(projected, body, prefix + " callback-to-wire payload")
        body = wire_history(body, row, runtime, checks)
    outcome = observation["result"]
    if name == "direct-simple-no-key" and runtime == "pi":
        checks(outcome, None, prefix + " synchronous simple missing key")
        checks(observation["syncError"], "No API key for provider: mistral", prefix + " thrown message")
        checks(observation["events"], [], prefix + " no stream constructed")
        return body
    checks(observation["syncError"], None, prefix + " returns a stream handle")
    checks(outcome is not None, True, prefix + " result exists")
    if outcome is None:
        return body
    for field, value in (("provider", "mistral"), ("model", model), ("api", api)):
        checks(outcome[field], value, f"{prefix} result {field}")
    failure = None if runtime == "pi" and name in PI_ONLY else (LOCAL_FAILURE | WIRE_FAILURE).get(name)
    stop = ("aborted" if failure[0] == "Cancelled" else "error") if failure else (
        "toolUse" if row.get("reply") in {"multiblock", "empty-arguments", "invalid-arguments", "chat-tool"} else
        "length" if name == "length" else "stop")
    checks(outcome["stop"], stop, prefix + " terminal reason")
    terminal = "error" if failure else "done"
    checks([event[0] for event in observation["events"] if event[0] in {"error", "done"}],
           [terminal], prefix + " exactly one terminal")
    if runtime == "rust":
        checks(outcome["cause"], failure[0] if failure else None, prefix + " typed cause")
        if failure:
            checks(failure[1].lower() in (outcome["error"] or "").lower(), True, prefix + " cause detail")
        elif name == "late-usage":
            checks(outcome["error"], None, prefix + " recovered stop clears earlier error")
    elif name == "late-usage":
        checks(outcome["error"], "Provider stopped with: error", prefix + " late stop retains earlier error")
    return body


def typed_arguments(value, runtime, checks, name):
    if runtime == "rust":
        checks(value.get("argumentsRaw"), '{"key":', name + " preserves original invalid arguments")
        return {**{k: v for k, v in value.items() if k != "argumentsRaw"}, "arguments": {}}
    checks(value["arguments"], {}, name + " invalid arguments parsed representation")
    return value


def compare(fixture, pi, rust, pi_http, rust_http, pi_close, rust_close):
    checks = Checks()
    checks(sorted(rust["public"]["catalog"]), pi["public"]["catalog"], "native published catalog routes")
    checks(pi["public"]["native"], ["stream", "streamSimple"], "Pi direct runtime exports")
    checks(pi["public"]["lazy"], ["mistralConversationsApi"], "Pi lazy runtime exports")
    checks(pi["public"]["factory"], ["mistralProvider"], "Pi factory runtime export")
    checks(pi["public"]["baseUrl"], "https://api.mistral.ai", "Pi canonical base")
    checks(rust["public"]["legacy"], [[f"{stem}-latest", "openai-completions"]
           for stem in ("mistral-large", "mistral-medium", "mistral-small", "codestral")],
           "Rust compatibility factory legacy models")
    names = [row["id"] for row in fixture["cases"]]
    checks([row["id"] for row in pi["cases"]], names, "Pi observed case order")
    checks([row["id"] for row in rust["cases"]], names, "Rust observed case order")
    requests = defaultdict(lambda: {"pi": [], "rust": []})
    for runtime, http in (("pi", pi_http), ("rust", rust_http)):
        for request in http:
            requests[request["id"]][runtime].append(request)
    checks(sorted(set(requests) - set(names)), [], "no unexpected request names")
    for row, upstream, candidate in zip(fixture["cases"], pi["cases"], rust["cases"], strict=True):
        name = row["id"]
        pair = requests[name]
        bodies = [requests_and_phases(fixture, row, sdk, pair[runtime], runtime, checks)
                  for runtime, sdk in (("pi", upstream), ("rust", candidate))]
        if name in PI_ONLY:
            continue
        checks(bodies[1], bodies[0], name + " paired complete wire body")
        checks(candidate["chunks"], upstream["chunks"], name + " raw chunks")
        events = [deepcopy(upstream["events"]), deepcopy(candidate["events"])]
        if name == "cancel-response":
            checks(events[0][0], ["start", None, None], name + " Pi exposes Start after response cancellation")
            events[0] = events[0][1:]
        if name == "direct-simple-no-key":
            checks(events[1], [["error", None, "error"]], name + " Rust typed missing credential")
            continue
        results = [deepcopy(upstream["result"]), deepcopy(candidate["result"])]
        if name == "invalid-arguments":
            for runtime, result, stream in zip(("pi", "rust"), results, events, strict=True):
                result["content"][0] = typed_arguments(result["content"][0], runtime, checks, name + " result")
                index = next(i for i, event in enumerate(stream) if event[0] == "toolcall_end")
                stream[index][2] = typed_arguments(stream[index][2], runtime, checks, name + " event")
        checks(events[1], events[0], name + " paired event sequence")
        if all(result is not None for result in results):
            if name == "chat-success":
                checks(results[0]["responseId"], "mistral-first", name + " Pi stable first ID")
                checks(results[1]["responseId"], "mistral-last", name + " Rust shared Chat last ID")
                for result in results:
                    result["responseId"] = None
            if name == "chat-cancel-delta":
                checks(results[0]["usage"][-1], 13, name + " Pi estimates missing grand total")
                checks(results[1]["reportedTotal"], None, name + " Rust leaves unreported grand total absent")
                results[0]["usage"][-1] = results[1]["usage"][-1]
            for field in ("api", "provider", "model", "content", "usage", "stop", "rawStop", "responseId"):
                checks(results[1][field], results[0][field], name + " paired result " + field)
            checks(round(results[1]["cost"], 12), round(results[0]["cost"], 12),
                     name + " billed cost")
            raw = candidate["chunks"][:-1] if row.get("observer") == "reject" else candidate["chunks"]
            checks(results[1]["usageReported"], any(isinstance(chunk.get("usage"), dict) for chunk in raw),
                   name + " Rust distinguishes unknown usage")
        if row.get("cancel") in {"delta", "response", "start"}:
            checks(upstream.get("cleanup"), True, name + " Pi active process confirms close")
            checks(candidate.get("cleanup"), True, name + " Rust active process confirms close")
    for label, closed in (("Pi", pi_close), ("Rust", rust_close)):
        for row in fixture["cases"]:
            if row.get("cancel") in {"delta", "response", "start"}:
                checks(closed.get(row["id"]), True, f"{row['id']} {label} releases body")
    return checks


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
        pin = verify_baseline(args.snapshot.resolve(), SOURCES, DIST)
        require(args.rust_executable.is_file(), True, "Rust executable exists")
        args.output.mkdir(parents=True, exist_ok=False)
        fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
        record(args.output / "inputs.json", {
            "pi": pin, "fixture": file_hash(FIXTURE), "observer": file_hash(OBSERVER),
            "rust": {"path": str(args.rust_executable.resolve()), "sha256": file_hash(args.rust_executable)},
        })
        for number in range(1, args.rounds + 1):
            output = args.output / f"round-{number}"
            output.mkdir()
            pi, pi_http, pi_close = observe(fixture, [
                args.node, "--experimental-import-meta-resolve", str(OBSERVER),
                str(args.snapshot.resolve()), str(FIXTURE),
            ], output, "pi")
            rust, rust_http, rust_close = observe(fixture, [
                str(args.rust_executable.resolve()), TEST, "--ignored", "--exact", "--nocapture",
            ], output, "rust")
            checks = compare(fixture, pi, rust, pi_http, rust_http, pi_close, rust_close)
            report = {"cases": len(fixture["cases"]), "assertions": checks.count, "mismatches": checks.differences,
                      "requests": {"pi": len(pi_http), "rust": len(rust_http)}}
            record(output / "comparison.json", report)
            print(as_json({**report, "mismatches": len(checks.differences), "round": number}))
            if checks.differences:
                return 1
    except (AssertionError, OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(2, f"{parser.prog}: {error}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
