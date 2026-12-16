"""Pair OpenRouter login, migration, and model refresh through the product terminals and RPC."""

from __future__ import annotations

import argparse
from collections import deque
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from dataclasses import dataclass
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import base64
import json
import os
from pathlib import Path
import platform
import queue
import re
import select as io_select
import shutil
import signal
import socket
import subprocess
import sys
import tarfile
import threading
import time
import traceback
from urllib.error import HTTPError
from urllib.parse import parse_qs, urlencode, urlsplit
from urllib.request import ProxyHandler, build_opener

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import REPO_ROOT, file_hash, runtime_environment
from codex.replay_codex_profile import verify_files
from codex.replay_codex_transport import AI_ARCHIVE
from auth.replay_copilot_pi_profile import source_bytes
from catalog.replay_openrouter_catalog import ALLOWED_A, ALLOWED_B, FAST, MINI, NATIVE, SHARD, SOURCES, sse
from catalog.replay_public_catalog_startup import DRIVER, MORE_SOURCES
from auth.replay_radius_profile import Rpc, read, terminal_reply, verify_product
from catalog.replay_remote_catalog import ETAG, NEW, product_library, write
from lifecycle.replay_telemetry import require, verify_baseline

PROVIDER = "openrouter"
TTY_DRIVER = "interactive::openrouter_replay::observe_openrouter_terminal"
PUBLIC = "/api/models/providers/openrouter"
ACCOUNT = "/api/v1/models/user"
TOKEN = "/api/v1/auth/keys"
CHAT = "/api/v1/chat/completions"
PROMPT = "Check the OpenRouter product"
CODE = "fixture+openrouter/code"
DENIAL = "synthetic-openrouter-private-denial"
KEY_PREFIX = "synthetic-openrouter-"
EXPIRES = 9007199254740991
ANSI = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07]*\x07|[()][A-Z])")
AUTH_URL = re.compile(r"https://openrouter\.ai/auth\?[^\s<>]+")
CALLBACK = re.compile(r"/oauth/callback/[0-9a-f-]{36}")
GUARD = r"""
const local = new URL(process.env.OPI_OPENROUTER_FIXTURE_ORIGIN);
if (local.protocol !== 'http:' || local.hostname !== '127.0.0.1' || !local.port) throw Error('literal loopback required');
let transport = globalThis.fetch;
const fixture = (input, init) => {
  const url = new URL(input instanceof Request ? input.url : input);
  const shard = url.origin === 'https://pi.dev' && url.pathname === '/api/models/providers/openrouter';
  const exchange = url.origin === 'https://openrouter.ai' && url.pathname === '/api/v1/auth/keys';
  if (shard || exchange) return transport(local.origin + url.pathname + url.search, { ...init, redirect: 'error' });
  if (url.origin === local.origin) return transport(input, { ...init, redirect: 'error' });
  process.stderr.write('OPI_OPENROUTER_REQUEST_BLOCKED ' + url.origin + url.pathname + '\n');
  throw Error('unexpected request outside the OpenRouter fixture');
};
Object.defineProperty(globalThis, 'fetch', { get: () => fixture, set: value => { if (value !== fixture) transport = value; } });
"""


def until(predicate, label, timeout=12):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if result := predicate():
            return result
        time.sleep(0.02)
    raise ValueError(f"timed out waiting for {label}")


def key(account):
    return KEY_PREFIX + account


def pi_credential(account, kind="oauth"):
    if kind == "api_key":
        return {"type": kind, "key": key(account)}
    return {"type": kind, "access": key(account), "refresh": "", "expires": EXPIRES}


def keychain(root, marker=False):
    service = "opi.presence" if marker else "opi"
    return root / "synthetic-keychain" / f"{service}-{sha256(PROVIDER.encode()).hexdigest()}"


def written_key(root, runtime):
    path = root / "pi/auth.json" if runtime == "pi" else keychain(root)
    value = read(path) if path.is_file() else {}
    if runtime == "pi":
        value = value.get(PROVIDER, {})
    return value.get("access") or value.get("key") or value.get("api_key")


def change_key(root, runtime, account):
    path = root / "pi/auth.json" if runtime == "pi" else keychain(root)
    stored = read(path)
    if runtime == "pi":
        stored[PROVIDER] = pi_credential(account)
    else:
        stored["access"] = key(account)
    pending = path.with_suffix(".next")
    write(pending, stored)
    pending.replace(path)


def cache_state(root, runtime):
    if runtime == "pi":
        candidates = list((root / "pi").glob("models-store.json"))
    else:
        candidates = list((root / "opi/openrouter-catalogs").glob("*.json"))
    state = {}
    for path in sorted(candidates):
        raw = path.read_bytes()
        require(KEY_PREFIX.encode() in raw, False, "cache contains no credential")
        document = json.loads(raw)
        entry = document["providers"][PROVIDER] if runtime == "rust" else document.get(PROVIDER, {})
        if not entry:
            continue
        rows = sorted(row["id"] for row in entry["models"] if row.get("type", "chat") == "chat")
        state[path.name] = {"chat": rows, "sha256": sha256(raw).hexdigest()}
    return state


def cache_has(root, runtime, ids):
    try:
        return any(entry["chat"] == sorted(ids) for entry in cache_state(root, runtime).values())
    except (FileNotFoundError, json.JSONDecodeError):
        # The observed Pi file can be between truncate and write. An invalid
        # completed snapshot still fails the eventual read/grade.
        return False


