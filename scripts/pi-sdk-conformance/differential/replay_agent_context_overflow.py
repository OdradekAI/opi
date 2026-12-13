"""Replay context-estimate and overflow through the public AI and Agent SDKs."""

from __future__ import annotations

import argparse
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
from threading import Event

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
import replay_context_estimate as context
import replay_overflow as overflow
from replay_builtin_routes import chat_reply, frame
from replay_schema_corpus import build_probe, write
from replay_telemetry import require, verify_baseline
from replay_transcript import ThreadContext


TOOLS = REPO_ROOT / DIFFERENTIAL_PATH / "tools"
SUPPORT = REPO_ROOT / "crates/opi-ai/tests/external_sdk"
FIXTURE = FIXTURE_DIR / "agent-context-overflow.json"
RUST = TOOLS / "observe_agent_context_overflow.rs"
OBSERVER = TOOLS / "observe_agent_context_overflow.mjs"
EXTERNS = frozenset({"opi_agent", "opi_ai", "serde_json", "futures_util", "regex", "tokio", "tokio_util", "url"})
SOURCES = tuple(dict.fromkeys((*context.SOURCES, *(
    "packages/ai/src/" + slug + ".ts" for slug in (
        "utils/overflow", "api/google-generative-ai", "api/mistral-conversations", "api/bedrock-converse-stream",
    )
), "packages/agent/src/agent.ts", "packages/agent/src/agent-loop.ts", "packages/agent/src/types.ts")))
DIST = tuple(dict.fromkeys((*context.DIST, *(
    ("ai", f"{slug}.{ext}") for slug in ("utils/overflow", *("api/" + route for route in (
        "google-generative-ai", "mistral-conversations", "bedrock-converse-stream",
    ))) for ext in ("js", "d.ts")
))))


def expand(source, estimates, diagnosis):
    wire = {case["id"]: case for case in diagnosis["wire"]}
    providers = {"chat": "openai", "responses": "openai", "anthropic": "anthropic"}
    cases = [
        {"provider": providers[case["route"]], "modelMax": 8000, "mode": "observe",
         "input": ["text", "image"], **case}
        for case in source["anchors"]
    ] + [
        {"modelMax": 64, "history": "exhausted", **wire[case["wire"]], **case}
        for case in source["recovery"]
    ]
    ids = [case["id"] for case in cases]
    require(len(set(ids)), len(ids), "unique Agent case IDs")
    for case in cases:
        if case["history"] not in estimates["histories"] or case["route"] not in diagnosis["routes"]:
            raise ValueError(f"unknown history or route in {case['id']}")
    return {
        "cases": cases, "context": estimates, "routes": diagnosis["routes"],
        "compacted": "compacted",
    }


class Peer(ThreadingHTTPServer):
    def __init__(self, fixture):
        super().__init__(("127.0.0.1", 0), Handler)
        self.cases = {case["id"]: case for case in fixture["cases"]}
        self.routes = fixture["routes"]
        self.requests = []
        self.closed = {}
        self.acks = {}
        self.sent = {case["id"]: Event() for case in fixture["cases"] if case.get("cancel") == "headers"}
        self.attempts = Counter()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path.startswith("/sent/"):
            sent = self.server.sent.get(self.path.removeprefix("/sent/"))
            if sent is None or not sent.wait(4):
                self.send_error(404)
                return
            self.send_response(204)
            self.end_headers()
            return
        name = self.path.removeprefix("/ack/")
        ack = self.server.acks.get(name)
        if ack is None:
            self.send_error(404)
            return
        ack.set()
        self.send_response(204)
        self.end_headers()

    def reply(self, case, attempt):
        route = self.server.routes[case["route"]]
        repeats = case.get("retries", 0) + 1 if case.get("status") == 429 else 1
        if "wire" in case and (attempt <= repeats or case.get("second") == "repeat"):
            media, body = overflow.wire_reply(
                (case | {"cancel": "delta"}) if case.get("cancel") == "trailer" else case, route["model"],
            )
            return case.get("status", 200), media, body
        if case.get("feed") == "cache" and attempt == 2:
            media, body = context.response_body(route["api"], route["model"], "cache")
        else:
            media, body = chat_reply(route["api"], route["model"])
        return 200, media, body

    def do_POST(self):
        name = self.path.split("/")[1]
        self.server.requests.append({
            "id": name, "path": self.path, "method": self.command,
            "headers": {key.lower(): self.headers.get_all(key) for key in self.headers},
            "body": json.loads(self.rfile.read(int(self.headers["content-length"]))),
        })
        case = self.server.cases.get(name)
        if case is None or self.path != "/" + name + self.server.routes[case["route"]]["path"]:
            self.send_error(404)
            return
        self.server.attempts[name] += 1
        cancel = case.get("cancel")
        if cancel == "headers":
            self.server.sent[name].set()
            self.connection.settimeout(4)
            try:
                self.server.closed[name] = self.connection.recv(1) == b""
            except (ConnectionResetError, ConnectionAbortedError):
                self.server.closed[name] = True
            except TimeoutError:
                self.server.closed[name] = False
            return
        hold = cancel in {"delta", "trailer"}
        if cancel == "trailer":
            self.server.acks[name] = Event()
        status, media, body = self.reply(case, self.server.attempts[name])
        self.send_response(status)
        self.send_header("content-type", media)
        self.send_header("x-amzn-requestid", "overflow-request-id")
        self.send_header("x-overflow-fixture", name)
        if "errorName" in case:
            self.send_header("x-amzn-errortype", case["errorName"])
        if "retries" in case:
            self.send_header("retry-after", "0")
            self.send_header("retry-after-ms", "0")
        if not hold:
            self.send_header("content-length", str(len(body)))
        self.end_headers()
        try:
            if cancel == "trailer":
                self.send_trailer(name, body)
            else:
                self.wfile.write(body)
                self.wfile.flush()
            if hold:
                self.connection.settimeout(4)
                self.server.closed[name] = self.connection.recv(1) == b""
        except (ConnectionResetError, ConnectionAbortedError, BrokenPipeError):
            if not hold:
                raise
            self.server.closed[name] = True
        except TimeoutError:
            self.server.closed[name] = False

    def send_trailer(self, name, body):
        packet = json.loads(body.decode().removeprefix("data: ").strip())
        usage = packet.pop("usage")
        self.wfile.write(frame(packet).encode())
        self.wfile.flush()
        if not self.server.acks[name].wait(4):
            raise TimeoutError("the subscriber did not acknowledge the text delta")
        self.wfile.write(frame(packet | {"choices": [], "usage": usage}).encode())
        self.wfile.write(frame(packet | {"choices": [], "opi_fixture_barrier": True}).encode())
        self.wfile.flush()


