"""Pair release SDK calls across fresh Pi hosts and a native Rust consumer."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import tarfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from zlib import crc32
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, runtime_environment
from hosts.compare_host_first_use import PROFILES, pair, validate
from sdk.replay_schema_corpus import build_probe
from lifecycle.replay_telemetry import PI_SOURCE_LOCK_SHA, require, verify_baseline


TOOLS = REPO_ROOT / DIFFERENTIAL_PATH / "tools/hosts"
JS_FILES = ("host_first_use_cases.mjs", "host_first_use_fault.mjs", "observe_host_first_use.mjs")
UNITS = {
    "api/anthropic-messages": "anthropic",
    "api/bedrock-converse-stream": "bedrock",
    "auth/oauth/anthropic": "oauth",
}
ENGINE = "packages/ai"


def write(file: Path, data):
    with file.open("x", encoding="utf-8", newline="\n") as stream:
        json.dump(data, stream, indent=2, ensure_ascii=False)
        stream.write("\n")


def bedrock_frame(event, payload):
    fields = {":message-type": "event", ":event-type": event, ":content-type": "application/json"}
    headers = b"".join(
        bytes([len(name)]) + name.encode() + b"\x07" + struct.pack(">H", len(value)) + value.encode()
        for name, value in fields.items()
    )
    body = json.dumps(payload, separators=(",", ":")).encode()
    prelude = struct.pack(">II", 16 + len(headers) + len(body), len(headers))
    record = prelude + struct.pack(">I", crc32(prelude)) + headers + body
    return record + struct.pack(">I", crc32(record))


BEDROCK_EVENTS = b"".join(bedrock_frame(event, body) for event, body in (
    ("messageStart", {"role": "assistant"}),
    ("contentBlockDelta", {"contentBlockIndex": 0, "delta": {"text": "Hello"}}),
    ("contentBlockStop", {"contentBlockIndex": 0}),
    ("messageStop", {"stopReason": "end_turn"}),
    ("metadata", {"usage": {"inputTokens": 10, "outputTokens": 5, "totalTokens": 15},
                  "metrics": {"latencyMs": 1}}),
))


def anthropic_events(model):
    rows = (
        ("message_start", {"message": {"id": "msg_fixture", "type": "message", "role": "assistant",
                                       "model": model, "content": [], "stop_reason": None,
                                       "usage": {"input_tokens": 10, "output_tokens": 0}}}),
        ("content_block_start", {"index": 0, "content_block": {"type": "text", "text": ""}}),
        ("content_block_delta", {"index": 0, "delta": {"type": "text_delta", "text": "Hello"}}),
        ("content_block_stop", {"index": 0}),
        ("message_delta", {"delta": {"stop_reason": "end_turn", "stop_sequence": None},
                           "usage": {"output_tokens": 5}}),
        ("message_stop", {}),
    )
    return "".join(f"event: {name}\ndata: {json.dumps({'type': name, **body})}\n\n"
                   for name, body in rows).encode()


class Fixture(ThreadingHTTPServer):
    request_queue_size = 64
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.lock = threading.Lock()
        self.wire = []
        self.errors = []
        self.barriers = {name: threading.Barrier(8, timeout=14) for name in ("anthropic", "bedrock")}
        self.attempts = {}
        self.active_cold = {"anthropic": 0, "bedrock": 0}
        self.max_cold = dict(self.active_cold)

    @property
    def origin(self):
        return f"http://127.0.0.1:{self.server_port}"

    def on_request(self, path, headers, body):
        oauth = path == "/v1/oauth/token"
        label = body["refresh_token"] if oauth else headers["x-fixture-case"]
        protocol, stage = ("oauth", label) if oauth else label.split("/")[:2]
        with self.lock:
            attempt = self.attempts[label] = self.attempts.get(label, 0) + 1
            if stage == "cold":
                self.active_cold[protocol] += 1
                self.max_cold[protocol] = max(self.max_cold[protocol], self.active_cold[protocol])
            fail = stage == "http-fail" or stage in {"retry", "refresh-recover"} and attempt == 1
            row = {"id": label, "attempt": attempt, "method": "POST", "path": path, "headers": dict(headers),
                   "body": body, "status": 503 if fail else 200}
            self.wire.append(row)
        if stage == "cold":
            self.barriers[protocol].wait()
            with self.lock:
                self.active_cold[protocol] -= 1
        if fail:
            detail = "fixture refresh rejected" if oauth else "fixture service unavailable"
            return row["status"], {
                "content-type": "application/json", "retry-after": "0",
                "x-amzn-errortype": "ServiceUnavailableException",
            }, json.dumps({"type": "error", "error": {"type": "overloaded_error", "message": detail},
                           "message": detail}).encode()
        if oauth:
            return 200, {"content-type": "application/json"}, json.dumps({
                "access_token": f"fixture-{stage}", "refresh_token": f"rotated-{stage}", "expires_in": 3600,
            }).encode()
        if protocol == "bedrock":
            return 200, {"content-type": "application/vnd.amazon.eventstream",
                         "x-amzn-requestid": "fixture-bedrock-request"}, BEDROCK_EVENTS
        return 200, {"content-type": "text/event-stream"}, anthropic_events(body["model"])


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def handle_one_request(self):
        try:
            super().handle_one_request()
        except ConnectionResetError:
            # Some clients reset idle keep-alive sockets at process exit.
            # Resets during an actual POST are recorded by do_POST.
            self.close_connection = True

    def do_POST(self):
        server: Fixture = self.server
        try:
            headers = {name.lower(): value for name, value in self.headers.items()}
            body = json.loads(self.rfile.read(int(headers["content-length"])))
            status, response_headers, response = server.on_request(self.path, headers, body)
            self.send_response(status)
            for name, value in response_headers.items():
                self.send_header(name, value)
            self.send_header("content-length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)
        except Exception as exc:
            with server.lock:
                server.errors.append(repr(exc))
            self.close_connection = True


def prepare(snapshot, tooling, bun, root, observed):
    units = (*UNITS, "index", "models", "api/lazy", "api/anthropic-messages.lazy",
             "api/bedrock-converse-stream.lazy", "auth/helpers", "auth/resolve", "auth/oauth/load",
             "providers/anthropic", "bedrock-provider", "bun-oauth", "lazy-bedrock-provider", "lazy-oauth")
    baseline = verify_baseline(snapshot, (), ())
    require(baseline["node"], "v24.13.0", "Node version")
    # The staged source tree may contain a subset of the frozen archive.
    with tarfile.open(snapshot.parent / "pi-1.6.1-source.tar.gz") as archive:
        for unit in units:
            rel = f"{ENGINE}/src/{unit}.ts"
            expected = archive.extractfile(f"pi-1.6.1/{rel}").read()
            local = REPO_ROOT / ".pi/pi-1.6.1" / rel
            require(local.read_bytes(), expected, rel)
            if (snapshot / rel).exists():
                require((snapshot / rel).read_bytes(), expected, f"staged {rel}")
            baseline["sources"][rel] = file_hash(local)
    package = snapshot.parent / "earendil-works-pi-ai-1.6.1.tgz"
    installed = snapshot.parent / "node_modules/@earendil-works/pi-ai"
    with tarfile.open(package) as archive:
        for unit in units:
            rel = f"dist/{unit}.js"
            expected = archive.extractfile(f"package/{rel}").read()
            require((installed / rel).read_bytes(), expected, f"published {rel}")
            baseline["dist"][f"{ENGINE}/{rel}"] = file_hash(installed / rel)
    baseline["ai_tarball_sha256"] = file_hash(package)
    require(file_hash(tooling / "package-lock.json"), PI_SOURCE_LOCK_SHA, "tools lock")
    tools = {}
    host_lock = json.loads((tooling / "package-lock.json").read_bytes())["packages"]
    for name in ("esbuild", "miniflare", "workerd", "wrangler"):
        slot = f"node_modules/{name}"
        manifest = tooling / slot / "package.json"
        version = json.loads(manifest.read_bytes())["version"]
        require(version, host_lock[slot]["version"], name)
        tools[name] = {"version": version, "manifest_sha256": file_hash(manifest)}
    os_name = "windows" if os.name == "nt" else "linux"
    workerd = tooling / f"node_modules/@cloudflare/workerd-{os_name}-64/bin" / (
        "workerd.exe" if os.name == "nt" else "workerd")
    esbuild = tooling / ("node_modules/@esbuild/win32-x64/esbuild.exe" if os.name == "nt"
                         else "node_modules/@esbuild/linux-x64/bin/esbuild")
    runtime_hashes = {str(path): file_hash(path) for path in (Path(shutil.which("node")), bun, workerd, esbuild)}
    root.mkdir(parents=True, exist_ok=False)
    shutil.copytree(snapshot.parent / "node_modules", root / "node_modules", copy_function=shutil.copyfile)
    for entry in JS_FILES[:2]:
        shutil.copyfile(TOOLS / entry, root / entry)
    instrumentation = {}
    for unit, label in UNITS.items():
        rel = f"dist/{unit}.js"
        path = root / "node_modules/@earendil-works/pi-ai" / rel
        original = path.read_bytes()
        require(file_hash(path), baseline["dist"][f"{ENGINE}/{rel}"], rel)
        if observed:
            marker = f'(globalThis.opiFixtureLoads ??= []).push("{label}");\n'.encode()
            path.write_bytes(marker + original)
            require(path.read_bytes()[len(marker):], original, f"observed bytes after marker {rel}")
        instrumentation[label] = {"published_sha256": baseline["dist"][f"{ENGINE}/{rel}"],
                                  "input_sha256": file_hash(path)}
    command = ["node", str(TOOLS / JS_FILES[2]), "prepare", str(root), str(tooling), str(bun)]
    completed = subprocess.run(command, env=runtime_environment(), timeout=150, capture_output=True)
    (root / "build.log").write_bytes(completed.stdout + completed.stderr)
    require(completed.returncode, 0, f"build ({root / 'build.log'})")
    receipt = {"baseline": baseline, "observed": observed, "tools": tools, "runtime_hashes": runtime_hashes,
               "instrumentation": instrumentation, "command": command,
               "scripts": {name: file_hash(TOOLS / name) for name in JS_FILES},
               "build_outputs": {str(path.relative_to(root)): file_hash(path)
                                 for path in root.rglob("*") if path.is_file() and "node_modules" not in path.parts}}
    write(root / "baseline.json", receipt)


def capture(command, output):
    with Fixture() as server:
        listener = threading.Thread(target=server.serve_forever)
        listener.start()
        try:
            completed = subprocess.run([*command, server.origin], capture_output=True, timeout=90,
                                       env=runtime_environment())
            output.with_suffix(".stdout").write_bytes(completed.stdout)
            output.with_suffix(".stderr").write_bytes(completed.stderr)
            write(output.with_suffix(".wire.json"), {"requests": server.wire, "errors": server.errors,
                                                     "max_cold": server.max_cold})
            require(completed.returncode, 0, f"observation {output}")
            require(server.errors, [], f"wire responder {output}")
            return {"trace": json.loads(completed.stdout), "wire": server.wire, "max_cold": server.max_cold}
        finally:
            server.shutdown()
            listener.join()


def validate_runs(baseline, stock, paired):
    summary = {"pi_only": [], "stock": [], "paired": []}
    for directory, key, count in ((baseline, "pi_only", 3), (stock, "stock", 1), (paired, "paired", 3)):
        files = sorted(directory.glob("round-*.json"))
        require(len(files), count, f"{key} complete rounds")
        for index, path in enumerate(files, 1):
            require(path.name, f"round-{index}.json", f"{key} round index")
            events = json.loads(path.read_bytes())
            profiles = (*PROFILES, "rust") if key == "paired" else PROFILES
            require(tuple(events), profiles, f"{key} profile inventory")
            row = {"input_sha256": file_hash(path), "profiles": {}}
            for profile in PROFILES:
                observed = events[profile]
                result = {"requests": len(observed["wire"])}
                if key == "paired":
                    result.update(pair(observed, events["rust"], profile))
                else:
                    validate(observed, profile, observed=key != "stock")
                row["profiles"][profile] = result
            if key == "paired":
                row["rust_requests"] = len(events["rust"]["wire"])
            summary[key].append(row)
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="mode", required=True)
    build = sub.add_parser("prepare")
    for name in ("snapshot", "tooling", "bun", "stage"):
        build.add_argument(f"--{name}", type=Path, required=True)
    build.add_argument("--stock", action="store_true")
    bind = sub.add_parser("bind-native")
    bind.add_argument("--cargo-log", type=Path, required=True)
    bind.add_argument("--output", type=Path, required=True)
    run = sub.add_parser("capture")
    run.add_argument("--stage", type=Path, required=True)
    run.add_argument("--output", type=Path, required=True)
    run.add_argument("--rust", type=Path)
    run.add_argument("--profiles", choices=PROFILES, nargs="+", default=PROFILES)
    run.add_argument("--rounds", type=int, default=3)
    check = sub.add_parser("validate")
    for name in ("baseline", "stock", "paired", "output"):
        check.add_argument(f"--{name}", type=Path, required=True)
    args = parser.parse_args()
    if args.mode == "prepare":
        prepare(args.snapshot, args.tooling, args.bun, args.stage, observed=not args.stock)
        return
    if args.mode == "validate":
        write(args.output, validate_runs(args.baseline, args.stock, args.paired))
        print(f"Validated paired wire and host behavior: {args.output}")
        return
    if args.mode == "bind-native":
        args.output.mkdir(parents=True, exist_ok=False)
        receipt = build_probe(
            args.cargo_log, args.output, source=TOOLS / "observe_host_first_use.rs",
            release=True, externs=frozenset({"opi_ai", "serde_json", "futures_util", "tokio",
                                            "tokio_util", "time", "secrecy"}),
            stem="host-first-use", cargo_native_links=True,
        )
        write(args.output / "rust.json", receipt)
        print(receipt["exe"])
        return
    if args.rounds <= 0:
        parser.error("--rounds must be positive")
    receipt = json.loads((args.stage / "baseline.json").read_bytes())
    require(receipt["scripts"], {name: file_hash(TOOLS / name) for name in JS_FILES}, "staged observation code")
    require(file_hash(args.stage / "programs.json"), receipt["build_outputs"]["programs.json"], "host program inventory")
    if args.rust is not None:
        native = json.loads((args.rust.parent / "rust.json").read_bytes())
        require(file_hash(args.rust), native["sha256"], "native release driver")
    args.output.mkdir(parents=True, exist_ok=False)
    for index in range(1, args.rounds + 1):
        round_ = {}
        for profile in args.profiles:
            command = ["node", str(TOOLS / JS_FILES[2]), profile, str(args.stage)]
            round_[profile] = capture(command, args.output / f"{index}-{profile}")
        if args.rust:
            round_["rust"] = capture([str(args.rust)], args.output / f"{index}-rust")
        write(args.output / f"round-{index}.json", round_)
        print(f"Captured {index}: {', '.join(round_)}", flush=True)


if __name__ == "__main__":
    main()
