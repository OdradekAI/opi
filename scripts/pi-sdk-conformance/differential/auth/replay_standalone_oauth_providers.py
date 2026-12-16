"""Replay Pi 1.6.1 standalone OAuth against a closed, synthetic HTTPS peer."""

from __future__ import annotations

import argparse
from contextlib import contextmanager
from http.client import HTTPSConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import shutil
import ssl
import subprocess
import sys
import threading
import time
from urllib.parse import parse_qsl, urlsplit

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash
from providers.replay_builtin_routes import create_certificate
from catalog.replay_openrouter_product import Terminal, callback_request, listener_closed, require, until
from sdk.replay_schema_corpus import build_probe
from auth.replay_standalone_oauth import binary_proof, isolated_environment
from auth.standalone_oauth_provider_fixture import (
    AUTHORIZATION, AUTHORIZATION_CODE, DEVICE, EXCHANGE, ISSUED_CLIENT_ID, USER_CODE,
    AUTHORITIES, Fixture,
)


CASES = {
    "anthropic-browser": ("anthropic", "browser"),
    "anthropic-copy": ("anthropic", "alternate"),
    "openai-browser": ("openai", "browser"),
    "codex-browser": ("openai-codex", "browser"),
    "codex-device": ("openai-codex", "alternate"),
    "radius-browser": ("radius", "browser"),
    "radius-device": ("radius", "alternate"),
    "copilot-device": ("github-copilot", "device"),
    "meta-device": ("meta", "device"),
    "xai-device": ("xai", "device"),
}
STAGES = ("cancel-before-save", "reopen-login", "cancel-with-saved", "denied-with-saved")
ANCHOR = {"fixture-other": {"type": "api_key", "key": "section131-unrelated"}}
WEB = re.compile(r"https?://[^\s<>'\"]+")


class Peer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, fixture, tls, stage):
        self.fixture = fixture
        self.tls = tls
        self.stage = stage
        self.requests = []
        self.connects = []
        self.closed = []
        self.errors = []
        self.held = threading.Event()
        self.released = threading.Event()
        self.started = time.monotonic()
        super().__init__(("127.0.0.1", 0), Handler)

    @property
    def origin(self):
        return f"http://127.0.0.1:{self.server_port}"


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def do_CONNECT(self):
        peer = self.server
        host, _, port = self.path.rpartition(":")
        if host not in AUTHORITIES or port != "443":
            peer.errors.append(f"unexpected CONNECT {self.path}")
            self.send_error(403)
            return
        peer.connects.append(self.path)
        self.send_response_only(200)
        self.end_headers()
        self.close_connection = True
        try:
            with peer.tls.wrap_socket(self.connection, server_side=True) as secured:
                Handler(secured, host, peer)
        except (BrokenPipeError, ConnectionResetError):
            pass
        except ssl.SSLError as error:
            peer.errors.append(f"TLS {host}: {error}")
        finally:
            peer.closed.append(self.path)

    def do_GET(self):
        self.respond(None)

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", "0"))).decode()
        content_type = self.headers.get("Content-Type", "")
        body = json.loads(raw) if content_type.startswith("application/json") else dict(parse_qsl(raw))
        self.respond(body)

    def respond(self, body):
        peer = self.server
        host = self.client_address
        path = urlsplit(self.path).path
        if not isinstance(host, str) or self.headers.get("Host") != host:
            peer.errors.append(f"unexpected HTTP origin {host!r} {self.path}")
            self.send_error(403)
            return
        headers = {name.lower(): value for name, value in self.headers.items()}
        record = {"host": host, "method": self.command, "path": self.path,
                  "headers": headers, "body": body, "ms": round((time.monotonic() - peer.started) * 1000)}
        peer.requests.append(record)
        fixture = peer.fixture
        device = DEVICE.get(fixture.provider)
        poll = fixture.is_device and device is not None and (host, path) == (device[0], device[2])
        exchange = (host, path) == EXCHANGE.get(fixture.provider)
        try:
            status, payload = fixture.respond(host, self.command, self.path, headers, body)
        except (AssertionError, ValueError) as error:
            peer.errors.append(str(error))
            self.send_error(400)
            return
        if self.command == "POST" and (poll or exchange):
            if peer.stage.startswith("cancel-"):
                record["status"] = "held"
                peer.held.set()
                self.connection.settimeout(9)
                try:
                    if self.connection.recv(1):
                        peer.errors.append("unexpected bytes after held OAuth request")
                    else:
                        peer.released.set()
                except (ConnectionResetError, ssl.SSLEOFError):
                    peer.released.set()
                except TimeoutError:
                    peer.errors.append("held OAuth request did not close")
                self.close_connection = True
                return
            if peer.stage == "denied-with-saved":
                status, payload = 400, {"error": "access_denied", "error_description": "fixture-denied"}
        record["status"] = status
        html = isinstance(payload, str)
        response = (payload if html else json.dumps(payload)).encode()
        self.send_response(status)
        self.send_header("Content-Type", "text/html" if html else "application/json")
        self.send_header("Content-Length", str(len(response)))
        self.send_header("Connection", "close")
        self.end_headers()
        try:
            self.wfile.write(response)
        except (BrokenPipeError, ConnectionResetError):
            pass


