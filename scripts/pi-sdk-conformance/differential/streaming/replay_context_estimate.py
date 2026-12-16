"""Pair the selected Pi estimator and Rust SDK over loopback HTTP."""

from __future__ import annotations

import argparse
from collections import Counter
from copy import deepcopy
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import platform
import re
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, require, runtime_environment
from pi_release import verify_baseline
from pi_source import verify_build
from providers.replay_builtin_routes import ANSWER, chat_reply, frame
from streaming.replay_transcript import ThreadContext, record


TEST = "paired_context_estimate::observe_pi_1_6_1_context_estimate"
FIXTURE = FIXTURE_DIR / "context-estimate.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/streaming/observe_context_estimate.mjs"
ADAPTERS = {
    "chat": ("openai-completions", "gpt-4o-mini", "/v1/chat/completions", "max_tokens"),
    "responses": ("openai-responses", "gpt-4o-mini", "/v1/responses", "max_output_tokens"),
    "anthropic": ("anthropic-messages", "claude-sonnet-4-5", "/v1/messages?beta=true", "max_tokens"),
}
ENTRIES = ("utils/estimate", "utils/text", "utils/transcript", "api/simple-options")
MODULES = ("index", "types", "models", *ENTRIES, *(f"api/{api}" for api, *_ in ADAPTERS.values()))
SOURCES = tuple(f"packages/ai/src/{name}.ts" for name in MODULES) + (
    "packages/ai/test/context-estimate.test.ts", "packages/ai/test/clamp-max-tokens.test.ts",
    "packages/ai/test/tokens.test.ts",
)
DIST = tuple(("ai", f"{name}.{ext}") for name in MODULES for ext in ("js", "d.ts"))
MEMBERS = ["calculateContextTokens", "estimateContextTokens", "estimateMessageTokens",
           "estimateTextAndImageContentTokens", "estimateTextTokens"]
SUCCESS = ["start", "text_start", "text_delta", "text_end", "done"]
ANCHORS = {
    "cache-anchor": (672, 670, 2, 2),
    "cross-model": (1001, 999, 2, 1),
    "anchor-with-image": (2114, 670, 1444, 2),
    "zero-and-unknown": (676, 670, 6, 1),
    "failed-cancelled": (677, 670, 7, 1),
    "compacted": (1006, 0, 1006, None),
    "compacted-fresh": (2002, 2000, 2, 3),
    "equal-time": (2002, 2000, 2, 1),
    "summary-after-anchor": (9504, 9500, 4, 0),
    "system-invalidates-anchor": (103, 0, 103, None),
    "result-invalidates-anchor": (8, 0, 8, None),
    "length-anchors": (1001, 999, 2, 2),
    "pending-positive-usage": (672, 670, 2, 2),
    "deferred-positive-usage": (2002, 2000, 2, 2),
}
FOLLOW_UP = {
    "returned-cache-usage-next": (672, 670, 2, 2),
    "returned-missing-usage-next": (1379, 0, 1379, None),
    "returned-failed-next": (1375, 0, 1375, None),
    "returned-stream-error-next": (1379, 0, 1379, None),
    "returned-aborted-next": (1379, 0, 1379, None),
}


def estimate_fields(values):
    return dict(zip(("tokens", "usageTokens", "trailingTokens", "lastUsageIndex"), values, strict=True))


def sends(fixture):
    for case in fixture["wire"]:
        yield case
        if "feed" in case:
            yield {**case, "id": case["id"] + "-next", "feed": None}


def response_body(api, model, feed):
    media, body = chat_reply(api, model)
    if feed not in {"cache", "no-usage", "cancel", "truncated"}:
        return media, body
    frames = body.decode().strip().split("\n\n")
    result = []
    for packet in frames:
        data = next(line[6:] for line in packet.splitlines() if line.startswith("data: "))
        if data == "[DONE]":
            result.append("data: [DONE]\n\n")
            continue
        value = json.loads(data)
        kind = value.get("type")
        if feed == "cache":
            if kind == "message_start":
                value["message"]["usage"] = {
                    "input_tokens": 500, "output_tokens": 0, "cache_read_input_tokens": 100,
                    "cache_creation_input_tokens": 50, "cache_creation": {"ephemeral_1h_input_tokens": 10},
                }
            if kind == "message_delta":
                value["usage"] = {"output_tokens": 20, "output_tokens_details": {"thinking_tokens": 15}}
        elif feed == "no-usage":
            value.pop("usage", None)
        else:
            value["usage"] = {"prompt_tokens": 24000, "completion_tokens": 3, "total_tokens": 24003}
            return media, frame(value).encode()
        result.append(frame(value, kind))
    return media, "".join(result).encode()


