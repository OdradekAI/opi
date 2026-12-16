"""Run the selected Pi overflow utilities and Rust SDK through the same loopback cases."""

from __future__ import annotations

import argparse
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import platform
import re
import struct
import subprocess
import zlib
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, require, runtime_environment
from pi_release import verify_baseline
from pi_source import verify_build
from providers.replay_builtin_routes import bedrock_frame, frame
from streaming.replay_transcript import ThreadContext, record


FIXTURE = FIXTURE_DIR / "overflow.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/streaming/observe_overflow.mjs"
TEST = "paired_overflow::observe_pi_1_6_1_overflow"
SOURCE_TESTS = ("overflow", "github-copilot-request-size-overflow", "context-overflow")
EXPORTS = ["getOverflowPatterns", "isContextOverflow", "isRecoverableLength"]
PRIVATE = "SYNTHETIC_PRIVATE_DETAIL"
TOKEN = "synthetic-overflow"


def usage_fields(case):
    input_, output, cache_read, cache_write = case.get("usage", [0, 0, 0, 0])
    return input_, output, cache_read, cache_write, input_ + output + cache_read + cache_write


def chat_stream(case, model):
    def chunk(delta=None, finish=None, usage=None):
        return {
            "id": "fixture-chat", "object": "chat.completion.chunk", "model": model, "created": 1,
            "choices": [{"index": 0, "delta": delta or {}, "finish_reason": finish}],
            **({"usage": usage} if usage is not None else {}),
        }

    if "streamError" in case:
        return frame({"error": case["streamError"]}).encode()
    input_, output, read, write, total = usage_fields(case)
    usage = {
        "prompt_tokens": input_ + read + write, "completion_tokens": output, "total_tokens": total,
        "prompt_tokens_details": {"cached_tokens": read, "cache_write_tokens": write},
    } if "usage" in case else None
    text = {"role": "assistant", "content": "frag"} if case.get("text") else {"role": "assistant"}
    if case.get("cancel") == "delta":
        return frame(chunk(text, usage=usage)).encode()
    packets = [chunk(text), chunk(finish=case["finish"], usage=usage)]
    return ("".join(map(frame, packets)) + "data: [DONE]\n\n").encode()


def responses_stream(case, model):
    def packet(event, **fields):
        return frame({"type": event, **fields}, event)

    start = {"id": "fixture-start", "model": model, "status": "in_progress", "output": []}
    events = [packet("response.created", response=start)]
    if case.get("text"):
        events.extend((
            packet("response.output_item.added", output_index=0, item={
                "type": "message", "id": "fixture-item", "role": "assistant", "status": "in_progress", "content": [],
            }),
            packet("response.content_part.added", item_id="fixture-item", output_index=0, content_index=0,
                   part={"type": "output_text", "text": "", "annotations": []}),
            packet("response.output_text.delta", item_id="fixture-item", output_index=0, content_index=0, delta="frag"),
        ))
    input_, output, read, _, total = usage_fields(case)
    terminal = {
        "id": "fixture-terminal", "model": model, "output": [],
        "usage": {"input_tokens": input_ + read, "output_tokens": output, "total_tokens": total,
                  "input_tokens_details": {"cached_tokens": read}, "output_tokens_details": {"reasoning_tokens": 0}},
    }
    if "streamError" in case:
        if case.get("failed"):
            terminal.update(status="failed", error=case["streamError"],
                            usage={"input_tokens": 4000, "output_tokens": 10, "total_tokens": 4010})
            events.append(packet("response.failed", response=terminal))
        else:
            error = {"type": "error", **case["streamError"]}
            events.append(frame(error, "error" if case.get("namedError") else None))
    else:
        terminal["status"] = "incomplete"
        if case["finish"] is not None:
            terminal["incomplete_details"] = {"reason": case["finish"]}
        event = "response.completed" if case.get("completedEnvelope") else "response.incomplete"
        events.append(packet(event, response=terminal))
    return "".join(events).encode()