@contextmanager
def controlled_peer(fixture, tls, stage):
    with Peer(fixture, tls, stage) as peer:
        thread = threading.Thread(target=peer.serve_forever, kwargs={"poll_interval": 0.025}, daemon=True)
        thread.start()
        try:
            yield peer
        finally:
            peer.shutdown()
            thread.join()


def browser_get(peer, target, ca):
    url = urlsplit(target)
    require(url.scheme, "https", "browser HTTPS handoff")
    require(url.hostname in AUTHORITIES, True, "fixture never follows external browser targets")
    require(url.port, None, "browser default HTTPS port")
    client = HTTPSConnection("127.0.0.1", peer.server_port, timeout=8,
                             context=ssl.create_default_context(cafile=str(ca)))
    client.set_tunnel(url.hostname, 443)
    path = url.path + ("?" + url.query if url.query else "")
    try:
        client.request("GET", path, headers={"Host": url.hostname, "User-Agent": "section131-fixture-browser"})
        response = client.getresponse()
        response.read()
        return response.status
    finally:
        client.close()


def published_authorize(term, fixture):
    def find():
        for target in WEB.findall(term.output()):
            url = urlsplit(target)
            if (url.hostname, url.path) == AUTHORIZATION[fixture.provider] and "redirect_uri=" in target:
                return target
        return None

    return until(find, "authorization URL printed", timeout=10)


def capture_launcher(path, expected):
    until(path.is_file, "platform browser launcher invoked", timeout=7)
    lines = path.read_text(encoding="utf-8").splitlines()
    require(Path(lines[0]).parent, Path(lines[0]), "launcher starts from drive/filesystem root")
    if os.name == "nt":
        require(lines[1:], ["url.dll,FileProtocolHandler", expected], "Windows launcher arguments")
    else:
        require(lines[1:], [expected], "WSL xdg-open arguments")
    return lines


def reopen(args, runtime, root, env, provider, credential):
    # Pi's public reader also consumes Rust's Pi-shaped file from an isolated profile.
    if runtime == "rust":
        (root / "pi" / "auth.json").write_bytes((root / "workspace" / "auth.json").read_bytes())
    command = [str(args.pi), "auth", "print-bearer-token", "--provider", provider]
    process = subprocess.run(command, cwd=root / "workspace", env=env | {"PI_OFFLINE": "1"},
                             capture_output=True, text=True, timeout=12)
    require(process.returncode, 0 if credential else 1, f"{runtime} saved credential visibility: {process.stderr}")
    require(process.stdout.strip(), credential["access"] if credential else "", f"{runtime} reopened bearer credential")
    if args.rust_reopen:
        profile = root / ("pi" if runtime == "pi" else "workspace") / "auth.json"
        observed = subprocess.run([str(args.rust_reopen), provider, str(profile)],
                                  cwd=root / "workspace", env=env, capture_output=True, text=True, timeout=12)
        require(observed.returncode, 0, f"Rust SDK reopened profile: {observed.stderr}")
        require(json.loads(observed.stdout), {"storedBearer": credential is not None}, "Rust SDK resolves stored bearer")
    return credential is not None


