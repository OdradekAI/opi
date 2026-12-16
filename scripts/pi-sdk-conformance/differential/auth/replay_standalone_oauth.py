"""Pair interactive OAuth through the frozen Pi single-file CLI and Rust release consumers."""

from __future__ import annotations

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import platform
import ssl
import subprocess
import sys
import threading
import time
import traceback
from urllib.parse import parse_qs, urlsplit

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash, runtime_environment
from sdk.replay_ai_cli import CLIENT_ID as KIMI_CLIENT_ID
from providers.replay_builtin_routes import create_certificate
from catalog.replay_openrouter_catalog import chat
from catalog.replay_openrouter_product import (
    ALLOWED_A, ALLOWED_B, FAST, MINI, NATIVE_CASES, PUBLIC, TOKEN,
    Handler, Peer, Replay, Reply, Terminal, account_reply, callback_request, grade_wire, key, native, prompt, require, seed,
    select_after_refresh, shard, turn_reply, until, written_key,
)
from auth.replay_radius_profile import terminal_reply
from catalog.replay_remote_catalog import write


OPENROUTER_CASES = tuple(NATIVE_CASES)
DEVICE_CASES = ("device-pending", "device-denied", "device-cancel")
CASES = OPENROUTER_CASES + DEVICE_CASES
PI_REVISION = "ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe"
PACKAGE_SHA = "e3b0eb54b6e1e95b60ec7c4204959bd69adc51fb1f0da3a59430bbc9a593734f"
INSTALL_LOCK_SHA = "fd07d62d5a6b160757b66b100f61f09f9db39473b5186537851c141b05b34efd"
DEVICE = "/api/oauth/device_authorization"
POLL = "/api/oauth/token"
APPROVE = "/approve"
DEVICE_CHAT = "/v1/chat/completions"
KIMI = "kimi-coding"
KIMI_MODEL = "kimi-for-coding"
KIMI_CATALOG = "/api/models/providers/kimi-coding"
AUTHORITIES = {TOKEN: "openrouter.ai:443", PUBLIC: "pi.dev:443", KIMI_CATALOG: "pi.dev:443"}
DEVICE_CODE = "STAND-0129"
POLL_CODE = "standalone-fixture-device-code"
ACCESS = "standalone-fixture-kimi-access"
REFRESH = "standalone-fixture-kimi-refresh"
DEVICE_PROMPT = "Respond to the device login replay"
KIMI_USER_FLOW = "urn:ietf:params:oauth:grant-type:device_code"


class StandalonePeer(Peer):
    def __init__(self, tls):
        super().__init__()
        self.RequestHandlerClass = StandaloneHandler
        self.tls = tls
        self.connects = []
        self.tunnel_closures = []


class StandaloneHandler(Handler):
    def do_POST(self):
        if urlsplit(self.path).path in (DEVICE, POLL):
            body = self.rfile.read(int(self.headers["Content-Length"])).decode("utf-8")
            self.respond(parse_qs(body, strict_parsing=True))
        else:
            super().do_POST()

    def do_CONNECT(self):
        peer = self.server
        if self.path not in AUTHORITIES.values():
            peer.errors.append(f"unexpected CONNECT authority {self.path}")
            self.send_error(403)
            return
        peer.connects.append(self.path)
        self.send_response_only(200)
        self.end_headers()
        self.close_connection = True
        try:
            with peer.tls.wrap_socket(self.connection, server_side=True) as secured:
                StandaloneHandler(secured, self.path, peer)
        except ssl.SSLError as exc:
            peer.errors.append(f"TLS {self.path}: {exc}")
        except (ConnectionResetError, BrokenPipeError):
            # The parent controls cancellation and checks the held request's EOF.
            pass
        finally:
            peer.tunnel_closures.append(self.path)

    def respond(self, request_body):
        # Keep Pi's production authority and Host while never forwarding
        # beyond this fixture. Other traffic is direct to its HTTP listener.
        if isinstance(self.client_address, str):
            expected = AUTHORITIES.get(urlsplit(self.path).path)
            host = self.headers.get("Host")
            if expected is None or self.client_address != expected or host != expected.removesuffix(":443"):
                self.server.errors.append(f"unexpected tunneled request {self.client_address} {host} {self.path}")
                self.send_error(403)
                return
        super().respond(request_body)


@contextmanager
def fixture_peer(tls):
    with StandalonePeer(tls) as peer:
        worker = threading.Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        worker.start()
        try:
            yield peer
            until(lambda: len(peer.connects) == len(peer.tunnel_closures), "CONNECT requests released")
            require(list(peer.pending), [], "fixture response queue consumed")
            require(peer.errors, [], "fixture outside routes and transport errors")
        finally:
            for gate in peer.gates.values():
                gate.set()
            peer.shutdown()
            worker.join()