def smithy_exception(name, error):
    headers = b""
    for key, value in ((b":message-type", b"exception"), (b":exception-type", name.encode())):
        headers += bytes([len(key)]) + key + b"\x07" + struct.pack(">H", len(value)) + value
    body = headers + json.dumps(error).encode()
    prelude = struct.pack(">II", 16 + len(body), len(headers))
    packet = prelude + struct.pack(">I", zlib.crc32(prelude)) + body
    return packet + struct.pack(">I", zlib.crc32(packet))


def wire_reply(case, model):
    if case.get("status", 200) != 200:
        if "body" in case:
            return "text/plain", ("x" * case.get("prefix", 0) + case["body"] + " " * case.get("pad", 0)).encode()
        error = case["error"]
        return "application/json", json.dumps(error if case.get("flat") else {"error": error}).encode()
    route = case["route"]
    if route == "chat":
        return "text/event-stream", chat_stream(case, model)
    if route == "responses":
        return "text/event-stream", responses_stream(case, model)
    if route == "bedrock":
        start = bedrock_frame("messageStart", {"role": "assistant"})
        if "exception" in case:
            return "application/vnd.amazon.eventstream", start + smithy_exception(case["exception"], case["streamError"])
        input_, output, _, _, total = usage_fields(case)
        return "application/vnd.amazon.eventstream", b"".join((
            start,
            bedrock_frame("messageStop", {"stopReason": case["finish"]}),
            bedrock_frame("metadata", {"usage": {"inputTokens": input_, "outputTokens": output, "totalTokens": total},
                                       "metrics": {"latencyMs": 1}}),
        ))
    raise ValueError(f"missing response for {case['id']}")


class Peer(ThreadingHTTPServer):
    def __init__(self, fixture):
        super().__init__(("127.0.0.1", 0), Handler)
        self.routes = fixture["routes"]
        self.cases = {case["id"]: case for case in fixture["wire"]}
        self.requests = []
        self.closed = {}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        name = self.path.split("/")[1]
        self.server.requests.append({
            "id": name, "path": self.path, "method": self.command,
            "headers": {key.lower(): self.headers.get_all(key) for key in self.headers},
            "body": json.loads(self.rfile.read(int(self.headers["content-length"]))),
        })
        case = self.server.cases.get(name)
        if case is None:
            self.send_error(404)
            return
        media, body = wire_reply(case, self.server.routes[case["route"]]["model"])
        self.send_response(case.get("status", 200))
        self.send_header("content-type", media)
        self.send_header("x-overflow-fixture", name)
        self.send_header("x-amzn-requestid", "overflow-request-id")
        if "errorName" in case:
            self.send_header("x-amzn-errortype", case["errorName"])
        if "retries" in case:
            self.send_header("retry-after", "0")
            self.send_header("retry-after-ms", "0")
        hold = case.get("cancel") == "delta"
        if not hold:
            self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        self.wfile.flush()
        if hold:
            self.connection.settimeout(4)
            try:
                self.server.closed[name] = self.connection.recv(1) == b""
            except ConnectionResetError:
                self.server.closed[name] = True
            except TimeoutError:
                self.server.closed[name] = False


def observe(fixture, command, output, runtime, version=None):
    with Peer(fixture) as peer, ThreadContext(peer):
        origin = f"http://127.0.0.1:{peer.server_port}"
        env = dict(runtime_environment(), AWS_MAX_ATTEMPTS="1",
                   OPI_OVERFLOW_FIXTURE=str(FIXTURE), OPI_OVERFLOW_PEER=origin)
        if runtime == "pi":
            command = [*command, origin]
            if version:
                command.append(version)
        result = subprocess.run(command, cwd=REPO_ROOT,
                                env=env, capture_output=True, timeout=120)
    (output / f"{runtime}.stdout").write_bytes(result.stdout)
    (output / f"{runtime}.stderr").write_bytes(result.stderr)
    record(output / f"{runtime}-http.json", peer.requests)
    record(output / f"{runtime}-closed.json", peer.closed)
    require(result.returncode, 0, f"{runtime} exit (see {output})")
    stdout = result.stdout.decode("utf-8")
    if runtime == "rust":
        require(len(re.findall(r"^test result: ok\. 1 passed;", stdout, re.M)), 1, "executed Rust driver")
        stdout, = re.findall(r"OVERFLOW (\{[^\r\n]+\})", stdout)
    value = json.loads(stdout)
    record(output / f"{runtime}-public.json", value)
    return value, peer.requests, peer.closed