def trace_attempt(args, root, runtime, provider, method, stage, ca, tls):
    fixture = Fixture(provider, method)
    auth = root / ("pi" if runtime == "pi" else "workspace") / "auth.json"
    prior = auth.read_bytes() if auth.is_file() else None
    launch_file = root / (stage + ".launcher")
    launch_path = root / "temp" / ("rundll32.exe" if os.name == "nt" else "xdg-open")
    browser = method != "alternate"
    with controlled_peer(fixture, tls, stage) as peer:
        env = isolated_environment(root, peer.origin) | {
            "NODE_EXTRA_CA_CERTS": str(ca), "OPI_OAUTH_LAUNCH_RECORD": str(launch_file),
        }
        command = ([str(args.pi), "auth", "login", provider] + ([] if browser else ["--no-browser"])
                   if runtime == "pi" else [str(args.rust), "login", provider, "--browser" if browser else "--no-browser"])
        if not launch_path.exists():
            shutil.copy2(args.launcher, launch_path)
        term = Terminal(command, root / "workspace", env)
        callback_uri = None
        launch = None
        browser_http = None
        callback_thread = None
        callback_result = []
        try:
            if provider == "github-copilot":
                until(lambda: "Enterprise" in term.output(), "GitHub installation prompt")
                term.send("\r")
            if fixture.is_device:
                until(lambda: USER_CODE in term.output(), "public device code shown")
                target = fixture.verification_uri
                require(target in term.output(), True, f"device verification URL {target}")
                if browser:
                    launch = capture_launcher(launch_file, target)
                    browser_http = browser_get(peer, target, ca)
            else:
                target = published_authorize(term, fixture)
                query = dict(parse_qsl(urlsplit(target).query))
                if browser:
                    launch = capture_launcher(launch_file, target)
                    browser_http = browser_get(peer, target, ca)
                else:
                    # The user follows the printed URL in the headless copy-code flow.
                    browser_http = browser_get(peer, target, ca)
                if method == "alternate":
                    until(lambda: "Paste the code" in term.output(), "copy-code prompt")
                    term.send(f"{AUTHORIZATION_CODE}#{query['state']}\r")
                else:
                    callback_uri = query["redirect_uri"]
                    redirect = urlsplit(callback_uri)
                    require((redirect.scheme, redirect.hostname in {"127.0.0.1", "localhost"}),
                            ("http", True), "loopback callback only")
                    callback_query = {"code": AUTHORIZATION_CODE, "state": query["state"]}
                    if provider == "openai":
                        callback_query["client_id"] = ISSUED_CLIENT_ID

                    def callback_request_thread():
                        try:
                            status, html = callback_request(callback_uri, **callback_query)
                            callback_result.append({"status": status, "html": "<html" in html.lower()})
                        except OSError as error:
                            callback_result.append({"closed": type(error).__name__})

                    callback_thread = threading.Thread(target=callback_request_thread, daemon=True)
                    callback_thread.start()
            if stage.startswith("cancel-"):
                until(peer.held.is_set, "in-flight exchange or poll to cancel")
                require(auth.read_bytes(), prior, "held request has not committed auth")
                if callback_uri and provider == "radius":
                    require(callback_result, [], "Radius browser still waits for token exchange")
                elif callback_uri:
                    until(lambda: callback_result == [{"status": 200, "html": True}],
                          "browser already acknowledged while token exchange remains held")
                term.send("\x03")
                until(peer.released.is_set, "cancel closes the pending TLS request")
            until(lambda: term.poll() is not None, "login process exit", timeout=20)
        finally:
            term.finish()
            (root / (stage + ".terminal")).write_text("".join(term.chunks), encoding="utf-8")
            if callback_thread is not None:
                callback_thread.join(9)
                require(callback_thread.is_alive(), False, "callback released")
            if callback_uri:
                until(lambda: listener_closed(callback_uri), "callback listener released")
            (root / (stage + ".wire.json")).write_text(json.dumps(peer.requests, indent=2) + "\n", encoding="utf-8")
        until(lambda: len(peer.closed) == len(peer.connects), "all CONNECT sockets released")
        require(peer.errors, [], "synthetic peer invariant")
        require(launch_file.is_file(), browser, "only requested mode launches a system handler")
        if browser_http is not None:
            require(browser_http, 200, "browser can navigate captured target through fixture")
        require(term.poll(), 0 if stage == "reopen-login" else 1, "terminal exit")
        if stage.startswith("cancel-"):
            require("Login cancelled." in term.output(), True, "cancelled diagnostic")
        if stage == "reopen-login":
            require("Credentials saved" in term.output(), True, "success announced after save")
            entry = json.loads(auth.read_bytes())[provider]
            require((entry["type"], entry["access"], entry["refresh"]),
                    ("oauth", fixture.access, fixture.refresh), "synthetic token persisted")
            require(entry["expires"] > int(time.time() * 1000), True, "future expiry persisted")
            if callback_uri:
                require(callback_result, [{"status": 200, "html": True}], "callback completed")
        else:
            require("Credentials saved" in term.output(), False, "failure never reports saved credential")
            require(auth.read_bytes(), prior, "abort/denial preserves prior credential bytes")
            entry = None
        end = len(peer.requests)
        reopen_has_credential = reopen(args, runtime, root, env, provider, json.loads(auth.read_bytes()).get(provider))
        require(len(peer.requests), end, "reopen with current credentials makes no auth request")
        return {"exit": term.poll(), "launch": launch, "browserHttp": browser_http,
                "callback": callback_result, "listenerReleased": callback_uri is not None,
                "connects": len(peer.connects), "closed": len(peer.closed), "requests": peer.requests,
                "cancelReleased": peer.released.is_set(), "credential": entry,
                "reopenedCredential": reopen_has_credential}


