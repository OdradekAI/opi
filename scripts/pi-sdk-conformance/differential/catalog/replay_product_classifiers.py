"""Pair Pi's published product registry and opi's CodingHarness classifier calls."""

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
import ssl
import subprocess
import sys
import threading
import time

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash, runtime_environment
from catalog.replay_copilot_catalog import TLS_FIXTURES, pem_fixture
from catalog.replay_copilot_product_catalog import chat_row, classifier_row
from catalog.replay_remote_catalog import HERE, NEW_MS, OLD_MS, product_library, write
from lifecycle.replay_telemetry import require, verify_baseline

DRIVER = "harness::classifier_replay::observe_product_classifiers"
PROVIDER = "github-copilot"
LUNA, MICROSOFT = "gpt-6-luna-decisions", "microsoft-decision-1"
SHARED, SYSTEM, CHAT_ONLY = "fixture-shared", "fixture-system-one", "gpt-6.1-sol"
DECISIONS, SYSTEM_ONE = "openai-decisions", "typesafe-system-one"
LOOKUP = (LUNA, MICROSOFT, SHARED, SYSTEM, CHAT_ONLY)
BUILTIN = sorted((LUNA, MICROSOFT))
MERGED = sorted((*BUILTIN, SHARED, SYSTEM))
SOURCES = (
    "packages/coding-agent/src/index.ts",
    "packages/coding-agent/src/core/model-registry.ts",
    "packages/coding-agent/src/core/model-runtime.ts",
    "packages/coding-agent/src/core/agent-session-services.ts",
    "packages/coding-agent/src/core/remote-catalog-provider.ts",
    "packages/coding-agent/src/core/runtime-credentials.ts",
    "packages/coding-agent/src/extensions/codemode/execute.ts",
    "packages/coding-agent/src/modes/rpc/rpc-mode.ts",
    "packages/ai/src/models.ts",
    "packages/ai/src/auth/resolve.ts",
    "packages/ai/src/auth/oauth/github-copilot.ts",
    "packages/ai/src/providers/github-copilot.ts",
    "packages/ai/src/providers/github-copilot.models.ts",
    "packages/ai/src/api/classifier-shared.ts",
    "packages/ai/src/api/openai-decisions.ts",
    "packages/ai/src/api/typesafe-system-one.ts",
    "packages/ai/src/api/system-one-shared.ts",
    "packages/ai/src/utils/model-operations.ts",
)
AI_DIST = ("auth/resolve.js", "auth/oauth/github-copilot.js", "providers/github-copilot.js", "providers/github-copilot.models.js",
           "api/classifier-shared.js", "api/openai-decisions.js", "api/typesafe-system-one.js",
           "api/system-one-shared.js", "utils/model-operations.js")
CONTEXT = {"state": {"fixture": "product classifier", "ordinal": 1},
           "questions": {"approved": {"type": "bool", "instructions": "Inspect the fixture",
                                     "criteria": {"true": "Fixture found", "false": "Fixture missing"}}}}
USAGE = {"input_tokens": 2000, "output_tokens": 40,
         "input_tokens_details": {"cached_tokens": 1600, "cache_write_tokens": 100}}
RATES = {"input": 1, "output": 2, "cacheRead": .1, "cacheWrite": .4}
ROWS = [chat_row(SHARED, "openai-completions", 1536),
        {**classifier_row(SHARED, DECISIONS), "cost": RATES,
         "headers": {"x-fixture-shard": "remote-metadata"}},
        {**classifier_row(SYSTEM, SYSTEM_ONE), "cost": RATES}]
A = {"name": "a", "chat": [SHARED], "classifiers": [SYSTEM, "entitlement-without-record"]}
B = {"name": "b", "chat": [], "classifiers": [SHARED]}
EMPTY = {"name": "empty", "chat": [SHARED], "classifiers": []}
LEGACY = {"name": "legacy", "chat": []}
EXPIRED = {**B, "expired": True}


def listing(name, available, **options):
    return {"name": name, "action": "list", "available": available, **options}


def call(name, id_=SHARED, *, account="a", statuses=(200,), mode="", terminal="stop", **options):
    return {"name": name, "action": "classify", "id": id_, "accountName": account,
            "statuses": statuses, "mode": mode, "terminal": terminal, **options}