def seed(root, origin, variant=None, prior="a"):
    for directory in ("opi", "pi", "sessions", "synthetic-keychain", "workspace", "home", "temp"):
        (root / directory).mkdir(parents=True)
    (root / "system.txt").write_text("Respond concisely.", encoding="utf-8")
    (root / "opi/config.toml").write_text(
        f'[providers.openrouter]\nbase_url = "{origin}/api/v1"\n'
        + (f'\n[defaults]\nmodel = "{PROVIDER}:{MINI}"\n' if variant is None else ""), encoding="utf-8",
    )
    settings = {"defaultProvider": PROVIDER, "defaultModel": MINI, "defaultThinkingLevel": "off"}
    if variant in ("legacy-settings", "legacy-settings-recovery"):
        settings["apiKeys"] = {PROVIDER: key(prior)}
    write(root / "pi/settings.json", settings)
    write(root / "pi/models.json", {"providers": {PROVIDER: {"baseUrl": f"{origin}/api/v1"}}})
    if variant in ("legacy-oauth", "shadowed"):
        entry = pi_credential(prior)
        entry.pop("type")
        write(root / "pi/oauth.json", {PROVIDER: entry})
    if variant == "shadowed":
        write(root / "pi/auth.json", {})
    if variant == "legacy-settings-recovery":
        (root / "pi/oauth.json").write_text("{invalid legacy JSON", encoding="utf-8")
    if variant in ("modern-oauth", "modern-key"):
        write(root / "pi/auth.json", {PROVIDER: pi_credential(prior, "api_key" if variant == "modern-key" else "oauth")})


@dataclass(frozen=True)
class Reply:
    path: str
    status: int = 200
    payload: dict | list | None = None
    account: str | None = None
    model: str | None = None
    cap: int | None = None
    hold: str | None = None


def turn_reply(runtime, model=FAST, account="a", cap=1024, status=200, hold=None):
    if model == NATIVE:
        path = "/api/v1/v1/messages" if runtime == "pi" else "/api/v1/messages"
    else:
        path = CHAT
    return Reply(path, status, account=account, model=model, cap=cap, hold=hold)


def shard():
    return Reply(PUBLIC, payload=SHARD)


def account_reply(account="a", allow=ALLOWED_A, **options):
    return Reply(ACCOUNT, payload={"data": allow}, account=account, **options)


class Peer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.origin = f"http://127.0.0.1:{self.server_port}"
        self.pending = deque()
        self.expected = []
        self.records = []
        self.releases, self.held, self.errors = set(), set(), []
        self.gates = {}
        self.guard = threading.Lock()

    def expect(self, *replies):
        with self.guard:
            self.pending.extend(replies)
            self.expected.extend(replies)
            for reply in replies:
                if reply.hold:
                    self.gates[reply.hold] = threading.Event()

    def handle_error(self, request, address):
        self.errors.append(str(sys.exc_info()[1]))


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, _format, *args):
        pass

    def do_GET(self):
        self.respond(None)

    def do_POST(self):
        self.respond(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))

    def respond(self, request_body):
        peer = self.server
        url = urlsplit(self.path)
        self.close_connection = True
        with peer.guard:
            reply = peer.pending.popleft() if peer.pending else None
            if reply is None or reply.path != url.path:
                peer.errors.append(f"unexpected {self.command} {self.path}, wanted {reply}")
                self.send_error(400)
                return
            peer.records.append({"path": self.path, "method": self.command, "status": reply.status,
                                 "headers": {k.lower(): v for k, v in self.headers.items()},
                                 "body": request_body, "hold": reply.hold})
        stream = reply.model is not None and reply.status == 200
        body = sse(reply) if stream else json.dumps(reply.payload or {}).encode()
        self.send_response(reply.status)
        self.send_header("Content-Type", "text/event-stream" if stream else "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        if url.path == PUBLIC:
            self.send_header("Last-Modified", NEW)
            self.send_header("ETag", ETAG)
        self.end_headers()
        if reply.hold:
            self.wfile.flush()
            peer.held.add(reply.hold)
            end = time.monotonic() + 14
            while not peer.gates[reply.hold].is_set():
                if io_select.select([self.connection], [], [], 0.025)[0]:
                    try:
                        require(self.connection.recv(1), b"", f"EOF for {reply.hold}")
                    except ConnectionResetError:
                        pass
                    peer.releases.add(reply.hold)
                    return
                if time.monotonic() >= end:
                    peer.errors.append(f"held socket never released {reply.hold}")
                    return
        self.wfile.write(body)


@contextmanager
def loopback(root):
    with Peer() as peer:
        thread = threading.Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        thread.start()
        try:
            yield peer
            require(list(peer.pending), [], "all expected requests were sent")
            require(peer.errors, [], "peer errors")
        finally:
            for gate in peer.gates.values():
                gate.set()
            peer.shutdown()
            thread.join()
            if root.is_dir():
                write(root / "wire.json", {"requests": peer.records, "held": sorted(peer.held),
                                           "released": sorted(peer.releases), "errors": peer.errors})


class Terminal:
    """Real ConPTY or POSIX PTY, as in the OAuth terminal-exit replay."""

    def __init__(self, argv, cwd, env):
        self.chunks = []
        self.exit = None
        if os.name == "nt":
            from winpty import PtyProcess
            self.process = PtyProcess.spawn(argv, cwd=str(cwd), env=env, dimensions=(32, 140))
        else:
            import fcntl
            import pty
            import struct
            import termios
            self.pid, self.master = pty.fork()
            if self.pid == 0:
                os.chdir(cwd)
                os.execvpe(argv[0], argv, env)
            fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 140, 0, 0))
        self.reader = threading.Thread(target=self.drain, daemon=True)
        self.reader.start()

    def drain(self):
        try:
            while True:
                if os.name == "nt":
                    chunk = self.process.read(4096)
                else:
                    chunk = os.read(self.master, 8192).decode("utf-8", errors="replace")
                if not chunk:
                    return
                self.chunks.append(chunk)
        except (EOFError, OSError):
            return

    def output(self):
        return ANSI.sub("", "".join(self.chunks))

    def send(self, text):
        if os.name == "nt":
            self.process.write(text)
        else:
            os.write(self.master, text.encode())

    def poll(self):
        if self.exit is None:
            if os.name == "nt":
                if not self.process.isalive():
                    self.exit = self.process.exitstatus
            else:
                pid, status = os.waitpid(self.pid, os.WNOHANG)
                if pid:
                    self.exit = os.waitstatus_to_exitcode(status)
        return self.exit

    def finish(self):
        if self.poll() is None:
            if os.name == "nt":
                self.process.terminate(force=True)
            else:
                os.kill(self.pid, signal.SIGKILL)
            until(lambda: self.poll() is not None, "terminal exit")
        self.reader.join(2)
        if os.name != "nt":
            os.close(self.master)