def pin(snapshot, fixture):
    modules = ("index", "models", "types", "utils/overflow", "utils/error-body", "utils/provider-retry",
               "utils/retry", "api/openai-responses-shared", *(f"api/{route['api']}" for route in fixture["routes"].values()))
    sources = (*(f"packages/ai/src/{module}.ts" for module in modules),
               *(f"packages/ai/test/{name}.test.ts" for name in SOURCE_TESTS))
    dist = tuple(("ai", f"{module}.{extension}") for module in modules for extension in ("js", "d.ts"))
    return verify_baseline(snapshot, sources, dist)


class Checks:
    def __init__(self):
        self.count = 0
        self.differences = []

    def __call__(self, actual, expected, name):
        self.count += 1
        if actual != expected:
            self.differences.append({"check": name, "actual": actual, "expected": expected})


def compare_public(check, fixture, pi, rust, *, published=True):
    # Positions in the pattern list belong to the pinned publication. A single
    # insertion must not appear as dozens of unrelated decision changes.
    if published:
        check(pi["exports"], EXPORTS, "Pi published exports")
        check(pi["rootReexports"], EXPORTS, "Pi identical root exports")
        check(pi["patterns"]["freshArray"], True, "Pi new array per call")
        check(pi["patterns"]["elementsShared"], True, "Pi shared RegExp entries")
        check([flags for _, flags in pi["patterns"]["expressions"]], ["i"] * 27, "Pi pattern flags")
        check(pi["untyped"], {"missingUsage": "TypeError", "missingOutput": False}, "Pi missing runtime fields")
        check(len((rust["patterns"] or {}).get("expressions", [])), 27, "Rust pattern count")
        check((rust["patterns"] or {}).get("sameSlice"), True, "Rust shared read-only slice")
    names = [row[0] for row in fixture["diagnostics"]]
    check(sorted(pi["diagnostics"]), sorted(names), "Pi diagnostic case IDs")
    check(sorted(rust["diagnostics"]), sorted(names), "Rust diagnostic case IDs")
    witnessed_patterns = set()
    for name, _, _, expected, *pattern in fixture["diagnostics"]:
        left, right = pi["diagnostics"][name], rust["diagnostics"][name]
        if not published:
            fields = ("overflow", "withoutWindow", "recoverable")
            check({key: right[key] for key in fields}, {key: left[key] for key in fields},
                  name + " diagnostic decisions (Rust vs Pi)")
        for runtime, row in (("Pi", left), ("Rust", right)):
            if runtime == "Pi" and not published:
                continue
            check(row["overflow"], expected, f"{runtime} {name} overflow")
            check(row["withoutWindow"], expected, f"{runtime} {name} overflow without a window")
            check(row["recoverable"], False, f"{runtime} {name} error is never length")
        if published:
            if pattern:
                check(pattern[0] in left["hits"], True, f"Pi {name} covers pattern {pattern[0]}")
                witnessed_patterns.add(pattern[0])
            check(right.get("hits"), left["hits"], f"{name} ordered individual pattern matches")
    if published:
        check(sorted(witnessed_patterns), list(range(1, 28)), "all patterns have a witness")
    names = sorted(case["id"] for case in fixture["usage"])
    check(sorted(pi["usage"]), names, "Pi usage case IDs")
    check(sorted(rust["usage"]), names, "Rust usage case IDs")
    for case in fixture["usage"]:
        name = case["id"]
        for runtime, row in (("Pi", pi["usage"][name]), ("Rust", rust["usage"][name])):
            recoverable = case.get("recoverable", False)
            if runtime == "Rust":
                recoverable = case.get("rustRecoverable", recoverable)
            check(row, {"overflow": case.get("overflow", False), "withoutWindow": False,
                        "recoverable": recoverable}, f"{runtime} {name} usage decisions")


