"""Pair first use of a saved synthetic Pi Copilot account with opi."""

from __future__ import annotations

import argparse
from collections import deque
from contextlib import contextmanager
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import platform
import queue
import re
import ssl
import subprocess
import sys
import threading
import time
from urllib.parse import urlsplit

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash
from catalog.replay_copilot_catalog import DIST, SOURCE, TLS_FIXTURES, pem_fixture
from catalog.replay_copilot_product_catalog import BASE, PROVIDER, chat_history, response_events
from catalog.replay_openrouter_catalog import Reply as ChatReply, sse
from auth.replay_radius_profile import PRODUCT_ARCHIVE, PRODUCT_LOCK, Replay, terminal_reply
from catalog.replay_remote_catalog import product_library, write
from lifecycle.replay_telemetry import require, verify_baseline

DRIVER = "provider_factory::pi_copilot_replay::observe_pi_copilot_profile"
ADOPTION = "pi-copilot-account.json"
MODEL, ALT = "gemini-3.8-flash", "gpt-6-luna"
CLASSIFIER = "gpt-6-luna-decisions"
FRESH_CLASSIFIER = "microsoft-decision-1"
PROMPT = "Check the migrated account"
FOLLOWUP = "Check it again"
GRANT = "synthetic-pi-copilot-github-grant"
SAVED_EXPIRY = 4_102_444_500_000
EXCHANGE = "/copilot_internal/v2/token"
SOURCES = tuple(f"packages/ai/src/{path}" for path in SOURCE) + tuple(
    f"packages/coding-agent/src/{path}.ts" for path in (
        "main", "migrations", "core/auth-storage", "core/model-resolver",
        "core/agent-session-runtime", "core/model-runtime", "core/http-dispatcher", "modes/rpc/rpc-mode",
    )
)
MODULES = tuple(path for _, path in DIST) + ("api/openai-completions.js", "api/openai-responses.js")

# No requests leave the fixture, including the public and enterprise exchanges.
NODE_GUARD = r"""
let transportFetch = globalThis.fetch;
const origin = new URL(process.env.OPI_COPILOT_REPLAY_ORIGIN).origin;
const exchanges = new Map([
  ["https://api.github.com/copilot_internal/v2/token", "/individual/copilot_internal/v2/token"],
  ["https://api.enterprise.fixture.invalid/copilot_internal/v2/token", "/enterprise/copilot_internal/v2/token"],
]);
const guard = (input, init) => {
  const url = new URL(input instanceof Request ? input.url : input);
  if (exchanges.has(url.href)) {
    return transportFetch(origin + exchanges.get(url.href), { ...init, redirect: "error" });
  }
  if (url.origin !== origin) throw Error("unexpected non-loopback fetch origin");
  return transportFetch(input, { ...init, redirect: "error" });
};
// Pi installs npm Undici during CLI setup. Keep the guard around that fetch
// as well so the OAuth exchanges always reach the synthetic peer.
Object.defineProperty(globalThis, "fetch", {
  get: () => guard,
  set: (value) => { if (value !== guard) transportFetch = value; },
});
"""


def token(origin, account):
    return f"tid=synthetic-{account};proxy-ep={urlsplit(origin).netloc}/{account};"


def seed(root, origin, *, expiry=SAVED_EXPIRY, models=(MODEL,), saved=None,
         legacy=False, enterprise=False, shadow=False):
    for directory in ("opi", "pi", "sessions", "synthetic-keychain", "workspace"):
        (root / directory).mkdir(parents=True)
    (root / "system.txt").write_text("Synthetic Copilot account migration", encoding="utf-8")
    if saved is not None:
        write(root / "pi/settings.json", {"defaultProvider": PROVIDER, "defaultModel": saved,
                                           "defaultThinkingLevel": "off"})
    credential = {
        "access": token(origin, "saved"), "refresh": GRANT, "expires": expiry,
        "availableModelIds": list(models), "availableClassifierModelIds": [CLASSIFIER],
    }
    if enterprise:
        credential["enterpriseUrl"] = "https://Enterprise.Fixture.Invalid:8443/settings"
    if legacy:
        write(root / "pi/oauth.json", {PROVIDER: credential})
    else:
        write(root / "pi/auth.json", {PROVIDER: {**credential, "type": "oauth"}})
    if shadow:
        write(root / "pi/auth.json", {})
    return credential