class Replay:
    def __init__(self, args, launcher, preload):
        self.args, self.launcher, self.preload = args, launcher, preload

    def command(self, root, runtime, peer, action, *, offline=False, profile=False, model=MINI):
        env = runtime_environment() | dict.fromkeys(("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME"), str(root / "home"))
        env.update({
            "PI_CODING_AGENT_DIR": str(root / "pi"), "PI_TELEMETRY": "0", "PI_SKIP_VERSION_CHECK": "1",
            "NODE_DISABLE_COMPILE_CACHE": "1", "OPI_OPENROUTER_FIXTURE_ORIGIN": peer.origin,
            "OPI_CATALOG_REPLAY_DIR": str(root), "OPI_CATALOG_REPLAY_PEER": urlsplit(peer.origin).netloc,
            "OPI_CATALOG_REPLAY_ACTION": action, "OPI_CATALOG_REPLAY_MODEL": "profile" if profile else f"{PROVIDER}:{model}",
            "OPI_SESSIONS_DIR": str(root / "sessions"), "RUST_MIN_STACK": "8388608", "TERM": "xterm-256color",
            "TMP": str(root / "temp"), "TEMP": str(root / "temp"), "TMPDIR": str(root / "temp"),
            "HTTP_PROXY": "http://127.0.0.1:1", "HTTPS_PROXY": "http://127.0.0.1:1",
            "ALL_PROXY": "http://127.0.0.1:1", "NO_PROXY": "127.0.0.1",
        })
        if offline:
            env["PI_OFFLINE"] = "1"
        if runtime == "rust":
            path, test = (self.args.rust_tty, TTY_DRIVER) if action == "tty" else (self.args.rust_cli, DRIVER)
            return [str(path), "--ignored", "--exact", test, "--nocapture"], env
        cmd = [shutil.which("node"), "--import", self.preload.as_uri(), str(self.launcher)]
        if action == "login":
            return cmd + ["auth", "login", PROVIDER, "--no-browser"], env
        if action == "logout":
            return cmd + ["auth", "logout", PROVIDER], env
        cmd += ["--no-extensions", "--no-skills", "--no-prompt-templates", "--no-themes", "--no-context-files",
                "--no-tools", "--no-mcp", "--no-session", "--system-prompt", "Respond concisely.", "--thinking", "off"]
        if not profile and action != "list":
            cmd += ["--provider", PROVIDER, "--model", model]
        return cmd + (["--list-models", PROVIDER] if action == "list" else ["--mode", "rpc"]), env

    def list(self, root, runtime, peer, phase):
        cmd, env = self.command(root, runtime, peer, "list", offline=True)
        result = subprocess.run(cmd, cwd=root / "workspace", env=env, capture_output=True, encoding="utf-8", timeout=25)
        (root / f"{phase}.out").write_text(result.stdout, encoding="utf-8")
        (root / f"{phase}.err").write_text(result.stderr, encoding="utf-8")
        require("OPI_OPENROUTER_REQUEST_BLOCKED" in result.stderr, False, "no outside fetch")
        if runtime == "pi":
            require(result.returncode, 0, "Pi list exit")
            ids = re.findall(r"^openrouter\s+(\S+)", result.stdout, re.MULTILINE)
        else:
            require(result.returncode, 0, "Rust list driver exit")
            require(bool(re.search(r"OPI_CATALOG_REPLAY_EXIT=[01]", result.stdout)), True, "Rust product list completed")
            ids = [row["model"] for line in result.stdout.splitlines() if line.startswith("{")
                   and (row := json.loads(line)).get("provider") == PROVIDER]
        return sorted(ids)

    @contextmanager
    def rpc(self, root, runtime, peer, phase, **options):
        cmd, env = self.command(root, runtime, peer, "rpc", **options)
        with (root / f"{phase}.out").open("w", encoding="utf-8") as stdout, (root / f"{phase}.err").open("w", encoding="utf-8") as stderr:
            proc = subprocess.Popen(cmd, cwd=root / "workspace", env=env, text=True, encoding="utf-8",
                                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=stderr)
            rpc = Rpc(proc, stdout)
            try:
                yield rpc
                rpc.close_input()
                rpc.exit_code = proc.wait(timeout=12)
                rpc.reader.join(2)
                errors = Path(stderr.name).read_text(encoding="utf-8")
                require("OPI_OPENROUTER_REQUEST_BLOCKED" in errors, False, "no outside fetch")
                if runtime == "pi" and os.name == "nt" and rpc.exit_code == 3221226505:
                    require("UV_HANDLE_CLOSING" in errors, True, "known Windows Pi EOF assertion")
                else:
                    require(rpc.exit_code, 0, "RPC process exit")
                if runtime == "rust":
                    require("OPI_CATALOG_REPLAY_EXIT=0" in Path(stdout.name).read_text(encoding="utf-8"), True, "Rust RPC completed")
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=6)
                rpc.close_input()
                rpc.reader.join(2)
                proc.stdout.close()

    @contextmanager
    def tty(self, root, runtime, peer, phase, *, offline=False, logout=False):
        action = "tty" if runtime == "rust" else "logout" if logout else "login"
        cmd, env = self.command(root, runtime, peer, action, offline=offline)
        term = Terminal(cmd, root / "workspace", env)
        try:
            if runtime == "rust":
                until(lambda: "Running" in term.output() or "gpt-4o-mini" in term.output(), "Rust TUI initialization")
                term.send(("/logout" if logout else "/login") + " openrouter\r")
            yield term
        finally:
            term.finish()
            (root / f"{phase}.terminal").write_text("".join(term.chunks), encoding="utf-8")
            require("OPI_OPENROUTER_REQUEST_BLOCKED" in term.output(), False, "no outside fetch")


