"""Pair the published Pi product and opi startup catalog over literal loopback."""

from __future__ import annotations

import argparse
from collections import defaultdict, deque
from contextlib import contextmanager
from dataclasses import dataclass
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import queue
import re
import subprocess
import sys
import threading
import time
from urllib.parse import parse_qs, urlsplit

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash, runtime_environment
from catalog.replay_copilot_product_catalog import chat_history, response_events
from auth.replay_radius_profile import PRODUCT_ARCHIVE, PRODUCT_LOCK, Rpc, terminal_reply
from catalog.replay_remote_catalog import ETAG, NEW, NEW_MS, SOURCES, chat, product_library, write
from lifecycle.replay_telemetry import require, verify_baseline

DRIVER = "catalog_startup_replay::observe_startup_public_catalog"
PREVIOUS_DRIVER = "radius_profile_replay::observe_radius_profile"
PROVIDER, MODEL, EXTRA = "openai", "gpt-4.1", "fixture-public-startup"
FRESH, STALE = 4 * 3600 - 120, 4 * 3600 + 120
KEY = "synthetic-catalog-chat-key"
PREFIX = "/api/models/providers/"
MORE_SOURCES = (
    "packages/coding-agent/src/core/agent-session-services.ts",
    "packages/coding-agent/src/core/agent-session-runtime.ts",
    "packages/coding-agent/src/modes/rpc/rpc-mode.ts",
    "packages/coding-agent/src/modes/interactive/interactive-mode.ts",
    "packages/coding-agent/src/modes/interactive/model-catalog-refresh.ts",
    "packages/coding-agent/src/modes/interactive/components/model-selector.ts",
)
NODE_GUARD = r"""
let transport = globalThis.fetch;
const peer = new URL(process.env.OPI_CATALOG_REPLAY_ORIGIN);
if (peer.protocol !== "http:" || peer.hostname !== "127.0.0.1" || !peer.port) {
  throw Error("startup catalog replay requires literal loopback");
}
const fetchFixture = (input, init) => {
  const url = new URL(input instanceof Request ? input.url : input);
  if (url.origin === "https://pi.dev" && url.pathname.startsWith("/api/models/providers/")) {
    return transport(peer.origin + url.pathname + url.search, { ...init, redirect: "error" });
  }
  if (url.origin !== peer.origin) {
    process.stderr.write("OPI_CATALOG_REQUEST_BLOCKED " + url.origin + "\n");
    throw Error("unexpected non-loopback fetch origin");
  }
  return transport(input, { ...init, redirect: "error" });
};
Object.defineProperty(globalThis, "fetch", {
  get: () => fetchFixture, set: (value) => { if (value !== fetchFixture) transport = value; },
});
"""


@dataclass(frozen=True)
class Shard:
    status: int = 200
    validator: str | None = None
    held: bool = False


def rows(origin):
    return [dict(chat(EXTRA, "Public Startup Fixture"), baseUrl=origin + "/v1"),
            dict(chat(MODEL, "Updated Startup Fixture"), baseUrl=origin + "/v1")]


class Peer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, runtime):
        super().__init__(("127.0.0.1", 0), Request)
        self.runtime = runtime
        self.origin = f"http://127.0.0.1:{self.server_port}"
        self.pending = defaultdict(deque)
        self.release = threading.Event()
        self.release_model = threading.Event()
        self.hold_model = False
        self.withdraw = False
        self.changed = threading.Condition()
        self.rows = []
        self.errors = []

    def expect(self, *replies, provider=PROVIDER):
        self.pending[provider].extend(replies)

    def wait(self, method, count):
        with self.changed:
            require(self.changed.wait_for(
                lambda: sum(row["method"] == method for row in self.rows) >= count or self.errors,
                timeout=12,
            ), True, f"{self.runtime} observed {method} {count}")
            require(self.errors, [], "loopback peer errors")

    def append(self, row):
        with self.changed:
            self.rows.append(row)
            self.changed.notify_all()