def source_bytes(root):
    return {path.name: file_hash(path) for path in (root / "pi").iterdir() if path.is_file()}


def keychain_entry(root, marker=False):
    service = "opi.presence" if marker else "opi"
    key = sha256(PROVIDER.encode()).hexdigest()
    return root / "synthetic-keychain" / f"{service}-{key}"


def account(root, runtime, origin, account_name, models, classifiers, enterprise=None):
    path = root / "pi/auth.json" if runtime == "pi" else keychain_entry(root)
    credential = json.loads(path.read_text(encoding="utf-8"))
    if runtime == "pi":
        credential = credential[PROVIDER]
        kind, available, classified = "type", "availableModelIds", "availableClassifierModelIds"
        expires = credential["expires"] / 1000 + 300
        domain = credential.get("enterpriseUrl")
        if domain:
            domain = urlsplit(domain if "://" in domain else f"https://{domain}").hostname
    else:
        kind, available, classified = "kind", "available_model_ids", "available_classifier_model_ids"
        expires = float(credential["expires_at"])
        domain = credential.get("enterprise_domain")
        require(credential.get("base_url"), None, "base derived from current token")
        require(keychain_entry(root, marker=True).read_text(encoding="utf-8"), "oauth_token",
                "published keychain presence")
    require(credential[kind], "oauth", "OAuth kind")
    require(credential["access"] == token(origin, account_name), True, "issued access identity")
    require(credential["refresh"] == GRANT, True, "same GitHub grant")
    require(sorted(credential[available]), sorted(models), "chat directory persisted")
    require(sorted(credential[classified]), sorted(classifiers), "classifier directory persisted")
    require(domain, enterprise, "enterprise deployment")
    return {"access": account_name, "actualExpiry": expires, "chat": sorted(models),
            "classifiers": sorted(classifiers), "enterprise": domain}


class Peer(ThreadingHTTPServer):
    def __init__(self, tls, expected, handler=None):
        super().__init__(("127.0.0.1", 0), handler or Handler)
        self.socket = tls.wrap_socket(self.socket, server_side=True)
        self.origin = f"https://127.0.0.1:{self.server_port}"
        self.expected = deque(expected)
        self.wire = []
        self.errors = []
        self.entered = threading.Event()
        self.release = threading.Event()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def reply(self, status, content_type, body):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.handle_fixture(None)

    def do_POST(self):
        self.handle_fixture(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))

    def expected_secret(self, label):
        return GRANT if label == "grant" else token(self.server.origin, label)

    def expected_query(self, path):
        return ""

    def handle_fixture(self, body):
        peer = self.server
        try:
            method, path, auth, mode = peer.expected.popleft()
            received = urlsplit(self.path)
            require((self.command, received.path, received.query),
                    (method, path, self.expected_query(path)), "wire request")
            require(self.headers.get("Authorization") == "Bearer " + self.expected_secret(auth),
                    True, "wire bearer")
            row = {"method": method, "path": path, "auth": auth}
            if received.query:
                row["query"] = received.query
            row["status"] = 401 if mode == "revoked" else 200
            if body is not None:
                row.update(body=body, initiator=self.headers.get("x-initiator"),
                           intent=self.headers.get("OpenAI-Intent"))
            peer.wire.append(row)
            if mode == "hold":
                peer.entered.set()
                require(peer.release.wait(12), True, "held exchange released")
            if mode == "revoked":
                self.reply(401, "application/json", b'{"error":"revoked synthetic grant"}')
            elif path.endswith(EXCHANGE):
                self.reply(200, "application/json", json.dumps({
                    "token": token(peer.origin, "rotated"), "expires_at": SAVED_EXPIRY // 1000 + 300,
                }).encode())
            elif path.endswith("/models"):
                data = [{"id": model, "capabilities": {"type": "chat"}, "model_picker_enabled": True,
                         "policy": {"state": "enabled"}} for model in (MODEL, ALT)]
                data.append({"id": FRESH_CLASSIFIER, "capabilities": {"type": "decisions"},
                             "supported_endpoints": ["/v1/systemone"]})
                self.reply(200, "application/json", json.dumps({"data": data}).encode())
            else:
                model = body["model"]
                data = response_events(model) if path.endswith("/responses") else sse(
                    ChatReply(path, 200, model=model))
                self.reply(200, "text/event-stream", data)
        except (IndexError, KeyError, ValueError, OSError) as error:
            peer.errors.append(str(error))
            self.reply(500, "text/plain", b"unexpected synthetic request")