class Peer(ThreadingHTTPServer):
    def __init__(self, fixture):
        super().__init__(("127.0.0.1", 0), Handler)
        self.cases = {f"/{test['id']}{ADAPTERS[test['route']][2]}": test for test in sends(fixture)}
        self.requests = []
        self.closed = {}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        self.server.requests.append({
            "id": self.path.split("/")[1], "method": self.command, "path": self.path,
            "headers": {name.lower(): self.headers.get_all(name) for name in self.headers},
            "body": body,
        })
        test = self.server.cases.get(self.path)
        if test is None:
            self.send_error(404)
            return
        api, model, _, _ = ADAPTERS[test["route"]]
        feed = test.get("feed")
        if feed == "rejected":
            status, media, body = 400, "application/json", b'{"error":{"message":"fixture rejection","type":"fixture"}}'
        else:
            status, (media, body) = 200, response_body(api, model, feed)
        self.send_response(status)
        self.send_header("Content-Type", media)
        self.send_header("Content-Length", str(len(body) + (4096 if feed in {"cancel", "truncated"} else 0)))
        self.end_headers()
        try:
            self.wfile.write(body)
            self.wfile.flush()
            if feed == "cancel":
                self.connection.settimeout(3)
                self.server.closed[test["id"]] = self.connection.recv(1) == b""
        except (ConnectionResetError, ConnectionAbortedError, BrokenPipeError):
            if feed != "cancel":
                raise
            self.server.closed[test["id"]] = True
        except TimeoutError:
            self.server.closed[test["id"]] = False


def observe(fixture, command, output, runtime, version=None):
    with Peer(fixture) as peer, ThreadContext(peer):
        origin = f"http://127.0.0.1:{peer.server_port}"
        env = dict(runtime_environment(), OPI_CONTEXT_ESTIMATE_FIXTURE=str(FIXTURE), OPI_CONTEXT_ESTIMATE_PEER=origin)
        if runtime == "pi":
            command = [*command, origin]
            if version:
                command.append(version)
        result = subprocess.run(command,
                                cwd=REPO_ROOT, env=env, capture_output=True, timeout=120)
    (output / f"{runtime}.stdout").write_bytes(result.stdout)
    (output / f"{runtime}.stderr").write_bytes(result.stderr)
    record(output / f"{runtime}-http.json", peer.requests)
    record(output / f"{runtime}-closed.json", peer.closed)
    require(result.returncode, 0, f"{runtime} exit (see {output})")
    stdout = result.stdout.decode("utf-8")
    if runtime == "rust":
        require(len(re.findall(r"^test result: ok\. 1 passed;", stdout, re.M)), 1, "executed Rust driver")
        stdout, = re.findall(r"CONTEXT_ESTIMATE (\{[^\r\n]+\})", stdout)
    value = json.loads(stdout)
    record(output / f"{runtime}-public.json", value)
    return value, peer.requests, peer.closed


def comparable(post, case, runtime, check, fixture):
    """Keep provider-visible order and separately assert each retained wire form."""
    name, route = case["id"], case["route"]
    body = post["body"]
    result = deepcopy(body)
    if route == "responses":
        for item in result["input"]:
            if item.get("role") == "user" and isinstance(item["content"], str):
                item["content"] = [{"type": "input_text", "text": item["content"]}]
            if item.get("type") == "message" and item.get("role") == "assistant":
                generated_id = item.pop("id", None)
                if runtime == "Pi":
                    check(name, "Pi synthetic message ID", bool(re.fullmatch(r"msg_pi_\d+", generated_id or "")), True)
                else:
                    check(name, "Rust can omit synthetic message IDs", generated_id, None)
            if item.get("role") == "user":
                for block in item["content"]:
                    if block["type"] == "input_image":
                        check(name, f"{runtime} default image detail", block.get("detail"), "auto" if runtime == "Pi" else None)
                        block.pop("detail", None)
    if route == "anthropic":
        check(name, f"{runtime} Anthropic version", post["headers"].get("anthropic-version"), ["2023-06-01"])
        for item in result["messages"]:
            if isinstance(item["content"], str):
                item["content"] = [{"type": "text", "text": item["content"]}]
        for tool in result.get("tools", []):
            schema = tool["input_schema"]
            if name in {"returned-cache-usage", "returned-cache-usage-next"}:
                empty_fields = {"properties": {}, "required": []}
                for key, empty in empty_fields.items():
                    check(name, f"{runtime} Anthropic default {key}", schema.get(key), empty)
        if name == "anthropic-redacted":
            redacted = [block["data"] for item in result["messages"] for block in item["content"]
                        if block["type"] == "redacted_thinking"]
            value, copies = fixture["messages"]["redacted"]["content"][0]["signatureRepeat"]
            check(name, f"{runtime} replays redacted data", redacted, [value * copies])
    if route == "chat":
        for message in result["messages"]:
            for call in message.get("tool_calls", []):
                raw = call["function"]["arguments"]
                if name == "chat-tool-arguments":
                    source = fixture["messages"]["tool-json"]["content"][0]["argumentsText"]
                    check(name, f"{runtime} replayed tool arguments", raw, '{"n":1}' if runtime == "Pi" else source)
                call["function"]["arguments"] = json.loads(raw)
    return result