def cancellation(mode):
    statuses = () if mode == "pre-cancel" else (503,) if mode == "cancel-backoff" else (200,)
    return [call(mode, mode=mode, statuses=statuses, terminal="aborted"),
            call("recovery", SYSTEM, mode="ordered")]


CASES = {
    "account-rotation": (A, NEW_MS, True, [
        listing("warm-a", [SYSTEM]), call("a-system-one", SYSTEM, mode="ordered"),
        listing("switch-account", [SHARED], account=B),
        call("b-hidden-explicit", SYSTEM, account="b"), call("b-decisions", account="b"),
        listing("explicit-empty", [], account=EMPTY), listing("legacy-missing", MERGED, account=LEGACY),
        listing("logout-env-fallback", MERGED, account=None),
        listing("reopen", MERGED, action="reopen"),
    ]),
    "signed-out": (None, NEW_MS, False, [
        listing("no-account", []), call("no-auth", statuses=(), terminal="error"),
        call("chat-is-not-classifier", CHAT_ONLY, statuses=(), terminal="selection"),
        call("wrong-provider", provider="openai", statuses=(), terminal="selection"),
    ]),
    "env-only": (None, NEW_MS, True, [listing("environment", MERGED)]),
    "old-cache": (LEGACY, OLD_MS, False, [
        listing("outdated-cache", BUILTIN), call("unadmitted-model", statuses=(), terminal="selection"),
    ]),
    "expired-account": (EXPIRED, NEW_MS, True, [
        listing("expired-listed", [SHARED]),
        call("expired-pre-cancel", account="b", mode="pre-cancel", statuses=(), terminal="aborted"),
    ]),
    "retry-and-result": (A, NEW_MS, False, [
        call("retry-decisions", statuses=(503, 200), mode="ordered"),
        call("system-one-invalid-answer", SYSTEM, mode="invalid-answer", terminal="error"),
    ]),
    "terminal-http-errors": (B, NEW_MS, False, [
        call("decisions-gateway-timeout", account="b", statuses=(504,), terminal="error"),
        call("decisions-unauthorized", account="b", statuses=(401,), terminal="error"),
    ]),
    **{mode: (A, NEW_MS, False, cancellation(mode)) for mode in
       ("pre-cancel", "cancel-headers", "cancel-body", "cancel-backoff")},
}


@dataclass(frozen=True)
class Reply:
    step: dict
    attempt: int
    status: int

    @property
    def path(self):
        endpoint = "systemone" if self.step["id"] == SYSTEM else "decisions"
        return f"/account-{self.step['accountName']}/v1/{endpoint}"

    @property
    def label(self):
        return f"{self.step['name']}-{self.attempt}"

    def body(self):
        if self.status >= 400:
            return {"error": {"message": "private-upstream-fixture"}}
        system = self.step["id"] == SYSTEM
        answers = ({"approved": {"type": "noul", "noul": .8}} if system else
                   [{"name": "approved", "type": "predicate", "probability": .8}])
        if self.step["mode"] == "invalid-answer":
            answers = {}
        return {"id": f"{self.label}-id", "answers": answers, "usage": USAGE}


def replies(steps):
    return [Reply(step, i, status) for step in steps if step["action"] == "classify"
            for i, status in enumerate(step["statuses"], 1)]