@contextmanager
def loopback(tls, expected, handler=None):
    with Peer(tls, expected, handler) as peer:
        thread = threading.Thread(target=peer.serve_forever, daemon=True)
        thread.start()
        try:
            yield peer
            require(peer.errors, [], "unexpected peer requests")
            require(list(peer.expected), [], "unobserved peer requests")
        finally:
            peer.release.set()
            peer.shutdown()
            thread.join()


class CopilotReplay(Replay):
    def __init__(self, args, launcher, guard, ca):
        super().__init__(args, launcher, guard)
        self.ca = ca
        self.origin = None
        self.wire_driver = False
        self.model = None

    def driver(self, runtime, root, action, offline):
        command, env = super().driver(runtime, root, action, True)
        env["OPI_COPILOT_REPLAY_ORIGIN"] = self.origin
        env.update(HOME=str(root), USERPROFILE=str(root), APPDATA=str(root / "app-data"),
                   LOCALAPPDATA=str(root / "local-app-data"), XDG_CONFIG_HOME=str(root / "xdg"))
        if runtime == "pi":
            env["NODE_EXTRA_CA_CERTS"] = str(self.ca)
            env.update(HTTP_PROXY="http://127.0.0.1:1", HTTPS_PROXY="http://127.0.0.1:1",
                       ALL_PROXY="http://127.0.0.1:1", NO_PROXY="127.0.0.1")
            if action == "list":
                command[-1] = PROVIDER
        else:
            env["OPI_REPLAY_LOGOUT_PROVIDER"] = PROVIDER
            if self.model:
                env["OPI_RADIUS_REPLAY_MODEL"] = self.model
            if self.wire_driver and action == "rpc":
                command = [str(self.args.rust_executable), "--ignored", "--exact", DRIVER, "--nocapture"]
                env["OPI_COPILOT_REPLAY_CA"] = str(self.ca)
        return command, env

    def rust_exit_prefix(self, phase):
        if self.wire_driver:
            return "OPI_COPILOT_REPLAY_EXIT="
        return super().rust_exit_prefix(phase)

    def listing(self, runtime, root, phase, expected=None):
        command, env = self.driver(runtime, root, "list", True)
        result = subprocess.run(command, cwd=root / "workspace", env=env, capture_output=True,
                                encoding="utf-8", timeout=25)
        (root / f"{phase}.out").write_text(result.stdout, encoding="utf-8")
        (root / f"{phase}.err").write_text(result.stderr, encoding="utf-8")
        require(result.returncode, 0, "list process result")
        if runtime == "pi":
            models = re.findall(r"^github-copilot\s+(\S+)", result.stdout, re.MULTILINE)
        else:
            code = int(re.search(r"OPI_RADIUS_REPLAY_EXIT=(\d+)", result.stdout)[1])
            rows = [json.loads(row) for row in result.stdout.splitlines() if row.startswith("{")]
            require(code, 0 if rows else 1, "Rust list command status")
            models = [row["model"] for row in rows if row["provider"] == PROVIDER]
        if expected is not None:
            require(sorted(models), sorted(expected), "offline visible models")
        return sorted(models)

    def logout(self, root, phase):
        command, env = self.driver("rust", root, "logout", True)
        result = subprocess.run(command, cwd=root / "workspace", env=env, capture_output=True,
                                encoding="utf-8", timeout=25)
        (root / f"{phase}.out").write_text(result.stdout, encoding="utf-8")
        (root / f"{phase}.err").write_text(result.stderr, encoding="utf-8")
        require(result.returncode, 0, "logout replay process")
        require("OPI_RADIUS_REPLAY_EXIT=0" in result.stdout, True, "logout command result")


