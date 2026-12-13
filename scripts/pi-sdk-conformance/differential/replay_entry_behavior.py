"""Pair Pi 1.6.1's published compatibility and utility entries with public Rust calls."""

from __future__ import annotations

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import platform
import re
import subprocess
from threading import Thread

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from replay_builtin_routes import chat_reply
from replay_models_dispatch import sse as dispatch_sse
from replay_radius_callback import page_text
from replay_telemetry import require, verify_baseline


TEST = "paired_entry_behavior::observe_pi_1_6_1_entry_behavior"
FIXTURE = FIXTURE_DIR / "entry-behavior.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/observe_entry_behavior.mjs"
UTILITIES = (
    "utils/identity", "utils/oauth-page", "utils/openrouter-finish-reason",
    "utils/sanitize-unicode", "utils/sleep", "utils/version",
)
MODULES = (
    "index", "compat", "legacy-api-aliases", "env-api-keys", "models", "providers/all",
    "api/openai-completions", "api/openai-completions.lazy", "api/openai-responses",
    "api/anthropic-messages", "api/google-generative-ai", "utils/retry", *UTILITIES,
)
SOURCES = tuple(f"packages/ai/src/{name}.ts" for name in MODULES) + (
    "packages/ai/test/openai-completions-raw-stop-reason.test.ts",
)
DIST = tuple(("ai", f"{name}.{ext}") for name in ("index", "compat", *UTILITIES) for ext in ("js", "d.ts"))
IDENTITY_HEADERS = (
    "user-agent", "http-referer", "x-openrouter-title", "x-openrouter-categories",
    "x-billing-invoke-origin", "x-opencode-client", "x-opencode-session", "x-title",
)


def frame(payload):
    return f"data: {json.dumps(payload, ensure_ascii=True, separators=(',', ':'))}\n\n"


def stream_reply(case):
    if case.get("wire") == "openai-responses":
        return dispatch_sse("gpt-4o-mini", True).encode("utf-8")
    if case.get("wire") in ("anthropic-messages", "google-generative-ai"):
        return chat_reply(case["wire"], case["model"])[1]

    def chunk(delta, finish=None, **extension):
        return frame({
            "id": "entry-response", "model": "gpt-4o-mini",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish, **extension}],
        })

    text = case.get("text", "" if "stop" in case else "ok")
    content = {"content": text} if text else {}
    if "reasoning" in case:
        content["reasoning_content"] = case["reasoning"]
    if case.get("tool"):
        content["tool_calls"] = [{
            "index": 0, "id": "call_entry", "type": "function",
            "function": {"name": "fixture_tool", "arguments": '{"value":1}'},
        }]
    reason = case.get("finish", "stop")
    extension = {"native_finish_reason": case["native"]} if "native" in case else {}
    frames = [chunk(content)] if content else []
    if case.get("splitFinish"):
        frames.append(chunk({}, **extension))
        extension = {}
    frames.append(chunk({}, reason, **extension))
    if case.get("repeatFinish"):
        frames.append(chunk({}, reason))
    return ("".join(frames) + "data: [DONE]\n\n").encode("utf-8")


class Peer(ThreadingHTTPServer):
    def __init__(self, cases):
        super().__init__(("127.0.0.1", 0), Handler)
        self.cases = {wire_path(case): case for case in cases}
        self.requests = []


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = self.rfile.read(int(self.headers["content-length"]))
        self.server.requests.append({
            "method": self.command, "path": self.path,
            "headers": {name.lower(): self.headers.get_all(name) for name in self.headers.keys()},
            "body": json.loads(body),
        })
        case = self.server.cases.get(self.path)
        if case is None:
            self.send_error(404)
            return
        body = stream_reply(case)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def record(path, value):
    path.write_text(json.dumps(value, ensure_ascii=True, indent=2) + "\n", encoding="utf-8")


def wire_path(case):
    operation = {
        "openai-responses": "responses",
        # Messages appends its versioned route to the fixture's /v1 mount.
        "anthropic-messages": "v1/messages?beta=true",
        "google-generative-ai": f"models/{case.get('model')}:streamGenerateContent?alt=sse",
    }.get(case.get("wire"), "chat/completions")
    return f"/{case['id']}/v1/{operation}"


