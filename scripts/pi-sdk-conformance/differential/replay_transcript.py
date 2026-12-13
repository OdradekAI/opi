"""Replay the same transcripts through the published Pi SDK and public Rust Models."""

from __future__ import annotations

import argparse
from copy import deepcopy
import csv
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import platform
import re
import subprocess
from threading import Thread

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from replay_builtin_routes import chat_reply
from replay_entry_behavior import record
from replay_telemetry import require, verify_baseline

FIXTURE = FIXTURE_DIR / "transcript.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/observe_transcript.mjs"
TEST = "paired_transcript::observe_pi_1_6_1_transcript"
ENTRIES = ("utils/transcript", "utils/text", "api/transform-messages")
ROUTES = {
    "chat": ("openai-completions", "gpt-4o-mini", "/v1/chat/completions"),
    "responses": ("openai-responses", "gpt-4o-mini", "/v1/responses"),
    "anthropic": ("anthropic-messages", "claude-sonnet-4-5", "/v1/messages?beta=true"),
    "gemini": ("google-generative-ai", "gemini-3-pro-preview", "/v1/models/{model}:streamGenerateContent?alt=sse"),
}
SOURCES = tuple(f"packages/ai/src/{entry}.ts" for entry in (*ENTRIES, "types",
    "api/openai-completions", "api/openai-responses", "api/openai-responses-shared",
    "api/openai-codex-responses", "api/anthropic-messages", "api/google-shared")) + tuple(
    f"packages/ai/test/{name}.test.ts" for name in ("text", "system-message-replay",
        "transcript-tool-changes", "transform-messages-cross-model-thinking",
        "transform-messages-copilot-openai-to-anthropic")
)
DIST = tuple(("ai", f"{entry}.{ext}") for entry in ENTRIES for ext in ("js", "d.ts"))


def route(case):
    api, default, suffix = ROUTES[case["route"]]
    model = case.get("model", default)
    return api, model, "/" + case["id"] + suffix.format(model=model)