class Request(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def handle_one_request(self):
        try:
            super().handle_one_request()
        except ConnectionError:
            self.close_connection = True
        except (IndexError, KeyError, ValueError) as error:
            with self.server.changed:
                self.server.errors.append(str(error))
                self.server.changed.notify_all()
            self.close_connection = True

    def reply(self, status, body, content_type, **headers):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        for name, value in headers.items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        url = urlsplit(self.path)
        name = url.path.removeprefix(PREFIX)
        require(url.path, PREFIX + name, "public shard route")
        expected = self.server.pending[name].popleft()
        for header in ("Authorization", "Proxy-Authorization", "x-api-key", "Cookie", "If-Modified-Since"):
            require(self.headers.get(header), None, f"public header {header}")
        require(self.headers.get("Accept"), "application/json", "public accept")
        require(self.headers.get("If-None-Match"), expected.validator, "public validator")
        query = {"types": ["chat,image,classifier"]}
        ua = self.headers["User-Agent"]
        if self.server.runtime == "rust":
            query["pi-version"] = ["1.6.1"]
            require(ua.startswith("opi/"), True, "Rust catalog agent")
        else:
            require(ua.startswith("pi/1.6.1 "), True, "Pi catalog agent")
        require(parse_qs(url.query), query, "catalog query")
        self.server.append({"method": "GET", "path": self.path, "status": expected.status,
                            "etagSent": expected.validator, "userAgent": ua,
                            "accountHeaders": False})
        if expected.held and not self.server.release.wait(12):
            raise ValueError("held public shard was never released")
        catalog = rows(self.server.origin)
        if expected.status == 200 and self.server.withdraw:
            catalog = [catalog[-1]]
        body = json.dumps(catalog).encode() if expected.status == 200 else b""
        self.reply(expected.status, body, "application/json", ETag=ETAG, **{"Last-Modified": NEW})

    def do_POST(self):
        require(self.path, "/v1/responses", "model endpoint")
        require(self.headers.get("Authorization"), "Bearer " + KEY, "model key")
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        require(body["model"] in (MODEL, EXTRA), True, "registered model")
        self.server.append({"method": "POST", "path": self.path, "status": 200,
                            "auth": "synthetic model key", "body": body})
        if self.server.hold_model and not self.server.release_model.wait(12):
            raise ValueError("held model request was never released")
        self.reply(200, response_events(body["model"]), "text/event-stream")


@contextmanager
def loopback(runtime):
    with Peer(runtime) as peer:
        thread = threading.Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        thread.start()
        try:
            yield peer
            require(peer.errors, [], "loopback peer errors")
            require({k: len(v) for k, v in peer.pending.items() if v}, {}, "all scripted requests sent")
        finally:
            peer.release.set()
            peer.release_model.set()
            peer.shutdown()
            thread.join(timeout=2)


def cache(root, runtime):
    return root / ("pi/models-store.json" if runtime == "pi" else "opi/remote-models.json")


def entry(root, runtime, provider=PROVIDER):
    path = cache(root, runtime)
    if not path.exists():
        return {}
    payload = json.loads(path.read_text(encoding="utf-8"))
    return payload.get("providers", payload).get(provider, {})


def millis():
    return int(time.time() * 1000)


def cached_identity(entry):
    fields = ("id", "name", "api", "baseUrl", "input", "reasoning", "contextWindow", "maxTokens", "cost")
    return (entry.get("etag"), entry.get("lastModified"),
            [{key: model.get(key) for key in fields} for model in entry["models"]])


def seed(root, peer, runtime, age=None):
    for sub in ("pi", "opi", "workspace", "synthetic-keychain", "sessions", "home"):
        (root / sub).mkdir(parents=True, exist_ok=True)
    (root / "system.txt").write_text("Respond concisely.", encoding="utf-8")
    write(root / "pi/settings.json", {
        "defaultProvider": PROVIDER, "defaultModel": MODEL, "defaultThinkingLevel": "off",
        "lastChangelogVersion": "1.6.1", "quietStartup": True,
    })
    write(root / "pi/models.json", {"providers": {PROVIDER: {"baseUrl": peer.origin + "/v1"}}})
    (root / "opi/config.toml").write_text(
        f'[providers.openai]\nbase_url = "{peer.origin}/v1"\n', encoding="utf-8")
    if age is not None:
        catalog = {PROVIDER: {"models": rows(peer.origin), "checkedAt": millis() - age * 1000,
                              "lastModified": NEW_MS, "etag": ETAG}}
        write(cache(root, runtime), catalog if runtime == "pi" else {"providers": catalog})


class Replay:
    def __init__(self, args, launcher, guard):
        self.args, self.launcher, self.guard = args, launcher, guard

    def command(self, runtime, root, peer, action, model, offline):
        home = str(root / "home")
        env = runtime_environment() | dict.fromkeys(
            ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME"), home)
        env.update({
            "OPENAI_API_KEY": KEY, "PI_CODING_AGENT_DIR": str(root / "pi"),
            "PI_SKIP_VERSION_CHECK": "1", "PI_TELEMETRY": "0", "NODE_DISABLE_COMPILE_CACHE": "1",
            "OPI_CATALOG_REPLAY_DIR": str(root), "OPI_CATALOG_REPLAY_ORIGIN": peer.origin,
            "OPI_CATALOG_REPLAY_PEER": urlsplit(peer.origin).netloc,
            "OPI_CATALOG_REPLAY_ACTION": action, "OPI_CATALOG_REPLAY_MODEL": f"openai:{model}",
            "OPI_SESSIONS_DIR": str(root / "sessions"), "RUST_MIN_STACK": "8388608",
            "HTTP_PROXY": "http://127.0.0.1:1", "HTTPS_PROXY": "http://127.0.0.1:1",
            "ALL_PROXY": "http://127.0.0.1:1", "NO_PROXY": "127.0.0.1",
        })
        if offline == "env":
            env["PI_OFFLINE"] = "1"
        if runtime == "rust":
            driver = DRIVER
            if self.args.before:
                driver = PREVIOUS_DRIVER
                env.update({"OPI_RADIUS_REPLAY_DIR": str(root), "OPI_RADIUS_REPLAY_ACTION": action,
                            "OPI_RADIUS_REPLAY_MODEL": f"openai:{model}"})
            if offline == "flag":
                env["OPI_CATALOG_REPLAY_OFFLINE"] = "1"
            return [str(self.args.rust_driver), "--ignored", "--exact", driver, "--nocapture"], env
        args = ["node", "--import", self.guard.as_uri(), str(self.launcher),
                "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-themes",
                "--no-context-files", "--no-tools", "--no-mcp", "--no-session",
                "--provider", PROVIDER, "--model", model, "--thinking", "off",
                "--system-prompt", "Respond concisely."]
        if offline == "flag":
            args.append("--offline")
        if action in ("rpc", "json"):
            args.extend(["--mode", action])
        if action == "list":
            args.extend(["--list-models", "openai"])
        if action in ("print", "json"):
            args.extend(["--print", "print fixture"])
        return args, env

    @contextmanager
    def rpc(self, runtime, root, peer, name, model=MODEL, offline=None):
        cmd, env = self.command(runtime, root, peer, "rpc", model, offline)
        err_path = root / f"{name}.err"
        with (root / f"{name}.out").open("w", encoding="utf-8") as out, err_path.open("w", encoding="utf-8") as err:
            proc = subprocess.Popen(cmd, cwd=root / "workspace", env=env, encoding="utf-8",
                                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=err)
            rpc = Rpc(proc, out)
            try:
                yield rpc
                rpc.close_input()
                rpc.exit_code = proc.wait(timeout=8)
                rpc.reader.join(timeout=2)
                errors = err_path.read_text(encoding="utf-8")
                require("OPI_CATALOG_REQUEST_BLOCKED" in errors, False, "guarded external URLs")
                if runtime == "pi" and os.name == "nt" and rpc.exit_code == 3221226505:
                    require("UV_HANDLE_CLOSING" in errors, True, "Pi Windows EOF assertion")
                else:
                    require(rpc.exit_code, 0, f"{runtime} {name} process exit")
                if runtime == "rust":
                    prefix = "OPI_RADIUS_REPLAY" if self.args.before else "OPI_CATALOG_REPLAY"
                    require(f"{prefix}_EXIT=0" in (root / f"{name}.out").read_text(encoding="utf-8"),
                            True, f"{name} Rust command exit")
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=8)
                rpc.close_input()
                rpc.reader.join(timeout=2)
                proc.stdout.close()

    def run(self, runtime, root, peer, action, offline=None):
        cmd, env = self.command(runtime, root, peer, action, EXTRA, offline)
        result = subprocess.run(cmd, cwd=root / "workspace", env=env, encoding="utf-8",
                                stdin=subprocess.DEVNULL, capture_output=True, timeout=18)
        (root / f"{action}.out").write_text(result.stdout, encoding="utf-8")
        (root / f"{action}.err").write_text(result.stderr, encoding="utf-8")
        require(result.returncode, 0, f"{runtime} {action} process exit")
        require("OPI_CATALOG_REQUEST_BLOCKED" in result.stderr, False, "guarded external URLs")
        if runtime == "rust":
            require("OPI_CATALOG_REPLAY_EXIT=0" in result.stdout, True, "Rust command exit")
        return result.stdout

    @contextmanager
    def tty(self, runtime, root, peer):
        import errno
        import fcntl
        import pty
        import select as io_select
        import struct
        import termios

        cmd, env = self.command(runtime, root, peer, "tui", MODEL, None)
        env["TERM"] = "xterm-256color"
        # The disabled file tools are discovered by Pi's TUI initializer.
        # Keep their availability probe local even on minimal Linux hosts.
        tools = root / "terminal-fixture-bin"
        tools.mkdir()
        for tool in ("fd", "rg"):
            stub = tools / tool
            stub.write_text("#!/bin/sh\nexit 127\n", encoding="utf-8")
            stub.chmod(0o700)
        env["PATH"] = str(tools) + os.pathsep + env["PATH"]
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 132, 0, 0))
        transcript = bytearray()

        def read_terminal():
            if io_select.select([master], [], [], 0.025)[0]:
                try:
                    transcript.extend(os.read(master, 32768))
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise

        def seen(pattern, start=0, *, compact=False):
            def read_and_find():
                read_terminal()
                rendered = re.sub(rb"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07]*\x07)", b"",
                                  transcript[start:]).lower()
                return pattern in (b"".join(rendered.split()) if compact else rendered)
            wait_until(read_and_find, f"{runtime} TUI output {pattern!r}")

        with (root / "tui.err").open("w", encoding="utf-8") as errors:
            try:
                process = subprocess.Popen(cmd, cwd=root / "workspace", env=env,
                                           stdin=slave, stdout=slave, stderr=errors)
            finally:
                os.close(slave)
            try:
                yield lambda keys: os.write(master, keys), seen, transcript
                require(process.wait(timeout=8), 0, f"{runtime} TUI exit")
                for _ in range(8):
                    read_terminal()
                require(b"OPI_CATALOG_REPLAY_EXIT=0" in transcript
                        if runtime == "rust" else True, True, "TUI core exit")
                require("OPI_CATALOG_REQUEST_BLOCKED" in (root / "tui.err").read_text(encoding="utf-8"),
                        False, "TUI guarded external URLs")
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait(timeout=8)
                (root / "tui.tty").write_bytes(transcript)
                os.close(master)