def exchange(deployment="individual", mode=None):
    return ("GET", f"/{deployment}{EXCHANGE}", "grant", mode)


def models():
    return ("GET", "/rotated/models", "rotated", None)


def chat(account_name, model=MODEL):
    suffix = "responses" if model == BASE else "chat/completions"
    return ("POST", f"/{account_name}/{suffix}", account_name, None)


def turn(rpc, runtime, id_, text, roles, usage=(2, 1, 3)):
    rpc.send("prompt", id_, message=text)
    start = len(rpc.rows)
    end_type = "agent_end" if runtime == "pi" else "AgentEnd"
    settled_type = "agent_settled" if runtime == "pi" else "run_summary"
    end = rpc.wait(lambda row: row.get("type") == end_type, "Agent terminal")
    rpc.wait(lambda row: row.get("type") == settled_type, "settled turn")
    settled = [row["type"] for row in rpc.rows[start:] if row["type"] in (end_type, settled_type)]
    require(settled, [end_type, settled_type], "summary follows agent terminal")
    result = terminal_reply(end, runtime)
    require(result["roles"], roles, "runtime's RPC history")
    require((result["text"], result["stop"]), ("ready", "stop"), "successful migrated turn")
    require(result["usage"], list(usage), "reply usage")
    events = rpc.rows[start:]
    public_updates = [row.get("assistantMessageEvent", row.get("assistant_event", {}))["type"]
                      for row in events if row["type"] in ("message_update", "MessageUpdate")]
    require(public_updates, ["text_start", "text_delta", "text_end"] if runtime == "pi" else ["text_delta"],
            "RPC text callbacks")
    return {"events": [row["type"] for row in events], "textEvents": public_updates,
            "terminal": result}


