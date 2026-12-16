"""Compare isolated Radius profile migration through both product command paths."""

from __future__ import annotations

import argparse
import base64
from contextlib import contextmanager
from hashlib import file_digest, sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import queue
import re
import subprocess
import tarfile
import threading
import time
from urllib.parse import parse_qs
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import REPO_ROOT, file_hash, runtime_environment
from lifecycle.replay_telemetry import require, verify_baseline


PRODUCT_ARCHIVE = "+VSb95N4PB+G7TLceg7wkbJT31BEeIBnUT9500g9a1rOsCx78CUw1YFGtLcRhS6jj8pdfm0fFwrakrMLu6lVAQ=="
PRODUCT_LOCK = "fd07d62d5a6b160757b66b100f61f09f9db39473b5186537851c141b05b34efd"
SOURCES = [
    "packages/coding-agent/install-lock/package-lock.json",
    "packages/coding-agent/src/main.ts",
    "packages/coding-agent/src/migrations.ts",
    "packages/coding-agent/src/core/model-runtime.ts",
    "packages/coding-agent/src/core/models-store.ts",
    "packages/coding-agent/src/core/runtime-credentials.ts",
    "packages/ai/src/auth/oauth/radius.ts",
    "packages/ai/src/providers/radius.ts",
]
MODEL = "legacy-chat"
ONLINE = "online-chat"
PROMPT = "Say hello from the Radius migration fixture."
SYSTEM = "Answer as the Radius migration fixture."
ISSUED = "synthetic-issued-access"
ROTATED = "synthetic-rotated-access"
REFRESH = "synthetic-issued-refresh"
NEW_REFRESH = "synthetic-rotated-refresh"
API_KEY = "synthetic-literal-key"
DRIVER = "radius_profile_replay::observe_radius_profile"
FRAMES = REPO_ROOT / "crates/opi-ai/tests/data/pi-messages-terminal.json"


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def write(path, value):
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def digest(path, algorithm="sha256"):
    with path.open("rb") as stream:
        return file_digest(stream, algorithm).hexdigest()


def verify_product(archive_path, installation):
    digest_bytes = bytes.fromhex(digest(archive_path, "sha512"))
    require(base64.b64encode(digest_bytes).decode(), PRODUCT_ARCHIVE, "published product archive")
    require(file_hash(installation / "package-lock.json"), PRODUCT_LOCK, "installed product lock")
    pkg = installation / "node_modules/@earendil-works/pi-coding-agent"
    files = {}
    with tarfile.open(archive_path) as archive:
        for entry in ("package.json", "dist/bundle/cli.js", "dist/bundle/cli-runtime.js"):
            with archive.extractfile(f"package/{entry}") as item:
                expected = sha256(item.read()).hexdigest()
            require(file_hash(pkg / entry), expected, entry)
            files[entry] = expected
    require(read(pkg / "package.json")["version"], "1.6.1", "Pi coding-agent version")
    return pkg / "dist/bundle/cli.js", files