class Peer(ThreadingHTTPServer):
    def __init__(self, cases):
        super().__init__(("127.0.0.1", 0), Handler)
        self.cases = {case["id"]: route(case)[:2] for case in cases}
        self.requests = []


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        case = self.path.split("/")[1]
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        self.server.requests.append({
            "case": case, "method": self.command, "path": self.path,
            "headers": {name.lower(): self.headers.get_all(name) for name in self.headers.keys()}, "body": body,
        })
        if case not in self.server.cases:
            self.send_error(404)
            return
        media_type, body = chat_reply(*self.server.cases[case])
        self.send_response(200)
        self.send_header("Content-Type", media_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.server.requests.append({"case": self.path.split("/")[1], "method": self.command, "path": self.path})
        self.send_error(405)


def observe(cases, command, env, output, runtime):
    with Peer(cases) as peer, ThreadContext(peer):
        origin = f"http://127.0.0.1:{peer.server_port}"
        child_env = dict(env, OPI_TRANSCRIPT_FIXTURE=str(FIXTURE), OPI_TRANSCRIPT_PEER=origin)
        arguments = [*command, origin] if runtime == "pi" else command
        child = subprocess.run(arguments, cwd=REPO_ROOT, env=child_env, capture_output=True, timeout=90)
    (output / f"{runtime}.stdout").write_bytes(child.stdout)
    (output / f"{runtime}.stderr").write_bytes(child.stderr)
    record(output / f"{runtime}-http.json", peer.requests)
    require(child.returncode, 0, f"{runtime} exit (see {output})")
    stdout = child.stdout.decode("utf-8")
    if runtime == "rust":
        require(len(re.findall(r"^test result: ok\. 1 passed;", stdout, re.M)), 1, "executed Rust test")
        stdout, = re.findall(r"TRANSCRIPT (\{[^\r\n]+\})", stdout)
    observation = json.loads(stdout)
    record(output / f"{runtime}-public.json", observation)
    return observation, peer.requests


class ThreadContext:
    def __init__(self, peer):
        self.peer = peer
        self.thread = Thread(target=peer.serve_forever)

    def __enter__(self):
        self.thread.start()

    def __exit__(self, *_):
        self.peer.shutdown()
        self.thread.join()


def exported_symbols():
    path = REPO_ROOT / "docs/iterations/opi-agent-pi-1-6-1/evidence/pi-1.6.1-entry-map-verified.tsv"
    with path.open(encoding="utf-8", newline="") as rows:
        return {
            row["export"][2:]: sorted(row["observed_npm_runtime_symbols"].split(", "))
            for row in csv.DictReader(rows, delimiter="\t")
            if row["package"] == "@earendil-works/pi-ai" and row["export"][2:] in ENTRIES
        }


def correlate_ids(rows, call_key, result_key):
    """Assign labels in call order, preserving unknown IDs and repeated associations."""
    labels = {}
    for call, result, row in rows:
        if call:
            identifier = row[call_key]
            row[call_key] = ["call", labels.setdefault(identifier, len(labels))]
        if result:
            identifier = row[result_key]
            row[result_key] = ["call", labels[identifier]] if identifier in labels else ["unmatched", identifier]
    return list(labels)


def public_projection(rows, case, runtime, check):
    rows = deepcopy(rows)
    associations = []
    for row in rows:
        if row["role"] == "assistant":
            associations.extend((True, False, block) for block in row["content"] if block["type"] == "toolCall")
        if row["role"] == "toolResult":
            associations.append((False, True, row))
            if row["timestamp"] == "synthetic":
                if runtime == "pi":
                    check(case, "Pi missing result wording", row["content"], [{"type": "text", "text": "No result provided"}])
                else:
                    check(case, "Rust unknown execution effect", "execution effect is unknown" in row["content"][0]["text"], True)
                row["content"] = [{"type": "text", "text": "<missing result>"}]
    ids = correlate_ids(associations, "id", "toolCallId")
    if runtime == "pi" and case.startswith("foreign-"):
        check(case, "Pi public ID callback", ids, ["wire_shared|fc_a", "wire_shared|fc_b"])
    if case == "anthropic-no-initial-tools" and runtime == "pi":
        check(case, "Pi keeps empty assistant in the utility result",
              [row["content"] for row in rows if row["role"] == "assistant"], [[]])
        rows = [row for row in rows if row["role"] != "assistant" or row["content"]]
    return rows


def wire_body(spec, request, runtime, check):
    """Normalize only the reviewed wire representations, keeping message and block order."""
    case = spec["id"]
    body = deepcopy(request["body"])
    route_kind = spec["route"]
    if route_kind == "responses":
        for item in body["input"]:
            if item.get("role") == "user" and isinstance(item["content"], str):
                item["content"] = [{"type": "input_text", "text": item["content"]}]
            if item.get("type") == "message" and item.get("role") == "assistant":
                expected = "msg_pi_1" if runtime == "pi" else None
                check(case, f"{runtime} generated Responses text ID", item.pop("id", None), expected)
    if route_kind == "anthropic":
        expected_beta = ["inline-tools-2026-09-15"] if case in ("anthropic-native", "foreign-anthropic") else None
        check(case, f"{runtime} inline-tool beta", request["headers"].get("anthropic-beta"), expected_beta)
        check(case, f"{runtime} Anthropic version", request["headers"].get("anthropic-version"), ["2023-06-01"])
        tools = body.get("tools", [])[:]
        associations = []
        for message in body["messages"]:
            if message["role"] == "user" and isinstance(message["content"], str):
                message["content"] = [{"type": "text", "text": message["content"]}]
            for block in message["content"]:
                kind = block["type"]
                if kind == "tool_addition":
                    tools.append(block["tool"]["definition"])
                if kind in ("tool_use", "tool_result"):
                    associations.append((kind == "tool_use", kind == "tool_result", block))
        if case == "foreign-anthropic":
            ids = correlate_ids(associations, "id", "tool_use_id")
            check(case, f"{runtime} Anthropic distinct valid IDs",
                  len(ids) == 2 and all(re.fullmatch(r"[A-Za-z0-9_-]{1,64}", identifier) for identifier in ids), True)
        for tool in tools:
            schema = tool["input_schema"]
            if schema.get("required") == []:
                del schema["required"]
    if case == "missing-chat":
        for message in body["messages"]:
            if message["role"] == "tool":
                if runtime == "pi":
                    check(case, "Pi missing result on the wire", message["content"], "No result provided")
                else:
                    check(case, "Rust missing result on the wire",
                          message["content"].startswith("[tool_error] Result unavailable:") and
                          "execution effect is unknown" in message["content"], True)
                message["content"] = "<missing result>"
    return body


def compare(fixture, pi, rust, pi_http, rust_http):
    """Compare actual observations. Each tolerated representation has its own assertion."""
    cases = fixture["cases"]
    require(pi["exports"], exported_symbols(), "exact public exports")
    for runtime, data in (("pi", pi), ("rust", rust)):
        require([row["id"] for row in data["rows"]], [case["id"] for case in cases], f"{runtime} case order")
    differences = []

    def check(case, field, actual, expected):
        if type(actual) is not type(expected) or actual != expected:
            differences.append({"case": case, "field": field, "actual": actual, "expected": expected})

    public = ("initial", "getInitial", "empty", "normalized", "withoutHead", "currentTools", "declaredTools", "current",
              "noHeadCurrent", "noHeadCollapsed", "prompt", "collapsed", "resolveNative", "resolveCollapse",
              "declaration", "equal", "different", "delta", "nonAdditive", "redefined", "repeated",
              "splits", "errorImages", "noSplit")
    for field in public:
        check("public converters", field, rust["recall"].get(field), pi["recall"][field])
    for field in ("input", "assistant", "head", "update"):
        check("text helpers", field, rust["recall"]["text"][field], pi["recall"]["text"][field])
    check("public converters", "Pi reordered-schema equality", pi["recall"]["reorderedSchema"], False)
    check("public converters", "Rust reordered-schema equality", rust["recall"]["reorderedSchema"], True)
    check("public converters", "original first system timestamp", pi["recall"]["noHeadCurrent"]["timestamp"], 2)
    check("public converters", "none/additions/changes folded systems",
          [pi["recall"]["splits"][support]["foldedSystemMessages"] for support in ("none", "additions", "changes")], [4, 3, 0])
    check("public converters", "explicit reassignment versus same definition",
          pi["recall"]["repeated"], {"nonAdditive": True, "redefined": False})
    check("public converters", "JS null content", pi["recall"]["nullContent"], [])
    check("text helpers", "JS UTF-16 slice/owned result", pi["recall"]["text"]["owned"], "😀中")
    check("text helpers", "explicit separator", pi["recall"]["text"]["separator"], "one | two")

    rejected = {
        "strict-temporal": ("Config", "3 mid-conversation system message(s)"),
        "strict-additions": ("Config", "1 mid-conversation system message(s)"),
        "strict-notice-removal": ("Config", "1 mid-conversation system message(s)"),
        "strict-thinking": ("Config", "dropped 2 thinking blocks"),
        "strict-missing": ("Config", "unknown execution effect"),
        "strict-images": ("Capability", "does not support image input"),
        "anthropic-text-only": ("Capability", "does not support image input"),
        "strict-aborted": ("Config", "omitted failed assistant turn"),
        "orphan-result": ("Config", "does not belong to any open tool-call batch"),
        "duplicate-id": ("Config", "duplicate tool call id"),
    }
    for runtime, data, requests in (("pi", pi, pi_http), ("rust", rust, rust_http)):
        expected = [case["id"] for case in cases if runtime == "pi" or not case.get("rejected")]
        check(runtime, "requests in case order", [req["case"] for req in requests], expected)
        by_id = {req["case"]: req for req in requests}
        for spec, row in zip(cases, data["rows"], strict=True):
            key = spec["id"]
            check(key, f"{runtime} canonical buffer", row["sourceUnchanged"], True)
            if runtime == "rust" and spec.get("rejected"):
                category, error = rejected[key]
                check(key, "preflight stages", row["stages"], [])
                check(key, "preflight category", row["category"], category)
                check(key, "preflight reason", error in (row.get("error") or ""), True)
                check(key, "preflight events", row["events"], ["error"])
                check(key, "preflight result", row["stop"], "error")
                continue
            check(key, f"{runtime} terminal", row["stop"], "stop")
            check(key, f"{runtime} event order", row["events"], ["start", "text_start", "text_delta", "text_end", "done"])
            stages = ["auth", "payload"]
            if spec["route"] != "gemini":
                stages.append("response")
            check(key, f"{runtime} hooks", row["stages"], stages)
            if key not in by_id:
                continue
            request = by_id[key]
            check(key, f"{runtime} wire path", request["path"], route(spec)[2])
            check(key, f"{runtime} verb", request["method"], "POST")
            name, credential = {
                "anthropic": ("x-api-key", "synthetic-transcript"),
                "gemini": ("x-goog-api-key", "synthetic-transcript"),
            }.get(spec["route"], ("authorization", "Bearer synthetic-transcript"))
            check(key, f"{runtime} auth header", request["headers"].get(name), [credential])

    pi_wires = {req["case"]: req for req in pi_http}
    rust_wires = {req["case"]: req for req in rust_http}
    for spec, left, right in zip(cases, pi["rows"], rust["rows"], strict=True):
        key = spec["id"]
        if key in ("orphan-result", "duplicate-id"):
            check(key, "association rejected in public replay", rejected[key][1] in right["replay"].get("error", ""), True)
        else:
            check(key, "projected message history",
                  public_projection(right["replay"]["messages"], key, "rust", check),
                  public_projection(left["projected"], key, "pi", check))
        if key == "strict-images":
            check(key, "explicit replay image loss", "3 image block(s)" in (right["strictReplay"] or ""), True)
        if key not in rust_wires or key not in pi_wires:
            continue
        check(key, "result text", right["text"], left["text"])
        check(key, "actual JSON body", wire_body(spec, rust_wires[key], "rust", check),
              wire_body(spec, pi_wires[key], "pi", check))
    check("chat-additions", "affected prefix only", rust["rows"][1]["projection"]["temporal"]["affectedRanges"],
          [{"start": 0, "end": 5}])
    return differences


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    ns = parser.parse_args(argv)
    try:
        baseline = verify_baseline(ns.snapshot.resolve(), SOURCES, DIST)
        executable = ns.rust_executable.resolve(strict=True)
        fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
        ns.output.mkdir(parents=True, exist_ok=False)
        env = runtime_environment()
        pi, pi_http = observe(fixture["cases"], [
            "node", "--experimental-import-meta-resolve", str(OBSERVER), str(ns.snapshot.resolve()), str(FIXTURE),
        ], env, ns.output, "pi")
        rust, rust_http = observe(fixture["cases"], [
            str(executable), "--ignored", "--exact", TEST, "--nocapture", "--test-threads=1",
        ], env, ns.output, "rust")
        differences = compare(fixture, pi, rust, pi_http, rust_http)
        result = {
            "baseline": baseline, "platform": platform.platform(), "fixtureSha256": file_hash(FIXTURE),
            "rustExecutableSha256": file_hash(executable), "cases": len(fixture["cases"]),
            "requests": {"pi": len(pi_http), "rust": len(rust_http)}, "differences": differences,
        }
        record(ns.output / "report.json", result)
        print(json.dumps({**result, "baseline": baseline["revision"], "differences": len(differences),
                          "report": str(ns.output / "report.json")}))
        return int(bool(differences))
    except (ValueError, OSError, AssertionError, subprocess.SubprocessError) as exc:
        parser.exit(2, f"transcript: {exc}\n")


if __name__ == "__main__":
    raise SystemExit(main())
