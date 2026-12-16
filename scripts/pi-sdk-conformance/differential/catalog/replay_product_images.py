"""Pair Pi 1.6.1's published product image registry with the Rust CodingHarness."""

from __future__ import annotations

import argparse
from collections import deque
from contextlib import contextmanager
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from math import isclose
from pathlib import Path
import platform
import ssl
import subprocess
import sys
import threading
import time
from urllib.parse import parse_qs, urlsplit

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash, runtime_environment
from catalog.replay_copilot_catalog import TLS_FIXTURES, pem_fixture
from catalog.replay_remote_catalog import HERE, NEW, product_library, write
from lifecycle.replay_telemetry import require, verify_baseline


DRIVER = "harness::image_replay::observe_product_images"
PROVIDER, API = "openrouter", "openrouter-images"
SHARED, IMAGE_ONLY, CHAT_ONLY = "google/gemini-3-pro-image", "black-forest-labs/flux.2-pro", "openai/gpt-4o"
REMOTE = "fixture-router/public-image"
LOOKUP = [SHARED, IMAGE_ONLY, REMOTE, CHAT_ONLY]
SHARD, USER, GENERATE = "/api/models/providers/openrouter", "/region/v1/models/user", "/region/v1/chat/completions"
SOURCES = (
    "packages/coding-agent/src/index.ts",
    "packages/coding-agent/src/core/agent-session-services.ts",
    "packages/coding-agent/src/core/auth-storage.ts",
    "packages/coding-agent/src/core/model-registry.ts",
    "packages/coding-agent/src/core/model-runtime.ts",
    "packages/coding-agent/src/core/provider-composer.ts",
    "packages/coding-agent/src/core/remote-catalog-provider.ts",
    "packages/coding-agent/src/extensions/codemode/execute.ts",
    "packages/coding-agent/test/model-runtime-images.test.ts",
    "packages/ai/src/api/openrouter-images.ts",
    "packages/ai/src/auth/oauth/openrouter.ts",
    "packages/ai/src/models.ts",
    "packages/ai/src/providers/openrouter.ts",
    "packages/ai/src/utils/provider-retry.ts",
)
AI_DIST = ("api/openrouter-images.js", "api/openrouter-images.lazy.js", "auth/oauth/openrouter.js",
           "providers/openrouter.js", "providers/openrouter.models.js", "providers/data/openrouter.json",
           "utils/provider-retry.js")
RATES = [2, 12, .2, .375]
REMOTE_RATES = [3, 8, .5, 1.25]
RATE_FIELDS = ("input", "output", "cacheRead", "cacheWrite")
INPUT = [{"type": "text", "text": "Draw a blue cube 蓝色"},
         {"type": "image", "data": "YWJj", "mimeType": "image/png"},
         {"type": "text", "text": "Keep this composition."}]
WIRE_INPUT = [INPUT[0], {"type": "image_url", "image_url": {"url": "data:image/png;base64,YWJj"}}, INPUT[2]]
OUTPUT = [{"type": "text", "text": "Image notes"},
          {"type": "image", "data": "cG5n", "mimeType": "image/png"},
          {"type": "image", "data": "d2VicA==", "mimeType": "image/webp"}]
USAGE = {"prompt_tokens": 2000, "completion_tokens": 40, "total_tokens": 2040,
         "prompt_tokens_details": {"cached_tokens": 1600, "cache_write_tokens": 100}}
BUCKETS = [400, 40, 1500, 100, 2040]
PRIVATE_ERROR_TEXT = "synthetic-private-upstream-detail"
PUBLIC_ROW = {
    "type": "image", "id": REMOTE, "provider": PROVIDER, "api": API, "name": "Public image fixture",
    "baseUrl": "https://catalog-fixture.invalid/v1", "headers": {"X-Fixture-Shard": "remote-metadata"},
    "input": ["text", "image"], "output": ["image", "text"],
    "cost": dict(zip(RATE_FIELDS, REMOTE_RATES)),
}