def observe(replay, runtime, root, tls, case, near_expiry):
    fresh = case == "modern-ready"
    near = case == "legacy-near-expiry"
    cancel = case == "cancel-after-exchange-start"
    revoked = case == "revoked"
    main_model = BASE if fresh else MODEL
    if fresh:
        old_models, expected = [MODEL, BASE], [chat("saved", BASE), chat("saved", BASE)]
    elif near:
        old_models, expected = [MODEL], [exchange("enterprise"), models(), chat("rotated")]
    elif cancel:
        old_models, expected = [MODEL], [exchange(mode="hold"), models(), chat("rotated")]
    elif revoked:
        old_models, expected = [MODEL], [exchange(mode="revoked")]
    else:
        raise ValueError(f"unknown case: {case}")
    with loopback(tls, expected) as peer:
        replay.origin = peer.origin
        replay.wire_driver = False
        saved_expiry = SAVED_EXPIRY if fresh else near_expiry if near else 1
        # The ready account has no settings. The legacy account's preferred
        # model is authenticated using the enterprise deployment.
        seed(root, peer.origin, expiry=saved_expiry, models=old_models, legacy=near,
             enterprise=near, saved=None if fresh else MODEL)
        before = source_bytes(root)
        with replay.rpc(runtime, root, "first-start", True) as rpc:
            startup = rpc.state(runtime)
            require(startup, f"{PROVIDER}:{main_model}", "first startup model")
        listed = replay.listing(runtime, root, "offline", old_models)
        require(peer.wire, [], "first startup and model list are offline")
        enterprise = "enterprise.fixture.invalid" if near else None
        initial = account(root, runtime, peer.origin, "saved", old_models, [CLASSIFIER], enterprise)
        require(abs(initial["actualExpiry"] - (saved_expiry / 1000 + 300)) <= 1, True, "import expiry")
        if near and runtime == "pi":
            require((root / "pi/oauth.json.migrated").is_file(), True, "published Pi legacy migration")
        replay.wire_driver = True
        turns = []
        if cancel:
            try:
                with replay.rpc(runtime, root, "cancel", True) as rpc:
                    require(rpc.state(runtime), startup, "cancel session selection")
                    rpc.send("prompt", "cancel-turn", message=PROMPT)
                    require(peer.entered.wait(10), True, "accepted Copilot exchange")
                    rpc.send("abort", "abort-turn")
                    rpc.response("abort-turn")
                    require(account(root, runtime, peer.origin, "saved", old_models, [CLASSIFIER]),
                            initial, "credential is unchanged at the cancellation acknowledgement")
                    rpc.close_input()
                    try:
                        rpc.proc.wait(timeout=0.3)
                    except subprocess.TimeoutExpired:
                        pass
                    else:
                        raise ValueError("RPC closed with refresh still in flight")
                    peer.release.set()
            finally:
                peer.release.set()
            require([row["method"] for row in peer.wire], ["GET", "GET"],
                    "a cancelled request never starts model dispatch")
            replay.listing(runtime, root, "after-cancel", [MODEL, ALT])
            with replay.rpc(runtime, root, "reopen", True) as rpc:
                require(rpc.state(runtime), startup, "reopened model")
                turns.append(turn(rpc, runtime, "reopen-turn", PROMPT, ["user", "assistant"]))
        elif revoked:
            with replay.rpc(runtime, root, "revoked", True) as rpc:
                rpc.send("prompt", "revoked-turn", message=PROMPT)
                settled_type = "agent_settled" if runtime == "pi" else "run_summary"
                rpc.wait(lambda row: row.get("type") == settled_type, "settled rejected turn")
                if runtime == "pi":
                    end = next(row for row in rpc.rows if row["type"] == "agent_end")
                    rejected = end["messages"][-1]
                    require(rejected["stopReason"], "error", "Pi revoked credential outcome")
                    require("OAuth refresh failed for github-copilot: 401" in rejected["errorMessage"],
                            True, "Pi reports rejected refresh")
                    turns.append({"error": "oauth refresh 401"})
                else:
                    rejected = next(row for row in rpc.rows if row["type"] == "CredentialRevoked")
                    require(rejected["provider_id"], PROVIDER, "Rust revoked credential outcome")
                    require(rejected["remediation"], "/login github-copilot", "Rust re-login remediation")
                    turns.append({"error": "CredentialRevoked", "remediation": rejected["remediation"]})
        else:
            with replay.rpc(runtime, root, "first-online", True) as rpc:
                require(rpc.state(runtime), startup, "online model selection")
                turns.append(turn(rpc, runtime, "first-turn", PROMPT, ["user", "assistant"]))
                if fresh:
                    roles = ["user", "assistant"] * (2 if runtime == "rust" else 1)
                    turns.append(turn(rpc, runtime, "second-turn", FOLLOWUP, roles))
        final = account(root, runtime, peer.origin, "rotated" if near or cancel else "saved",
                        [MODEL, ALT] if near or cancel else old_models,
                        [FRESH_CLASSIFIER] if near or cancel else [CLASSIFIER], enterprise)
        if runtime == "rust":
            require(source_bytes(root), before, "Pi source bytes retained")
        if near or cancel:
            require(final["actualExpiry"], SAVED_EXPIRY / 1000 + 300, "refresh expiry persisted")
        messages = [row for row in peer.wire if row["method"] == "POST"]
        history = [chat_history(row["body"]) for row in messages]
        want_history = [] if revoked else [[("user", PROMPT)]]
        if fresh:
            want_history.append([("user", PROMPT), ("assistant", "ready"), ("user", FOLLOWUP)])
        require(history, want_history, "actual model history")
        for row in messages:
            require(row["body"]["model"], main_model, "actual model ID")
            require(row["intent"], "conversation-edits", "Copilot caller intent")
            require(row["initiator"], "user", "Copilot caller role")
        return {"startup": startup, "offline": listed, "initial": initial, "final": final,
                "wire": peer.wire, "turns": turns, "closeWaited": cancel}