def isolated_environment(root, proxy):
    env = runtime_environment() | dict.fromkeys(
        ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME"),
        str(root / "home"),
    )
    return env | {
        "PATH": str(root / "temp"), "TERM": "xterm-256color",
        "TEMP": str(root / "temp"), "TMP": str(root / "temp"), "TMPDIR": str(root / "temp"),
        "HTTP_PROXY": proxy, "HTTPS_PROXY": proxy, "ALL_PROXY": proxy, "NO_PROXY": "127.0.0.1,localhost",
        "PI_CODING_AGENT_DIR": str(root / "pi"), "PI_TELEMETRY": "0", "PI_SKIP_VERSION_CHECK": "1",
        "DBUS_SESSION_BUS_ADDRESS": f"unix:path={root / 'unused-dbus'}",
        "OPI_SESSIONS_DIR": str(root / "sessions"), "RUST_MIN_STACK": "8388608",
    }


class StandaloneReplay(Replay):
    def __init__(self, args, executable, ca):
        # Reuse the §124 product drivers and their public RPC assertions.
        super().__init__(args, launcher=None, preload=None)
        self.executable = executable
        self.ca = ca

    def command(self, root, runtime, peer, action, *, offline=False, profile=False, model=MINI):
        if runtime == "rust":
            argv, env = super().command(root, runtime, peer, action, offline=offline, profile=profile, model=model)
            if offline:
                env["OPI_CATALOG_REPLAY_OFFLINE"] = "1"
            return argv, env
        env = isolated_environment(root, peer.origin) | {"NODE_EXTRA_CA_CERTS": str(self.ca)}
        if offline:
            env["PI_OFFLINE"] = "1"
        argv = [str(self.executable)]
        if action == "login":
            return argv + ["auth", "login", "openrouter", "--no-browser"], env
        argv += [
            "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-themes",
            "--no-context-files", "--no-tools", "--no-mcp", "--no-session",
            "--system-prompt", "Respond concisely.", "--thinking", "off",
        ]
        if not profile and action != "list":
            argv += ["--provider", "openrouter", "--model", model]
        return argv + (["--list-models", "openrouter"] if action == "list" else ["--mode", "rpc"]), env


def first_model(replay, root, runtime, peer, account):
    offline = account == "a"
    begin = len(peer.records)
    if not offline:
        # A model absent from the bundled catalog makes publication observable.
        # MINI can already be selected before the refresh commits its new cap.
        refreshed = {"id": FAST, "context_length": 27001, "top_provider": {"max_completion_tokens": 700}}
        peer.expect(shard(), account_reply(account, allow=[*ALLOWED_B, refreshed]))
    with replay.rpc(root, runtime, peer, "first-new-process-model", offline=offline,
                    model=FAST if offline else MINI) as rpc:
        if not offline:
            until(lambda: len(peer.records) == begin + 2, "account refresh on first restart")
        select_after_refresh(rpc, runtime, FAST)
        peer.expect(turn_reply(runtime, model=FAST, account=account, cap=1024 if account == "a" else 700))
        return prompt(rpc, runtime)


def run_openrouter(replay, name, root, runtime, tls):
    with fixture_peer(tls) as peer:
        try:
            result = openrouter_scenario(replay, name, root, runtime, peer)
        finally:
            if root.is_dir():
                write(root / "peer.json", {"wire": peer.records, "errors": peer.errors,
                                          "connects": peer.connects, "closedTunnels": peer.tunnel_closures})
    return {**result, "wire": peer.records, "released": sorted(peer.releases),
            "connects": peer.connects, "closedTunnels": peer.tunnel_closures}


def openrouter_scenario(replay, name, root, runtime, peer):
    # The §124 cases provide the same start, denial and in-flight gates.
    # Before that flow seeds its replay workspace, check a genuinely empty one.
    empty = root / "empty-account"
    seed(empty, peer.origin)
    require(replay.list(empty, runtime, peer, "before-login"), [], "empty offline OpenRouter listing")
    require(peer.records, [], "offline startup sends no requests")
    result = native(replay, root / "login", runtime, peer, name)
    before_reopen = len(peer.records)
    if name in ("login", "login-rejected", "callback-denied"):
        account = "a" if name == "login" else "b"
        result["reopened"] = first_model(replay, root / "login", runtime, peer, account)
    elif name in ("cancel-listener", "cancel-exchange"):
        require(replay.list(root / "login", runtime, peer, "after-cancel"), [], "empty account on cancelled restart")
    require(written_key(root / "login", runtime), {
        "login": key("a"), "cancel-after-login": key("a"), "login-rejected": key("b"),
        "callback-denied": key("b"), "cancel-listener": None, "cancel-exchange": None,
    }[name], "credential after process restart")
    grade_wire(runtime, peer.records, peer.expected, pi_version="0.0.0" if replay.args.layout == "bare" else "1.6.1")
    return {**result, "nativeRequestCount": before_reopen}


