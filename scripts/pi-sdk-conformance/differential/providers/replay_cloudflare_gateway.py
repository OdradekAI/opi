"""Replay public Cloudflare routes in workerd and the native release SDK."""

from __future__ import annotations

import argparse
from contextlib import contextmanager
from itertools import count
import json
import os
from pathlib import Path
from queue import Queue
import shutil
from ssl import SSLEOFError, SSLError
import subprocess
import tarfile
from threading import Event, Thread
from http.server import ThreadingHTTPServer
from urllib.request import ProxyHandler as UrlProxy, build_opener
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, runtime_environment
from providers.replay_builtin_routes import ProxyHandler, QuietHandler, chat_reply, create_certificate
from hosts.replay_host_first_use import write
from sdk.replay_schema_corpus import build_probe
from lifecycle.replay_telemetry import PI_SOURCE_LOCK_SHA, require, verify_baseline


PROFILES = ("workerd-browser", "workerd-node")
GATEWAY = "cloudflare-ai-gateway"
WORKERS = "cloudflare-workers-ai"
BINDING_PATH = "/ai-gateway/gateways/fixture-binding"
GATEWAY_HOST = "gateway.ai.cloudflare.com"
REST_HOST = "api.cloudflare.com"
BINDING_HOST = "workers-binding.ai"
TAG = "x-fixture-case"
ACCOUNT = "CLOUDFLARE_ACCOUNT_ID"
GATEWAY_ID = "CLOUDFLARE_GATEWAY_ID"
KEY = "CLOUDFLARE_API_KEY"
AMBIENT = {KEY: "fixture-key", ACCOUNT: "fixture-account", GATEWAY_ID: "fixture-gateway"}
SENTINEL = "cloudflare-gateway-binding"
TOOLS = REPO_ROOT / DIFFERENTIAL_PATH / "tools/providers"
SOURCE = TOOLS / "cloudflare_gateway_worker.mjs"
BASELINE_UNITS = (
    "api/cloudflare", "api/cloudflare-ai-binding", "api/anthropic-messages", "api/openai-completions",
    "api/openai-responses", "providers/cloudflare-ai-gateway", "providers/cloudflare-ai-gateway.models",
    "providers/cloudflare-workers-ai", "providers/cloudflare-workers-ai.models", "providers/cloudflare-auth",
    "providers/cloudflare-stream", "models",
)
RAW_IDS = ("binding-raw-put", "binding-raw-get")
KEEPALIVE = b": fixture keepalive\n\n"
PULSES = 30
local_http = build_opener(UrlProxy({}))


def plan():
    models = (
        ("messages", "claude-sonnet-4-6", "anthropic-messages", "/anthropic"),
        ("chat", "workers-ai/@cf/deepseek-ai/deepseek-v4.1-flash-1017", "openai-completions", "/compat"),
        ("responses", "gpt-4.1-mini", "openai-responses", "/openai"),
    )
    cases = []
    for mode, routes in [("gateway", models), ("binding", models), ("rest", (
        ("chat", "@cf/deepseek-ai/deepseek-v4.1-flash-1017", "openai-completions", "/ai/v1"),
    ))]:
        for name, model, api, route in routes:
            provider = WORKERS if mode == "rest" else GATEWAY
            for stage in ("pre-cancel", "ok", "http", "cancel", "reopen"):
                cases.append({"id": f"{mode}-{name}-{stage}", "mode": mode, "stage": stage,
                              "provider": provider, "api": api, "model": model, "route": route,
                              "native": stage == "reopen"})

    originals = {case["id"]: case for case in cases}
    for name, source in (("gateway-messages", "gateway-messages-ok"), ("gateway-chat", "gateway-chat-ok"),
                         ("gateway-responses", "gateway-responses-ok"), ("rest-chat", "rest-chat-ok")):
        original = originals[source]
        host = REST_HOST if original["mode"] == "rest" else GATEWAY_HOST
        scope = f"/custom/{{{ACCOUNT}}}/again/{{{ACCOUNT}}}/via/{{{GATEWAY_ID}}}"
        if host == REST_HOST:
            scope = f"/custom/{{{ACCOUNT}}}/again/{{{ACCOUNT}}}"
        cases.append({**original, "id": name + "-custom", "base": "https://" + host + scope + original["route"]})

    gateway = originals["gateway-chat-ok"]
    rest = originals["rest-chat-ok"]
    cases.extend([
        {**gateway, "id": "gateway-stored", "stored": {"key": "fixture-stored", "env": {ACCOUNT: "saved-account"}}},
        {**gateway, "id": "gateway-call-scope", "stored": {"key": "fixture-stored", "env": {ACCOUNT: "saved-account"}},
         "options": {"env": {ACCOUNT: "call-account", GATEWAY_ID: "call-gateway"}}},
        {**gateway, "id": "gateway-explicit", "stored": {"key": "fixture-stored", "env": {ACCOUNT: "saved-account"}},
         "options": {"apiKey": "fixture-explicit", "env": {GATEWAY_ID: "call-gateway"}}},
        {**gateway, "id": "gateway-missing-scope", "stage": "auth", "stored": {"key": "fixture-stored", "env": {GATEWAY_ID: ""}}},
        {**rest, "id": "rest-missing-scope", "stage": "auth", "stored": {"key": "fixture-stored", "env": {ACCOUNT: ""}}},
    ])
    return {"ambient": AMBIENT, "cases": cases}