def listing(name, view, *, action="list", **changes):
    return {"name": name, "action": action, "view": view, **changes}


def generate(name, id_=SHARED, *, key="a", status=200, mode="", outcome="stop", **changes):
    return {"name": name, "action": "generate", "id": id_, "key": key, "status": status,
            "mode": mode, "outcome": outcome, **changes}


CASES = {
    "missing-credential": (None, [
        listing("offline", "hidden"), generate("known-no-account", status=None, outcome="error"),
        generate("chat-only", CHAT_ONLY, status=None, outcome="selection"),
        generate("wrong-provider", provider="openai", status=None, outcome="selection"),
        generate("unknown-id", "unknown-image", status=None, outcome="selection"),
        listing("reopen-no-account", "hidden", action="reopen"),
    ]),
    "keychain-environment-rotation": ("env", [
        listing("environment", "builtin"), generate("environment-generation", key="env"),
        listing("saved-key-over-environment", "builtin", account="a"), generate("saved-key-generation"),
        listing("rotate-to-saved-oauth", "builtin", account="oauth"),
        generate("permanent-oauth-access", IMAGE_ONLY, key="oauth"),
        listing("reopen-saved-oauth", "builtin", action="reopen"),
        generate("reopened-oauth-generation", key="oauth"),
        listing("logout-environment-fallback", "builtin", account=None),
        generate("after-logout", key="env"),
    ]),
    "personalized-catalog": (None, [
        listing("cold-account-a", "builtin", account="a"),
        listing("refresh-account-a", "public", action="refresh", key="a"),
        generate("same-id-image", mode="gated-body"), generate("account-a-public-image", REMOTE),
        listing("reopen-account-a", "public", action="reopen"),
        listing("rotate-before-b-refresh", "pi-public", account="b"),
        generate("account-b-builtin-image", key="b"),
        generate("previous-public-snapshot", REMOTE, key="b", rust_outcome="selection"),
        listing("reopen-before-b-refresh", "pi-public", action="reopen"),
        listing("refresh-account-b", "public", action="refresh", key="b"),
        generate("account-b-public-image", REMOTE, key="b"),
        listing("restore-account-a", "public", action="reopen", account="a"),
        generate("account-a-after-restore", REMOTE),
    ]),
    "result-order-and-errors": (None, [
        listing("open-saved-key", "builtin", account="a"),
        generate("ordered-success", mode="gated-body"),
        generate("ordered-http-failure", status=429, mode="gated-body", outcome="error"),
        generate("empty-choices", mode="empty-choices"),
        generate("invalid-response-shape", mode="missing-choices", outcome="error"),
        generate("bad-json", mode="bad-json", outcome="error"),
        generate("unauthorized", status=401, outcome="error"),
        generate("unavailable-no-default-retry", status=503, outcome="error"),
        generate("recovery"),
    ]),
    "cancellation-and-reopen": (None, [
        listing("open-saved-key", "builtin", account="a"),
        generate("cancel-before-call", status=None, mode="pre-cancel", outcome="aborted"),
        generate("after-pre-cancel"),
        generate("cancel-before-heads", mode="cancel-heads", outcome="aborted"),
        generate("after-head-cancel"),
        generate("cancel-partial-success-body", mode="cancel-body", outcome="aborted"),
        generate("after-body-cancel"),
        listing("reopen-after-cancellation", "builtin", action="reopen", account="b"),
        generate("after-reopen-current-account", IMAGE_ONLY, key="b"),
    ]),
}


@dataclass(frozen=True)
class Reply:
    path: str
    status: int
    body: object
    step: dict