def configured_device_peer(peer, name, runtime):
    verification = f"{peer.origin}{APPROVE}?user_code={DEVICE_CODE}"
    peer.expect(Reply(DEVICE, payload={
        "device_code": POLL_CODE, "user_code": DEVICE_CODE,
        "verification_uri": f"{peer.origin}{APPROVE}", "verification_uri_complete": verification,
        "expires_in": 20, "interval": 1,
    }))
    token = {"access_token": ACCESS, "refresh_token": REFRESH, "expires_in": 3600}
    if name == "device-pending":
        peer.expect(Reply(POLL, 400, {"error": "authorization_pending"}), Reply(APPROVE),
                    Reply(POLL, payload=token, hold="accepted-device-poll"))
        if runtime == "pi":
            model = chat(KIMI_MODEL, "Device replay model", "openai-completions") | {"baseUrl": peer.origin + "/v1"}
            peer.expect(Reply(KIMI_CATALOG, payload=[model], hold="device-catalog"))
    elif name == "device-denied":
        peer.expect(Reply(POLL, 400, {"error": "access_denied"}))
    elif name == "device-cancel":
        peer.expect(Reply(POLL, payload=token, hold="cancelled-device-poll"))
    return verification


def device_login(replay, root, runtime, peer, name, stage, auth):
    success, denied, cancelled = (name == "device-pending", name == "device-denied", name == "device-cancel")
    verification = configured_device_peer(peer, name, runtime)
    env = isolated_environment(root, peer.origin) | {
        "KIMI_CODE_OAUTH_HOST": peer.origin, "NODE_EXTRA_CA_CERTS": str(replay.ca),
    }
    argv = ([str(replay.executable), "auth", "login", KIMI, "--no-browser"] if runtime == "pi"
            else [str(replay.args.rust_ai), "login", KIMI])
    prior = auth.read_bytes() if auth.is_file() else None
    uncommitted = b"{}" if runtime == "pi" and prior is None else prior
    started = time.time()
    offset = len(peer.records)
    term = Terminal(argv, root / "workspace", env)
    try:
        until(lambda: verification in term.output() and DEVICE_CODE in term.output(), "device code presented")
        if success:
            until(lambda: len(peer.records) == offset + 2, "first poll was pending")
            require(callback_request(verification)[0], 200, "device approval at the fixture")
            until(lambda: "accepted-device-poll" in peer.held, "successful poll before body release")
            require(auth.read_bytes() if auth.is_file() else None, uncommitted, "no credential before accepted response")
            peer.gates["accepted-device-poll"].set()
            if runtime == "pi":
                until(lambda: "device-catalog" in peer.held, "Pi refresh after login")
                require(json.loads(auth.read_bytes())[KIMI]["access"], ACCESS, "Pi persists before the first refresh")
                peer.gates["device-catalog"].set()
        elif cancelled:
            until(lambda: "cancelled-device-poll" in peer.held, "pending cancellation after request headers")
            term.send("\x03")
            until(lambda: "cancelled-device-poll" in peer.releases, "cancelled device polling connection closes")
        until(lambda: term.poll() is not None, "device login process exit")
    finally:
        term.finish()
        (root / f"{stage}.terminal").write_text("".join(term.chunks), encoding="utf-8")
    stdout = term.output()
    stored = auth.read_bytes() if auth.is_file() else None
    if success:
        require(term.poll(), 0, "device login succeeded")
        require("Credentials saved" in stdout, True, "device login persisted")
        credential = json.loads(stored)[KIMI]
        require({k: credential[k] for k in ("type", "access", "refresh")},
                {"type": "oauth", "access": ACCESS, "refresh": REFRESH}, "persisted device credentials")
        expires = credential["expires"] / 1000
        require(started + 3599 <= expires <= time.time() + 3601, True, "device expiry preserves expires_in")
    else:
        if denied:
            require(term.poll(), 1, "denied device login exit")
            require("Kimi Code login was denied." in stdout, True, "device denial reported")
        else:
            require(term.poll() != 0, True, "cancelled device login exits with failure")
            if runtime == "pi":
                require("Login cancelled." in stdout, True, "Pi cancellation reported")
        require(stored, uncommitted, "failed device login leaves prior credential bytes")
        require("Credentials saved" in stdout, False, "failed device login does not claim persistence")
    return {"argv": argv, "exit": term.poll(), "success": success, "denied": denied,
            "cancel_reported": "Login cancelled." in stdout,
            "prior_file": prior is not None, "result_file": stored is not None}