def select(rpc, runtime, model, identifier):
    fields = {"provider": PROVIDER, "modelId": model} if runtime == "pi" else {"model": f"openai:{model}"}
    rpc.send("set_model", identifier, **fields)
    return rpc.response(identifier, expect_success=False)["success"]


def wait_until(lookup, label):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        if lookup():
            return
        time.sleep(0.025)
    raise ValueError(f"no {label}")


def turn(rpc, runtime, identifier, message):
    start = len(rpc.rows)
    rpc.send("prompt", identifier, message=message)
    rpc.response(identifier)
    terminal, settled = ("agent_end", "agent_settled") if runtime == "pi" else ("AgentEnd", "run_summary")
    end = rpc.wait(lambda row: row.get("type") == terminal, terminal)
    rpc.wait(lambda row: row.get("type") == settled, settled)
    events = [row["type"] for row in rpc.rows[start:]]
    require([event for event in events if event in (terminal, settled)], [terminal, settled], "turn ordering")
    reply = terminal_reply(end, runtime)
    require((reply["text"], reply["stop"], reply["usage"]), ("ready", "stop", [2, 1, 3]), "completed model turn")
    return {"events": events, "reply": reply}


def cold(replay, runtime, root, peer):
    seed(root, peer, runtime)
    if replay.args.before and runtime == "rust":
        with replay.rpc(runtime, root, peer, "before") as rpc:
            require(rpc.state(runtime), f"openai:{MODEL}", "previous Rust startup model")
            require(select(rpc, runtime, EXTRA, "missing"), False, "no startup catalog in previous Rust")
            first = turn(rpc, runtime, "first", "first turn uses the bundled model")
        require(entry(root, runtime), {}, "previous Rust did not create a catalog")
        require([row["method"] for row in peer.rows], ["POST"], "previous Rust startup has no shard request")
        return {"turns": [first], "exit": rpc.exit_code}
    peer.expect(Shard(held=True))
    with replay.rpc(runtime, root, peer, "cold") as rpc:
        require(rpc.state(runtime), f"openai:{MODEL}", "startup model while public fetch is held")
        peer.wait("GET", 1)
        require(select(rpc, runtime, EXTRA, "not-yet"), False, "unpublished catalog model")
        first = turn(rpc, runtime, "first", "first turn uses the bundled model")
        require(entry(root, runtime), {}, "empty cache before release")
        peer.release.set()
        attempts = iter(range(500))
        wait_until(lambda: select(rpc, runtime, EXTRA, f"select-{next(attempts)}"), "live catalog selection")
        second = turn(rpc, runtime, "second", "second turn uses the refreshed model")
    require(entry(root, runtime)["etag"], ETAG, "wrote new cache")
    require([row["method"] for row in peer.rows], ["GET", "POST", "POST"], "public and model ordering")
    return {"turns": [first, second], "exit": rpc.exit_code}