def response(step):
    if step["status"] == 204 or step["mode"] == "empty-body":
        return b""
    if step["status"] != 200:
        return {"error": {"message": PRIVATE_ERROR_TEXT}}
    if step["mode"] == "bad-json":
        return b"{"
    body = {"id": f"response-{step['name']}", "object": "chat.completion", "usage": step.get("usage", USAGE)}
    if step["mode"] == "missing-choices":
        return body
    message = {"content": "Image notes", "images": [
        {"image_url": {"url": "data:image/png;base64,cG5n"}},
        {"image_url": {"url": "https://fixture.invalid/do-not-download"}},
        {"image_url": "data:image/gif;base64,"},
        {"image_url": "data:image/webp;base64,d2VicA=="},
    ]}
    if "output" in step:
        content, images = [], []
        for part in step["output"]:
            if part["type"] == "text":
                content.append(part["text"])
            else:
                url = f"data:{part['mimeType']};base64,{part['data']}"
                images.append({"image_url": {"url": url} if not images else url})
        message["content"] = "".join(content) or None
        message["images"] = [*images[:1], *message["images"][1:3], *images[1:]]
    if step["mode"] == "object-images":
        message["images"] = {"image_url": "data:image/png;base64,cG5n"}
    elif step["mode"] in ("null-image", "wrong-url-type"):
        invalid = None if step["mode"] == "null-image" else {"image_url": {"url": 123}}
        message["images"].insert(1, invalid)
    elif step["mode"] == "string-images":
        message["images"] = "not an image list"
    body["choices"] = [] if step["mode"] == "empty-choices" else [
        {"index": 0, "message": message, "finish_reason": "stop"},
        {"index": 1, "message": {"content": "Ignore the second choice"}, "finish_reason": "stop"},
    ]
    return body


def replies(steps, runtime):
    expected = []
    for step in steps:
        if step["action"] == "refresh":
            # Deliberately reprice the chat record with the same ID as SHARED on A.
            allowed = ([{"id": SHARED, "pricing": {"prompt": "0.0003", "completion": "0.0008",
                "input_cache_read": "0.0001", "input_cache_write": "0.0002"}}] if step["key"] == "a" else [])
            expected.extend([Reply(SHARD, 200, [PUBLIC_ROW], step), Reply(USER, 200, {"data": allowed}, step)])
        elif step["action"] == "generate" and step["status"] is not None and (
                step.get(f"{runtime}_outcome", step["outcome"]) != "selection"):
            expected.append(Reply(GENERATE, step["status"], response(step), step))
    return expected