class Wire(QuietHandler):
    protocol_version = "HTTP/1.1"

    def handle_one_request(self):
        try:
            super().handle_one_request()
        except (ConnectionResetError, SSLError):
            self.close_connection = True

    def body(self):
        if self.headers.get("transfer-encoding", "").lower() != "chunked":
            return self.rfile.read(int(self.headers.get("content-length", "0")))
        blocks = []
        while True:
            size = int(self.rfile.readline().split(b";", 1)[0], 16)
            if not size:
                require(self.rfile.readline(), b"\r\n", "end of chunked request")
                return b"".join(blocks)
            blocks.append(self.rfile.read(size))
            require(self.rfile.read(2), b"\r\n", "end of chunk")

    def respond(self):
        try:
            self.reply_to_probe()
        except Exception as exc:
            self.server.errors.append(repr(exc))
            self.close_connection = True

    def reply_to_probe(self):
        id = self.headers.get(TAG)
        body = self.body()
        headers = {key.lower(): value for key, value in self.headers.items()}
        row = {"id": id, "method": self.command, "path": self.path, "headers": headers,
               "bodyBytes": body.hex(), "authority": self.client_address if isinstance(self.client_address, str) else None}
        if id in RAW_IDS:
            status = 202 if id == RAW_IDS[0] else 418
            mime = "application/octet-stream" if status == 202 else "application/json"
            reply = bytes([4, 3, 2, 1]) if status == 202 else b'{"success":false,"errors":[{"code":7003}]}'
            hold_at = None
        else:
            case = self.server.cases[id]
            row["body"] = json.loads(body)
            status = 401 if case["stage"] == "http" else 200
            if status == 401:
                mime = "application/json"
                reply = b'{"type":"error","error":{"type":"authentication_error","message":"fixture gateway denied"}}'
            else:
                mime, reply = chat_reply(case["api"], case["model"])
            hold_at = reply.index(b"\n\n", reply.index(b"fixture answer")) + 2 if case["stage"] == "cancel" else None
        row["status"] = status
        row["arrival"] = next(self.server.arrivals)
        self.server.wire.append(row)
        self.send_response(status)
        self.send_header("content-type", mime)
        self.send_header("content-length", str(len(reply) + (len(KEEPALIVE) * PULSES if hold_at else 0)))
        self.send_header("cf-aig-log-id", "log-" + id)
        self.send_header("x-request-id", "req-" + id)
        if hold_at is not None:
            self.send_header("connection", "close")
        self.end_headers()
        self.wfile.write(reply[:hold_at])
        self.wfile.flush()
        if hold_at is None:
            return
        self.close_connection = True
        row["releasePulses"] = 0
        try:
            self.connection.settimeout(0.1)
            for pulse in range(PULSES + 1):
                try:
                    row["release"] = "eof" if self.connection.recv(1) == b"" else "unexpected-data"
                    break
                except TimeoutError:
                    if pulse == PULSES:
                        row["release"] = "deadline"
                        break
                    self.wfile.write(KEEPALIVE)
                    self.wfile.flush()
                    row["releasePulses"] += 1
        except (BrokenPipeError, ConnectionResetError, SSLEOFError):
            row["release"] = "reset"
        finally:
            self.server.released[id].set()

    do_GET = do_POST = do_PUT = respond


