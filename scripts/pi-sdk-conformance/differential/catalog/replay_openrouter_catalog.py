"""Compare Pi 1.6.1 and opi OpenRouter account catalogs using synthetic keys."""

from __future__ import annotations

import argparse
from collections import deque
from contextlib import contextmanager
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
from pathlib import Path
import platform
import socket
import subprocess
import sys
import threading
from urllib.parse import parse_qs, urlsplit

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash, runtime_environment
from catalog.replay_remote_catalog import ETAG, HERE, NEW, OLD, SOURCES as REMOTE_SOURCES, chat, product_library, write
from auth.replay_radius_profile import PRODUCT_ARCHIVE, PRODUCT_LOCK
from lifecycle.replay_telemetry import require, verify_baseline


DRIVER = "remote_catalog::openrouter::tests::observe_openrouter_catalog"
SOURCES = (*REMOTE_SOURCES,
    "packages/coding-agent/src/core/provider-composer.ts",
    "packages/coding-agent/src/core/runtime-credentials.ts",
    "packages/ai/src/providers/openrouter.ts",
    "packages/ai/src/providers/openrouter-api.ts",
    "packages/ai/src/auth/oauth/openrouter.ts",
    "packages/ai/src/api/anthropic-messages.ts",
    "packages/ai/src/api/openai-completions.ts",
    "packages/ai/test/openrouter-user-models.test.ts",
    "packages/ai/test/openrouter-cost.test.ts",
)
PUBLIC = "/api/models/providers/openrouter"
REGION = "region/api/v1"
ALTERNATE = "other-region/api/v1"
FAST = "fixture-router/expedited"
NATIVE = "fixture-router/native-messages"
MINI = "openai/gpt-4o-mini"
STANDARD = "openai/gpt-4o"
AUTO = "openrouter/auto"
EVENTS = ["start", "text_start", "text_delta", "text_end", "done"]
PROMPT = "Check the OpenRouter catalog"


@dataclass(frozen=True)
class Reply:
    path: str
    status: int | str
    payload: dict | list | bytes | int | None = None
    modified: str | None = None
    account: str | None = None
    marker: str | None = None
    model: str | None = None
    cap: int | None = None


def shard(payload=None, *, status=200, modified=NEW):
    return Reply(PUBLIC, status, payload, modified if status == 200 else None)


def user(account, entries=None, *, status=200, endpoint=REGION, marker=None, payload=None):
    if entries is not None:
        payload = {"data": entries}
    return Reply(f"/{endpoint}/models/user", status, payload, account=account, marker=marker)


def turn(model, cap, account="a", *, messages=False, pi=False):
    suffix = ("v1/messages" if pi else "messages") if messages else "chat/completions"
    return Reply(f"/{REGION}/{suffix}", 200, account=account, model=model, cap=cap)


def step(name, op="offline", account="a", *, endpoint=REGION, send=(), reuse=False,
         pi, rust, error=None, saved=False):
    return {"name": name, "op": op, "account": account, "endpoint": endpoint,
            "send": list(send), "reuse": reuse, "expected": {"pi": pi, "rust": rust,
            "error": error, "saved": saved}}


def fixture(steps, replies=(), *, rust_replies=None, env_account=None, offline=False):
    return {"steps": steps, "envAccount": env_account, "offline": offline}, {
        "pi": replies, "rust": replies if rust_replies is None else rust_replies,
    }


SHARD = [
    chat(FAST, "OpenRouter account fixture", "openai-completions"),
    chat(NATIVE, "OpenRouter native fixture", "anthropic-messages"),
    {"id": FAST, "type": "image", "api": "openrouter-images", "name": "Test image",
     "baseUrl": "https://catalog-fixture.invalid/v1", "input": ["text"], "output": ["image"]},
    {"id": FAST, "type": "classifier", "api": "typesafe-system-one", "name": "Test classifier",
     "baseUrl": "https://catalog-fixture.invalid/v1", "input": ["text"], "contextWindow": 8192},
]
ALLOWED_A = [
    {"id": FAST, "context_length": 8888, "top_provider": {"context_length": 65001, "max_completion_tokens": 1024},
     "pricing": {"prompt": "0.000003", "completion": "0.000015"}},
    {"id": NATIVE, "context_length": 64002, "top_provider": {"context_length": 0, "max_completion_tokens": 1536}},
    {"id": "not-in-catalog", "context_length": 9999},
    {}, None,
]
ALLOWED_B = [{"id": MINI, "context_length": 27001, "top_provider": {"max_completion_tokens": 700}}]
ACCOUNT_A = [FAST, NATIVE]
CANCEL_REPLIES = [shard(SHARD), user("a", ALLOWED_A), shard(SHARD),
                  user("a", status="hold-body", marker="cancel-body"),
                  shard(SHARD), user("a", ALLOWED_A)]