def select_model(rpc, runtime, model, tag):
    args = {"provider": PROVIDER, "modelId": model} if runtime == "pi" else {"model": f"{PROVIDER}:{model}"}
    rpc.send("set_model", tag, **args)
    return rpc.response(tag, expect_success=False)["success"]


def select_after_refresh(rpc, runtime, model):
    sequence = iter(range(400))
    until(lambda: select_model(rpc, runtime, model, f"select-{next(sequence)}"), f"visible OpenRouter model {model}")


def finish_turn(rpc, runtime, begin, expected="stop"):
    terminal, settled = ("agent_end", "agent_settled") if runtime == "pi" else ("AgentEnd", "run_summary")

    def event(kind):
        return next((row for row in rpc.rows[begin:] if row.get("type") == kind), None) or rpc.wait(
            lambda row: row.get("type") == kind, kind)

    end, summary = event(terminal), event(settled)
    events = [row["type"] for row in rpc.rows[begin:]]
    require([event for event in events if event in (terminal, settled)], [terminal, settled], "terminal then summary")
    start = ("agent_start", "turn_start") if runtime == "pi" else ("AgentStart", "TurnStart")
    require([name for name in events if name in start], list(start), "start then turn start")
    if expected == "stop":
        result = terminal_reply(end, runtime)
        # The Messages service reports counts separately. Pi synthesizes a
        # total while Rust preserves whether the service reported that field.
        total = None if runtime == "rust" and result["response_id"] == "fixture-message" else 3
        require((result["roles"], result["text"], result["stop"], result["usage"]),
                (["user", "assistant"], "ready", "stop", [2, 1, total]), "product turn")
    else:
        roles = [row["role"] for row in end["messages"] if row["role"] in ("user", "assistant")]
        if expected == "cancel":
            require(roles, ["user", "assistant"] if runtime == "pi" else ["user"], "cancelled product history")
            if runtime == "pi":
                require(end["messages"][-1]["stopReason"], "aborted", "Pi aborted assistant")
                require(summary["aborted"], True, "Pi cancelled settlement")
            else:
                require(summary["diagnostics"]["error"], 0, "Rust cancelled settlement")
        elif expected == "revoked":
            last = end["messages"][-1]
            stop, error = ("stopReason", "errorMessage") if runtime == "pi" else ("stop_reason", "error_message")
            require((roles, last[stop]), (["user", "assistant"], "error"), "revoked credential terminal")
            require(last[error].startswith("401" if runtime == "pi" else "authentication failed"), True, "auth failure before model text")
        result = {"terminal": end, "summary": summary}
    return {"events": events, "result": result}


def prompt(rpc, runtime, *, expect="stop"):
    begin = len(rpc.rows)
    rpc.send("prompt", "turn", message=PROMPT)
    rpc.response("turn")
    return finish_turn(rpc, runtime, begin, expect)


def callback(term):
    match = until(lambda: AUTH_URL.search(term.output()), "published authorization URL")
    url = urlsplit(match.group())
    query = parse_qs(url.query)
    require(sorted(query), ["callback_url", "code_challenge", "code_challenge_method"], "PKCE query keys")
    require(query["code_challenge_method"], ["S256"], "PKCE method")
    require(len(query["code_challenge"][0]), 43, "PKCE challenge length")
    local = urlsplit(query["callback_url"][0])
    require((local.scheme, local.hostname, bool(local.port), bool(CALLBACK.fullmatch(local.path))),
            ("http", "127.0.0.1", True, True), "ephemeral OAuth callback")
    return local.geturl(), query["code_challenge"][0]


def callback_request(uri, **query):
    opener = build_opener(ProxyHandler({}))
    path = uri + ("?" + urlencode(query) if query else "")
    try:
        with opener.open(path, timeout=8) as response:
            return response.status, response.read().decode()
    except HTTPError as error:
        with error:
            return error.code, error.read().decode()


def listener_closed(uri):
    port = urlsplit(uri).port
    if os.name == "nt":
        # A closed loopback port can time out instead of immediately
        # refusing a new connection under Windows. Read the listening table.
        import psutil
        return not any(row.status == psutil.CONN_LISTEN and row.laddr.port == port
                       for row in psutil.net_connections(kind="tcp4"))
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.2):
            return False
    except (ConnectionRefusedError, ConnectionResetError):
        return True


def exit_terminal(term, runtime, code):
    if runtime == "rust":
        term.send("quit\r")
    until(lambda: term.poll() is not None, "controlled terminal exit")
    require(term.poll(), code if runtime == "pi" else 0, "terminal exit")