class Tunnel(ProxyHandler):
    def do_CONNECT(self):
        if self.path not in self.server.authorities:
            self.server.errors.append(f"unexpected CONNECT {self.path}")
            self.send_error(403)
            return
        self.send_response_only(200)
        self.end_headers()
        self.close_connection = True
        with self.server.tls.wrap_socket(self.connection, server_side=True) as secured:
            Wire(secured, self.path, self.server)


class Peer(ThreadingHTTPServer):
    def __init__(self, cases, handler, tls, arrivals):
        self.cases = {case["id"]: case for case in cases}
        self.authorities = {f"{host}:443" for host in (GATEWAY_HOST, REST_HOST)}
        self.tls = tls
        self.wire = []
        self.errors = []
        self.arrivals = arrivals
        self.released = {case["id"]: Event() for case in cases if case["stage"] == "cancel"}
        super().__init__(("127.0.0.1", 0), handler)


@contextmanager
def running(server):
    with server:
        runner = Thread(target=server.serve_forever, daemon=True)
        runner.start()
        try:
            yield server
        finally:
            server.shutdown()
            runner.join()


def frozen_inputs(snapshot, tooling):
    baseline = verify_baseline(snapshot, (), ())
    require(baseline["node"], "v24.13.0", "Node version")
    package = snapshot.parent / "earendil-works-pi-ai-1.6.1.tgz"
    installed = snapshot.parent / "node_modules/@earendil-works/pi-ai"
    with tarfile.open(snapshot.parent / "pi-1.6.1-source.tar.gz") as frozen, tarfile.open(package) as published:
        for unit in BASELINE_UNITS:
            rel = f"packages/ai/src/{unit}.ts"
            local = REPO_ROOT / ".pi/pi-1.6.1" / rel
            require(local.read_bytes(), frozen.extractfile(f"pi-1.6.1/{rel}").read(), rel)
            baseline["sources"][rel] = file_hash(local)
            dist = f"dist/{unit}.js"
            require((installed / dist).read_bytes(), published.extractfile(f"package/{dist}").read(), dist)
            baseline["dist"][dist] = file_hash(installed / dist)
    baseline["ai_tarball_sha256"] = file_hash(package)
    require(file_hash(tooling / "package-lock.json"), PI_SOURCE_LOCK_SHA, "§125 tools lock")
    host = "windows" if os.name == "nt" else "linux"
    suffix = ".exe" if os.name == "nt" else ""
    binaries = {"workerd": tooling / f"node_modules/@cloudflare/workerd-{host}-64/bin/workerd{suffix}",
                "node": Path(shutil.which("node"))}
    lock = json.loads((tooling / "package-lock.json").read_bytes())["packages"]
    manifests = {}
    for name in ("esbuild", "workerd", "wrangler"):
        slot = f"node_modules/{name}"
        manifest = tooling / slot / "package.json"
        require(json.loads(manifest.read_bytes())["version"], lock[slot]["version"], name)
        manifests[name] = {"version": lock[slot]["version"], "sha256": file_hash(manifest)}
    return baseline, binaries, manifests