def expected_usage(case, runtime):
    route, feed = case["route"], case.get("feed")
    known = feed not in {"rejected", "no-usage"}
    value = dict(input=12, output=3, cacheRead=0, cacheWrite=0, cacheWrite1h=None, reasoning=None)
    if feed == "cache":
        value.update(input=500, output=20, cacheRead=100, cacheWrite=50, cacheWrite1h=10, reasoning=15)
    elif feed in {"cancel", "truncated"}:
        value.update(input=24000)
    elif not known:
        value.update(input=0, output=0)
    value["computed"] = sum(value[key] for key in ("input", "output", "cacheRead", "cacheWrite"))
    if runtime == "Pi":
        value["totalTokens"] = value["computed"]
        if route == "anthropic" and feed != "cache":
            value["cacheWrite1h"] = 0
        if route in {"chat", "responses"} and known:
            value["reasoning"] = 0
    else:
        value.update(reported=known, totalTokens=value["computed"] if known and route != "anthropic" else None)
    return value


def expected_cap(case, tokens):
    window = case.get("window", 10000)
    asked = case.get("maxTokens", case.get("modelMax", 8000))
    margin = max(4096, (tokens * 15 + 99) // 100)
    room = window - tokens - margin
    if room < 32768:
        room = min(32768, window - tokens - 4096)
    return min(asked, max(1, room))


def compare(fixture, pi, rust, pi_http, rust_http, pi_closed, rust_closed, *, published=True):
    checks = Counter()
    differences = []

    def check(case, field, actual, wanted):
        checks[case] += 1
        if type(actual) is not type(wanted) or actual != wanted:
            differences.append({"id": case, "field": field, "wanted": wanted, "actual": actual})

    if published:
        check("public", "Pi estimator exports", pi["exports"], MEMBERS)
        check("public", "Pi package-root reexports", pi["rootReexports"], [])
    pairs = {"text": "text", "content": "content", "usage": "usage", "message": "messages", "history": "histories"}
    for group, key in pairs.items():
        for runtime, values in (("Pi", pi), ("Rust", rust)):
            check(group, f"{runtime} observed keys", sorted(values["utility"][group]), sorted(fixture[key]))
        for key in fixture[key]:
            reference, actual = pi["utility"][group][key], rust["utility"][group][key]
            name = f"{group}/{key}"
            if name == "usage/partial":
                check(name, "Pi incomplete bucket value", reference, "NaN")
                check(name, "Rust incomplete bucket value", actual, 0)
            elif name == "history/missing-field":
                check(name, "Pi untyped absent usage", reference, {"error": "TypeError"})
                check(name, "Rust typed unknown usage", actual, estimate_fields((6, 0, 6, None)))
            else:
                check(name, "estimate", actual, reference)
                if group == "history" and key in ANCHORS:
                    check(name, "anchor and tail", reference, estimate_fields(ANCHORS[key]))

    cases = list(sends(fixture))
    case_ids = [case["id"] for case in cases]
    check("driver", "unique case IDs", len(set(case_ids)), len(cases))
    for runtime, observation, wire, closed in (("Pi", pi, pi_http, pi_closed), ("Rust", rust, rust_http, rust_closed)):
        check("driver", f"{runtime} call sequence", [row["id"] for row in observation["rows"]], case_ids)
        check("driver", f"{runtime} POST sequence", [post["id"] for post in wire], case_ids)
        check("driver", f"{runtime} cancelled body released", closed,
              {case["id"]: True for case in cases if case.get("feed") == "cancel"})
    if any(diff["id"] == "driver" and diff["field"].endswith("sequence") for diff in differences):
        return {"checks": checks.total(), "checksByCase": checks, "differences": differences}

    for case, a, b, p, r in zip(cases, pi["rows"], rust["rows"], pi_http, rust_http, strict=True):
        name, route, feed = case["id"], case["route"], case.get("feed")
        _, model, suffix, output_field = ADAPTERS[route]
        check(name, "estimate", b["estimate"], a["estimate"])
        check(name, "context limit", b["cap"], a["cap"])
        if name in FOLLOW_UP:
            check(name, "anchor from previous result", a["estimate"], estimate_fields(FOLLOW_UP[name]))
        for runtime, row, post in (("Pi", a, p), ("Rust", b, r)):
            if feed == "rejected":
                expected = ["error"]
            elif feed == "cancel":
                expected = [*SUCCESS[:-1], "error"]
            elif feed == "truncated":
                expected = [*SUCCESS[:3], "error"]
            else:
                expected = SUCCESS
            stop = {"rejected": "error", "truncated": "error", "cancel": "aborted"}.get(feed, "stop")
            check(name, f"{runtime} terminal order", row["events"], expected)
            check(name, f"{runtime} stop", row["stop"], stop)
            check(name, f"{runtime} reply text", row["text"], "" if feed == "rejected" else ANSWER)
            check(name, f"{runtime} response callback", row["response"], [400 if feed == "rejected" else 200])
            check(name, f"{runtime} method and path", (post["method"], post["path"]), ("POST", f"/{name}{suffix}"))
            check(name, f"{runtime} model", post["body"]["model"], model)
            check(name, f"{runtime} stream", post["body"]["stream"], True)
            check(name, f"{runtime} authorization", post["headers"].get("x-api-key" if route == "anthropic" else "authorization"),
                  ["synthetic-context-estimate" if route == "anthropic" else "Bearer synthetic-context-estimate"])
            cap = expected_cap(case, row["estimate"]["tokens"])
            check(name, f"{runtime} context arithmetic", row["cap"], cap)
            limit = case["maxTokens"] if case.get("native") else cap
            check(name, f"{runtime} request limit", post["body"].get(output_field),
                  max(limit, 16) if route == "responses" else limit)
            check(name, f"{runtime} callback payload", row["payload"], [post["body"]])
            check(name, f"{runtime} returned usage", row["usage"], expected_usage(case, runtime))
        check(name, "model request", comparable(r, case, "Rust", check, fixture),
              comparable(p, case, "Pi", check, fixture))
    return {"checks": checks.total(), "checksByCase": checks, "differences": differences}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument("--snapshot", type=Path, help="frozen Pi 1.6.1 release")
    target.add_argument("--source-build", type=Path, help="prepared Pi source build")
    parser.add_argument("--rust-executable", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    ns = parser.parse_args(argv)
    try:
        if ns.source_build:
            install = ns.source_build.resolve(strict=True)
            baseline = verify_build(install)
        else:
            snapshot = ns.snapshot.resolve(strict=True)
            install = snapshot.parent
            baseline = verify_baseline(snapshot, SOURCES, DIST)
        executable = ns.rust_executable.resolve(strict=True)
        fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
        ns.output.mkdir(parents=True, exist_ok=False)
        pi, pi_http, pi_closed = observe(fixture, [
            "node", "--experimental-import-meta-resolve", str(OBSERVER), str(install), str(FIXTURE),
        ], ns.output, "pi", baseline["version"])
        rust, rust_http, rust_closed = observe(fixture, [
            str(executable), "--ignored", "--exact", TEST, "--nocapture", "--test-threads=1",
        ], ns.output, "rust")
        if ns.source_build:
            require(verify_build(install), baseline, "unchanged Pi source build")
        result = {
            "baseline": baseline, "platform": platform.platform(), "fixtureSha256": file_hash(FIXTURE),
            "rustExecutableSha256": file_hash(executable), "publicCases": sum(len(fixture[k]) for k in
                                                                           ("text", "content", "usage", "messages", "histories")),
            "requestCases": len(list(sends(fixture))), "requests": {"pi": len(pi_http), "rust": len(rust_http)},
            **compare(fixture, pi, rust, pi_http, rust_http, pi_closed, rust_closed, published=not ns.source_build),
        }
        record(ns.output / "report.json", result)
        print(json.dumps({key: result[key] for key in ("publicCases", "requestCases", "requests", "checks")}
                         | {"differences": len(result["differences"]), "report": str(ns.output / "report.json")}))
        return int(bool(result["differences"]))
    except (ValueError, OSError, AssertionError, subprocess.SubprocessError) as exc:
        parser.exit(2, f"context-estimate: {exc}\n")


if __name__ == "__main__":
    raise SystemExit(main())