@contextmanager
def serve(directory, expected, tls):
    pending, requests, release, errors = deque(expected), [], [], []
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_GET(self):
            errors.append(f"unexpected GET {self.path}")
            self.send_error(400)

        def do_POST(self):
            self.close_connection = True
            headers = {name.lower(): value for name, value in self.headers.items()}
            body = json.loads(self.rfile.read(int(headers["content-length"])))
            with lock:
                reply = pending[0] if pending else None
                if not reply or self.path != reply.path or headers.get("x-fixture-step") != reply.step["name"]:
                    errors.append(f"unexpected POST {self.path} ({headers.get('x-fixture-step')})")
                    self.send_error(400)
                    return
                pending.popleft()
                requests.append({"path": self.path, "headers": headers, "body": body, "status": reply.status})
            mode = reply.step["mode"]
            name = reply.step["name"]
            if mode == "cancel-headers":
                self.await_disconnect(name)
                return
            held_body = mode == "cancel-body"
            payload = json.dumps(reply.body()).encode()
            self.send_response(reply.status)
            self.send_header("x-fixture-attempt", reply.label)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(4096 if held_body else len(payload)))
            if mode == "cancel-backoff":
                self.send_header("Retry-After", "2")
            self.end_headers()
            if held_body:
                self.wfile.write(b"{")
                self.wfile.flush()
                self.await_disconnect(name)
                return
            if mode == "ordered" and reply.status == 200:
                checkpoint = directory / f"{name}.headers-200"
                deadline = time.monotonic() + 8
                while not checkpoint.exists() and time.monotonic() < deadline:
                    time.sleep(.005)
                if not checkpoint.exists():
                    errors.append(f"response observer failed to release {name}")
                else:
                    release.append([name, "body-after-head"])
            self.wfile.write(payload)

        def await_disconnect(self, name):
            (directory / f"{name}.ready").touch()
            self.connection.settimeout(8)
            try:
                if self.connection.recv(1):
                    errors.append(f"unexpected bytes on held request {name}")
                    return
            except (ConnectionResetError, ConnectionAbortedError, ssl.SSLEOFError):
                pass
            except TimeoutError:
                errors.append(f"held request was left open: {name}")
                return
            release.append([name, "disconnected"])

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        if tls:
            server.socket = tls.wrap_socket(server.socket, server_side=True)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            origin = f"{'https' if tls else 'http'}://127.0.0.1:{server.server_port}"
            yield origin, requests, release, errors, pending
        finally:
            server.shutdown()
            thread.join()


def seed(directory, runtime, origin, account, cache):
    for subdir in ("home", "workspace", "agent", "opi", "keychain", "sessions"):
        (directory / subdir).mkdir(parents=True)
    host = origin.split("://", 1)[1]
    if account:
        name = account["name"]
        access = f"tid=fixture-{name};proxy-ep={host}/account-{name};"
        expires = 1 if account.get("expired") else 4_102_444_800
        secret = {"access": access, "refresh": "synthetic-unused-grant"}
        if runtime == "pi":
            lists = {name: account[key] for key, name in (("chat", "availableModelIds"),
                     ("classifiers", "availableClassifierModelIds")) if key in account}
            write(directory / "agent/auth.json", {PROVIDER: {**secret, **lists, "type": "oauth", "expires": expires * 1000}})
        else:
            digest = sha256(PROVIDER.encode()).hexdigest()
            write(directory / "keychain" / f"opi-{digest}", {**secret, "version": 1, "kind": "oauth",
                  "expires_at": expires, "base_url": f"{origin}/account-{name}",
                  "available_model_ids": account.get("chat"), "available_classifier_model_ids": account.get("classifiers")})
            (directory / "keychain" / f"opi.presence-{digest}").write_text("oauth_token", encoding="utf-8")
    entry = {PROVIDER: {"models": ROWS, "lastModified": cache, "checkedAt": NEW_MS}}
    path = directory / ("agent/models-store.json" if runtime == "pi" else "opi/remote-models.json")
    write(path, entry if runtime == "pi" else {"providers": entry, "revision": 1})
    return path