def prepare(snapshot, tooling, root):
    baseline, binaries, manifests = frozen_inputs(snapshot, tooling)
    root.mkdir(parents=True, exist_ok=False)
    shutil.copytree(snapshot.parent / "node_modules", root / "node_modules", copy_function=shutil.copyfile)
    entry = root / SOURCE.name
    shutil.copyfile(SOURCE, entry)
    browser = root / "worker-browser.mjs"
    node_file = root / "wrangler-output" / SOURCE.with_suffix(".js").name
    write(root / "wrangler.json", {"name": "opi-cloudflare-gateway-fixture", "main": SOURCE.name,
                                    "compatibility_date": "2026-08-03",
                                    "compatibility_flags": ["nodejs_compat", "enable_request_signal"],
                                    "send_metrics": False, "ai": {"binding": "AI"}})
    esbuild = """
        const [tool, entry, outfile] = process.argv.slice(1);
        require(tool).build({ entryPoints: [entry], outfile, platform: 'browser', bundle: true,
            conditions: ['workerd','worker'], format: 'esm', metafile: true, logLevel: 'silent' })
            .then(({metafile}) => { console.log(JSON.stringify(metafile)); })
            .catch((error) => { console.error(error); process.exitCode = 1; });
    """
    commands = {
        "browser": [str(binaries["node"]), "-e", esbuild, str(tooling / "node_modules/esbuild"), str(entry), str(browser)],
        "node": [str(binaries["node"]), str(tooling / "node_modules/wrangler/bin/wrangler.js"),
                 "deploy", "--dry-run", "--outdir", str(node_file.parent)],
    }
    env = runtime_environment() | {"WRANGLER_SEND_METRICS": "false", "CLOUDFLARE_CF_FETCH_ENABLED": "false",
                                   "WRANGLER_BUILD_PLATFORM": "node", "WRANGLER_BUILD_CONDITIONS": "workerd,worker,node",
                                   "WRANGLER_LOG_PATH": str(root / "wrangler-logs"),
                                   "XDG_CONFIG_HOME": str(root / "wrangler-config")}
    for mode, command in commands.items():
        run = subprocess.run(command, cwd=root, env=env, capture_output=True, timeout=85)
        (root / f"bundle-{mode}.log").write_bytes(run.stdout + run.stderr)
        require(run.returncode, 0, f"{mode} bundle ({root / f'bundle-{mode}.log'})")
    write(root / "programs.json", {
        "baseline": baseline, "tooling": manifests, "commands": commands,
        "runtimeFiles": {name: {"path": str(path), "sha256": file_hash(path)} for name, path in binaries.items()},
        "bundles": {profile: {"path": str(path), "sha256": file_hash(path)} for profile, path in
                    zip(PROFILES, (browser, node_file), strict=True)},
        "entrySha256": file_hash(entry),
    })


@contextmanager
def worker(programs, profile, peer, output):
    bundle = programs["bundles"][profile]
    runtime = programs["runtimeFiles"]["workerd"]
    require(file_hash(Path(bundle["path"])), bundle["sha256"], "bundled worker")
    require(file_hash(Path(runtime["path"])), runtime["sha256"], "workerd executable")
    shutil.copyfile(bundle["path"], output / "worker.mjs")
    flags = ["enable_request_signal"]
    if profile == "workerd-node":
        flags.append("nodejs_compat")
    # This is the same workerd internal Ai wrapper that Miniflare installs.
    # Bind its fetcher and global outbound to the named loopback service.
    configuration = f'''
using Workerd = import "/workerd/workerd.capnp";
const fixture :Workerd.Config = (
  services = [
    (name = "fixture", worker = (
      compatibilityDate = "2026-08-03", compatibilityFlags = {json.dumps(flags)},
      modules = [(name = "worker.mjs", esModule = embed "worker.mjs")],
      globalOutbound = "peer",
      bindings = [
        (name = "PLAN", json = embed "plan.json"),
        (name = "AI", wrapped = (moduleName = "cloudflare-internal:ai-api",
          innerBindings = [(name = "fetcher", service = "peer")]))
      ]
    )),
    (name = "peer", external = (address = "127.0.0.1:{peer.server_port}", http = ()))
  ],
  sockets = [(name = "http", address = "127.0.0.1:0", http = (), service = "fixture")]
);
'''
    config = output / "workerd.capnp"
    config.write_text(configuration, encoding="utf-8", newline="\n")
    command = [runtime["path"], "serve", "--experimental", "--control-fd=1", str(config)]
    with (output / "workerd.stderr").open("wb") as err:
        proc = subprocess.Popen(command, cwd=output, env=runtime_environment(), stdout=subprocess.PIPE, stderr=err)
        startup = Queue()
        reader = Thread(target=lambda: startup.put(proc.stdout.readline()), daemon=True)
        reader.start()
        try:
            raw = startup.get(timeout=15)
            (output / "workerd.control").write_bytes(raw)
            if not raw:
                raise ValueError(f"workerd failed to start: {output / 'workerd.stderr'}")
            ready = json.loads(raw)
            require(ready["event"], "listen", "workerd listen event")
            origin = f"http://127.0.0.1:{ready['port']}"
            with local_http.open(origin + "/ready", timeout=7) as response:
                require(response.read(), b"ready", "workerd readiness")
            yield origin, command
        finally:
            proc.terminate()
            proc.wait(timeout=6)
            reader.join(timeout=2)
            proc.stdout.close()