def exchange(case):
    status = case.get("status", 200)
    stop = case.get("stop", "error" if status != 200 or "streamError" in case else case.get("finish"))
    events = []
    posts = 0 if case.get("cancel") == "before" else 1
    if "retries" in case and not case.get("cancel"):
        posts += case["retries"]
    if posts and status == 200:
        events.append("start")
        if case.get("text"):
            events.extend(("text_start", "text_delta"))
            if stop != "error":
                events.append("text_end")
    events.append("error" if stop in ("error", "aborted") else "done")
    trace = (["payload"] if posts else []) + [f"response:{status}"] * posts
    trace.extend("event:" + event for event in events)

    raw = None
    response_id = None
    route = case["route"]
    if status == 200 and posts:
        if route == "chat" and "streamError" not in case:
            raw = case.get("finish")
            response_id = "fixture-chat"
        elif route == "responses":
            if "streamError" in case:
                raw = "failed" if case.get("failed") else None
                response_id = "fixture-start"
            else:
                raw = "incomplete" + (f".{case['finish']}" if case.get("finish") else "")
                response_id = "fixture-terminal"
        elif route == "bedrock":
            raw = case.get("finish")
    return stop, events, posts, trace, raw, response_id


def compare_request(check, post, case, route, runtime):
    label = f"{runtime} {case['id']}"
    check(post["method"], "POST", label + " method")
    check(post["path"], "/" + case["id"] + route["path"], label + " selected model endpoint")
    auth = "Bearer " + TOKEN if route["auth"] == "authorization" else TOKEN
    check(post["headers"].get(route["auth"]), [auth], label + " credential")
    body = dict(post["body"])
    limit = body
    for key in route["limit"].split("."):
        limit = limit.get(key, {}) if isinstance(limit, dict) else None
    check(limit, 64, label + " requested output limit")
    if case["route"] not in {"google", "bedrock"}:
        check(body.get("model"), route["model"], label + " requested model")
        check(body.get("stream"), True, label + " enables streaming")

    # The two SDKs use these equivalent one-text encodings on these two wires.
    # Assert the exact original form before comparing the remaining body.
    if case["route"] == "responses":
        content = [{"type": "input_text", "text": "Continue"}] if runtime == "Pi" else "Continue"
        check(body["input"], [{"role": "user", "content": content}], label + " input representation")
        body["input"] = [{"role": "user", "content": "Continue"}]
    elif case["route"] == "anthropic":
        content = "Continue" if runtime == "Pi" else [{"type": "text", "text": "Continue"}]
        check(body["messages"], [{"role": "user", "content": content}], label + " input representation")
        body["messages"] = [{"role": "user", "content": "Continue"}]
    return body


def expected_cause(case, stop):
    if stop == "aborted":
        return "Cancelled"
    if stop != "error":
        return None
    status = case.get("status", 200)
    if status == 200:
        return "Stream"
    if case["id"] == "google-400-auth":
        return "Auth"
    if status == 429 and case["route"] != "bedrock":
        return "RateLimit"
    return "Provider"