def observe(runtime, command, directory, case, tls, ca):
    account, cache, use_env, steps = CASES[case]
    expected = replies(steps)
    with serve(directory, expected, tls) as (origin, requests, release, errors, pending):
        cache_file = seed(directory, runtime, origin, account, cache)
        cache_before = file_hash(cache_file)
        write(directory / "input.json", {"origin": origin, "context": CONTEXT, "lookup": LOOKUP, "steps": steps,
              "activeModel": f"{PROVIDER}:{CHAT_ONLY}" if case == "retry-and-result" else "openai:gpt-4.1"})
        home = str(directory / "home")
        blocked_proxy = "http://127.0.0.1:1"
        env = runtime_environment() | {key: home for key in
                ("HOME", "USERPROFILE", "LOCALAPPDATA", "APPDATA", "XDG_CONFIG_HOME")}
        env.update(PI_CODING_AGENT_DIR=str(directory / "agent"), OPI_SESSIONS_DIR=str(directory / "sessions"),
                   OPI_CLASSIFIER_REPLAY_DIR=str(directory), PI_OFFLINE="1", PI_TELEMETRY="0",
                   OPENAI_API_KEY="synthetic-unused-openai-key", RUST_MIN_STACK="8388608",
                   DBUS_SESSION_BUS_ADDRESS="unix:path=" + str(directory / "absent-session-bus"),
                   HTTP_PROXY=blocked_proxy, HTTPS_PROXY=blocked_proxy, ALL_PROXY=blocked_proxy, NO_PROXY="127.0.0.1")
        if use_env:
            env["COPILOT_GITHUB_TOKEN"] = "synthetic-environment-bearer"
        if tls:
            env["NODE_EXTRA_CA_CERTS"] = str(ca)
        process = subprocess.run(command, cwd=directory / "workspace", env=env, capture_output=True, timeout=40)
        (directory / "stdout.log").write_bytes(process.stdout)
        (directory / "stderr.log").write_bytes(process.stderr)
        require(process.returncode, 0, f"{runtime} product driver, see {directory}")
        write(directory / "wire.json", {"requests": requests, "release": release, "errors": errors})
        require(errors, [], "loopback fixture")
        require(len(pending), 0, "unconsumed replies")
        require(file_hash(cache_file), cache_before, "offline catalog cache bytes")
        return {"origin": origin, "requests": requests, "release": release, "cacheSha256": cache_before,
                "result": json.loads((directory / "result.json").read_text(encoding="utf-8"))}


def wire(runtime, trace, expected):
    require(len(trace["requests"]), len(expected), "classifier request count")
    host = trace["origin"].split("://", 1)[1]
    projected = []
    for request, reply in zip(trace["requests"], expected, strict=True):
        headers, body = request["headers"], request["body"]
        require(request["path"], reply.path, "classifier endpoint")
        require(request["status"], reply.status, "fixture response status")
        account = reply.step["accountName"]
        require(headers.get("authorization"), f"Bearer tid=fixture-{account};proxy-ep={host}/account-{account};",
                "request-time account bearer")
        require(headers.get("x-api-key"), None, "no API-key header for the Copilot bearer")
        require(headers.get("x-fixture-option"), "product-sdk", "call header")
        require(headers.get("x-fixture-step"), reply.step["name"], "request belongs to this operation")
        require(body["fixture_hook"], "applied", "payload callback transformation")
        require(body["model"], reply.step["id"], "wire model ID")
        if reply.path.endswith("/decisions"):
            require(json.loads(body["input"]), CONTEXT["state"], "Decisions input")
            require(body["questions"], [{"name": "approved", "type": "predicate",
                   "instructions": "Inspect the fixture\n\nTrue means: Fixture found\nFalse means: Fixture missing"}],
                   "Decisions question")
        else:
            require(body["state"], CONTEXT["state"], "System One state")
            require(body["questions"], {"approved": {**CONTEXT["questions"]["approved"], "type": "noul"}},
                    "System One question")
        shard_header = "remote-metadata" if runtime == "pi" and reply.step["id"] == SHARED else None
        require(headers.get("x-fixture-shard"), shard_header, "documented classifier shard header policy")
        projected.append([request["path"], request["status"], body])
    return projected


