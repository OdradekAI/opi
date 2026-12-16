"""Compare Pi 1.6.1 product model catalogs and opi on loopback HTTP."""

from __future__ import annotations

import argparse
from collections import deque
from contextlib import contextmanager
from dataclasses import dataclass
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import platform
import socket
import subprocess
import sys
import tarfile
import threading
from urllib.parse import parse_qs, urlsplit

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash, runtime_environment
from auth.replay_radius_profile import PRODUCT_ARCHIVE, PRODUCT_LOCK, verify_product
from lifecycle.replay_telemetry import require, verify_baseline


HERE = Path(__file__).resolve().parents[1]
DRIVER = "remote_catalog::tests::observe_remote_catalog"
SOURCES = (
    "packages/coding-agent/install-lock/package-lock.json",
    "packages/coding-agent/src/core/model-runtime.ts",
    "packages/coding-agent/src/core/models-store.ts",
    "packages/coding-agent/src/core/remote-catalog-provider.ts",
    "packages/coding-agent/src/utils/management-http.ts",
    "packages/coding-agent/src/main.ts",
    "packages/coding-agent/src/package-manager-cli.ts",
    "packages/ai/src/models.ts",
    "scripts/model-catalog-protocol.ts",
)
GENERATED = 1795612706631
NEW = "Tue, 01 Dec 2026 01:02:03 GMT"
OLD = "Wed, 25 Nov 2026 13:18:26 GMT"
NEW_MS = 1796086923000
OLD_MS = 1795612706000
ETAG = 'W/"fixture-1"'
NEXT = '"fixture-2"'


def chat(identifier="fixture-chat", name="Catalog fixture", api="openai-responses"):
    return {
        "id": identifier, "provider": "openai", "api": api, "name": name,
        "baseUrl": "https://catalog-fixture.invalid/v1", "input": ["text", "image"],
        "reasoning": False, "contextWindow": 32768, "maxTokens": 1536,
        "cost": {"input": 1, "output": 2, "cacheRead": 0.25, "cacheWrite": 0.5},
    }


def mixed():
    image = {
        "id": "fixture-chat", "type": "image", "api": "openai-images",
        "name": "Image with the same ID", "baseUrl": "https://catalog-fixture.invalid/v1",
        "input": ["text"], "output": ["image"],
    }
    classifier = {
        "id": "fixture-chat", "type": "classifier", "api": "openai-decisions",
        "name": "Classifier with the same ID", "baseUrl": "https://catalog-fixture.invalid/v1",
        "input": ["text"], "contextWindow": 8192,
    }
    return [
        chat(name="Earlier duplicate"), image, chat("gpt-5.2", "Catalog override"),
        classifier, {"id": "fixture-unknown", "type": "video"}, {}, None,
        {**chat(), "provider": "foreign-provider"},
    ]


@dataclass(frozen=True)
class Reply:
    status: int | str
    validator: str | None = None
    payload: dict | list | bytes | None = None
    modified: str | None = None
    etag: str | None = None
    provider: str = "openai"
    marker: str | None = None


def step(name, op="force", *, changed=False, errors=(), visible=None):
    return {"name": name, "op": op, "changed": changed, "errors": list(errors), "visible": visible}


def fixture(steps, replies, *, providers=("openai",), keys=("openai",), oauth=(), seed=None):
    return ({
        "steps": steps, "providers": providers, "keys": keys, "oauth": oauth, "seed": seed,
        "baselineId": "gpt-5.2",
    }, replies)