def native(replay, root, runtime, peer, variant):
    seed(root, peer.origin)
    denied = variant == "callback-denied"
    failure = variant == "login-rejected" or denied
    abort = variant in ("cancel-listener", "cancel-exchange")
    cancel_refresh = variant == "cancel-after-login"
    exchanging = variant != "cancel-listener" and not denied
    if failure:
        write(root / "pi/auth.json", {PROVIDER: pi_credential("b")})
        require(len(replay.list(root, runtime, peer, "before-rejected-login")), 412, "previous account is stored")
    previous_key = key("b") if failure else None
    if exchanging:
        peer.expect(Reply(TOKEN, 403 if failure else 200, {"message": DENIAL} if failure else {"key": key("a")}, hold="exchange"))
    if not (failure or abort):
        peer.expect(shard(), account_reply(hold="after-login"))
    with replay.tty(root, runtime, peer, variant, offline=failure or abort) as term:
        uri, challenge = callback(term)
        stray = callback_request(uri + "/wrong", code="irrelevant")[0]
        require(stray, 404, "stray callback leaves listener open")
        status = None
        if exchanging:
            with ThreadPoolExecutor(1) as pool:
                browser = pool.submit(callback_request, uri, code=CODE)
                until(lambda: "exchange" in peer.held, "held key exchange")
                require(browser.done(), False, "browser must wait for key exchange")
                require(written_key(root, runtime), previous_key, "credential unchanged before key exchange")
                if abort:
                    term.send("\x03")
                    until(lambda: "exchange" in peer.releases, "cancelled exchange socket closed")
                    try:
                        status, _ = browser.result(timeout=8)
                    except OSError:
                        status = "closed"
                    # Pi may send its error page while shutting down. Rust
                    # closes the pending browser socket on cancellation.
                    require(status in (("closed", 502) if runtime == "pi" else ("closed",)), True, "cancelled browser callback result")
                else:
                    peer.gates["exchange"].set()
                    status, page = browser.result(timeout=8)
                    require(status, 502 if failure else 200, "browser result after exchange")
                    if runtime == "rust":
                        require(DENIAL in page, False, "exchange errors are redacted")
        elif denied:
            status, page = callback_request(uri, error="access_denied", error_description=DENIAL)
            require(status, 400, "browser denial callback status")
            if runtime == "rust":
                require(DENIAL in page, False, "callback denial is redacted")
        else:
            term.send("\x03")
        until(lambda: listener_closed(uri), "closed callback listener")
        if not (failure or abort):
            until(lambda: "after-login" in peer.held, "first catalog request after login")
            require(written_key(root, runtime), key("a"), "key saved before first authenticated catalog request")
            if cancel_refresh:
                if runtime == "pi":
                    term.send("\x03")
                else:
                    term.send("quit\r")
                until(lambda: "after-login" in peer.releases, "post-login refresh socket closed")
                require(cache_state(root, runtime), {}, "cancelled refresh did not publish")
            else:
                peer.gates["after-login"].set()
                until(lambda: cache_has(root, runtime, [FAST, NATIVE]), "first catalog cache")
            if runtime == "rust" and not cancel_refresh:
                peer.expect(turn_reply(runtime))
                for _ in range(8):
                    before = len(term.output())
                    term.send("/model\r")
                    until(lambda: "Select model" in term.output()[before:], "OpenRouter TUI picker after log in")
                    term.send("account fixture")
                    try:
                        until(lambda: "openrouteraccountfixture" in "".join(term.output()[before:].lower().split()),
                              "refresh result in picker", timeout=0.6)
                        break
                    except ValueError:
                        pass
                    term.send("\x1b")
                    time.sleep(0.15)
                else:
                    raise ValueError("refreshed model missing in original TUI")
                term.send("\r")
                until(lambda: FAST in term.output(), "selected refreshed model")
                before_turn = len(term.output())
                term.send(PROMPT + "\r")
                until(lambda: len(peer.records) == 4, "selected model sends in original TUI")
                # AgentEnd paints idle before the foreground takes back the
                # finished task. Cost is drawn by the next foreground frame.
                until(lambda: re.search(r"ready[\s\S]*\[idle\][\s\S]*\$\d+\.\d+", term.output()[before_turn:]),
                      "settled TUI turn and session cost")
        elif runtime == "rust":
            until(lambda: "authenticationcommandfailed" in "".join(term.output().split()), "Rust login terminal restored")
        if cancel_refresh:
            until(lambda: term.poll() is not None, "cancel after the login was saved")
            require(term.poll(), 0, "closing refresh retains successful login")
        else:
            exit_terminal(term, runtime, int(failure or abort))
        login_exit = term.poll()
    if exchanging:
        grade_exchange(peer.records[0], challenge)
    reopened = None
    if failure or abort:
        require(written_key(root, runtime), previous_key, "no new credential on interrupted or failed exchange")
        require(cache_state(root, runtime), {}, "no account cache on interrupted or failed exchange")
    else:
        if cancel_refresh:
            require(written_key(root, runtime), key("a"), "key is durable after interrupted first refresh")
            peer.expect(shard(), account_reply())
            with replay.rpc(root, runtime, peer, "reopen-after-login") as rpc:
                select_after_refresh(rpc, runtime, FAST)
                peer.expect(turn_reply(runtime))
                reopened = prompt(rpc, runtime)
        rows = replay.list(root, runtime, peer, "offline-logged-in")
        require(rows, sorted([FAST, NATIVE]), "logged-in cache survives process reopening")
    return {"callback": status, "strayCallback": stray, "challenge": challenge, "portClosed": True,
            "loginExit": login_exit, "cache": cache_state(root, runtime), "reopened": reopened}


def migrate(replay, root, runtime, peer, variant):
    seed(root, peer.origin, variant)
    previous = source_bytes(root)
    rows = replay.list(root, runtime, peer, "offline-cold")
    if variant == "shadowed":
        require(rows, [], "existing auth.json suppresses older credentials")
        require(written_key(root, runtime), None, "shadowed key is not imported")
        return {"offline": rows, "cache": cache_state(root, runtime)}
    require((len(rows), MINI in rows), (412, True), "offline bundled directory")
    require(written_key(root, runtime), key("a"), "saved key accepted without login")
    if runtime == "rust":
        require(source_bytes(root), previous, "Pi source files unchanged after adoption")
    model = NATIVE if variant == "modern-key" else FAST
    peer.expect(shard(), account_reply(hold="migration"))
    with replay.rpc(root, runtime, peer, "first-online", profile=True) as rpc:
        require(rpc.state(runtime), f"{PROVIDER}:{MINI}", "saved startup model")
        until(lambda: "migration" in peer.held, "first authenticated background fetch")
        require(select_model(rpc, runtime, model, "before-publication"), False, "new model hidden before refresh")
        require(cache_state(root, runtime), {}, "held refresh has no published cache")
        peer.gates["migration"].set()
        select_after_refresh(rpc, runtime, model)
        peer.expect(turn_reply(runtime, model, cap=1536 if model == NATIVE else 1024))
        result = prompt(rpc, runtime)
    require(replay.list(root, runtime, peer, "offline-reopen"), sorted([FAST, NATIVE]), "offline personalized catalog")
    return {"offline": rows, "exit": rpc.exit_code, "turn": result, "cache": cache_state(root, runtime)}


