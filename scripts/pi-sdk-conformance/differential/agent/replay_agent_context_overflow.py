"""Replay context-estimate and overflow through the public AI and Agent SDKs."""

from __future__ import annotations

import argparse
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
from threading import Event
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from streaming import replay_context_estimate as context
from streaming import replay_overflow as overflow
from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, require, runtime_environment, write_json
from pi_release import verify_baseline
from pi_source import verify_build
from providers.replay_builtin_routes import chat_reply, frame
from streaming.replay_transcript import ThreadContext
from rust_probe import build_probe


TOOLS = REPO_ROOT / DIFFERENTIAL_PATH / "tools"
SUPPORT = REPO_ROOT / "crates/opi-ai/tests/external_sdk"
FIXTURE = FIXTURE_DIR / "agent-context-overflow.json"
RUST = TOOLS / "agent/observe_agent_context_overflow.rs"
OBSERVER = TOOLS / "agent/observe_agent_context_overflow.mjs"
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


def select_cases(source, estimates, diagnosis, selected):
    """Keep only the direct SDK inputs used by the requested Agent cases."""
    ids = [row["id"] for group in ("anchors", "recovery") for row in source[group]]
    if not ids or not all(ids) or len(set(ids)) != len(ids):
        raise ValueError("expected unique, non-empty Agent cases")
    if selected is None:
        return expand(source, estimates, diagnosis), estimates, diagnosis
    if not selected or len(set(selected)) != len(selected) or not set(selected).issubset(ids):
        raise ValueError(f"select distinct Agent case IDs from {', '.join(ids)}")

    subset = {key: [row for row in source[key] if row["id"] in selected] for key in ("anchors", "recovery")}
    wires = {row["wire"] for row in subset["recovery"]}
    wire = [row for row in diagnosis["wire"] if row["id"] in wires]
    require(sorted(row["id"] for row in wire), sorted(wires), "selected overflow inputs")
    direct_ids = {row["id"] for row in subset["anchors"] if row.get("direct", True)}
    estimates = estimates | {"wire": [row for row in estimates["wire"] if row["id"] in direct_ids]}
    cases = expand(subset, estimates, diagnosis | {"wire": wire})
    routes = {row["route"] for row in cases["cases"]}
    cases["routes"] = {name: route for name, route in diagnosis["routes"].items() if name in routes}
    diagnosis = {"diagnostics": [], "usage": [], "wire": wire,
                 "routes": {row["route"]: cases["routes"][row["route"]] for row in wire}}

    history_ids = {row["history"] for row in cases["cases"]} | {"compacted"}
    histories = {name: estimates["histories"][name] for name in sorted(history_ids)}
    refs = {ref for history in histories.values() for ref in history["messages"]} | {"tail"}
    messages = {ref: estimates["messages"][ref] for ref in sorted(refs)}
    tools = {tool for row in histories.values() for tool in row.get("tools", [])}
    tools.update(tool for row in messages.values() for tool in row.get("toolsAdded", []))
    usage = {row.get("usage", "unknown") for row in messages.values()
             if row.get("usage") or (row["role"] == "assistant" and "usage" not in row)}
    content = {row["contentRef"] for row in messages.values() if "contentRef" in row}
    estimates = {
        "histories": histories, "messages": messages, "text": {},
        "tools": {key: estimates["tools"][key] for key in sorted(tools)},
        "usage": {key: estimates["usage"][key] for key in sorted(usage)},
        "content": {key: estimates["content"][key] for key in sorted(content)},
        "wire": estimates["wire"],
    }
    cases["context"] = estimates
    return cases, estimates, diagnosis


def expand(source, estimates, diagnosis):
    wire = {case["id"]: case for case in diagnosis["wire"]}
    require(len(wire), len(diagnosis["wire"]), "unique overflow inputs")
    direct = {case["id"]: case for case in estimates["wire"]}
    require(len(direct), len(estimates["wire"]), "unique estimator inputs")
    for case in source["anchors"]:
        if case.get("direct", True):
            sdk = direct.get(case["id"])
            if not sdk or (sdk["history"], sdk["route"]) != (case["history"], case["route"]):
                raise ValueError(f"missing or mismatched estimator input for {case['id']}")
    providers = {"chat": "openai", "responses": "openai", "anthropic": "anthropic"}
    cases = [
        {"provider": providers[case["route"]], "modelMax": 8000, "mode": "observe",
         "input": ["text", "image"], **case}
        for case in source["anchors"]
    ] + [
        {"modelMax": 64, "history": "exhausted", **wire[case["wire"]], **case}
        for case in source["recovery"]
    ]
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