def compare(fixture, pi, rust, pi_http, rust_http, pi_closed, rust_closed, *, published=True, wire_only=False):
    check = Checks()
    if not wire_only:
        compare_public(check, fixture, pi, rust["public"], published=published)
    ids = [case["id"] for case in fixture["wire"]]
    check([row["id"] for row in pi["rows"]], ids, "Pi provider case order")
    check([row["id"] for row in rust["rows"]], ids, "Rust provider case order")
    held = {case["id"]: True for case in fixture["wire"] if case.get("cancel") == "delta"}
    check(pi_closed, held, "Pi cancellation closes the streaming connection")
    check(rust_closed, pi_closed, "Rust cancellation closes the streaming connection")
    if any([row["id"] for row in data["rows"]] != ids for data in (pi, rust)):
        return {"checks": check.count, "differences": check.differences}
    by_id = {key: Counter(post["id"] for post in posts) for key, posts in (("Pi", pi_http), ("Rust", rust_http))}
    for case, left, right in zip(fixture["wire"], pi["rows"], rust["rows"], strict=True):
        name, route = case["id"], fixture["routes"][case["route"]]
        stop, events, posts, trace, raw, response_id = exchange(case)
        bodies = {}
        if not published:
            check(right["retryable"], left["retryable"], name + " retry decision (Rust vs Pi)")
        for runtime, row, captured in (("Pi", left, pi_http), ("Rust", right, rust_http)):
            label = f"{runtime} {name}"
            paired = runtime == "Rust"
            overflow = case.get("overflow", False)
            recoverable = case.get("recoverable", False)
            if paired:
                overflow = case.get("rustOverflow", overflow)
                recoverable = case.get("rustRecoverable", recoverable)
            check(row["overflow"], overflow, label + " overflow")
            check(row["withoutWindow"], overflow and stop == "error", label + " overflow without window")
            check(row["recoverable"], recoverable, label + " recoverable length")
            check(row["stop"], stop, label + " stop")
            check(row["events"], events, label + " events")
            check(row["trace"], trace, label + " callbacks and terminal")
            check(row["rawStop"], raw, label + " raw stop")
            check(row["responseId"], response_id, label + " response ID")
            check(row["text"], "frag" if case.get("text") else "", label + " partial text")
            check(row["usage"], case.get("usage", [0, 0, 0, 0]), label + " usage buckets")
            check(len(row["payload"]), int(posts > 0), label + " payload callback count")
            check(by_id[runtime].pop(name, 0), posts, label + " actual POST count")
            bodies[runtime] = [compare_request(check, post, case, route, runtime)
                               for post in captured if post["id"] == name]

            retryable = name in {"chat-413-rate-veto", "chat-429-rate", "chat-sse-rate"}
            if paired:
                # The Smithy cause retains its numeric status. Pi's generic
                # assistant retry classifier sees the formatted service text.
                retryable |= name == "bedrock-429-throttle"
            if published or paired:
                check(row["retryable"], retryable, label + " whole-call retry decision")
            identity = [case["provider"], route["model"]]
            if paired and "retries" in case:
                check(row.get("preparedRoute"), identity, label + " prepared route identity")
                check([row["provider"], row["model"]], ["", ""], label + " raw attempt partial identity")
                check(row["attempts"], [["error"]] * posts, label + " one terminal per attempt")
            else:
                check([row["provider"], row["model"]], identity, label + " returned identity")
            if paired:
                check(row["reported"], "usage" in case, label + " reported usage")
                check(row["category"], expected_cause(case, stop), label + " typed failure cause")
            if case.get("redacted"):
                exposed = (row["errorMessage"] or "") + (row.get("cause") or "")
                check(PRIVATE in exposed, not paired, label + " diagnostic visibility")
            if case.get("quota"):
                check("quota" in (row["errorMessage"] or ""), True, label + " quota signal")
        check(bodies["Rust"], bodies["Pi"], f"{name} complete normalized wire bodies")

    check(dict(by_id["Pi"]), {}, "Pi unexpected request IDs")
    check(dict(by_id["Rust"]), {}, "Rust unexpected request IDs")
    return {"checks": check.count, "differences": check.differences}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument("--snapshot", type=Path, help="frozen Pi 1.6.1 release")
    target.add_argument("--source-build", type=Path, help="prepared Pi source build")
    parser.add_argument("--rust-executable", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    ns = parser.parse_args(argv)
    try:
        fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
        if ns.source_build:
            install = ns.source_build.resolve(strict=True)
            baseline = verify_build(install)
        else:
            snapshot = ns.snapshot.resolve(strict=True)
            install = snapshot.parent
            baseline = pin(snapshot, fixture)
        executable = ns.rust_executable.resolve(strict=True)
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
            "rustExecutableSha256": file_hash(executable), "publicCases": len(fixture["diagnostics"]) + len(fixture["usage"]),
            "patterns": {"pi": len(pi["patterns"]["expressions"]), "rust": len(rust["public"]["patterns"]["expressions"])},
            "requestCases": len(fixture["wire"]), "requests": {"pi": len(pi_http), "rust": len(rust_http)},
            **compare(fixture, pi, rust, pi_http, rust_http, pi_closed, rust_closed, published=not ns.source_build),
        }
        record(ns.output / "report.json", result)
        print(json.dumps({key: result[key] for key in ("publicCases", "requestCases", "requests", "checks")}
                         | {"differences": len(result["differences"]), "report": str(ns.output / "report.json")}))
        return int(bool(result["differences"]))
    except (ValueError, OSError, AssertionError, subprocess.SubprocessError) as exc:
        parser.exit(2, f"overflow: {exc}\n")


if __name__ == "__main__":
    raise SystemExit(main())