def device_model(replay, root, runtime, peer, auth):
    credential = json.loads(auth.read_bytes())[KIMI]["access"]
    peer.expect(Reply(DEVICE_CHAT, model=KIMI_MODEL))
    env = isolated_environment(root, peer.origin) | {"PI_OFFLINE": "1"}
    if runtime == "pi":
        cmd = [str(replay.executable), "--offline", "--no-extensions", "--no-skills",
               "--no-prompt-templates", "--no-context-files", "--no-mcp", "--no-tools", "--no-session",
               "--provider", KIMI, "--model", KIMI_MODEL, "--thinking", "off",
               "--mode", "json", DEVICE_PROMPT]
    else:
        # The standalone AI CLI writes auth.json. The product exposes Kimi
        # through a mapped provider and its configured credential input.
        config = root / "kimi.toml"
        config.write_text(f'''[thinking]
enabled = false
[providers.custom.kimi-fixture]
base_url = "{peer.origin}"
api_key_env = "OPI_FIXTURE_KIMI_KEY"
auth_scheme = "bearer"
api = "openai-completions"
[[providers.custom.kimi-fixture.models]]
id = "{KIMI_MODEL}"
context_window = 262144
max_output_tokens = 32768
''', encoding="utf-8")
        env["OPI_FIXTURE_KIMI_KEY"] = credential
        cmd = [str(replay.args.rust_product), "--offline", "--no-trust", "--no-tools",
               "--config", str(config), "--model", f"kimi-fixture:{KIMI_MODEL}", "--json", DEVICE_PROMPT]
    completed = subprocess.run(cmd, cwd=root / "workspace", env=env, stdin=subprocess.DEVNULL,
                               capture_output=True, timeout=20)
    (root / "first-model.stdout").write_bytes(completed.stdout)
    (root / "first-model.stderr").write_bytes(completed.stderr)
    require(completed.returncode, 0, "device first model process exit")
    rows = [json.loads(line) for line in completed.stdout.splitlines()]
    if runtime == "rust":
        rows = [row["event"] if row["type"] == "Agent" else row for row in rows]
    events = [row["type"] for row in rows]
    end, = [row for row in rows if row["type"] == ("agent_end" if runtime == "pi" else "AgentEnd")]
    result = terminal_reply(end, runtime)
    require((result["text"], result["stop"], result["usage"], result["roles"]),
            ("ready", "stop", [2, 1, 3], ["user", "assistant"]), "first authenticated device model result")
    return {"events": events, "result": result, "credential": credential, "argv": cmd}


def run_device(replay, name, root, runtime, tls):
    with fixture_peer(tls) as peer:
        seed(root, peer.origin)
        auth = root / ("pi" if runtime == "pi" else "workspace") / "auth.json"
        write(root / "pi" / "models.json", {"providers": {KIMI: {"baseUrl": peer.origin + "/v1"}}})
        if name == "device-denied":
            write(auth, {KIMI: {"type": "oauth", "access": ACCESS + "-prior", "refresh": REFRESH + "-prior",
                                "expires": 4102444800000}})
        log = []
        try:
            log.append(device_login(replay, root, runtime, peer, name, "login", auth))
            if name == "device-cancel":
                log.append(device_login(replay, root, runtime, peer, "device-pending", "relogin", auth))
            model = device_model(replay, root, runtime, peer, auth)
        finally:
            write(root / "peer.json", {"wire": peer.records, "errors": peer.errors})
    return {"logins": log, "model": model, "wire": peer.records, "released": sorted(peer.releases),
            "connects": peer.connects, "closedTunnels": peer.tunnel_closures}