@contextmanager
def peer(directory, expected, tls):
    pending, requests, release, errors = deque(expected), [], [], []
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        timeout = 12

        def log_message(self, *args):
            pass

        def do_GET(self):
            self.handle_reply(None)

        def do_POST(self):
            self.handle_reply(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))

        def handle_reply(self, body):
            self.close_connection = True
            url = urlsplit(self.path)
            headers = {name.lower(): value for name, value in self.headers.items()}
            with lock:
                reply = pending[0] if pending else None
                if not reply or reply.path != url.path or (
                        reply.path == GENERATE and headers.get("x-fixture-step") != reply.step["name"]):
                    errors.append(f"unexpected {self.command} {self.path} ({headers.get('x-fixture-step')})")
                    self.send_error(400)
                    return
                pending.popleft()
                requests.append({"method": self.command, "path": url.path, "query": parse_qs(url.query),
                                 "headers": headers, "body": body, "status": reply.status})
            name = reply.step["name"]
            mode = reply.step.get("mode", "")
            if mode == "cancel-heads":
                self.disconnect(name)
                return
            payload = reply.body if isinstance(reply.body, bytes) else json.dumps(reply.body).encode()
            self.send_response(reply.status)
            self.send_header("Connection", "close")
            self.send_header("Content-Type", "text/plain" if mode == "plain-json" else "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("x-fixture-attempt", name)
            if reply.path == SHARD:
                self.send_header("Last-Modified", NEW)
            self.end_headers()
            if mode in ("gated-body", "cancel-body"):
                self.wfile.write(payload[:1])
                self.wfile.flush()
                if mode == "cancel-body":
                    self.disconnect(name)
                    return
                (directory / f"{name}.ready").touch()
                checkpoint = directory / f"{name}.release"
                deadline = time.monotonic() + 7
                while not checkpoint.is_file() and time.monotonic() < deadline:
                    time.sleep(.005)
                if not checkpoint.is_file():
                    errors.append(f"observer ran too early or body was not released for {name}")
                release.append([name, "body-released-before-observer"])
                (directory / f"{name}.body-release").touch()
                payload = payload[1:]
            self.wfile.write(payload)

        def disconnect(self, name):
            (directory / f"{name}.ready").touch()
            self.connection.settimeout(7)
            try:
                if self.connection.recv(1):
                    errors.append(f"unexpected bytes on held request {name}")
                    return
            except (ConnectionResetError, ConnectionAbortedError, ssl.SSLEOFError):
                pass
            except TimeoutError:
                after_result = (directory / f"{name}.terminal").is_file()
                release.append([name, "peer-timeout-after-result" if after_result else "peer-timeout"])
                return
            release.append([name, "disconnected"])

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        server.daemon_threads = False  # Join held responses before the caller records cleanup.
        if tls:
            server.socket = tls.wrap_socket(server.socket, server_side=True)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"{'https' if tls else 'http'}://127.0.0.1:{server.server_port}", requests, release, errors, pending
        finally:
            server.shutdown()
            thread.join()


def observe(runtime, command, directory, env_key, steps, tls, ca, *, entry="product", lookup=LOOKUP):
    for name in ("home", "agent", "opi", "keychain", "sessions", "workspace"):
        (directory / name).mkdir(parents=True)
    with peer(directory, replies(steps, runtime), tls) as (origin, requests, release, errors, pending):
        write(directory / "input.json", {"origin": origin, "steps": steps, "input": INPUT,
              "lookup": lookup, "entry": entry})
        env = runtime_environment() | {key: str(directory / "home") for key in (
            "HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME")}
        proxy = "http://127.0.0.1:1"
        env.update(PI_CODING_AGENT_DIR=str(directory / "agent"), PI_TELEMETRY="0",
                   OPI_PRODUCT_IMAGES_REPLAY=str(directory), OPI_SESSIONS_DIR=str(directory / "sessions"),
                   RUST_MIN_STACK="8388608", DBUS_SESSION_BUS_ADDRESS="unix:path=" + str(directory / "no-bus"),
                   HTTP_PROXY=proxy, HTTPS_PROXY=proxy, ALL_PROXY=proxy, NO_PROXY="127.0.0.1")
        if env_key:
            env["OPENROUTER_API_KEY"] = f"synthetic-openrouter-{env_key}"
        if tls:
            env["NODE_EXTRA_CA_CERTS"] = str(ca)
        if not any(step["action"] == "refresh" for step in steps):
            env["PI_OFFLINE"] = "1"
        run = subprocess.run(command, cwd=directory / "workspace", env=env, capture_output=True, timeout=55)
    (directory / "stdout.log").write_bytes(run.stdout)
    (directory / "stderr.log").write_bytes(run.stderr)
    write(directory / "wire.json", {"requests": requests, "release": release, "errors": errors})
    require(run.returncode, 0, f"{runtime} {entry} image driver, see {directory}")
    require(errors, [], "loopback peer")
    require(len(pending), 0, "unconsumed replies")
    catalogs = inspect_cache(runtime, directory, steps)
    return {"origin": origin, "requests": requests, "release": release, "catalogs": catalogs,
            "results": json.loads((directory / "result.json").read_text(encoding="utf-8"))}


def inspect_cache(runtime, directory, steps):
    if runtime == "pi":
        files = [directory / "agent/models-store.json"]
        files = [file for file in files if file.is_file()]
    else:
        files = sorted((directory / "opi/openrouter-catalogs").glob("*.json"))
    refreshed = any(step["action"] == "refresh" for step in steps)
    catalogs = []
    for file in files:
        content = file.read_bytes()
        require(b"synthetic-openrouter-" in content, False, "cached catalog excludes credentials")
        value = json.loads(content)
        entry = value.get("providers", value).get(PROVIDER)
        if entry is None:
            require(runtime, "pi", "scoped Rust file contains OpenRouter data")
            continue
        models = entry["models"]
        chat = [row for row in models if row.get("type", "chat") == "chat"]
        images = [row for row in models if row.get("type") == "image"]
        image_shared = next(row for row in images if row["id"] == SHARED)
        require(len(images), 75, "personalized cache keeps every image model")
        require([image_shared["cost"][key] for key in RATE_FIELDS], RATES, "cached same-id image prices")
        if chat:
            require([row["id"] for row in chat], [SHARED], "account A chat filter")
            expected = [300, 800, 100, 200]
            require(all(isclose(chat[0]["cost"][key], price) for key, price in zip(RATE_FIELDS, expected)), True,
                    "account A chat prices")
        catalogs.append({"sha256": file_hash(file), "chatIds": [row["id"] for row in chat], "imageCount": len(images)})
    require(len(catalogs), (1 if runtime == "pi" else 2) if refreshed else 0, "saved account catalogs")
    if refreshed:
        require(sorted(row["chatIds"] for row in catalogs), [[]] if runtime == "pi" else [[], [SHARED]],
                "Pi provider cache and Rust account-scoped caches")
    return catalogs


def verify_wire(runtime, trace, steps, builtin=None, *, permit_pi_body_timeout=False):
    expected = replies(steps, runtime)
    require(len(trace["requests"]), len(expected), "actual request count")
    releases = []
    projection = []
    for row, reply in zip(trace["requests"], expected, strict=True):
        headers, step = row["headers"], reply.step
        name = step["name"]
        require(row["path"], reply.path, f"{name} path")
        require(row["status"], reply.status, f"{name} HTTP status")
        require(row["method"], "POST" if reply.path == GENERATE else "GET", f"{name} method")
        auth = None if reply.path == SHARD else f"Bearer synthetic-openrouter-{step['key']}"
        require(headers.get("authorization"), auth, f"{name} auth")
        if reply.path == SHARD:
            query = {"types": ["chat,image,classifier"]}
            if runtime == "rust":
                query["pi-version"] = ["1.6.1"]
            require(row["query"], query, f"{name} public catalog query")
            require(headers.get("if-none-match"), None, "personalized refresh is unconditional")
        else:
            require(row["query"], {}, f"{name} query")
        if reply.path == GENERATE:
            require(headers.get("http-referer"), "https://fixture.invalid/opi", f"{name} referer")
            require(headers.get("x-title"), "opi", f"{name} title")
            require(headers.get("x-fixture-option"), "product-sdk", f"{name} option header")
            require(headers.get("x-fixture-shard"),
                    "remote-metadata" if step["id"] == REMOTE and runtime == "pi" else None,
                    f"{name} catalog headers")
            model = (builtin or {}).get(step["id"])
            has_text = "text" in model["output"] if model else step["id"] != IMAGE_ONLY
            content = [{"type": "image_url", "image_url": {"url": f"data:{part['mimeType']};base64,{part['data']}"}}
                       if part["type"] == "image" else part for part in step.get("input", INPUT)]
            require(row["body"], {"model": step["id"], "stream": False, "fixture_hook": "applied",
                    "messages": [{"role": "user", "content": content}],
                    "modalities": ["image", "text"] if has_text else ["image"]},
                    f"{name} actual transformed request")
            mode = step["mode"]
            if mode == "gated-body":
                releases.append([name, "body-released-before-observer"])
            elif mode.startswith("cancel-"):
                releases.append([name, "disconnected"])
        if "rust_outcome" not in step:
            projection.append((name, row["path"], auth, row["body"], row["status"]))
    observed_releases = trace["release"]
    if runtime == "pi" and permit_pi_body_timeout:
        body_cancels = {step["name"] for step in steps if step.get("mode") == "cancel-body"}
        observed_releases = [
            [name, "disconnected"] if name in body_cancels and state == "peer-timeout-after-result" else [name, state]
            for name, state in observed_releases
        ]
    require(sorted(observed_releases), sorted(releases), "body chronology and cancellation socket release")
    return projection


def verify_results(runtime, trace, steps, builtin, lookup=LOOKUP):
    projection = []
    for observed, step in zip(trace["results"], steps, strict=True):
        name = step["name"]
        require(observed["name"], name, "step order")
        value = observed["output"]
        if step["action"] != "generate":
            view = step["view"]
            pi_public = view in ("pi-public", "pi-public-hidden")
            public = view == "public" or pi_public and runtime == "pi"
            hidden = view in ("hidden", "pi-public-hidden")
            available = [] if hidden else sorted([*builtin, *([REMOTE] if public else [])])
            require(value["available"], available, f"{name} visible image IDs")
            known = dict(builtin)
            if public:
                known[REMOTE] = PUBLIC_ROW
            models = []
            for model, id_ in zip(value["known"], lookup, strict=True):
                expected = known.get(id_)
                if expected is None:
                    require(model, None, f"{name} unknown image {id_}")
                    models.append(None)
                    continue
                require(model is not None, True, f"{name} known image {id_}")
                data = {key: expected[key] for key in ("id", "api", "name", "provider", "input", "output")}
                data["inputLimits"] = expected.get("inputLimits")
                data["rates"] = [expected["cost"][key] for key in RATE_FIELDS]
                require({key: model[key] for key in data}, data, f"{name} image metadata and unmodified prices")
                require(model["baseUrl"], f"{trace['origin']}/region/v1", f"{name} configured endpoint")
                shard_header = {key.lower(): v for key, v in model["headers"]}.get("x-fixture-shard")
                require(shard_header, "remote-metadata" if id_ == REMOTE and runtime == "pi" else None,
                        f"{name} service header ownership")
                models.append(data)
            if pi_public:
                available = [id_ for id_ in available if id_ != REMOTE]
                models = [model for id_, model in zip(lookup, models, strict=True) if id_ != REMOTE]
            projection.append((name, available, models))
            continue

        outcome = step.get(f"{runtime}_outcome", step["outcome"])
        if outcome == "selection":
            require(value, {"events": [["selection-error"]],
                            "selection": [step.get("provider", PROVIDER), step["id"]]}, f"{name} local selection")
        else:
            events = [["payload"]] if step["status"] is not None else []
            mode = step["mode"]
            if step["status"] is not None and not mode.startswith("cancel-") and mode != "bad-json":
                events.append(["response", step["status"], name])
            require(value["events"], [*events, ["result", outcome]], f"{name} event sequence")
            result = value["result"]
            require([result["provider"], result["model"], result["api"]], [PROVIDER, step["id"], API], f"{name} identity")
            billed = outcome == "stop" or mode in ("missing-choices", "object-images", "null-image", "wrong-url-type")
            require(result["responseId"], f"response-{name}" if billed else None, f"{name} response ID")
            require(result["usage"], BUCKETS if billed else None, f"{name} token usage")
            output = step.get("output", OUTPUT)
            if mode in ("object-images", "string-images"):
                output = [part for part in output if part["type"] == "text"]
            elif mode in ("null-image", "wrong-url-type"):
                output = output[:next(i for i, part in enumerate(output) if part["type"] == "image") + 1]
            elif outcome != "stop" or mode == "empty-choices":
                output = []
            require(result["output"], output, f"{name} first-choice ordered output")
            costs = None
            if billed:
                model = builtin.get(step["id"], PUBLIC_ROW if step["id"] == REMOTE else None)
                rates = ([model["cost"][key] for key in RATE_FIELDS] if model else
                         [0] * 4 if step["id"] == IMAGE_ONLY else RATES)
                costs = [value * tokens / 1_000_000 for value, tokens in zip(rates, BUCKETS[:4], strict=True)]
                costs.append(sum(costs))
                require(len(result["cost"]), len(costs), f"{name} cost parts")
                require(all(isclose(left, right, abs_tol=1e-12) for left, right in zip(result["cost"], costs)), True,
                        f"{name} base pricing")
            else:
                require(result["cost"], None, f"{name} no billed cost")
            require(bool(result["error"]), outcome != "stop", f"{name} error state")
            if step["status"] in (400, 401, 429, 503):
                require(PRIVATE_ERROR_TEXT in result["error"], runtime == "pi", f"{name} upstream error body")
            value = {"events": value["events"], "result": result | {"cost": costs, "error": bool(result["error"])}}
        if "rust_outcome" not in step:
            projection.append((name, value))
    return projection


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--pi-archive", type=Path, required=True)
    parser.add_argument("--pi-install", type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--side", choices=("pi", "rust"))
    parser.add_argument("--case", choices=CASES, action="append")
    args = parser.parse_args()
    try:
        directory = args.output.resolve()
        snapshot = args.snapshot.resolve()
        baseline = verify_baseline(snapshot, SOURCES, tuple(("ai", path) for path in AI_DIST))
        product, count = product_library(args.pi_archive.resolve(), args.pi_install.resolve(), snapshot)
        ai = args.pi_install / "node_modules/@earendil-works/pi-ai/dist"
        for path in AI_DIST:
            require(file_hash(ai / path), baseline["dist"][f"packages/ai/dist/{path}"], "product AI module")
        builtin = {row["id"]: row for row in json.loads(
            (ai / "providers/data/openrouter.json").read_text(encoding="utf-8"))[API].values()}
        require(len(builtin), 74, "published builtin image rows")
        if args.side != "pi" and args.rust_executable is None:
            raise ValueError("--rust-executable is required for Rust replays")
        driver = args.rust_executable.resolve(strict=True) if args.rust_executable else None
        directory.mkdir()
        ca, cert, key = [directory / f"{name}.pem" for name in ("ca", "cert", "key")]
        pem = TLS_FIXTURES.read_text(encoding="utf-8")
        for path, name in ((ca, "CERT_CA"), (cert, "CERT_SERVER_RSA"), (key, "KEY_SERVER_RSA")):
            path.write_text(pem_fixture(pem, name), encoding="ascii")
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(cert, key)
        outcomes = []
        for case in dict.fromkeys(args.case or CASES):
            env_key, steps = CASES[case]
            traces, projections = {}, {}
            for runtime in (args.side,) if args.side else ("pi", "rust"):
                work = directory / case / runtime
                command = (["node", str(HERE / "tools/catalog/observe_product_images.mjs"), str(product), str(work)]
                           if runtime == "pi" else [str(driver), DRIVER, "--exact", "--ignored", "--nocapture"])
                trace = observe(runtime, command, work, env_key, steps, tls if runtime == "pi" else None, ca)
                projections[runtime] = (verify_wire(runtime, trace, steps, builtin),
                                        verify_results(runtime, trace, steps, builtin))
                traces[runtime] = trace
            if not args.side:
                require(projections["rust"], projections["pi"], f"{case} paired wire and ordered results")
            counts = {name: len(trace["requests"]) for name, trace in traces.items()}
            outcomes.append({"case": case, "requests": counts, "runtimes": traces})
            print(f"{case} passed {counts}", flush=True)
        write(directory / "report.json", {"baseline": baseline, "platform": platform.platform(),
              "verifiedProductFiles": count, "rustSha256": file_hash(driver) if driver else None, "cases": outcomes})
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"product image replay failed: {error}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