def run(args):
    args.output.mkdir(exist_ok=False, parents=True)
    proof = binary_proof(args.programs, args.pi, args.layout)
    ca, tls = create_certificate(args.output, sorted(AUTHORITIES))
    results = {"layout": args.layout, "pi": proof,
               "rust": file_hash(args.rust) if args.rust else None,
               "rustReopen": file_hash(args.rust_reopen) if args.rust_reopen else None,
               "launcher": file_hash(args.launcher), "cases": {}}
    try:
        for name in args.case or CASES:
            provider, method = CASES[name]
            results["cases"][name] = {}
            for runtime in ("pi", "rust") if args.rust else ("pi",):
                root = args.output / name / runtime
                for directory in ("workspace", "pi", "home", "temp", "sessions"):
                    (root / directory).mkdir(parents=True)
                auth = root / ("pi" if runtime == "pi" else "workspace") / "auth.json"
                auth.write_text(json.dumps(ANCHOR), encoding="utf-8")
                results["cases"][name][runtime] = {}
                for stage in args.stage or STAGES:
                    print(f"{name} {runtime} {stage}", flush=True)
                    observed = trace_attempt(args, root, runtime, provider, method, stage, ca, tls)
                    results["cases"][name][runtime][stage] = observed
                    require(json.loads(auth.read_bytes())["fixture-other"], ANCHOR["fixture-other"],
                            "unrelated stored credential preserved")
    finally:
        (args.output / "run.json").write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")


def main():
    if sys.argv[1:2] == ["bind-native"]:
        parser = argparse.ArgumentParser(description="Bind the external OAuth reader to a Cargo release build")
        parser.add_argument("--cargo-log", type=Path, required=True)
        parser.add_argument("--output", type=Path, required=True)
        args = parser.parse_args(sys.argv[2:])
        args.output.mkdir(exist_ok=False, parents=True)
        source = Path(__file__).resolve().parents[1] / "tools" / "auth/reopen_oauth_provider.rs"
        receipt = build_probe(args.cargo_log, args.output, source=source, release=True,
                              externs=frozenset({"opi_ai", "serde_json", "secrecy", "time", "tokio"}),
                              stem="reopen-oauth-provider", cargo_native_links=True)
        (args.output / "rust.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
        return
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("pi", "rust", "programs", "launcher", "output"):
        parser.add_argument("--" + name, type=lambda path: Path(path).resolve(), required=name != "rust")
    parser.add_argument("--rust-reopen", type=lambda path: Path(path).resolve())
    parser.add_argument("--layout", choices=("bare", "release"), default="release")
    parser.add_argument("--case", choices=tuple(CASES), action="append")
    parser.add_argument("--stage", choices=STAGES, action="append")
    run(parser.parse_args())


if __name__ == "__main__":
    main()