def rotate(replay, root, runtime, peer):
    seed(root, peer.origin, "modern-oauth")
    peer.expect(shard(), account_reply(hold="old-account"))
    with replay.rpc(root, runtime, peer, "before-rotation") as rpc:
        require(rpc.state(runtime), f"{PROVIDER}:{MINI}", "startup with account A")
        until(lambda: "old-account" in peer.held, "old account response outstanding")
        change_key(root, runtime, "b")
        peer.gates["old-account"].set()
        until(lambda: cache_has(root, runtime, [FAST, NATIVE]), "old account's persistent cache")
        if runtime == "pi":
            select_after_refresh(rpc, runtime, FAST)
            peer.expect(turn_reply(runtime, account="b"))
            result = prompt(rpc, runtime)
        else:
            # An offline list is a separate process with no pinned account view.
            require(len(replay.list(root, runtime, peer, "new-key-offline")), 412, "new key has no old scoped cache")
            require(select_model(rpc, runtime, FAST, "deny-old-catalog"), False, "stale catalog not published into a rotated session")
            result = None
    peer.expect(shard(), account_reply("b", ALLOWED_B))
    with replay.rpc(root, runtime, peer, "after-rotation") as rpc:
        until(lambda: cache_has(root, runtime, [MINI]), "new account directory")
        require(select_model(rpc, runtime, FAST, "no-old-model"), False, "old model is absent after reopened refresh")
        require(select_model(rpc, runtime, MINI, "new-model"), True, "new account model")
        peer.expect(turn_reply(runtime, MINI, "b", cap=700))
        current = prompt(rpc, runtime)
    cache = cache_state(root, runtime)
    require(len(cache), 1 if runtime == "pi" else 2, "cache partition across credentials")
    return {"oldView": result, "newView": current, "cache": cache}


def cancel_catalog(replay, root, runtime, peer):
    seed(root, peer.origin, "modern-oauth")
    peer.expect(shard(), account_reply())
    with replay.rpc(root, runtime, peer, "initial-cache") as rpc:
        select_after_refresh(rpc, runtime, FAST)
    before = cache_state(root, runtime)
    peer.expect(shard(), account_reply(allow=ALLOWED_B, hold="catalog-cancel"))
    with replay.rpc(root, runtime, peer, "cancel", model=FAST) as rpc:
        require(rpc.state(runtime), f"{PROVIDER}:{FAST}", "cached startup during pending refresh")
        until(lambda: "catalog-cancel" in peer.held, "held account body")
    until(lambda: "catalog-cancel" in peer.releases, "release on product exit")
    require(cache_state(root, runtime), before, "interrupted refresh keeps the exact snapshot")
    peer.expect(shard(), account_reply(allow=ALLOWED_B))
    with replay.rpc(root, runtime, peer, "reopen", model=FAST) as rpc:
        require(rpc.state(runtime), f"{PROVIDER}:{FAST}", "reopened account uses last cache")
        select_after_refresh(rpc, runtime, MINI)
        peer.expect(turn_reply(runtime, MINI, cap=700))
        result = prompt(rpc, runtime)
    require(replay.list(root, runtime, peer, "offline-new"), [MINI], "new catalog reopens offline")
    return {"oldCache": before, "cache": cache_state(root, runtime), "turn": result}


def selection(replay, root, runtime, peer):
    seed(root, peer.origin, "modern-key")
    peer.expect(shard(), account_reply(hold="change-selection"))
    with replay.rpc(root, runtime, peer, "selection") as rpc:
        require(rpc.state(runtime), f"{PROVIDER}:{MINI}", "initial bundled model")
        until(lambda: "change-selection" in peer.held, "account refresh in flight")
        bundled = "openai/gpt-4o"
        require(select_model(rpc, runtime, bundled, "choose-before-refresh"), True, "changed selected model while loading catalog")
        peer.gates["change-selection"].set()
        until(lambda: cache_has(root, runtime, [FAST, NATIVE]), "fresh cache excludes selected bundled model")
        require(rpc.state(runtime), f"{PROVIDER}:{bundled}", "current model survived catalog refresh")
        peer.expect(turn_reply(runtime, bundled, cap=None))
        result = prompt(rpc, runtime)
    return {"cache": cache_state(root, runtime), "turn": result}


def abort_turn(replay, root, runtime, peer):
    seed(root, peer.origin, "modern-oauth")
    peer.expect(shard(), account_reply(hold="continue-catalog"))
    with replay.rpc(root, runtime, peer, "cancel-turn") as rpc:
        until(lambda: "continue-catalog" in peer.held, "background before model cancellation")
        peer.expect(turn_reply(runtime, MINI, cap=None, hold="cancel-turn"))
        begin = len(rpc.rows)
        rpc.send("prompt", "held", message=PROMPT)
        rpc.response("held")
        until(lambda: "cancel-turn" in peer.held, "stream socket before cancel")
        rpc.send("abort", "cancel")
        rpc.response("cancel")
        cancelled = finish_turn(rpc, runtime, begin, "cancel")
        until(lambda: "cancel-turn" in peer.releases, "stream socket released on cancel")
        require(cache_state(root, runtime), {}, "cancelled call left account refresh outstanding")
        peer.gates["continue-catalog"].set()
        select_after_refresh(rpc, runtime, FAST)
        peer.expect(turn_reply(runtime))
        begin = len(rpc.rows)
        rpc.send("prompt", "after-cancel", message=PROMPT)
        rpc.response("after-cancel")
        recovered = finish_turn(rpc, runtime, begin)
    return {"cancelled": cancelled, "recovered": recovered, "cache": cache_state(root, runtime)}