def observe(side, peer, command, fixture_path, output, version):
    with peer, ThreadContext(peer):
        origin = f"http://127.0.0.1:{peer.server_port}"
        arguments = [*command, str(fixture_path), origin]
        if side == "pi":
            arguments.append(version)
        env = runtime_environment() | {"AWS_MAX_ATTEMPTS": "1"}
        child = subprocess.run(arguments, cwd=REPO_ROOT, env=env,
                               capture_output=True, timeout=120)
    (output / f"{side}.stdout").write_bytes(child.stdout)
    (output / f"{side}.stderr").write_bytes(child.stderr)
    write_json(output / f"{side}-http.json", peer.requests)
    write_json(output / f"{side}-closed.json", peer.closed)
    require(child.returncode, 0, f"{side} driver in {output}")
    return {"observed": json.loads(child.stdout), "posts": peer.requests, "closed": peer.closed,
            "command": arguments}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    target = parser.add_mutually_exclusive_group()
    target.add_argument("--snapshot", type=Path, help="frozen Pi 1.6.1 release")
    target.add_argument("--source-build", type=Path, help="prepared Pi source build")
    parser.add_argument("legacy_target", nargs="?", type=Path, help="old positional release snapshot")
    parser.add_argument("--case", action="append", help="Agent fixture ID, repeat for more cases")
    parser.add_argument("cargo_log", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--observe-only", action="store_true")
    args = parser.parse_intermixed_args(argv)
    if sum(path is not None for path in (args.legacy_target, args.source_build, args.snapshot)) != 1:
        parser.error("select one --snapshot, --source-build or positional release")
    if args.repeat < (1 if args.observe_only else 3):
        parser.error("verification requires three or more paired rounds")
    try:
        cases, estimates, diagnosis = select_cases(
            json.loads(FIXTURE.read_bytes()), json.loads(context.FIXTURE.read_bytes()),
            json.loads(overflow.FIXTURE.read_bytes()), args.case,
        )
    except (OSError, KeyError, ValueError) as error:
        parser.error(f"invalid context or overflow input: {error}")
    if args.source_build:
        install = args.source_build.resolve(strict=True)
        baseline = verify_build(install)
    else:
        snapshot = (args.snapshot or args.legacy_target).resolve(strict=True)
        install = snapshot.parent
        if args.case:
            entries = ("index", "utils/estimate", "utils/transcript", "utils/overflow", "api/simple-options",
                       *("api/" + route["api"] for route in cases["routes"].values()))
            sources = [f"packages/ai/src/{entry}.ts" for entry in entries]
            sources.extend(path for path in SOURCES if path.startswith("packages/agent/"))
            baseline = verify_baseline(snapshot, sources, [("ai", f"{entry}.js") for entry in entries])
        else:
            baseline = verify_baseline(snapshot, SOURCES, DIST)
    output = args.output.resolve()
    output.mkdir()
    candidate = build_probe(args.cargo_log.resolve(strict=True), output, source=RUST,
                            release=True, externs=EXTERNS, stem="observe-agent-context-overflow")
    modules = {"context": (context.OBSERVER, context.Peer, estimates)}
    if diagnosis["wire"]:
        modules["overflow"] = (overflow.OBSERVER, overflow.Peer, diagnosis)
    modules["agent"] = (OBSERVER, Peer, cases)
    paths = {"context": context.FIXTURE, "overflow": overflow.FIXTURE,
             "agent": output / "agent-context-overflow.expanded.json"}
    write_json(paths["agent"], cases)
    if args.case:
        for suite in ("context", "overflow"):
            if suite in modules:
                paths[suite] = output / f"{suite}.selected.json"
                write_json(paths[suite], modules[suite][2])
    expected = {"context": list(context.sends(estimates)), "overflow": diagnosis["wire"], "agent": cases["cases"]}
    rounds = []
    for index in range(1, args.repeat + 1):
        round_ = {}
        for suite, (observer, server, fixture) in modules.items():
            folder = output / f"round-{index}" / suite
            folder.mkdir(parents=True)
            round_[suite] = {
                side: observe(side, server(fixture), command, paths[suite], folder, baseline["version"])
                for side, command in (
                    ("pi", ["node", "--experimental-import-meta-resolve", str(observer), str(install)]),
                    ("rust", [candidate["exe"], suite]),
                )
            }
            for side, result in round_[suite].items():
                require([row["id"] for row in result["observed"]["rows"]],
                        [case["id"] for case in expected[suite]], f"{side} observed {suite} cases")
        rounds.append(round_)
        print(f"round {index}: {list(round_)} captured for {len(cases['cases'])} Agent cases", flush=True)
    require(file_hash(Path(candidate["exe"])), candidate["sha256"], "immutable Rust consumer")
    if args.source_build:
        require(verify_build(install), baseline, "unchanged Pi source build")
    materials = (
        FIXTURE, context.FIXTURE, overflow.FIXTURE, RUST,
        *(observer for observer, _, _ in modules.values()), TOOLS / "streaming/context_estimate_cases.mjs", TOOLS / "pi_runtime.mjs",
        REPO_ROOT / "crates/opi-agent/tests/common/mod.rs",
        *(SUPPORT / file for file in ("chat_requests.rs", "paired_context_estimate.rs", "paired_overflow.rs")),
        *(REPO_ROOT / DIFFERENTIAL_PATH / file for file in (
            "agent/replay_agent_context_overflow.py", "agent/compare_agent_context_overflow.py", "streaming/replay_context_estimate.py",
            "streaming/replay_overflow.py", "providers/replay_builtin_routes.py", "common.py", "pi_release.py", "pi_source.py",
            "streaming/replay_transcript.py", "rust_probe.py",
        )),
    )
    write_json(output / "report.json", {
        "mode": "observe-only" if args.observe_only else "verify",
        "scope": "selected" if args.case else "full",
        "inputs": {suite: file_hash(paths[suite]) for suite in modules},
        "cases": [case["id"] for case in cases["cases"]], "suites": list(modules),
        "baseline": baseline, "candidate": candidate, "rounds": rounds,
        "materials": {path.relative_to(REPO_ROOT).as_posix(): file_hash(path) for path in materials},
    })
    if not args.observe_only:
        from agent.compare_agent_context_overflow import verify

        result = verify(cases, estimates, diagnosis, rounds, selected=bool(args.case), published=not args.source_build)
        write_json(output / "verification.json", result)
        print(json.dumps({"rounds": result["rounds"], "checks": result["checks"],
                          "differences": len(result["differences"]), "mutations": result["mutations"]}), flush=True)
        return int(bool(result["differences"]))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