def capture(root, profile, output, native):
    programs = json.loads((root / "programs.json").read_bytes())
    fixture = plan()
    output.mkdir(parents=True, exist_ok=False)
    plan_file = output / "plan.json"
    write(plan_file, fixture)
    cert, tls = create_certificate(output, (GATEWAY_HOST, REST_HOST)) if native else (None, None)
    cases = fixture["cases"]
    arrivals = count(1)
    with running(Peer(cases, Wire, None, arrivals)) as peer, running(Peer(cases, Tunnel, tls, arrivals)) as tunnel:
        with worker(programs, profile, peer, output) as (origin, command):
            if native:
                link = json.loads(native.read_bytes())
                exe = Path(link["exe"])
                require(file_hash(exe), link["sha256"], "native release probe")
                invoke = [str(exe), str(plan_file), origin, f"http://127.0.0.1:{tunnel.server_port}", str(cert)]
                run = subprocess.run(invoke, capture_output=True, timeout=130, env=runtime_environment() | {"RUST_MIN_STACK": "8388608"})
                (output / "capture.stdout").write_bytes(run.stdout)
                (output / "capture.stderr").write_bytes(run.stderr)
                require(run.returncode, 0, f"Rust release ({output / 'capture.stderr'})")
                sdk = json.loads(run.stdout)
            else:
                invoke = ["GET", origin + "/exercise"]
                with local_http.open(invoke[1], timeout=130) as response:
                    raw = response.read()
                (output / "capture.stdout").write_bytes(raw)
                sdk = json.loads(raw)
            # Observe cancellation with the Worker still alive.
            for server in (peer, tunnel):
                for row in server.wire:
                    if row["id"] in server.released:
                        require(server.released[row["id"]].wait(timeout=4), True, f"release for {row['id']}")
    write(output / "trace.json", {
        "profile": profile, "runtime": "rust" if native else "pi", "command": invoke, "workerCommand": command,
        "programsSha256": file_hash(root / "programs.json"), "nativeSha256": link["sha256"] if native else None,
        "sdk": sdk, "bindingWire": peer.wire, "tunnelWire": tunnel.wire, "peerErrors": peer.errors + tunnel.errors,
    })


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="operation", required=True)
    staged = sub.add_parser("prepare")
    for name in ("snapshot", "tooling", "output"):
        staged.add_argument(name, type=Path)
    native = sub.add_parser("bind-native")
    native.add_argument("cargo_log", type=Path)
    native.add_argument("output", type=Path)
    run = sub.add_parser("capture")
    run.add_argument("programs", type=Path)
    run.add_argument("profile", choices=PROFILES)
    run.add_argument("output", type=Path)
    run.add_argument("--native", type=Path)
    args = parser.parse_args()
    if args.operation == "prepare":
        prepare(args.snapshot.resolve(), args.tooling.resolve(), args.output.resolve())
    elif args.operation == "bind-native":
        args.output.mkdir(parents=True, exist_ok=False)
        link = build_probe(args.cargo_log.resolve(), args.output.resolve(),
                           source=TOOLS / "observe_cloudflare_gateway.rs", release=True,
                           externs=frozenset({"opi_ai", "serde_json", "tokio", "futures_util", "reqwest"}),
                           stem="observe-cloudflare-gateway", cargo_native_links=True)
        write(args.output / "native.json", link)
    else:
        capture(args.programs.resolve(), args.profile, args.output.resolve(), args.native)


if __name__ == "__main__":
    main()