def controls(replay, directory, tls):
    observations = {}
    replay.wire_driver = False
    with loopback(tls, []) as peer:
        replay.origin = peer.origin
        for runtime in ("pi", "rust"):
            shadow = directory / f"shadow-{runtime}"
            seed(shadow, peer.origin, legacy=True, shadow=True)
            observations[runtime] = replay.listing(runtime, shadow, "shadowed", [])
            for name, saved, selected in (("only-visible", None, MODEL), ("saved-hidden", ALT, ALT)):
                case = directory / f"{name}-{runtime}"
                seed(case, peer.origin, saved=saved)
                replay.listing(runtime, case, "offline", [MODEL])
                with replay.rpc(runtime, case, "startup", True) as rpc:
                    observations[f"{name}-{runtime}"] = rpc.state(runtime)
                    require(observations[f"{name}-{runtime}"], f"{PROVIDER}:{selected}",
                            "inherited selection on the proper catalog")
        existing = directory / "existing-opi"
        seed(existing, peer.origin, saved=MODEL)
        write(keychain_entry(existing), {"version": 1, "kind": "oauth", "access": token(peer.origin, "native"),
              "refresh": "synthetic-existing-grant", "expires_at": SAVED_EXPIRY // 1000,
              "available_model_ids": [ALT]})
        keychain_entry(existing, marker=True).write_text("oauth_token", encoding="utf-8")
        prior = file_hash(keychain_entry(existing))
        observations["existing"] = replay.listing("rust", existing, "existing", [ALT])
        require(file_hash(keychain_entry(existing)), prior, "existing opi account wins")
        require((existing / "opi" / ADOPTION).exists(), False, "existing account needs no adoption")

        dropped = directory / "logout-after-import"
        seed(dropped, peer.origin, saved=MODEL)
        before = source_bytes(dropped)
        replay.listing("rust", dropped, "before-logout", [MODEL])
        replay.logout(dropped, "logout")
        require(keychain_entry(dropped).exists(), False, "logout removed protected entry")
        observations["logoutAfterImport"] = replay.listing("rust", dropped, "reopen", [])
        require(source_bytes(dropped), before, "logout leaves Pi intact")

        dismissed = directory / "logout-before-import"
        seed(dismissed, peer.origin, legacy=True, shadow=True)
        replay.logout(dismissed, "logout")
        (dismissed / "pi/auth.json").unlink()
        observations["logoutBeforeImport"] = replay.listing("rust", dismissed, "reopen", [])

        moved = directory / "removed-pi"
        seed(moved, peer.origin, saved=MODEL)
        replay.listing("rust", moved, "import", [MODEL])
        (moved / "pi").rename(moved / "retired-pi")
        with replay.rpc("rust", moved, "reopen", True) as rpc:
            observations["removedPi"] = rpc.state("rust")
            require(observations["removedPi"], f"{PROVIDER}:{MODEL}", "source-independent reopen")
        replay.model = f"{PROVIDER}:{ALT}"
        try:
            with replay.rpc("rust", moved, "override", True) as rpc:
                observations["cliOverride"] = rpc.state("rust")
                require(observations["cliOverride"], replay.model, "explicit CLI model wins")
        finally:
            replay.model = None
        opi_model = "anthropic:claude-sonnet-4-5-20250514"
        (moved / "opi/config.toml").write_text(f'[defaults]\nmodel = "{opi_model}"\n',
                                              encoding="utf-8")
        with replay.rpc("rust", moved, "explicit-default", True) as rpc:
            observations["opiConfigWins"] = rpc.state("rust")
            require(observations["opiConfigWins"], opi_model, "explicit opi default wins")
    return observations


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for attr in ("snapshot", "pi-archive", "pi-install", "rust-cli-driver", "output"):
        parser.add_argument("--" + attr, type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path)
    parser.add_argument("--before-only", action="store_true")
    args = parser.parse_args()
    if not args.before_only and args.rust_executable is None:
        parser.error("--rust-executable is required for the paired run")
    try:
        args.rust_driver = args.rust_cli_driver.resolve(strict=True)
        if args.rust_executable is not None:
            args.rust_executable = args.rust_executable.resolve(strict=True)
        snapshot = args.snapshot.resolve(strict=True)
        baseline = verify_baseline(snapshot, SOURCES, tuple(("ai", path) for path in MODULES))
        product, count = product_library(args.pi_archive.resolve(), args.pi_install.resolve(), snapshot)
        for path in MODULES:
            require(file_hash(args.pi_install / "node_modules/@earendil-works/pi-ai/dist" / path),
                    file_hash(snapshot.parent / "node_modules/@earendil-works/pi-ai/dist" / path),
                    f"published AI module {path}")
        output = args.output.resolve()
        output.mkdir()
        ca, cert, key = (output / f"{name}.pem" for name in ("ca", "cert", "key"))
        material = TLS_FIXTURES.read_text(encoding="utf-8")
        for path, const in ((ca, "CERT_CA"), (cert, "CERT_SERVER_RSA"), (key, "KEY_SERVER_RSA")):
            path.write_text(pem_fixture(material, const), encoding="ascii", newline="\n")
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(cert, key)
        guard = output / "network-guard.mjs"
        guard.write_text(NODE_GUARD, encoding="utf-8")
        replay = CopilotReplay(args, product / "dist/bundle/cli.js", guard, ca)
        binaries = [path for path in (args.rust_driver, args.rust_executable) if path]
        hashes = {str(path): file_hash(path) for path in binaries}
        cases = {}
        if args.before_only:
            with loopback(tls, []) as peer:
                replay.origin = peer.origin
                for runtime in ("pi", "rust"):
                    root = output / runtime
                    seed(root, peer.origin)
                    expected = [MODEL] if runtime == "pi" else []
                    cases[runtime] = {"offline": replay.listing(runtime, root, "before", expected)}
        else:
            for case in ("modern-ready", "legacy-near-expiry", "cancel-after-exchange-start", "revoked"):
                near_expiry = int(time.time() * 1000 + 120_000)
                pair = {runtime: observe(replay, runtime, output / case / runtime, tls, case, near_expiry)
                        for runtime in ("pi", "rust")}
                for key in ("startup", "offline", "closeWaited"):
                    require(pair["pi"][key], pair["rust"][key], f"{case}: {key}")
                for key in ("initial", "final"):
                    rust = pair["rust"][key]
                    pi = pair["pi"][key]
                    require({**pi, "actualExpiry": None}, {**rust, "actualExpiry": None}, f"{case}: {key}")
                    require(abs(pi["actualExpiry"] - rust["actualExpiry"]) < 2, True, f"{case}: {key} expiry")
                cases[case] = pair
                print(f"{case} passed", flush=True)
            cases["controls"] = controls(replay, output / "controls", tls)
        require({str(path): file_hash(path) for path in binaries}, hashes, "replayed executable bytes")
        write(output / "report.json", {"schema": 1, "host": platform.platform(), "baseline": baseline,
              "verifiedProductFiles": count, "product": {"npmSha512": PRODUCT_ARCHIVE, "lockSha256": PRODUCT_LOCK},
              "rustSha256": hashes, "cases": cases})
    except (AssertionError, KeyError, ValueError, OSError, queue.Empty, subprocess.SubprocessError) as error:
        print(str(error), file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