LIFECYCLE_FIRST = [shard(SHARD), user("a", ALLOWED_A), turn(FAST, 1024)]
LIFECYCLE_REST = [shard(SHARD), user("b", ALLOWED_B), shard(SHARD),
                  user("a", [{"id": STANDARD}], endpoint=ALTERNATE)]
PRICES = {
    "prompt": "0.00000123456789", "completion": "0.000003", "input_cache_read": "0.0000002",
    "overrides": [
        {"min_prompt_tokens": -0.5, "prompt": "0.000005"},
        {"min_prompt_tokens": 1.5, "completion": "0.000004"},
        {"min_prompt_tokens": 1.5, "completion": "0.000006", "input_cache_write": "0.00000025"},
        {"min_prompt_tokens": 0, "utc_days": ["mon"], "prompt": "8"},
        {"prompt": "0.1"},
    ],
}

CASES = {
    "lifecycle": fixture([
        step("cold", pi="builtin", rust="product"),
        step("first-account", "refresh", pi=ACCOUNT_A, rust=ACCOUNT_A, saved=True),
        step("offline-sends", pi=ACCOUNT_A, rust=ACCOUNT_A, send=[FAST, NATIVE]),
        step("switch-before-refresh", account="b", pi=ACCOUNT_A, rust="product"),
        step("switch-refresh", "refresh", "b", pi=[MINI], rust=[MINI], saved=True),
        step("return-to-key", pi=[MINI], rust=ACCOUNT_A),
        step("change-region", endpoint=ALTERNATE, pi=[MINI], rust="product"),
        step("refresh-region", "refresh", endpoint=ALTERNATE, pi=[STANDARD], rust=[STANDARD], saved=True),
        step("original-region", pi=[STANDARD], rust=ACCOUNT_A),
        step("logout", account=None, pi=[STANDARD], rust="product"),
    ], [*LIFECYCLE_FIRST, turn(NATIVE, 1536, messages=True, pi=True), *LIFECYCLE_REST],
       rust_replies=[*LIFECYCLE_FIRST, turn(NATIVE, 1536, messages=True), *LIFECYCLE_REST]),
    "user-fallback": fixture([
        step("unauthorized", "refresh", pi="builtin", rust="builtin", saved=True),
        step("denied-with-overlay", "refresh", pi="merged", rust="merged", saved=True),
        step("missing-proxy-route", "force", pi="builtin", rust="builtin", saved=True),
        step("empty-allowlist", "refresh", pi=[], rust=[], saved=True),
        step("offline-empty", pi=[], rust=[]),
    ], [shard(status=404), user("a", status=401), shard(SHARD), user("a", status=403),
        shard(status=501), user("a", status=404), shard(SHARD), user("a", [])]),
    "user-failure": fixture([
        step("first-failure", "refresh", pi="builtin", rust="product", error="500"),
        step("first-success", "refresh", pi=ACCOUNT_A, rust=ACCOUNT_A, saved=True),
        step("key-service-throttled", "refresh", pi=ACCOUNT_A, rust=ACCOUNT_A, error="429"),
        step("key-service-failed", "refresh", pi=ACCOUNT_A, rust=ACCOUNT_A, error="503"),
        step("invalid-shape", "refresh", pi=ACCOUNT_A, rust=ACCOUNT_A, error="Invalid"),
        step("invalid-body", "refresh", pi=ACCOUNT_A, rust=ACCOUNT_A, error="JSON"),
        step("recovers", "refresh", pi=[MINI], rust=[MINI], saved=True),
    ], [shard(SHARD), user("a", status=500), shard(SHARD), user("a", ALLOWED_A),
        shard(SHARD), user("a", status=429), shard(SHARD), user("a", status=503),
        shard(SHARD), user("a", payload={"data": {}}), shard(SHARD), user("a", payload=b"{broken"),
        shard(SHARD), user("a", ALLOWED_B)]),
    "cancel-and-open-session": fixture([
        step("first", "refresh", pi=ACCOUNT_A, rust=ACCOUNT_A, saved=True),
        step("cancel-body", "cancel", pi=ACCOUNT_A, rust=ACCOUNT_A, error="cancel"),
        step("reopen", pi=ACCOUNT_A, rust=ACCOUNT_A),
        step("refresh-after-cancel", "refresh", pi=ACCOUNT_A, rust=ACCOUNT_A, saved=True),
        step("hot-key-switch", account="b", pi=ACCOUNT_A, rust="product", send=[FAST], reuse=True),
    ], [*CANCEL_REPLIES, turn(FAST, 1024, "b")], rust_replies=CANCEL_REPLIES),
    "timestamp-gate": fixture([
        step("within-bundled-second", "refresh", pi=[STANDARD], rust=[STANDARD], saved=True),
        step("missing-date", "refresh", pi=[STANDARD], rust=[STANDARD], saved=True),
        step("fresh-keyed-shard", "force", pi=ACCOUNT_A, rust=ACCOUNT_A, saved=True),
    ], [shard(SHARD, modified=OLD), user("a", [*ALLOWED_A, {"id": STANDARD}]),
        shard(SHARD, modified=None), user("a", [*ALLOWED_A, {"id": STANDARD}]),
        shard({record["type"] if "type" in record else record["id"]: record for record in SHARD}), user("a", ALLOWED_A)]),
    "public-failure": fixture([
        step("public-throttle", "refresh", pi="builtin", rust="product", error="429"),
        step("invalid-public-shard", "refresh", pi="builtin", rust="product", error="invalid"),
        step("public-retry-recovers", "refresh", pi=ACCOUNT_A, rust=ACCOUNT_A, saved=True),
        step("later-public-failure", "force", pi=ACCOUNT_A, rust=ACCOUNT_A, error="503"),
    ], [*[shard(status=429)] * 3, shard(14), *[shard(status=503)] * 2,
        shard(SHARD), user("a", ALLOWED_A), *[shard(status=503)] * 3]),
    "oauth-and-env": fixture([
        step("saved-permanent-oauth-key", "refresh", "oauth", pi=ACCOUNT_A, rust=ACCOUNT_A, saved=True),
        step("env-fallback-before-refresh", account=None, pi=ACCOUNT_A, rust="product"),
        step("env-refresh", "refresh", None, endpoint=REGION + "///", pi=[MINI], rust=[MINI], saved=True),
        step("canonical-endpoint-reopen", account=None, pi=[MINI], rust=[MINI]),
    ], [shard(SHARD), user("oauth", ALLOWED_A), shard(SHARD), user("b", ALLOWED_B)], env_account="b"),
    "pricing-tiers": fixture([
        step("rates-and-limits", "refresh", pi=[FAST, AUTO], rust=[FAST, AUTO], saved=True),
        step("restored-pricing", pi=[FAST, AUTO], rust=[FAST, AUTO], send=[FAST]),
    ], [shard(SHARD), user("a", [
        {"id": FAST, "context_length": 46001, "top_provider": {"context_length": 0, "max_completion_tokens": None}, "pricing": PRICES},
        {"id": AUTO, "pricing": {"prompt": "-1", "completion": "-1"}},
    ]), turn(FAST, 1536)]),
    "unconfigured": fixture([step("no-account", "refresh", None, pi="builtin", rust="product")]),
    "offline-profile": fixture([
        step("offline-startup", pi="builtin", rust="product"),
        step("explicit-network-refresh", "force", pi=ACCOUNT_A, rust=ACCOUNT_A, saved=True),
    ], [shard(SHARD), user("a", ALLOWED_A)], offline=True),
}