def run(command, env, output, name):
    completed = subprocess.run(command, cwd=REPO_ROOT, env=env, capture_output=True, timeout=60)
    (output / f"{name}.stdout").write_bytes(completed.stdout)
    (output / f"{name}.stderr").write_bytes(completed.stderr)
    require(completed.returncode, 0, f"{name} exit (see {output})")
    stdout = completed.stdout.decode("utf-8")
    if name == "rust":
        require(len(re.findall(r"^test result: ok\. 1 passed;", stdout, re.M)), 1, "executed Rust test")
        observation, = re.findall(r"ENTRY_BEHAVIOR (\{[^\r\n]+\})", stdout)
    else:
        observation = stdout
    return json.loads(observation)


def read_symbols():
    import csv

    path = REPO_ROOT / "docs/iterations/opi-agent-pi-1-6-1/evidence/pi-1.6.1-entry-map-verified.tsv"
    names = {"/" + entry for entry in ("compat", *UTILITIES)}
    with path.open(encoding="utf-8", newline="") as lines:
        return {
            row["export"][2:]: row["observed_npm_runtime_symbols"].split(", ")
            for row in csv.DictReader(lines, delimiter="\t")
            if row["package"] == "@earendil-works/pi-ai" and row["export"][1:] in names
        }


def sent_identity(wire):
    return {name: wire["headers"][name] for name in IDENTITY_HEADERS if name in wire["headers"]}