def row(model):
    return {
        "id": model, "name": model, "reasoning": False, "input": ["text"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": 24000, "maxTokens": 1024,
    }


def profile(root, gateway, variant="oauth"):
    for name in ("pi", "opi", "workspace", "sessions", "synthetic-keychain"):
        (root / name).mkdir(parents=True)
    (root / "system.txt").write_text(SYSTEM, encoding="utf-8")
    write(root / "pi/models.json", {"providers": {
        "radius": {"name": "Radius fixture", "oauth": "radius", "baseUrl": f"{gateway}/owner/v1/"}
    }})
    write(root / "pi/settings.json", {
        "defaultProvider": "radius", "defaultModel": MODEL, "defaultThinkingLevel": "off",
        "apiKeys": {"radius": "synthetic-competing-api-key"},
    })
    base = f"{gateway}/legacy/v1"
    if variant == "foreign":
        base = "http://127.0.0.1:1/foreign/v1"
    write(root / "pi/oauth.json", {"radius": {
        "access": ISSUED, "refresh": REFRESH, "expires": 1, "accountId": "synthetic-account",
        "gatewayConfig": {"baseUrl": base, "models": [row(MODEL), {"id": "invalid"}],
                          "classifiers": [row("legacy-classifier")]},
    }})
    if variant == "auth-file":
        write(root / "pi/auth.json", {})
    if variant == "api-key":
        write(root / "pi/auth.json", {"radius": {"type": "api_key", "key": API_KEY}})
    if variant in ("modern", "empty", "api-key"):
        write(root / "pi/models-store.json", {"radius": {"checkedAt": 2, "models": [
            {**row("cached-chat"), "api": "pi-messages", "provider": "radius",
             "baseUrl": f"{gateway}/cached/v1"},
            {**row("cached-classifier"), "api": "pi-decision", "type": "classifier",
             "provider": "radius", "baseUrl": f"{gateway}/cached/v1"},
        ] if variant != "empty" else []}})


def canonical_request(body):
    def text(message):
        content = message.get("content")
        if isinstance(content, str):
            return content
        return "".join(part["text"] for part in (content or []) if part.get("type") == "text")

    context = body["context"]["messages"]
    return {
        "model": body["model"],
        "roles": [item["role"] for item in context],
        "user": [text(item) for item in context if item["role"] == "user"],
        "tools": [tool["name"] for item in context for tool in (item.get("tools") or [])],
    }


def terminal_reply(event, runtime):
    conversation = [msg for msg in event["messages"] if msg["role"] in ("user", "assistant")]
    message = conversation[-1]
    usage = message["usage"]
    return {
        "roles": [msg["role"] for msg in conversation],
        "text": "".join(part["text"] for part in message["content"] if part["type"] == "text"),
        "stop": message["stopReason" if runtime == "pi" else "stop_reason"],
        "response_id": message["responseId" if runtime == "pi" else "response_id"],
        "usage": [usage[field] for field in (
            ("input", "output", "totalTokens") if runtime == "pi"
            else ("input_tokens", "output_tokens", "total_tokens")
        )],
    }


class Peer(ThreadingHTTPServer):
    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.gateway = f"http://127.0.0.1:{self.server_port}"
        self.arrived = threading.Event()
        self.release = threading.Event()
        self.release.set()
        self.wire = []
        events = read(FRAMES)["events"][:5]
        self.frames = "".join(f"data: {json.dumps(event)}\n\n" for event in events).encode()

    def record(self, entry):
        self.wire.append(entry)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def reply(self, value, content_type="application/json"):
        body = json.dumps(value).encode() if content_type == "application/json" else value
        self.close_connection = True
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        require(self.path, "/v1/config", "catalog path")
        self.server.record({"kind": "catalog", "url": self.path,
                            "bearer": self.headers.get("Authorization")})
        self.reply({"baseUrl": f"{self.server.gateway}/online/v1", "models": [row(MODEL), row(ONLINE)]})

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.path == "/v1/oauth/token":
            form = parse_qs(body.decode(), strict_parsing=True)
            self.server.record({"kind": "token", "url": self.path, "form": form})
            self.server.arrived.set()
            require(self.server.release.wait(35), True, "token release checkpoint")
            self.reply({"access_token": ROTATED, "refresh_token": NEW_REFRESH, "expires_in": 7200})
        else:
            payload = json.loads(body)
            self.server.record({"kind": "message", "url": self.path,
                                "bearer": self.headers.get("Authorization"),
                                "body": payload})
            self.reply(self.server.frames, "text/event-stream")


def rust_path(root, gateway):
    slot = "radius:" + sha256(gateway.encode()).hexdigest()
    id_sha = sha256(slot.encode()).hexdigest()
    return root / "synthetic-keychain" / f"opi-{id_sha}"


def account(root, runtime, gateway, expected):
    file = root / "pi/auth.json" if runtime == "pi" else rust_path(root, gateway)
    document = read(file)
    entry = document["radius"] if runtime == "pi" else document
    require(entry["access"], expected, f"{runtime} durable access")
    require(entry["refresh"], REFRESH if expected == ISSUED else NEW_REFRESH, f"{runtime} durable refresh")
    account_id = entry.get("accountId" if runtime == "pi" else "account_id")
    require(account_id, None if runtime == "pi" and expected == ROTATED else "synthetic-account",
            f"{runtime} account metadata")
    require(entry["expires" if runtime == "pi" else "expires_at"] > 1000, expected == ROTATED,
            f"{runtime} persisted expiry")
    return "issued" if expected == ISSUED else "rotated"


class Rpc:
    def __init__(self, process, stdout):
        self.proc = process
        self.output = queue.Queue()
        self.rows = []
        self.stdout = stdout
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        for line in self.proc.stdout:
            self.stdout.write(line)
            self.stdout.flush()
            if line.startswith("{"):
                self.output.put(json.loads(line))
        self.output.put(None)

    def send(self, kind, command_id, **fields):
        self.proc.stdin.write(json.dumps({"type": kind, "id": command_id, **fields}) + "\n")
        self.proc.stdin.flush()

    def wait(self, predicate, label):
        until = time.monotonic() + 25
        while time.monotonic() < until:
            row = self.output.get(timeout=max(0, until - time.monotonic()))
            if row is None:
                raise ValueError(f"RPC closed while waiting for {label}; see {self.stdout.name}")
            self.rows.append(row)
            if predicate(row):
                return row
        raise ValueError(f"timed out waiting for {label}")

    def response(self, command_id, expect_success=True):
        row = self.wait(lambda row: row.get("id") == command_id, command_id)
        if expect_success:
            require(row["success"], True, f"RPC {command_id}")
        return row

    def state(self, runtime):
        self.send("get_state" if runtime == "pi" else "session_info", "state")
        model = self.response("state")["data"]["model"]
        return f"{model['provider']}:{model['id']}" if runtime == "pi" else model

    def close_input(self):
        if not self.proc.stdin.closed:
            self.proc.stdin.close()


class Replay:
    def __init__(self, argv, launcher, guard):
        self.args = argv
        self.launcher = launcher
        self.guard = guard

    def driver(self, runtime, root, action, offline):
        env = runtime_environment() | {
            "PI_CODING_AGENT_DIR": str(root / "pi"),
            "PI_TELEMETRY": "0",
            "PI_SKIP_VERSION_CHECK": "1",
            "NODE_DISABLE_COMPILE_CACHE": "1",
            "OPI_RADIUS_REPLAY_DIR": str(root),
            "OPI_RADIUS_REPLAY_ACTION": action,
            "OPI_SESSIONS_DIR": str(root / "sessions"),
            "RUST_MIN_STACK": "8388608",
        }
        if offline:
            env["PI_OFFLINE"] = "1"
        if runtime == "rust":
            return [str(self.args.rust_driver), "--ignored", "--exact", DRIVER, "--nocapture"], env
        args = ["node", "--import", self.guard.as_uri(), str(self.launcher),
                "--no-extensions", "--no-skills", "--no-prompt-templates",
                "--no-themes", "--no-context-files", "--no-tools", "--no-mcp", "--no-session",
                "--system-prompt", SYSTEM]
        return args + (["--list-models", "radius"] if action == "list" else ["--mode", "rpc"]), env

    def rust_exit_prefix(self, phase):
        return "OPI_RADIUS_REPLAY_EXIT="

    @contextmanager
    def rpc(self, runtime, root, phase, offline):
        command, env = self.driver(runtime, root, "rpc", offline)
        with (root / f"{phase}.out").open("w", encoding="utf-8") as out, (
            root / f"{phase}.err"
        ).open("w", encoding="utf-8") as err:
            proc = subprocess.Popen(command, cwd=root / "workspace", env=env, text=True,
                                    encoding="utf-8", stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                    stderr=err)
            rpc = Rpc(proc, out)
            try:
                yield rpc
                rpc.close_input()
                rpc.exit_code = proc.wait(timeout=25)
                rpc.reader.join(timeout=10)
                if runtime == "pi" and os.name == "nt" and phase in ("first-online", "reopen") \
                        and rpc.exit_code == 3221226505:
                    # The bundled Windows CLI can hit libuv's stdin shutdown
                    # assertion after the successful turn has already settled.
                    require("UV_HANDLE_CLOSING" in (root / f"{phase}.err").read_text(encoding="utf-8"),
                            True, "known Pi Windows shutdown assertion")
                else:
                    require(rpc.exit_code, 0, f"{runtime} {phase} process exit")
                if runtime == "rust":
                    require(f"{self.rust_exit_prefix(phase)}0" in (root / f"{phase}.out").read_text(encoding="utf-8"),
                            True, f"{phase} product exit")
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
                rpc.reader.join(timeout=10)
                proc.stdout.close()

    def command(self, runtime, root, phase, action="list"):
        command, env = self.driver(runtime, root, action, True)
        result = subprocess.run(command, cwd=root / "workspace", env=env, capture_output=True,
                                encoding="utf-8", timeout=25)
        (root / f"{phase}.out").write_text(result.stdout, encoding="utf-8")
        (root / f"{phase}.err").write_text(result.stderr, encoding="utf-8")
        require(result.returncode, 0, f"{runtime} {phase} process exit")
        if runtime == "pi":
            return 0, sorted(re.findall(r"^radius\s+(\S+)", result.stdout, re.MULTILINE))
        code = int(re.search(r"OPI_RADIUS_REPLAY_EXIT=(\d+)", result.stdout)[1])
        return code, sorted(json.loads(line)["model"] for line in result.stdout.splitlines()
                            if line.startswith("{") and json.loads(line).get("provider") == "radius")

    def online(self, runtime, root, phase, model):
        with self.rpc(runtime, root, phase, False) as rpc:
            selected = rpc.state(runtime)
            # Pi runs its catalog refresh in the background. Select the new
            # row as a publication barrier before sending either prompt.
            for attempt in range(60):
                if select_model(rpc, runtime, ONLINE, f"select-{attempt}"):
                    break
                time.sleep(0.05)
            else:
                raise ValueError("fresh Radius model was never selectable")
            if model != ONLINE:
                require(select_model(rpc, runtime, model, "select-reopened"), True, "reopened model selectable")
            rpc.send("prompt", phase, message=PROMPT)
            end_kind = "agent_end" if runtime == "pi" else "AgentEnd"
            event = rpc.wait(lambda row: row.get("type") == end_kind, "successful Radius turn")
            terminal = terminal_reply(event, runtime)
            require(terminal, {
                "roles": ["user", "assistant"], "text": "hello", "stop": "stop",
                "response_id": "resp-1", "usage": [10, 5, 15],
            }, "Radius stream result")
            if runtime == "pi":
                rpc.wait(lambda row: row.get("type") == "agent_settled", "settled Pi turn")
                require(rpc.state(runtime), f"radius:{model}", "settled model")
        return selected, rpc.exit_code, terminal


def select_model(rpc, runtime, model, command_id):
    settings = ({"provider": "radius", "modelId": model} if runtime == "pi"
                else {"model": f"radius:{model}"})
    rpc.send("set_model", command_id, **settings)
    return rpc.response(command_id, expect_success=False)["success"]


def check_wire(wire, expected, model=MODEL):
    require([entry["kind"] for entry in wire], expected, "ordered Radius gateway requests")
    for entry in wire:
        if entry["kind"] == "token":
            require(entry["form"], {"grant_type": ["refresh_token"], "client_id": ["pi-gateway"],
                                    "refresh_token": [REFRESH]}, "OAuth rotation form")
        else:
            require(entry["bearer"], f"Bearer {ROTATED}", "selected bearer")
        if entry["kind"] == "message":
            require(entry["url"], "/online/v1/messages", "selected model endpoint")
            require(canonical_request(entry["body"]), {
                "model": model, "roles": ["system", "user"], "user": [PROMPT], "tools": [],
            }, "selected model input")


def run_round(replay, output, peer):
    traces = {}
    for runtime in ("pi", "rust"):
        root = output / f"{runtime}-old"
        profile(root, peer.gateway)
        before = {item.name: file_hash(item) for item in (root / "pi").iterdir()}
        begin = len(peer.wire)
        with replay.rpc(runtime, root, "first-start", True) as rpc:
            require(rpc.state(runtime), f"radius:{MODEL}", "inherited startup model")
            issued = account(root, runtime, peer.gateway, ISSUED)
        require(replay.command(runtime, root, "offline-list"), (0, [MODEL]), "offline list")
        check_wire(peer.wire[begin:], [])
        selected, first_exit, first_terminal = replay.online(runtime, root, "first-online", ONLINE)
        require(selected, f"radius:{MODEL}", "online startup model")
        first_online = peer.wire[begin:].copy()
        check_wire(first_online, ["token", "catalog", "message"], ONLINE)
        rotated = account(root, runtime, peer.gateway, ROTATED)
        require(replay.command(runtime, root, "updated-list"), (0, [MODEL, ONLINE]), "updated offline list")
        if runtime == "pi":
            require((root / "pi/oauth.json.migrated").is_file(), True, "Pi renamed legacy file")
        else:
            require({item.name: file_hash(item) for item in (root / "pi").iterdir()}, before,
                    "opi read-only Pi source")

        root = output / f"{runtime}-cancel"
        profile(root, peer.gateway)
        begin = len(peer.wire)
        peer.arrived.clear()
        peer.release.clear()
        try:
            with replay.rpc(runtime, root, "cancel", True) as rpc:
                require(rpc.state(runtime), f"radius:{MODEL}", "cancel startup model")
                rpc.send("prompt", "cancel-turn", message=PROMPT)
                require(peer.arrived.wait(20), True, "rotation request received")
                rpc.send("abort", "abort-turn")
                rpc.response("abort-turn")
                at_cancel = account(root, runtime, peer.gateway, ISSUED)
                rpc.close_input()
                try:
                    rpc.proc.wait(timeout=0.25)
                except subprocess.TimeoutExpired:
                    pass
                else:
                    raise ValueError("product exited with an accepted rotation still in flight")
                peer.release.set()
        finally:
            peer.release.set()
        check_wire(peer.wire[begin:], ["token"])
        after_cancel = account(root, runtime, peer.gateway, ROTATED)
        require(replay.command(runtime, root, "cancelled-list"), (0, [MODEL]), "directory after cancel")
        selected, reopen_exit, reopen_terminal = replay.online(runtime, root, "reopen", MODEL)
        require(selected, f"radius:{MODEL}", "reopened model")
        reopened = peer.wire[begin:].copy()
        check_wire(reopened, ["token", "catalog", "message"])
        traces[runtime] = {
            "first_start": issued, "offline_models": [MODEL], "first_online": first_online,
            "first_online_account": rotated, "cancel_ack_account": at_cancel,
            "close_waited_for_rotation": True, "closed_account": after_cancel,
            "reopen": reopened, "online_process_exits": [first_exit, reopen_exit],
            "terminal_replies": [first_terminal, reopen_terminal],
        }
    return traces


def controls(replay, output, peer):
    results = {}
    for variant, pi_models, rust_models in (
        ("modern", ["cached-chat"], ["cached-chat"]), ("empty", [], []), ("auth-file", [], []),
        ("foreign", [MODEL], []), ("api-key", ["cached-chat"], ["cached-chat"]),
    ):
        begin = len(peer.wire)
        results[variant] = {}
        for runtime, expected in (("pi", pi_models), ("rust", rust_models)):
            root = output / f"{runtime}-{variant}"
            profile(root, peer.gateway, variant)
            code, listed = replay.command(runtime, root, "list")
            require(listed, expected, f"{runtime} {variant} model list")
            require(code, 0, f"{runtime} list exit")
            if runtime == "rust" and variant in ("auth-file", "foreign"):
                require(rust_path(root, peer.gateway).exists(), False, f"{variant} has no imported account")
            if variant == "api-key":
                entry = read(root / "pi/auth.json")["radius"] if runtime == "pi" else read(rust_path(root, peer.gateway))
                require(entry["key" if runtime == "pi" else "api_key"], API_KEY, "stored API key")
            results[variant][runtime] = {"exit": code, "models": listed}
        check_wire(peer.wire[begin:], [])

    root = output / "rust-logout"
    profile(root, peer.gateway)
    begin = len(peer.wire)
    require(replay.command("rust", root, "adopt"), (0, [MODEL]), "account adopted before logout")
    require(replay.command("rust", root, "logout", "logout"), (0, []), "logout")
    require(replay.command("rust", root, "list-again"), (0, []), "logout survives reopen")
    require(rust_path(root, peer.gateway).exists(), False, "old source stays logged out")
    check_wire(peer.wire[begin:], [])
    results["rust-logout"] = "not reimported"

    root = output / "rust-no-pi-source"
    profile(root, peer.gateway)
    begin = len(peer.wire)
    require(replay.command("rust", root, "adopt"), (0, [MODEL]), "account and catalog adopted")
    (root / "pi").rename(root / "migrated-source")
    with replay.rpc("rust", root, "reopen-offline", True) as rpc:
        require(rpc.state("rust"), f"radius:{MODEL}", "default remains after removing Pi profile")
    require(replay.command("rust", root, "list-again"), (0, [MODEL]), "standalone cached model")
    check_wire(peer.wire[begin:], [])
    results["rust-no-pi-source"] = "model, account and config available"

    root = output / "rust-existing-account"
    profile(root, peer.gateway)
    entry = rust_path(root, peer.gateway)
    entry.with_name(entry.name.replace("opi-", "opi.presence-", 1)).write_text("oauth_token", encoding="utf-8")
    write(entry, {"version": 1, "kind": "oauth", "access": ROTATED, "refresh": NEW_REFRESH,
                  "expires_at": 4102444800, "account_id": "synthetic-account"})
    begin = len(peer.wire)
    require(replay.command("rust", root, "adopt"), (0, [MODEL]), "already-authenticated profile")
    account(root, "rust", peer.gateway, ROTATED)
    check_wire(peer.wire[begin:], [])
    results["rust-existing-account"] = "native slot preserved"
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--pi-install", type=Path, required=True)
    parser.add_argument("--pi-archive", type=Path, required=True)
    parser.add_argument("--rust-driver", type=Path, required=True)
    parser.add_argument("--rust-before", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if args.snapshot.name != "pi-1.6.1" or args.rounds < 1:
        parser.error("expected pi-1.6.1 and a positive round count")
    baseline = verify_baseline(args.snapshot.resolve(strict=True), SOURCES, ())
    require(baseline["node"], "v24.13.0", "Node version")
    cli, product = verify_product(args.pi_archive, args.pi_install.resolve())
    binary = digest(args.rust_driver)
    args.output = args.output.resolve()
    args.output.mkdir()
    guard = args.output / "loopback-fetch.mjs"
    guard.write_text(
        'const fetchImpl = globalThis.fetch;\n'
        'globalThis.fetch = (input, ...args) => {\n'
        '  const url = new URL(input?.url ?? input);\n'
        '  if (url.hostname !== "127.0.0.1") throw new Error("external fixture fetch blocked");\n'
        '  return fetchImpl(input, ...args);\n'
        '};\n', encoding="utf-8",
    )
    replay = Replay(args, cli, guard)
    with Peer() as peer:
        thread = threading.Thread(target=peer.serve_forever, daemon=True)
        thread.start()
        try:
            before = None
            if args.rust_before:
                directory = args.output / "rust-before"
                profile(directory, peer.gateway)
                env = runtime_environment() | {"PI_CODING_AGENT_DIR": str(directory / "pi"),
                                               "APPDATA": str(directory / "opi"), "RUST_MIN_STACK": "8388608"}
                command = [str(args.rust_before), "--rpc", "--no-tools", "--no-trust", "--model", f"radius:{MODEL}"]
                result = subprocess.run(command, env=env, cwd=directory / "workspace", input="",
                                        capture_output=True, encoding="utf-8", timeout=20)
                require(result.returncode, 2, "pre-migration product exit")
                require("unknown provider" in result.stderr.lower(), True, "pre-migration route missing")
                (directory / "baseline.log").write_text(result.stderr, encoding="utf-8")
                check_wire(peer.wire, [])
                before = {"sha256": digest(args.rust_before), "exit": result.returncode}
            rounds = []
            for index in range(1, args.rounds + 1):
                rounds.append(run_round(replay, args.output / f"round-{index}", peer))
                print(f"round {index}: startup, list, first online, cancellation and reopen", flush=True)
            results = controls(replay, args.output / "controls", peer)
        finally:
            peer.release.set()
            peer.shutdown()
            thread.join(timeout=10)
            write(args.output / "wire.json", peer.wire)
    require(digest(args.rust_driver), binary, "immutable Rust driver")
    write(args.output / "report.json", {
        "baseline": baseline, "product_files": product, "product_lock": PRODUCT_LOCK,
        "rust_driver_sha256": binary, "rust_before": before, "runner_sha256": file_hash(Path(__file__)),
        "gateway": peer.gateway, "sse_fixture_sha256": file_hash(FRAMES), "rounds": rounds, "controls": results,
    })


if __name__ == "__main__":
    main()