def local_paths(replay, runtime, root, peer):
    seed(root, peer, runtime, STALE)
    saved = cache(root, runtime).read_bytes()
    require(EXTRA in replay.run(runtime, root, peer, "list"), True, "list uses cache")
    for mode in ("env", "flag"):
        with replay.rpc(runtime, root, peer, mode, EXTRA, mode) as rpc:
            require(rpc.state(runtime), f"openai:{EXTRA}", "offline cached startup")
            require(select(rpc, runtime, EXTRA, "cached"), True, "offline cached model selectable")
    replay.run(runtime, root, peer, "print")
    replay.run(runtime, root, peer, "json")
    require(cache(root, runtime).read_bytes(), saved, "local entry points preserve stale cache")
    seed(root, peer, runtime, FRESH)
    fresh = cache(root, runtime).read_bytes()
    with replay.rpc(runtime, root, peer, "fresh", EXTRA) as rpc:
        require(rpc.state(runtime), f"openai:{EXTRA}", "four-hour cache hit")
        observations = [turn(rpc, runtime, "warm", "warm session uses cached model")]
    require(cache(root, runtime).read_bytes(), fresh, "online startup preserves fresh cache")
    require([row["method"] for row in peer.rows], ["POST"] * 3, "warm entry points use only model network")
    return {"turns": observations}