CASES = {
    "lifecycle": fixture([
        step("first-open", "offline", visible=[]),
        step("publish", "normal", changed=True, visible=["fixture-chat", "gpt-5.2"]),
        step("reuse", "normal", visible=["fixture-chat", "gpt-5.2"]),
        step("not-modified", changed=True, visible=["fixture-chat", "gpt-5.2"]),
        step("malformed", errors=["openai"], visible=["fixture-chat", "gpt-5.2"]),
        step("rate-limited", changed=True, errors=["openai"], visible=["fixture-chat", "gpt-5.2"]),
        step("reuse-after-rate-limit", "normal", visible=["fixture-chat", "gpt-5.2"]),
        step("withdraw", changed=True, visible=[]),
        step("reopen", "offline", visible=[]),
        step("recent-missing", "normal", visible=[]),
        step("recover", changed=True, visible=["fixture-new"]),
        step("reopen-recovered", "offline", visible=["fixture-new"]),
    ], [
        Reply(200, payload=mixed(), modified=NEW, etag=ETAG),
        Reply(503, ETAG), Reply(304, ETAG),
        Reply(200, ETAG, b"{broken", NEW),
        Reply(429, ETAG), Reply(429, ETAG), Reply(429, ETAG),
        Reply(404, ETAG),
        Reply(200, payload={"latest": chat("fixture-new")}, modified=NEW, etag=NEXT),
    ]),
    "timestamp-gate": fixture([
        step("equal-generation", "offline", visible=[]),
        step("older-http-date", "normal", changed=True, visible=[]),
        step("missing-date", changed=True, visible=[]),
        step("invalid-date", changed=True, visible=[]),
        step("newer-http-date", changed=True, visible=["fixture-chat"]),
    ], [
        Reply(200, ETAG, [chat()], OLD, NEXT),
        Reply(200, NEXT, [chat()], None, ETAG),
        Reply(200, ETAG, [chat()], "invalid-date", NEXT),
        Reply(200, NEXT, [chat()], NEW, ETAG),
    ], seed={"openai": {"models": [chat()], "checkedAt": 1, "lastModified": GENERATED, "etag": ETAG}}),
    "empty-and-legacy": fixture([
        step("legacy-without-modification-time", "normal", changed=True, visible=[]),
        step("recent-unsupported", "normal", visible=[]),
        step("empty-success", changed=True, visible=[]),
        step("empty-validator-unused", changed=True, visible=["fixture-chat"]),
    ], [
        Reply(501), Reply(200, payload=[], modified=NEW, etag=ETAG),
        Reply(200, payload={"models": [chat()]}, modified=NEW, etag=NEXT),
    ], seed={"openai": {"models": [], "checkedAt": 2000000000000, "etag": ETAG}}),
    "expired-oauth": fixture([
        step("cold", "offline", visible=[]),
        step("refresh-without-oauth", changed=True, visible=["fixture-chat"]),
        step("reopen", "offline", visible=["fixture-chat"]),
    ], [Reply(200, payload=[chat(api="openai-codex-responses")], modified=NEW, provider="openai-codex")],
        providers=["openai-codex"], keys=[], oauth=["openai-codex"]),
    "copilot-credential": fixture([
        step("refresh-without-oauth", changed=True, visible=["fixture-chat"]),
        step("reopen", "offline", visible=["fixture-chat"]),
    ], [Reply(200, payload=[chat()], modified=NEW, provider="github-copilot")],
        providers=["github-copilot"], keys=[], oauth=["github-copilot"]),
    "unconfigured": fixture([
        step("cached-configured-independently", "offline", visible=["fixture-chat"]),
        step("unconfigured-no-request", visible=["fixture-chat"]),
    ], [], keys=[], seed={"openai": {"models": [chat()], "lastModified": NEW_MS}}),
    "cancel-body": fixture([
        step("seed", changed=True, visible=["fixture-chat"]),
        step("cancel-reading-body", "cancel", visible=["fixture-chat"]),
        step("reopen", "offline", visible=["fixture-chat"]),
        step("recover", changed=True, visible=["fixture-new"]),
    ], [
        Reply(200, payload=[chat()], modified=NEW, etag=ETAG),
        Reply("hold-body", ETAG, marker="cancel-reading-body"),
        Reply(200, ETAG, [chat("fixture-new")], NEW, NEXT),
    ]),
    "transient-first": fixture([
        step("first-failure", changed=True, errors=["openai"], visible=[]),
        step("recheck-without-date", "normal", changed=True, errors=["openai"], visible=[]),
        step("recover", "normal", changed=True, visible=["fixture-chat"]),
    ], [
        Reply(503), Reply(503), Reply(503), Reply(401),
        Reply(200, payload=[chat()], modified=NEW, etag=ETAG),
    ]),
    "provider-isolation": fixture([
        step("partial", changed=True, errors=["anthropic"], visible=["fixture-chat"]),
        step("reopen", "offline", visible=["fixture-chat"]),
        step("recover-one", "normal", changed=True, visible=["fixture-chat"]),
    ], [
        Reply(200, payload=[chat()], modified=NEW),
        Reply(503, provider="anthropic"), Reply(503, provider="anthropic"),
        Reply(503, provider="anthropic"),
        Reply(200, payload=[chat("fixture-anthropic", api="anthropic-messages")], modified=NEW, provider="anthropic"),
    ], providers=["openai", "anthropic"], keys=["openai", "anthropic"]),
    "header-timeout": fixture([
        step("retry-timeout", changed=True, visible=["fixture-chat"]),
    ], [Reply("hold-head"), Reply(200, payload=[chat()], modified=NEW)]),
    "body-timeout": fixture([
        step("body-timeout-no-retry", errors=["openai"], visible=[]),
        step("recover", changed=True, visible=["fixture-chat"]),
    ], [Reply("hold-body", marker="body-timeout-no-retry"), Reply(200, payload=[chat()], modified=NEW)]),
    "transport-recovery": fixture([
        step("closed-before-headers", errors=["openai"], visible=[]),
        step("recover", changed=True, visible=["fixture-chat"]),
    ], [Reply("drop"), Reply("drop"), Reply("drop"), Reply(200, payload=[chat()], modified=NEW)]),
}