def revoke(replay, root, runtime, peer):
    seed(root, peer.origin, "modern-oauth")
    peer.expect(shard(), account_reply(status=401))
    with replay.rpc(root, runtime, peer, "revoked") as rpc:
        require(rpc.state(runtime), f"{PROVIDER}:{MINI}", "ready before revoked model request")
        until(lambda: cache_state(root, runtime), "fallback catalog after provider 401")
        peer.expect(turn_reply(runtime, MINI, cap=None, status=401))
        result = prompt(rpc, runtime, expect="revoked")
    require(written_key(root, runtime), key("a"), "403/401 do not silently change a permanent key")
    return {"terminal": result, "cache": cache_state(root, runtime)}


def logout(replay, root, runtime, peer):
    seed(root, peer.origin, "modern-oauth")
    require(len(replay.list(root, runtime, peer, "before-logout")), 412, "local models before logout")
    previous = source_bytes(root)
    # The Rust terminal needs an explicit usable model while signing out.
    with (root / "opi/config.toml").open("a", encoding="utf-8") as config:
        config.write(f'\n[defaults]\nmodel = "{PROVIDER}:{MINI}"\n')
    with replay.tty(root, runtime, peer, "logout", offline=True, logout=True) as term:
        if runtime == "rust":
            until(lambda: "/logout:openrouterdeleted" in "".join(term.output().split()), "logout acknowledgement")
        exit_terminal(term, runtime, 0)
    require(replay.list(root, runtime, peer, "after-logout"), [], "old auth file does not recreate logged-out account")
    if runtime == "rust":
        require(source_bytes(root), previous, "logout preserves the original Pi profile")
    require(written_key(root, runtime), None, "no account after logout and reopen")
    return {"cache": cache_state(root, runtime)}


def old_cache(replay, root, runtime, peer):
    seed(root, peer.origin, "modern-oauth")
    # Pi's old format is provider-only, with no key or endpoint identity.
    row = {**SHARD[0], "provider": PROVIDER, "baseUrl": f"{peer.origin}/api/v1"}
    write(root / "pi/models-store.json", {PROVIDER: {"models": [row], "checkedAt": 1796500000000}})
    original = (root / "pi/models-store.json").read_bytes()
    rows = replay.list(root, runtime, peer, "old-cache-offline")
    if runtime == "pi":
        require(rows, [FAST], "Pi restores its provider-only cache offline")
    else:
        require((len(rows), FAST in rows), (412, False), "unscoped cache cannot populate a different account")
        require(cache_state(root, runtime), {}, "unscoped cache did not enter the opi cache directory")
    require((root / "pi/models-store.json").read_bytes(), original, "offline list left Pi cache untouched")
    require(written_key(root, runtime), key("a"), "legacy cache does not block credential migration")
    return {"offline": rows, "cache": cache_state(root, runtime)}


def grade_exchange(row, challenge):
    require((row["method"], row["path"]), ("POST", TOKEN), "key exchange request")
    body = row["body"]
    require(sorted(body), ["code", "code_challenge_method", "code_verifier"], "exchange fields")
    require(body["code"], CODE, "URL-decoded authorization code")
    require(body["code_challenge_method"], "S256", "exchange PKCE method")
    verifier = body["code_verifier"].encode()
    actual = base64.urlsafe_b64encode(sha256(verifier).digest()).decode().rstrip("=")
    require(actual, challenge, "request verifier reproduces the presented challenge")


def grade_wire(runtime, rows, expected, *, pi_version="1.6.1"):
    require(len(rows), len(expected), "request count without unobserved retries")
    for row in rows:
        url, headers = urlsplit(row["path"]), row["headers"]
        require(headers.get("cookie"), None, "no cookie on OpenRouter fixtures")
        require(headers.get("if-none-match"), None, "no conditional validator for personalized catalog")
        if url.path in (PUBLIC, TOKEN):
            require((headers.get("authorization"), headers.get("x-api-key")), (None, None), "public shard and exchange carry no account key")
            require(headers.get("accept"), "application/json", "JSON negotiation")
            if url.path == PUBLIC:
                query = {"types": ["chat,image,classifier"]}
                if runtime == "rust":
                    query["pi-version"] = ["1.6.1"]
                require((row["method"], parse_qs(url.query)), ("GET", query), "public catalog query")
                require(headers["user-agent"].startswith(f"pi/{pi_version} " if runtime == "pi" else "opi/"),
                        True, "public catalog user agent")
            else:
                require(headers.get("content-type"), "application/json", "exchange media type")
        elif url.path == ACCOUNT:
            require((row["method"], url.query), ("GET", ""), "account directory request")
            require(headers.get("authorization") in (f"Bearer {key('a')}", f"Bearer {key('b')}"), True, "account bearer")
            require(headers.get("x-api-key"), None, "no second credential header")
            require(headers.get("accept"), "application/json", "account content negotiation")
        else:
            messages = url.path.endswith("/messages")
            expected_query = {"beta": ["true"]} if messages and runtime == "pi" else {}
            require((row["method"], parse_qs(url.query)), ("POST", expected_query), "model transport")
            header = "x-api-key" if messages else "authorization"
            require(headers.get("authorization" if messages else "x-api-key"), None, "single model credential")
            prefix = "" if messages else "Bearer "
            require(headers.get(header) in [prefix + key(k) for k in ("a", "b")], True, "model credential")
            body = row["body"]
            require(body.get("stream"), True, "wire is streaming")
            require(body.get("model") in (MINI, FAST, NATIVE, "openai/gpt-4o"), True, "wire model ID")
            user = [message["content"] for message in body["messages"] if message["role"] == "user"][-1]
            text = user if isinstance(user, str) else "".join(part["text"] for part in user if part["type"] == "text")
            require(text, PROMPT, "user message on the wire")
    for row, reply in zip(rows, expected, strict=True):
        require((urlsplit(row["path"]).path, row["status"]), (reply.path, reply.status), "exact request order and fixture status")
        if reply.account:
            header, value = ("x-api-key", key(reply.account)) if reply.path.endswith("/messages") else ("authorization", f"Bearer {key(reply.account)}")
            require(row["headers"].get(header), value, "exact expected account on each request")
        if reply.model:
            require(row["body"]["model"], reply.model, "exact selected model")
        if reply.cap is not None:
            body = row["body"]
            require(body.get("max_completion_tokens", body.get("max_tokens")), reply.cap, "effective account output cap")