def revalidate(replay, runtime, root, peer, status):
    seed(root, peer, runtime, STALE)
    old = entry(root, runtime)
    count = 1 if status == 304 else 3
    peer.expect(*(Shard(status, ETAG) for _ in range(count)))
    with replay.rpc(runtime, root, peer, "revalidate", EXTRA) as rpc:
        require(rpc.state(runtime), f"openai:{EXTRA}", "stale cached startup")
        peer.wait("GET", count)
        wait_until(lambda: entry(root, runtime).get("checkedAt", 0) > old["checkedAt"], "cache revalidation")
        new = entry(root, runtime)
        require(cached_identity(new), cached_identity(old), "status preserves model metadata and validator")
        require(select(rpc, runtime, EXTRA, "live-cache"), True, "usable cached catalog")
    with replay.rpc(runtime, root, peer, "reopen", EXTRA) as rpc:
        require(rpc.state(runtime), f"openai:{EXTRA}", "cache still usable on reopen")
    require(len(peer.rows), count, "retry and fresh re-open request count")
    return {"status": status, "attempts": count}


def recover(replay, runtime, root, peer):
    seed(root, peer, runtime)
    peer.expect(Shard(503), Shard(503), Shard(503))
    with replay.rpc(runtime, root, peer, "failure") as rpc:
        require(rpc.state(runtime), f"openai:{MODEL}", "cold failure uses bundled model")
        peer.wait("GET", 3)
        wait_until(lambda: entry(root, runtime).get("checkedAt") is not None, "first failed check")
        require(entry(root, runtime).get("lastModified"), None, "cold failure has no cache version")
    peer.expect(Shard())
    with replay.rpc(runtime, root, peer, "recovered") as rpc:
        peer.wait("GET", 4)
        wait_until(lambda: entry(root, runtime).get("lastModified") == NEW_MS, "persisted recovery")
        require(rpc.state(runtime), f"openai:{MODEL}", "recovered from prior transport status")
    require(len(peer.rows), 4, "cold cache retries immediately on reopen")
    return {"statuses": [row["status"] for row in peer.rows]}