def binary_proof(programs_path, executable, layout):
    programs = json.loads(programs_path.read_bytes())
    for field, expected in {
        "piRevision": PI_REVISION, "npmArchiveSha256": PACKAGE_SHA, "npmLockSha256": INSTALL_LOCK_SHA,
    }.items():
        require(programs[field], expected, f"standalone build {field}")
    digest = file_hash(executable)
    require(digest, programs["binary"]["sha256"], f"{layout} executable digest")
    require(executable.name, programs["binary"]["name"], f"{layout} executable name")
    if layout == "bare":
        require(sorted(path.name for path in executable.parent.iterdir()), [executable.name], "bare layout")
    else:
        require(file_hash(executable.parent / "package.json"), programs["npmFiles"]["package.json"], "release package.json")
    return {"path": str(executable), "sha256": digest, "programs_sha256": file_hash(programs_path)}


OAUTH_REGISTRARS = ("anthropic", "github-copilot", "kimi-coding", "meta", "openai",
                    "openai-codex", "openrouter", "radius", "xai")


def check_cli_boundaries(output, args):
    root = output / "entry"
    seed(root, "http://127.0.0.1:1")
    env = isolated_environment(root, "http://127.0.0.1:1") | {"PI_OFFLINE": "1"}

    def run(name, cmd):
        completed = subprocess.run(cmd, cwd=root / "workspace", env=env, stdin=subprocess.DEVNULL,
                                   capture_output=True, timeout=15, encoding="utf-8")
        (root / f"{name}.stdout").write_text(completed.stdout, encoding="utf-8")
        (root / f"{name}.stderr").write_text(completed.stderr, encoding="utf-8")
        return completed

    pi = str(args.pi)
    version = run("version", [pi, "--version"])
    expected = "1.6.1" if args.layout == "release" else "0.0.0"
    require((version.returncode, version.stdout.strip()), (0, expected), "Pi exit and release layout version")
    entries = {}
    for provider in OAUTH_REGISTRARS:
        command = run(provider, [pi, "auth", "login", provider, "--no-browser"])
        require((command.returncode, "requires an interactive terminal" in command.stderr,
                 "Unknown provider" in command.stderr), (1, True, False), f"Pi CLI recognition for {provider}")
        entries[provider] = command.returncode
    if args.rust_ai:
        commands = run("rust-ai-list", [str(args.rust_ai), "list"])
        ids = sorted(line.split()[0] for line in commands.stdout.splitlines() if line)
        require((commands.returncode, ids), (0, sorted(OAUTH_REGISTRARS)), "Rust AI CLI registrars")
    return {"version": expected, "recognized_noninteractive": entries}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--programs", type=Path, required=True)
    parser.add_argument("--pi", type=Path, required=True)
    parser.add_argument("--layout", choices=("release", "bare"), required=True)
    parser.add_argument("--rust-cli", type=Path)
    parser.add_argument("--rust-tty", type=Path)
    parser.add_argument("--rust-ai", type=Path)
    parser.add_argument("--rust-product", type=Path)
    parser.add_argument("--side", choices=("pi", "rust"))
    parser.add_argument("--case", choices=CASES, action="append")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    cases = args.case or CASES
    if args.side != "pi" and set(cases).intersection(OPENROUTER_CASES) and not (args.rust_cli and args.rust_tty):
        parser.error("Both Rust product release test executables are required")
    if args.side != "pi" and set(cases).intersection(DEVICE_CASES) and not (args.rust_ai and args.rust_product):
        parser.error("Both the Rust opi-ai and opi release executables are required")
    try:
        proof = binary_proof(args.programs, args.pi, args.layout)
        output = args.output.resolve()
        output.mkdir(parents=True, exist_ok=False)
        ca, tls = create_certificate(output, sorted(set(host.split(":")[0] for host in AUTHORITIES.values())))
        replay = StandaloneReplay(args, args.pi.resolve(), ca)
        report = {"pi": proof, "layout": args.layout, "scenarios": {}, "rust": {},
                  "platform": platform.system(), "cli": check_cli_boundaries(output, args)}
        if args.side != "pi":
            report["rust"] = {kind: {"path": str(path), "sha256": file_hash(path)} for kind, path in (
                ("rpc", args.rust_cli), ("tty", args.rust_tty), ("ai", args.rust_ai), ("product", args.rust_product),
            ) if path}
        for name in cases:
            case = {}
            capture = run_device if name in DEVICE_CASES else run_openrouter
            for runtime in (args.side,) if args.side else ("pi", "rust"):
                case[runtime] = capture(replay, name, output / name / runtime, runtime, tls)
                print(f"PASS {args.layout}/{name}/{runtime}", flush=True)
            report["scenarios"][name] = case
        write(output / "report.json", report)
        return 0
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as exc:
        print(f"standalone OAuth replay failed: {exc}", file=sys.stderr)
        traceback.print_exc()
        return 2


if __name__ == "__main__":
    sys.exit(main())