def wire_contract(rows):
    projected = []
    for row in rows:
        path = urlsplit(row["path"]).path
        if path.endswith("/messages"):
            path = "/api/v1/messages"
        headers, body = row["headers"], row["body"] or {}
        projected.append((row["method"], path, row["status"], headers.get("authorization"),
                          headers.get("x-api-key"), body.get("model"), row["hold"]))
    return projected


def compare_case(name, pair):
    pi, rust = (wire_contract(pair[runtime]["wire"]) for runtime in ("pi", "rust"))
    if name == "login":
        require(rust.pop(), ("POST", CHAT, 200, f"Bearer {key('a')}", None, FAST, None), "in-session Rust TUI model request")
    elif name == "rotate-in-flight":
        require(pi.pop(2), ("POST", CHAT, 200, f"Bearer {key('b')}", None, FAST, None), "Pi reused the old catalog with the new key")
    require(rust, pi, f"{name} paired requests")
    require(pair["rust"]["released"], pair["pi"]["released"], f"{name} paired socket release")
    if name == "cancel-turn":
        for runtime, count in (("pi", 2), ("rust", 1)):
            replayed = pair[runtime]["wire"][-1]["body"]["messages"]
            require([row["role"] for row in replayed], ["system", *(["user"] * count)], "history after cancelling a held response")


NATIVE_CASES = ("login", "callback-denied", "login-rejected", "cancel-listener", "cancel-exchange", "cancel-after-login")
MIGRATIONS = ("modern-oauth", "modern-key", "legacy-oauth", "legacy-settings", "legacy-settings-recovery", "shadowed")
LIFECYCLES = {"rotate-in-flight": rotate, "cancel-catalog": cancel_catalog,
              "cancel-turn": abort_turn, "revoked": revoke, "logout": logout,
              "old-cache": old_cache, "selection": selection}
CASES = (*NATIVE_CASES, *MIGRATIONS, *LIFECYCLES)


def run_case(replay, name, root, runtime):
    with loopback(root) as peer:
        if name in NATIVE_CASES:
            result = native(replay, root, runtime, peer, name)
        elif name in MIGRATIONS:
            result = migrate(replay, root, runtime, peer, name)
        else:
            result = LIFECYCLES[name](replay, root, runtime, peer)
        grade_wire(runtime, peer.records, peer.expected)
        return {**result, "wire": peer.records, "released": sorted(peer.releases)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for item in ("snapshot", "pi-install", "pi-archive", "output"):
        parser.add_argument(f"--{item}", type=Path, required=True)
    for item in ("rust-cli", "rust-tty"):
        parser.add_argument(f"--{item}", type=Path)
    parser.add_argument("--side", choices=("pi", "rust"))
    parser.add_argument("--case", action="append", choices=CASES)
    args = parser.parse_args()
    if args.side != "pi" and not (args.rust_cli and args.rust_tty):
        parser.error("Rust CLI and terminal release test executables are required")
    try:
        more = ("packages/coding-agent/src/cli/auth-login.ts", "packages/coding-agent/src/migrations.ts",
                "packages/ai/src/auth/oauth/callback-server.ts")
        baseline = verify_baseline(args.snapshot, tuple(dict.fromkeys((*SOURCES, *MORE_SOURCES))), ())
        with tarfile.open(args.snapshot.parent / "pi-1.6.1-source.tar.gz") as archive:
            for path in more:
                with archive.extractfile(f"pi-1.6.1/{path}") as entry:
                    contents = entry.read()
                require((REPO_ROOT / ".pi/pi-1.6.1" / path).read_bytes() == contents, True, path)
                baseline["sources"][path] = sha256(contents).hexdigest()
        launcher, product = verify_product(args.pi_archive, args.pi_install)
        _, modules = product_library(args.pi_archive, args.pi_install, args.snapshot)
        ai_archive = args.snapshot.parent / "earendil-works-pi-ai-1.6.1.tgz"
        require(file_hash(ai_archive), AI_ARCHIVE, "published AI archive")
        ai = verify_files(args.pi_install, "pi-ai", ai_archive, (
            "dist/auth/oauth/openrouter.js", "dist/auth/oauth/callback-server.js",
            "dist/providers/openrouter.js", "dist/providers/openrouter-api.js",
            "dist/api/openai-completions.js", "dist/api/anthropic-messages.js",
        ))
        args.output.mkdir(parents=True, exist_ok=False)
        preload = (args.output / "loopback.mjs").resolve()
        preload.write_text(GUARD, encoding="utf-8")
        replay = Replay(args, launcher, preload)
        report = {"baseline": baseline, "product": product, "productModules": modules, "ai": ai,
                  "platform": platform.system(), "rust": {}, "scenarios": {}}
        if args.side != "pi":
            report["rust"] = {name: file_hash(driver) for name, driver in (("rpc", args.rust_cli), ("tty", args.rust_tty))}
        for name in args.case or CASES:
            results = {}
            for runtime in (args.side,) if args.side else ("pi", "rust"):
                results[runtime] = run_case(replay, name, (args.output / name / runtime).resolve(), runtime)
                print(f"PASS {name} {runtime}", flush=True)
            if args.side is None:
                compare_case(name, results)
            report["scenarios"][name] = results
        write(args.output / "report.json", report)
        return 0
    except (OSError, ValueError, KeyError, queue.Empty, subprocess.SubprocessError) as error:
        print(f"OpenRouter product replay failed: {error}", file=sys.stderr)
        traceback.print_exc()
        return 2


if __name__ == "__main__":
    sys.exit(main())