def compare(runtime, trace, steps, expected):
    require(len(trace["result"]), len(steps), "ordered product step count")
    projected = []
    released = []
    for observed, step in zip(trace["result"], steps, strict=True):
        name, result = step["name"], observed["output"]
        require(observed["name"], name, "product step order")
        if step["action"] != "classify":
            require(result["available"], step["available"], "account-filtered classifier IDs")
            known = [record[0] if record else None for record in result["records"]]
            cached = name != "outdated-cache"
            require(known, [LUNA, MICROSOFT, SHARED if cached else None, SYSTEM if cached else None, None],
                    "known classifier lookup is operation-qualified and account-independent")
            for record in filter(None, result["records"]):
                remote_base = runtime == "pi" and record[0] in (SHARED, SYSTEM)
                base = "https://catalog-fixture.invalid" if remote_base else "https://api.individual.githubcopilot.com"
                require(record[4], base, "documented classifier model endpoint policy")
            projected.append({"available": result["available"],
                              "records": [r[:4] if r else None for r in result["records"]]})
            continue
        heads = [reply for reply in expected if reply.step["name"] == name]
        terminal, mode = step["terminal"], step["mode"]
        if terminal == "selection":
            require(result, {"events": [["selection-error"]],
                             "selection": [step.get("provider", PROVIDER), step["id"]]}, "local selection failure")
            projected.append(result)
            continue
        events = [["payload"]] if heads else []
        if mode != "cancel-headers":
            events.extend(["response", head.status, head.label] for head in heads)
        events.append(["result", terminal])
        require(result["events"], events, "payload, headers and terminal result ordering")
        if mode in ("cancel-headers", "cancel-body"):
            released.append([name, "disconnected"])
        if mode == "ordered":
            released.append([name, "body-after-head"])
        model_result = result["result"].copy()
        system = step["id"] == SYSTEM
        require([model_result["provider"], model_result["model"], model_result["api"]],
                [PROVIDER, step["id"], SYSTEM_ONE if system else DECISIONS], "result identity")
        parsed = terminal == "stop" or mode == "invalid-answer"
        require(model_result["responseId"], heads[-1].label + "-id" if parsed and system else None, "response ID")
        require(model_result["probability"], .8 if terminal == "stop" else None, "classifier answer")
        require(model_result["usage"], [300, 40, 1600, 100, 2040] if parsed else None, "reported usage buckets")
        cost = model_result["cost"]
        if parsed:
            require(round(cost, 12), .00058, "catalog-rated cost")
            model_result["cost"] = round(cost, 12)
        else:
            require(cost, None, "no cost when no usage was observed")
        error = model_result.pop("error")
        require(bool(error), terminal != "stop", "terminal diagnostic")
        if runtime == "rust" and error:
            require("private-upstream-fixture" in error or "synthetic-unused-grant" in error, False, "error redaction")
        projected.append({"events": events, "result": model_result})
    require(sorted(trace["release"]), sorted(released), "held response observer or connection release")
    return projected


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
        baseline = verify_baseline(args.snapshot.resolve(), SOURCES, tuple(("ai", path) for path in AI_DIST))
        product, count = product_library(args.pi_archive.resolve(), args.pi_install.resolve(), args.snapshot.resolve())
        for path in AI_DIST:
            require(file_hash(args.pi_install / "node_modules/@earendil-works/pi-ai/dist" / path),
                    baseline["dist"][f"packages/ai/dist/{path}"], "actual published product AI dependency")
        if args.side != "pi" and args.rust_executable is None:
            raise ValueError("--rust-executable is required when replaying Rust")
        driver = args.rust_executable.resolve(strict=True) if args.rust_executable else None
        directory.mkdir()
        ca, cert, key = [directory / f"{kind}.pem" for kind in ("ca", "cert", "key")]
        pem = TLS_FIXTURES.read_text(encoding="utf-8")
        for path, name in ((ca, "CERT_CA"), (cert, "CERT_SERVER_RSA"), (key, "KEY_SERVER_RSA")):
            path.write_text(pem_fixture(pem, name), encoding="ascii")
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(cert, key)
        outcomes = []
        for case in dict.fromkeys(args.case or CASES):
            expected = replies(CASES[case][3])
            results, projections = {}, {}
            for runtime in (args.side,) if args.side else ("pi", "rust"):
                work = directory / case / runtime
                command = (["node", str(HERE / "tools/catalog/observe_product_classifiers.mjs"), str(product), str(work)]
                           if runtime == "pi" else [str(driver), DRIVER, "--exact", "--ignored", "--nocapture"])
                result = observe(runtime, command, work, case, tls if runtime == "pi" else None, ca)
                projections[runtime] = (wire(runtime, result, expected), compare(runtime, result, CASES[case][3], expected))
                results[runtime] = result
            if not args.side:
                require(projections["rust"], projections["pi"], f"{case} paired wire and ordered results")
            outcomes.append({"case": case, "requestsPerRuntime": len(expected), "runtimes": results})
            print(f"{case} passed ({len(expected)} POSTs per runtime)", flush=True)
        write(directory / "report.json", {"baseline": baseline, "platform": platform.platform(),
              "verifiedProductFiles": count, "rustSha256": file_hash(driver) if driver else None, "cases": outcomes})
    except (OSError, ValueError, subprocess.SubprocessError) as failure:
        print(f"product classifier replay failed: {failure}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