def cancel_and_reopen(replay, runtime, root, peer):
    seed(root, peer, runtime, STALE)
    old = cache(root, runtime).read_bytes()
    peer.expect(Shard(validator=ETAG, held=True))
    peer.hold_model = True
    with replay.rpc(runtime, root, peer, "cancel") as rpc:
        require(rpc.state(runtime), f"openai:{MODEL}", "ready with pending catalog")
        peer.wait("GET", 1)
        rpc.send("prompt", "exit-turn", message="stop the active turn when closing")
        rpc.response("exit-turn")
        peer.wait("POST", 1)
        require(cache(root, runtime).read_bytes(), old, "request is still held")
    first_exit = rpc.exit_code
    require(cache(root, runtime).read_bytes(), old, "graceful exit kept old cache")
    peer.release.set()
    peer.release_model.set()
    peer.expect(Shard(304, ETAG))
    with replay.rpc(runtime, root, peer, "reopen", EXTRA) as rpc:
        require(rpc.state(runtime), f"openai:{EXTRA}", "reopen while validator is reused")
        peer.wait("GET", 2)
        wait_until(lambda: cache(root, runtime).read_bytes() != old, "reopened cache update")
    require([row["method"] for row in peer.rows], ["GET", "POST", "GET"], "no retry from the exited runtime")
    return {"firstExit": first_exit, "reopenExit": rpc.exit_code}


def turn_abort(replay, runtime, root, peer):
    seed(root, peer, runtime)
    peer.expect(Shard(held=True))
    peer.hold_model = True
    with replay.rpc(runtime, root, peer, "abort") as rpc:
        require(rpc.state(runtime), f"openai:{MODEL}", "ready before abort")
        peer.wait("GET", 1)
        rpc.send("prompt", "held-turn", message="cancel this model turn")
        rpc.response("held-turn")
        peer.wait("POST", 1)
        rpc.send("abort", "cancel")
        rpc.response("cancel")
        terminal, settled = ("agent_end", "agent_settled") if runtime == "pi" else ("AgentEnd", "run_summary")
        for kind in (terminal, settled):
            if not any(row["type"] == kind for row in rpc.rows):
                rpc.wait(lambda row: row.get("type") == kind, kind)
        end = next(row for row in rpc.rows if row["type"] == terminal)
        require([row["type"] for row in rpc.rows if row["type"] in (terminal, settled)],
                [terminal, settled], "aborted terminal precedes settlement")
        require(entry(root, runtime), {}, "model abort leaves catalog in flight")
        peer.release_model.set()
        peer.release.set()
        wait_until(lambda: entry(root, runtime).get("etag") == ETAG, "catalog survived model abort")
    require([row["method"] for row in peer.rows], ["GET", "POST"], "model abort does not retry")
    return {"eventOrder": [row["type"] for row in rpc.rows], "terminal": end}


def withdrawn_model(replay, runtime, root, peer):
    seed(root, peer, runtime, STALE)
    peer.expect(Shard(validator=ETAG))
    peer.withdraw = True
    with replay.rpc(runtime, root, peer, "withdraw", EXTRA) as rpc:
        require(rpc.state(runtime), f"openai:{EXTRA}", "startup-only model selected")
        peer.wait("GET", 1)
        wait_until(lambda: [row["id"] for row in entry(root, runtime).get("models", [])] == [MODEL],
                   "withdrawal persisted")
        finished = turn(rpc, runtime, "held-selection", "preserve the selected cached model")
    with replay.rpc(runtime, root, peer, "withdraw-reopen") as rpc:
        require(rpc.state(runtime), f"openai:{MODEL}", "bundled model after reopening")
        require(select(rpc, runtime, EXTRA, "withdrawn"), False, "withdrawn model dropped on reopen")
    return {"turns": [finished]}


def expired_public_auth(replay, runtime, root, peer):
    seed(root, peer, runtime)
    provider = "github-copilot"
    digest = sha256(provider.encode()).hexdigest()
    if runtime == "pi":
        auth = root / "pi/auth.json"
        write(auth, {provider: {"type": "oauth", "access": "expired-fixture",
                                "refresh": "synthetic-unused-grant", "expires": 1}})
    else:
        pseudo_keychain = root / "synthetic-keychain"
        auth = pseudo_keychain / f"opi-{digest}"
        write(auth, {"version": 1, "kind": "oauth", "access": "expired-fixture",
                     "refresh": "synthetic-unused-grant", "expires_at": 1})
        (pseudo_keychain / f"opi.presence-{digest}").write_text("oauth_token", encoding="utf-8")
    original = auth.read_bytes()
    peer.expect(Shard())
    peer.expect(Shard(404), provider=provider)
    with replay.rpc(runtime, root, peer, "expired") as rpc:
        require(rpc.state(runtime), f"openai:{MODEL}", "expired Copilot credential is inactive")
        peer.wait("GET", 2)
        wait_until(lambda: entry(root, runtime, provider).get("lastModified") == 0, "unsupported cache")
    require(auth.read_bytes(), original, "expired OAuth entry was never refreshed")
    return {"oauthUnchanged": True}