def write(path, value):
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


@contextmanager
def server(directory, replies):
    by_provider = {}
    for reply in replies:
        by_provider.setdefault(reply.provider, deque()).append(reply)
    requests, released, errors = [], [], []
    mutex = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format, *args):
            pass

        def do_GET(self):
            provider = urlsplit(self.path).path.split("/")[-1]
            with mutex:
                pending = by_provider.get(provider)
                if not pending:
                    errors.append(f"unexpected GET {self.path}")
                    self.send_error(500)
                    return
                reply = pending.popleft()
                requests.append({
                    "provider": provider, "path": self.path, "status": reply.status,
                    "method": self.command, "headers": {name.lower(): val for name, val in self.headers.items()},
                })
            self.close_connection = True
            if reply.status == "drop":
                self.connection.shutdown(socket.SHUT_RDWR)
                return
            if reply.status == "hold-body":
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", "4096")
                self.end_headers()
                self.wfile.write(b"{")
                self.wfile.flush()
                (directory / f"{reply.marker}.ready").touch()
            if reply.status in ("hold-head", "hold-body"):
                try:
                    self.connection.settimeout(9)
                    if self.connection.recv(1) != b"":
                        errors.append(f"{reply.status} received extra bytes")
                except ConnectionResetError:
                    pass
                except TimeoutError:
                    errors.append(f"{reply.status} did not release its socket")
                released.append(reply.status)
                return
            body = reply.payload
            if body is None:
                body = b""
            elif not isinstance(body, bytes):
                body = json.dumps(body).encode()
            self.send_response(reply.status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            if reply.modified:
                self.send_header("Last-Modified", reply.modified)
            if reply.etag:
                self.send_header("ETag", reply.etag)
            if reply.status == 429:
                self.send_header("Retry-After", "120")
            self.end_headers()
            if body:
                self.wfile.write(body)

    class Server(ThreadingHTTPServer):
        def handle_error(self, request, address):
            errors.append(str(sys.exc_info()[1]))

    with Server(("127.0.0.1", 0), Handler) as peer:
        worker = threading.Thread(target=peer.serve_forever, daemon=True)
        worker.start()
        try:
            yield f"http://127.0.0.1:{peer.server_port}/ignored-prefix", requests, released
            require(errors, [], "loopback fixture health")
            require(sum(map(len, by_provider.values())), 0, "unconsumed responses")
        finally:
            peer.shutdown()
            worker.join()


def observe(runtime, cmd, directory, inputs, replies):
    directory.mkdir(parents=True)
    env = runtime_environment()
    env["RUST_MIN_STACK"] = "8388608"
    env["OPI_REMOTE_CATALOG_REPLAY"] = str(directory)
    if runtime == "rust":
        for provider in inputs["keys"]:
            env[f"OPI_FIXTURE_{provider.upper()}_KEY"] = "synthetic-catalog-key"
    with server(directory, replies) as (origin, wire, released):
        write(directory / "input.json", {**inputs, "origin": origin})
        completed = subprocess.run(cmd, env=env, cwd=directory, capture_output=True, timeout=32)
        (directory / "stdout.log").write_bytes(completed.stdout)
        (directory / "stderr.log").write_bytes(completed.stderr)
        write(directory / "wire.json", {"requests": wire, "released": released})
        if completed.returncode:
            raise ValueError(f"{runtime} probe exited {completed.returncode}. See {directory}")
        if runtime == "rust":
            require(b"1 passed" in completed.stdout, True, "ignored Rust observer ran explicitly")
        result = json.loads((directory / "result.json").read_text(encoding="utf-8"))
    return {"result": result, "requests": wire, "released": released}


def validate_wire(runtime, requests, released, replies):
    expected = sorted(replies, key=lambda reply: reply.provider)
    require(len(requests), len(expected), f"{runtime} HTTP attempts")
    for request, reply in zip(sorted(requests, key=lambda item: item["provider"]), expected, strict=True):
        require(request["method"], "GET", "catalog method")
        require(request["status"], reply.status, "loopback HTTP observation")
        url = urlsplit(request["path"])
        require(url.path, f"/api/models/providers/{reply.provider}", "catalog shard")
        headers = request["headers"]
        require(headers.get("accept"), "application/json", "catalog media type")
        require(headers.get("if-none-match"), reply.validator, "catalog validator")
        require(headers.get("authorization"), None, "provider secret withheld")
        require(headers.get("x-api-key"), None, "provider key withheld")
        require(headers.get("cookie"), None, "credential cookie withheld")
        query = {"types": ["chat,image,classifier"]}
        if runtime == "rust":
            query["pi-version"] = ["1.6.1"]
            require(headers["user-agent"].startswith("opi/"), True, "opi user agent")
        else:
            require(headers["user-agent"].startswith("pi/1.6.1 "), True, "Pi user agent")
        require(parse_qs(url.query), query, "typed/versioned shard request")
    require(sorted(released), sorted(reply.status for reply in replies if reply.status in ("hold-body", "hold-head")),
            f"{runtime} released held sockets")


def compare_case(case, pi, rust, inputs, replies):
    expected_configured = [provider for provider in inputs["providers"] if provider in (*inputs["keys"], *inputs["oauth"])]
    for runtime, trace in (("pi", pi), ("rust", rust)):
        validate_wire(runtime, trace["requests"], trace["released"], replies)
        result = trace["result"]
        require(result["configured"], expected_configured, f"{runtime} configured")
        primary = inputs["providers"][0]
        for actual, expected in zip(result["steps"], inputs["steps"], strict=True):
            context = f"{case}/{runtime}/{expected['name']}"
            require(actual["name"], expected["name"], "step order")
            require(actual["cancelled"], expected["op"] == "cancel", f"{context} cancellation")
            require(actual["changed"], expected["changed"], f"{context} durable publication")
            require(sorted(actual["errors"]), expected["errors"], f"{context} provider errors")
            require(sorted({row["id"] for row in actual["visible"].get(primary, [])}),
                    expected["visible"], f"{context} reopened overlay")
    for left, right in zip(pi["result"]["steps"], rust["result"]["steps"], strict=True):
        label = f"{case}/{left['name']}"
        for field in ("stored", "visible"):
            require(right[field], left[field], f"{label} {field}")
        if inputs["providers"][0] in expected_configured:
            require(right["chat"], left["chat"], f"{label} configured chat lookups")
    if case == "lifecycle":
        withdraw = next(item for item in pi["result"]["steps"] if item["name"] == "withdraw")
        require([row["type"] for row in withdraw["immediate"]["openai"]], ["chat", "image", "classifier"],
                "open Pi runtime retains the previous overlay during a withdrawal")
        require(withdraw["stored"]["openai"]["lastModified"], 0, "withdrawal sentinel")
    if case == "timestamp-gate":
        require([item["stored"]["openai"]["lastModified"] for item in rust["result"]["steps"]],
                [GENERATED, OLD_MS, 0, 0, NEW_MS], "HTTP date and shipped generation boundaries")
    if case == "provider-isolation":
        require([row["id"] for row in rust["result"]["steps"][-1]["visible"]["anthropic"]],
                ["fixture-anthropic"], "failed provider recovered independently")


def product_library(archive, install, snapshot):
    cli, _ = verify_product(archive, install)
    product = cli.parents[2]
    count = 0
    with tarfile.open(archive) as package:
        for item in package:
            if item.isfile() and item.name.startswith("package/dist/") and item.name.endswith((".js", ".json")):
                require(file_hash(product / item.name.removeprefix("package/")),
                        sha256(package.extractfile(item).read()).hexdigest(), item.name)
                count += 1
    require(count > 0, True, "verified published product modules")
    published_ai = snapshot.parent / "node_modules/@earendil-works/pi-ai"
    product_ai = install / "node_modules/@earendil-works/pi-ai"
    for entry in ("package.json", "dist/index.js", "dist/models.js", "dist/providers/data/.manifest.json"):
        require(file_hash(product_ai / entry), file_hash(published_ai / entry), f"frozen product dependency {entry}")
    data_manifest = json.loads((product_ai / "dist/providers/data/.manifest.json").read_text(encoding="utf-8"))
    require(data_manifest["generatedAt"], "2026-11-25T13:18:26.631Z", "published catalog generation")
    return product, count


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
        baseline = verify_baseline(args.snapshot.resolve(), SOURCES, (("ai", "providers/data/.manifest.json"),))
        product, count = product_library(args.pi_archive.resolve(), args.pi_install.resolve(), args.snapshot.resolve())
        executable = args.rust_executable.resolve(strict=True)
        directory.mkdir()
        trace = []
        for name in dict.fromkeys(args.case or CASES):
            inputs, replies = CASES[name]
            pi_dir, rust_dir = directory / name / "pi", directory / name / "rust"
            pi = observe("pi", ["node", str(HERE / "tools/catalog/observe_remote_catalog.mjs"), str(product), str(pi_dir)],
                         pi_dir, inputs, replies)
            rust = observe("rust", [str(executable), DRIVER, "--exact", "--ignored", "--nocapture"],
                           rust_dir, inputs, replies)
            compare_case(name, pi, rust, inputs, replies)
            trace.append({"name": name, "requestsPerRuntime": len(replies), "pi": pi, "rust": rust})
            print(f"{name} passed ({len(replies)} requests per runtime)", flush=True)
        write(directory / "report.json", {
            "baseline": baseline, "platform": platform.platform(), "verifiedProductFiles": count,
            "product": {"install": str(args.pi_install.resolve()), "npmSha512": PRODUCT_ARCHIVE,
                        "lockSha256": PRODUCT_LOCK, "publicEntrySha256": file_hash(product / "dist/index.js")},
            "rustExecutable": str(executable), "rustSha256": file_hash(executable), "cases": trace,
        })
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        print(str(error), file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