def compare(cases, pi, rust, requests):
    differences, retained = [], []

    def check(case, field, actual, expected):
        if actual != expected:
            differences.append({"case": case, "field": field, "actual": actual, "expected": expected})

    expected_ids = [case["id"] for case in cases]
    check("inventory", "exports", pi["exports"], {name: sorted(values) for name, values in read_symbols().items()})
    check("inventory", "static-chat", pi["inventory"], rust["inventory"])
    check("sleep", "waits", pi["sleep"], {"completed": True, "preCancelled": True, "midCancelled": True})
    check("sleep", "paired", rust["sleep"], pi["sleep"])
    check("inventory", "version", pi["version"], "1.6.1")
    sdk_version = re.search(r'^version = "([^"]+)"$', (REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8"), re.M)[1]
    check("inventory", "Rust version from workspace manifest", rust["version"], sdk_version)
    retained.append({"case": "version", "pi": pi["version"], "rust": rust["version"]})
    expected_pages = {
        "success": ("Authentication successful", '登录 <complete> & \'quoted\' "text"', None),
        "error": ("Authentication failed", '登录 <failed> & \'quoted\' "text"', "detail <sample>\nnext line"),
        "emptyDetails": ("Authentication failed", "no details", None),
    }
    for page, (heading, message, detail) in expected_pages.items():
        for runtime, observations in (("pi", pi), ("rust", rust)):
            body = observations.get("pages", {}).get(page, "")
            check(page, f"{runtime} OAuth page",
                  page_text(body), {"title": heading, "heading": heading, "message": message, "details": detail})
            if page != "emptyDetails":
                check(page, f"{runtime} HTML entities",
                      all(entity in body for entity in ("&lt;", "&gt;", "&amp;", "&#39;", "&quot;")), True)
    identity = rust.get("identity", {})
    check("identity", "provider header mapping", identity.get("targets"), pi["identity"]["targets"])
    check("identity", "overlay attribution clear", identity.get("combined"),
          {"userAgent": "opi-ai", "version": "custom-version", "headers": [["User-Agent", "opi-ai"]]})
    check("identity", "hostname match", identity.get("pathLookalike"), [])
    check("identity", "detailed SDK version",
          identity.get("defaultUserAgent", "").startswith(f"opi-ai/{sdk_version} ("), True)
    for runtime, observation in (("pi", pi), ("rust", rust)):
        require([row["id"] for row in observation["rows"]], expected_ids, f"{runtime} ordered cases")
    remaining = {runtime: list(rows) for runtime, rows in requests.items()}

    for case, pi_row, rust_row in zip(cases, pi["rows"], rust["rows"], strict=True):
        key = case["id"]
        wire = case.get("wire")
        expected_path = wire_path(case)
        wires = {}
        for runtime in ("pi", "rust"):
            skip = runtime == "rust" and (case.get("invalidUtf16") or key == "compat-unregistered")
            if skip:
                continue
            require(bool(remaining[runtime]), True, f"{runtime} {key} observed POST")
            request = remaining[runtime].pop(0)
            wires[runtime] = request
            check(key, f"{runtime} endpoint", [request["method"], request["path"]], ["POST", expected_path])
            credential = "synthetic-explicit" if case.get("auth") == "explicit" else "synthetic-ambient"
            auth_header, auth_value = {
                "anthropic-messages": ("x-api-key", credential),
                "google-generative-ai": ("x-goog-api-key", credential),
            }.get(wire, ("authorization", f"Bearer {credential}"))
            check(key, f"{runtime} authorization", request["headers"].get(auth_header), [auth_value])
            prompt = pi["unicode"].get(key, "entry probe")
            body = request["body"]
            if wire == "openai-responses":
                content = [{"type": "input_text", "text": prompt}] if runtime == "pi" else prompt
                check(key, f"{runtime} projection", body,
                      {"stream": True, "model": "gpt-4o-mini", "max_output_tokens": 256,
                       "store": False, "input": [{"role": "user", "content": content}]})
                continue
            if wire == "anthropic-messages":
                content = prompt if runtime == "pi" else [{"type": "text", "text": prompt}]
                check(key, f"{runtime} projection", body,
                      {"model": case["model"], "max_tokens": 256, "stream": True,
                       "messages": [{"role": "user", "content": content}]})
                continue
            if wire == "google-generative-ai":
                check(key, f"{runtime} projection", body, {
                    "generationConfig": {"maxOutputTokens": 256},
                    "contents": [{"role": "user", "parts": [{"text": prompt}]}],
                })
                continue
            check(key, f"{runtime} body", body,
                  {"stream": True, "model": "gpt-4o-mini", "max_tokens": 256,
                "stream_options": {"include_usage": True}, "messages": [{"role": "user", "content": prompt}]})
        if case.get("invalidUtf16"):
            check(key, "Rust UTF-16 boundary", rust_row.get("boundary"), "utf16")
            retained.append({"case": key, "pi": "sanitized before sending", "rust": "invalid UTF-16 rejected before SDK"})
            continue
        if key == "compat-unregistered":
            check(key, "Rust scoped route", [rust_row["result"]["stop"], rust_row["order"]], ["error", []])
            check(key, "Pi compatibility fallback", pi_row["result"]["stop"], "stop")
            retained.append({"case": key, "pi": "legacy API fallback sent a request", "rust": rust_row["failureKind"]})
            continue
        result = pi_row["result"]
        raw_stop = {"openai-responses": "completed", "anthropic-messages": "end_turn",
                    "google-generative-ai": "STOP"}.get(wire, "stop")
        check(key, "Pi finish contract", [result["stop"], result["rawStop"], result["retry"]],
              [case.get("stop", "stop"), case.get("rawStop", raw_stop),
               "transient" if case.get("retry") else "terminal" if case.get("stop") == "error" else "valid"])
        for name in ("stop", "responseId", "rawStop", "retry", "text", "reasoning", "tools"):
            check(key, name, rust_row["result"][name], result[name])
        check(key, "events", rust_row["events"], pi_row["events"])
        check(key, "callbacks", rust_row["order"], pi_row["order"])
        check(key, "callback start", pi_row["order"][:2],
              ["payload", "raw"] if wire == "google-generative-ai" else ["payload", "response"])
        check(key, "terminal count", sum(event in ("done", "error") for event in pi_row["events"]), 1)
        if result["stop"] == "error":
            check(key, "typed error", rust_row["failureKind"], "Stream")
            retained.append({"case": key, "field": "error detail", "pi": result["error"], "rust": rust_row["result"]["error"]})
        if key.startswith("identity-"):
            left = sent_identity(wires["pi"])
            right = sent_identity(wires["rust"])
            expected = dict(left)
            if key in ("identity-default", "identity-short"):
                if key == "identity-default":
                    check(key, "Pi default", left["user-agent"], [pi["identity"]["defaultUserAgent"]])
                    expected.pop("user-agent")
                else:
                    check(key, "Pi short", left["user-agent"], ["pi"])
                    expected["user-agent"] = ["opi-ai"]
                retained.append({"case": key, "field": "client identity defaults and branding",
                                 "pi": left, "rust": right})
            check(key, "actual client headers", right, expected)
        if wire == "openai-responses":
            retained.append({"case": key, "field": "Responses singleton encodings",
                             "pi": wires["pi"]["body"]["input"], "rust": wires["rust"]["body"]["input"]})
        if wire == "anthropic-messages":
            retained.append({"case": key, "field": "Messages singleton encodings",
                             "pi": wires["pi"]["body"]["messages"], "rust": wires["rust"]["body"]["messages"]})
    for name, trailing in remaining.items():
        check("wire", f"{name} extra requests", trailing, [])
    return differences, retained


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", required=True, type=Path)
    parser.add_argument("--rust-executable", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args(argv)
    try:
        snapshot = args.snapshot.resolve(strict=True)
        baseline = verify_baseline(snapshot, SOURCES, DIST)
        executable = args.rust_executable.resolve(strict=True)
    except (OSError, ValueError) as error:
        parser.error(str(error))
    output = args.output.resolve()
    output.mkdir()
    cases = json.loads(FIXTURE.read_bytes())["cases"]
    peer = Peer(cases)
    serving = Thread(target=peer.serve_forever, daemon=True)
    serving.start()
    origin = f"http://127.0.0.1:{peer.server_port}"
    env = runtime_environment()
    commands = {
        "pi": ["node", "--experimental-import-meta-resolve", str(OBSERVER), str(snapshot), str(FIXTURE), origin],
        "rust": [str(executable), TEST, "--exact", "--ignored", "--nocapture", "--test-threads=1"],
    }
    requests = {}
    observations = {}
    digest = file_hash(executable)
    try:
        for runtime, command in commands.items():
            observations[runtime] = run(command, env | {"OPI_ENTRY_FIXTURE": str(FIXTURE), "OPI_ENTRY_PEER": origin},
                                        output, runtime)
            requests[runtime] = peer.requests[:]
            peer.requests.clear()
            record(output / f"{runtime}.json", observations[runtime])
            record(output / f"{runtime}-wire.json", requests[runtime])
    finally:
        peer.shutdown()
        serving.join()
        peer.server_close()
    require(file_hash(executable), digest, "unchanged executable")
    differences, retained = compare(cases, observations["pi"], observations["rust"], requests)
    record(output / "report.json", {
        "baseline": baseline, "platform": platform.platform(), "commands": commands,
        "candidate": {"path": str(executable), "sha256": digest, "lockSha256": file_hash(REPO_ROOT / "Cargo.lock")},
        "sourceInputs": {file.name: file_hash(file) for file in (
            FIXTURE, OBSERVER, Path(__file__), FIXTURE.with_name("entry-behavior-types.mts"),
            *(Path(__file__).with_name(name) for name in (
                "common.py", "replay_models_dispatch.py", "replay_builtin_routes.py", "replay_radius_callback.py",
                "replay_telemetry.py",
            )),
        )},
        "logs": {file.name: file_hash(file) for file in sorted(output.iterdir())},
        "cases": len(cases), "requests": {key: len(value) for key, value in requests.items()},
        "differences": differences, "retained": retained,
    })
    print(f"{len(cases)} cases, {len(requests['pi'])} Pi and {len(requests['rust'])} Rust POSTs, "
          f"{len(differences)} differences")
    return int(bool(differences))


if __name__ == "__main__":
    raise SystemExit(main())