def sse(reply):
    def event(frame):
        return f"event: {frame['type']}\ndata: {json.dumps(frame)}\n\n"

    if reply.path.endswith("/messages"):
        lines = [
            {"type": "message_start", "message": {"id": "fixture-message", "type": "message",
             "role": "assistant", "model": reply.model, "content": [], "stop_reason": None,
             "usage": {"input_tokens": 2, "output_tokens": 0}}},
            {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
            {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ready"}},
            {"type": "content_block_stop", "index": 0},
            {"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None},
             "usage": {"output_tokens": 1}},
            {"type": "message_stop"},
        ]
        return "".join(map(event, lines)).encode()
    chunk = {"id": "fixture-chat", "object": "chat.completion.chunk", "created": 1, "model": reply.model,
             "choices": [{"index": 0, "delta": {"content": "ready"}, "finish_reason": "stop"}],
             "usage": {"prompt_tokens": 2, "completion_tokens": 1, "total_tokens": 3}}
    return f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode()


@contextmanager
def serve(directory, replies):
    pending = deque(replies)
    records, released, errors = [], [], []
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format, *args):
            pass

        def do_GET(self):
            self.respond(None)

        def do_POST(self):
            self.respond(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))

        def respond(self, request_body):
            self.close_connection = True
            with lock:
                if not pending or pending[0].path != urlsplit(self.path).path:
                    errors.append(f"unexpected {self.command} {self.path}")
                    self.send_error(400)
                    return
                reply = pending.popleft()
                records.append({"path": self.path, "method": self.command, "status": reply.status,
                                "headers": {name.lower(): value for name, value in self.headers.items()},
                                "body": request_body})
            if reply.status == "hold-body":
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", "4096")
                self.end_headers()
                self.wfile.write(b"{")
                self.wfile.flush()
                (directory / f"{reply.marker}.ready").touch()
                self.connection.settimeout(8)
                try:
                    if self.connection.recv(1) != b"":
                        errors.append("held response received more request data")
                except ConnectionResetError:
                    pass
                except TimeoutError:
                    errors.append("held response was not released")
                released.append(reply.marker)
                return
            body = sse(reply) if reply.model else reply.payload
            if body is None:
                body = b""
            elif not isinstance(body, bytes):
                body = json.dumps(body).encode()
            self.send_response(reply.status)
            self.send_header("Content-Type", "text/event-stream" if reply.model else "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            if reply.modified:
                self.send_header("Last-Modified", reply.modified)
                self.send_header("ETag", ETAG)
            if reply.status == 429:
                self.send_header("Retry-After", "120")
            self.end_headers()
            if body:
                self.wfile.write(body)

    class Server(ThreadingHTTPServer):
        daemon_threads = True

        def handle_error(self, request, address):
            errors.append(str(sys.exc_info()[1]))

    with Server(("127.0.0.1", 0), Handler) as peer:
        thread = threading.Thread(target=peer.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{peer.server_port}", records, released
            require(errors, [], "account fixture health")
            require(len(pending), 0, "unconsumed account/model requests")
        finally:
            peer.shutdown()
            thread.join()


def observe(runtime, command, directory, inputs, replies):
    directory.mkdir(parents=True)
    env = runtime_environment()
    env.update(RUST_MIN_STACK="8388608", OPI_OPENROUTER_CATALOG_REPLAY=str(directory), PI_CODING_AGENT_DIR=str(directory))
    if inputs["envAccount"]:
        env["OPENROUTER_API_KEY" if runtime == "pi" else "OPI_OPENROUTER_FIXTURE_KEY"] = f"synthetic-openrouter-{inputs['envAccount']}"
    if inputs["offline"]:
        env["PI_OFFLINE"] = "1"
    with serve(directory, replies) as (origin, records, released):
        write(directory / "input.json", {**inputs, "origin": origin})
        completed = subprocess.run(command, cwd=directory, env=env, capture_output=True, timeout=35)
        (directory / "stdout.log").write_bytes(completed.stdout)
        (directory / "stderr.log").write_bytes(completed.stderr)
        write(directory / "wire.json", {"requests": records, "released": released})
        if completed.returncode:
            raise ValueError(f"{runtime} observer exited {completed.returncode}. See {directory}")
        if runtime == "rust":
            require(b"1 passed" in completed.stdout, True, "Rust observer ran")
        steps = json.loads((directory / "result.json").read_text(encoding="utf-8"))
    return {"steps": steps, "requests": records, "released": released}


def validate_wire(runtime, result, replies):
    require(len(result["requests"]), len(replies), f"{runtime} HTTP attempt count")
    for record, reply in zip(result["requests"], replies, strict=True):
        headers = record["headers"]
        url = urlsplit(record["path"])
        require(url.path, reply.path, "request path and order")
        require(record["status"], reply.status, "response script")
        require(record["method"], "POST" if reply.model else "GET", "method")
        for field in ("if-none-match", "cookie"):
            require(headers.get(field), None, f"no {field} on {reply.path}")
        if reply.model is None:
            require(headers.get("accept"), "application/json", "catalog content negotiation")
            require(headers.get("http-referer"), None, "model headers absent on catalog requests")
        if reply.path == PUBLIC:
            prefix = "opi/" if runtime == "rust" else "pi/1.6.1 "
            require(headers["user-agent"].startswith(prefix), True, "public shard user agent")
            query = {"types": ["chat,image,classifier"]}
            if runtime == "rust":
                query["pi-version"] = ["1.6.1"]
            require(parse_qs(url.query), query, "public typed shard negotiation")
            require(headers.get("authorization"), None, "no bearer on public shard")
            require(headers.get("x-api-key"), None, "no API key on public shard")
            continue
        key = f"synthetic-openrouter-{reply.account}"
        if reply.path.endswith("/messages"):
            require(parse_qs(url.query), {"beta": ["true"]} if runtime == "pi" else {}, "native Messages query")
            require(headers.get("x-api-key"), key, "native Messages authentication")
            require(headers.get("authorization"), None, "single native credential header")
        else:
            require(url.query, "", "account endpoint query")
            require(headers.get("authorization"), f"Bearer {key}", "effective account bearer")
            require(headers.get("x-api-key"), None, "single account credential header")
        if reply.model:
            body = record["body"]
            require(body["model"], reply.model, "cold catalog model selection")
            require(body.get("max_completion_tokens", body.get("max_tokens")), reply.cap, "account output cap")
            require(body["stream"], True, "streaming request")
            messages = body["messages"]
            require([message["role"] for message in messages], ["user"], "message history roles")
            content = messages[0]["content"]
            text = content if isinstance(content, str) else "".join(part["text"] for part in content)
            require(text, PROMPT, "message history text")
    require(result["released"], [reply.marker for reply in replies if reply.marker], "cancel released held socket")


def compare_case(name, inputs, replies, observed):
    expected_steps = inputs["steps"]
    for runtime, result in observed.items():
        validate_wire(runtime, result, replies[runtime])
        require(len(result["steps"]), len(expected_steps), "observations")
        for actual, request in zip(result["steps"], expected_steps, strict=True):
            label = f"{name}/{request['name']}/{runtime}"
            checked = request["expected"]
            require(actual["name"], request["name"], label)
            require(actual["cancelled"], request["op"] == "cancel", f"{label} cancellation")
            if checked["error"] == "cancel":
                if runtime == "rust":
                    require("cancelled" in actual["error"], True, f"{label} cancellation result")
                else:
                    require(actual["error"], None, f"{label} cancellation result")
            elif checked["error"] == "JSON":
                require(bool(actual["error"]), True, f"{label} malformed body error")
            elif checked["error"]:
                require(checked["error"].lower() in (actual["error"] or "").lower(), True, f"{label} refresh failure")
            else:
                require(actual["error"], None, f"{label} refresh succeeded")
            require(actual["changed"], checked["saved"], f"{label} cache byte change")
            ids = [row["id"] for row in actual["session"]]
            catalog = checked[runtime]
            if catalog in ("builtin", "merged", "product"):
                merged = catalog == "merged"
                require(len(ids), 412 + (2 if merged else 0), f"{label} published chat count")
                require(sorted(set(ids) & set(ACCOUNT_A)), ACCOUNT_A if merged else [], f"{label} overlay")
            else:
                require(ids, catalog, f"{label} session model IDs")
            configured = bool(request["account"] or inputs["envAccount"])
            require(actual["listed"], actual["session"] if configured else [], f"{label} available models")
            if actual["stored"] is not None:
                require(actual["stored"]["chat"], actual["session"], f"{label} restored account rows")
            require(len(actual["sends"]), len(request["send"]), f"{label} send result count")
            for outcome, model in zip(actual["sends"], request["send"], strict=True):
                require(outcome["id"], model, f"{label} send selection")
                if request["reuse"] and runtime == "rust":
                    require("account changed" in outcome.get("error", ""), True, f"{label} guard")
                    require(outcome["events"], ["error"], f"{label} rejected before start")
                else:
                    require(outcome.get("error"), None, f"{label} successful send")
                    require(outcome["events"], EVENTS, f"{label} stream event order")
                    require(outcome["text"], "ready", f"{label} response")
                    require(outcome["tokens"], [2, 1], f"{label} usage")
    pi, rust = (observed[runtime]["steps"] for runtime in ("pi", "rust"))
    for left, right, request in zip(pi, rust, expected_steps, strict=True):
        if request["expected"]["saved"]:
            expected = left["stored"]
            if name == "pricing-tiers":
                expected = {**expected, "chat": [{**row, "cost": None} if row["id"] == AUTO else row for row in expected["chat"]]}
                auto = next(row for row in left["stored"]["chat"] if row["id"] == AUTO)
                require(auto["cost"], [0, 0, 0, 0], "Pi unknown router price")
            require(right["stored"], expected, f"{name}/{request['name']} both published catalogs")
            nonchat = (75, 45) if request["name"] not in ("unauthorized", "missing-proxy-route", "within-bundled-second", "missing-date") else (74, 44)
            require(tuple(len(right["stored"][op]) for op in ("image", "classifier")), nonchat, "nonchat operation counts")
        if not request["reuse"]:
            for left_send, right_send in zip(left["sends"], right["sends"], strict=True):
                require(math.isclose(right_send["cost"], left_send["cost"], rel_tol=1e-10), True, "billed estimate parity")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--pi-archive", type=Path, required=True)
    parser.add_argument("--pi-install", type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--case", choices=CASES, action="append")
    args = parser.parse_args()
    directory = args.output.resolve()
    try:
        baseline = verify_baseline(args.snapshot.resolve(), SOURCES, (
            ("ai", "providers/data/.manifest.json"), ("ai", "providers/openrouter.js"),
            ("ai", "providers/openrouter-api.js"),
        ))
        product, count = product_library(args.pi_archive.resolve(), args.pi_install.resolve(), args.snapshot.resolve())
        import_root = args.pi_install.resolve() / "node_modules/@earendil-works/pi-ai/dist"
        frozen_root = args.snapshot.resolve().parent / "node_modules/@earendil-works/pi-ai/dist"
        for entry in ("providers/openrouter.js", "providers/openrouter-api.js"):
            require(file_hash(import_root / entry), file_hash(frozen_root / entry), f"product AI {entry}")
        executable = args.rust_executable.resolve(strict=True)
        directory.mkdir()
        cases = []
        for name in dict.fromkeys(args.case or CASES):
            inputs, replies = CASES[name]
            pi_dir, rust_dir = directory / name / "pi", directory / name / "rust"
            observed = {
                "pi": observe("pi", ["node", str(HERE / "tools/catalog/observe_openrouter_catalog.mjs"), str(product), str(pi_dir)],
                              pi_dir, inputs, replies["pi"]),
                "rust": observe("rust", [str(executable), DRIVER, "--exact", "--ignored", "--nocapture"],
                                rust_dir, inputs, replies["rust"]),
            }
            compare_case(name, inputs, replies, observed)
            cases.append({"name": name, **observed})
            print(f"{name} passed ({len(replies['pi'])} Pi and {len(replies['rust'])} Rust requests)", flush=True)
        write(directory / "report.json", {
            "baseline": baseline, "platform": platform.platform(), "verifiedProductFiles": count,
            "product": {"install": str(args.pi_install.resolve()), "npmSha512": PRODUCT_ARCHIVE,
                        "lockSha256": PRODUCT_LOCK, "publicEntrySha256": file_hash(product / "dist/index.js")},
            "rustExecutable": str(executable), "rustSha256": file_hash(executable), "cases": cases,
        })
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        print(str(error), file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