def tty_catalog(replay, runtime, root, peer):
    seed(root, peer, runtime)
    peer.expect(Shard(held=True))
    with replay.tty(runtime, root, peer) as (send, seen, transcript):
        peer.wait("GET", 1)
        seen(MODEL.encode())
        send(b"tui first prompt\r")
        peer.wait("POST", 1)
        seen(b"ready")
        require(entry(root, runtime), {}, "TUI served a turn before the refresh landed")
        peer.release.set()
        wait_until(lambda: entry(root, runtime).get("etag") == ETAG, "TUI cache publication")
        start = len(transcript)
        send(b"/model\r")
        seen(b"select model" if runtime == "rust" else b"only showing models", start)
        send(b"Public Startup Fixture")
        seen(b"public startup fixture", start)
        send(b"\r")
        if runtime == "rust":
            seen(b"modelswitched:openai:" + EXTRA.encode(), start, compact=True)
        else:
            seen(EXTRA.encode(), start)
        send(b"tui second prompt\r")
        peer.wait("POST", 2)
        seen(b"ready", start)
        send(b"/quit\r" if runtime == "pi" else b"quit\r")
    require([row["method"] for row in peer.rows], ["GET", "POST", "POST"], "TUI request order")
    return {"freshSelection": True}


SCENARIOS = {
    "cold": cold, "local": local_paths, "304": lambda *args: revalidate(*args, 304),
    "stale-503": lambda *args: revalidate(*args, 503), "cold-503": recover,
    "cancel-reopen": cancel_and_reopen,
    "turn-abort": turn_abort, "withdrawn-model": withdrawn_model, "expired-public-auth": expired_public_auth,
    "tty": tty_catalog,
}


def projection(observed):
    return [(row["path"].split("?")[0], row["status"], row.get("etagSent"))
            if row["method"] == "GET" else
            (row["path"], row["body"]["model"], chat_history(row["body"]), row["body"].get("max_output_tokens"))
            for row in observed["wire"]]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("snapshot", "pi-archive", "pi-install", "rust-driver", "output"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    parser.add_argument("--before", action="store_true")
    parser.add_argument("--side", choices=("pi", "rust"))
    parser.add_argument("--case", action="append", choices=SCENARIOS)
    args = parser.parse_args()
    try:
        baseline = verify_baseline(args.snapshot, SOURCES + MORE_SOURCES, ())
        product, count = product_library(args.pi_archive, args.pi_install, args.snapshot)
        args.output.mkdir(parents=True, exist_ok=False)
        guard = (args.output / "loopback-guard.mjs").resolve()
        guard.write_text(NODE_GUARD, encoding="utf-8")
        replay = Replay(args, product / "dist/bundle/cli.js", guard)
        report = {"baseline": baseline, "published": {"archive": PRODUCT_ARCHIVE, "lock": PRODUCT_LOCK,
                  "modules": count}, "rustDriver": file_hash(args.rust_driver),
                  "platform": platform.system(), "scenarios": {}}
        for name in args.case or [case for case in SCENARIOS if case != "tty"]:
            results = {}
            for runtime in (args.side,) if args.side else ("pi", "rust"):
                with loopback(runtime) as peer:
                    root = (args.output / name / runtime).resolve()
                    try:
                        results[runtime] = SCENARIOS[name](replay, runtime, root, peer)
                    finally:
                        write(root / "wire.json", peer.rows)
                    results[runtime]["wire"] = peer.rows
            if not args.side and not args.before:
                rust, pi = projection(results["rust"]), projection(results["pi"])
                if name == "expired-public-auth":
                    rust, pi = sorted(rust), sorted(pi)
                require(rust, pi, f"{name} public and model wire")
            report["scenarios"][name] = results
            print(f"PASS {name}", flush=True)
        write(args.output / "report.json", report)
        return 0
    except (KeyError, OSError, ValueError, queue.Empty, subprocess.SubprocessError) as error:
        print(f"startup catalog replay failed: {error!r}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