def observe(side, peer, command, fixture_path, output):
    with peer, ThreadContext(peer):
        origin = f"http://127.0.0.1:{peer.server_port}"
        arguments = [*command, str(fixture_path), origin]
        env = runtime_environment() | {"AWS_MAX_ATTEMPTS": "1"}
        child = subprocess.run(arguments, cwd=REPO_ROOT, env=env,
                               capture_output=True, timeout=120)
    (output / f"{side}.stdout").write_bytes(child.stdout)
    (output / f"{side}.stderr").write_bytes(child.stderr)
    write(output / f"{side}-http.json", peer.requests)
    write(output / f"{side}-closed.json", peer.closed)
    require(child.returncode, 0, f"{side} driver in {output}")
    return {"observed": json.loads(child.stdout), "posts": peer.requests, "closed": peer.closed,
            "command": arguments}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("snapshot", type=Path)
    parser.add_argument("cargo_log", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--observe-only", action="store_true")
    args = parser.parse_args(argv)
    if args.repeat < (1 if args.observe_only else 3):
        parser.error("verification requires three or more paired rounds")
    snapshot = args.snapshot.resolve(strict=True)
    baseline = verify_baseline(snapshot, SOURCES, DIST)
    output = args.output.resolve()
    output.mkdir()
    candidate = build_probe(args.cargo_log.resolve(strict=True), output, source=RUST,
                            release=True, externs=EXTERNS, stem="observe-agent-context-overflow")
    estimates = json.loads(context.FIXTURE.read_bytes())
    diagnosis = json.loads(overflow.FIXTURE.read_bytes())
    cases = expand(json.loads(FIXTURE.read_bytes()), estimates, diagnosis)
    agent_path = output / "agent-context-overflow.expanded.json"
    write(agent_path, cases)
    modules = {"context": (context.OBSERVER, context.FIXTURE, context.Peer, estimates),
               "overflow": (overflow.OBSERVER, overflow.FIXTURE, overflow.Peer, diagnosis),
               "agent": (OBSERVER, agent_path, Peer, cases)}
    rounds = []
    for index in range(1, args.repeat + 1):
        round_ = {}
        for suite, (observer, path, server, fixture) in modules.items():
            folder = output / f"round-{index}" / suite
            folder.mkdir(parents=True)
            round_[suite] = {
                side: observe(side, server(fixture), command, path, folder)
                for side, command in (
                    ("pi", ["node", "--experimental-import-meta-resolve", str(observer), str(snapshot)]),
                    ("rust", [candidate["exe"], suite]),
                )
            }
        rounds.append(round_)
        print(f"round {index}: direct estimator, overflow and Agent lanes captured", flush=True)
    require(file_hash(Path(candidate["exe"])), candidate["sha256"], "immutable Rust consumer")
    materials = (
        FIXTURE, context.FIXTURE, overflow.FIXTURE, RUST, OBSERVER,
        context.OBSERVER, overflow.OBSERVER, TOOLS / "context_estimate_cases.mjs",
        REPO_ROOT / "crates/opi-agent/tests/common/mod.rs",
        *(SUPPORT / file for file in ("chat_requests.rs", "paired_context_estimate.rs", "paired_overflow.rs")),
        *(REPO_ROOT / DIFFERENTIAL_PATH / file for file in (
            "replay_agent_context_overflow.py", "compare_agent_context_overflow.py", "replay_context_estimate.py",
            "replay_overflow.py", "replay_builtin_routes.py", "common.py", "replay_telemetry.py",
            "replay_transcript.py", "replay_schema_corpus.py",
        )),
    )
    write(output / "report.json", {"baseline": baseline, "candidate": candidate, "rounds": rounds,
                                   "materials": {path.relative_to(REPO_ROOT).as_posix(): file_hash(path)
                                                 for path in materials}})
    if not args.observe_only:
        from compare_agent_context_overflow import verify

        result = verify(cases, estimates, diagnosis, rounds)
        write(output / "verification.json", result)
        print(json.dumps({"rounds": result["rounds"], "checks": result["checks"],
                          "differences": len(result["differences"]), "mutations": result["mutations"]}), flush=True)
        return int(bool(result["differences"]))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
