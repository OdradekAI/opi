"""Replay custom API routing and Agent declaration timing through public SDKs."""

from __future__ import annotations

import argparse
import hashlib
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
from queue import Queue
from threading import Thread
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, require, runtime_environment, write_json as write
from agent.compare_agent_ai_shared import compare, verify_mutations
from agent.replay_agent_public import Peer as DeclarationPeer, USAGE
from pi_source import agent_arguments, agent_target, check_agent_target, selected_cases
from rust_probe import build_probe


FIXTURE = FIXTURE_DIR / "agent-ai-shared.json"
MODEL = REPO_ROOT / DIFFERENTIAL_PATH.parent / "fixtures/agent_stream_proxy/model.json"
TOOLS = REPO_ROOT / DIFFERENTIAL_PATH / "tools"
PI = TOOLS / "agent/observe_agent_ai_shared.mjs"
RUST = TOOLS / "agent/observe_agent_ai_shared.rs"
AUTHORIZE = REPO_ROOT / "crates/opi-agent/tests/common/mod.rs"
EXTERNS = frozenset({"opi_agent", "opi_ai", "serde_json", "futures_util", "tokio", "tokio_util"})
SOURCES = (
    "packages/agent/src/agent.ts", "packages/agent/src/agent-loop.ts", "packages/agent/src/proxy.ts",
    "packages/ai/src/models.ts", "packages/ai/src/utils/transcript.ts", "packages/ai/src/api/lazy.ts",
)


def reply_frames(messages):
    last = messages[-1]
    content = last["content"]
    prompt = content[0]["text"] if last["role"] == "user" and isinstance(content, list) else content
    if last["role"] == "user" and prompt in ("execute old lookup", "execute revised lookup"):
        call_id = "lookup-old" if prompt == "execute old lookup" else "lookup-new"
        call = {"type": "toolCall", "id": call_id, "name": "lookup", "arguments": {"n": 7}}
        return [
            {"type": "start"},
            {"type": "toolcall_start", "contentIndex": 0, "id": call_id, "toolName": "lookup"},
            {"type": "toolcall_delta", "contentIndex": 0, "delta": '{"n":7}'},
            {"type": "toolcall_end", "contentIndex": 0, "toolCall": call},
            {"type": "done", "reason": "toolUse", "usage": USAGE},
        ]
    return [
        {"type": "start"},
        {"type": "text_start", "contentIndex": 0},
        {"type": "text_delta", "contentIndex": 0, "delta": "fixture reply"},
        {"type": "text_end", "contentIndex": 0},
        {"type": "done", "reason": "stop", "usage": USAGE},
    ]


class Peer(DeclarationPeer):
    def do_GET(self):
        scope, _, kind = self.path.rpartition("/")
        if scope == "/checkpoint":
            require(kind in ("message_start", "message_end"), True, "declaration checkpoint")
            self.server.timeline.append(["declaration", kind])
            self.send_response(204)
            self.end_headers()
        else:
            super().do_GET()

    def do_POST(self):
        server = self.server
        try:
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            server.timeline.append(["post", self.path])
            server.requests.append({
                "method": self.command, "path": self.path,
                "authorization": self.headers.get("Authorization"), "body": body,
            })
            frames = reply_frames(body["context"]["messages"])
            payloads = [f"data: {json.dumps(frame)}\n\n".encode() for frame in frames]
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(sum(map(len, payloads))))
            self.end_headers()
            for frame, chunk in zip(frames, payloads, strict=True):
                self.wfile.write(chunk)
                self.wfile.flush()
                if frame["type"] != "done":
                    require(server.acks.get(timeout=8), frame["type"], "frame delivered before next write")
        except Exception as error:
            server.failures.append(str(error))
            raise


def execute(command, scenario, fixture, model, peer, out):
    peer.requests.clear()
    peer.observed.clear()
    peer.failures.clear()
    peer.timeline.clear()
    require(peer.acks.empty(), True, "no unclaimed checkpoint")
    input = {
        "endpoint": f"http://127.0.0.1:{peer.server_port}", "scenario": scenario,
        "fixture": fixture, "model": model,
    }
    run = subprocess.run(
        command, cwd=REPO_ROOT,
        env=runtime_environment() | {"OPI_PAIRED_AGENT_INPUT": json.dumps(input)},
        capture_output=True, timeout=40,
    )
    out.with_suffix(".stdout").write_bytes(run.stdout)
    out.with_suffix(".stderr").write_bytes(run.stderr)
    run.check_returncode()
    require(peer.failures, [], "peer failures")
    return {
        "trace": json.loads(run.stdout), "requests": peer.requests.copy(),
        "observed": peer.observed.copy(), "timeline": peer.timeline.copy(),
        "stdout_sha256": file_hash(out.with_suffix(".stdout")),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--case", action="append", help="exact shared API case, repeat for more")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--verify", action="store_true", help="verify instead of only capturing release observations")
    mode.add_argument("--observe-only", action="store_true", help="capture without a verdict")
    args = agent_arguments(parser)
    args.verify = args.verify or bool(args.source_build and not args.observe_only)
    if args.repeat < (3 if args.verify else 1):
        parser.error("verification requires at least three rounds; observation requires one")
    fixture = json.loads(FIXTURE.read_bytes())
    fixture["cases"] = selected_cases(fixture["cases"], args.case)
    install, baseline = agent_target(args, SOURCES, ())
    model = json.loads(MODEL.read_bytes())
    del model["headers"]
    output = args.output.resolve()
    output.mkdir()
    candidate = build_probe(
        args.cargo_log.resolve(strict=True), output, source=RUST, release=True,
        externs=EXTERNS, stem="observe-agent-ai-shared",
    )
    commands = {
        "pi": ["node", "--experimental-import-meta-resolve", str(PI), str(install), baseline["version"]],
        "rust": [candidate["exe"]],
    }
    rounds = []
    with ThreadingHTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.requests, peer.observed, peer.failures = [], [], []
        peer.timeline = []
        peer.acks = Queue()
        worker = Thread(target=peer.serve_forever, daemon=True)
        worker.start()
        try:
            for index in range(1, args.repeat + 1):
                rows = {}
                for name, scenario in fixture["cases"].items():
                    rows[name] = {
                        side: execute(command, scenario, fixture, model, peer, output / f"{index}-{name}-{side}")
                        for side, command in commands.items()
                    }
                rounds.append(rows)
                print(f"round {index}: {len(rows)} paired cases", flush=True)
        finally:
            peer.shutdown()
            worker.join()
    check_agent_target(install, baseline)
    require(file_hash(Path(candidate["exe"])), candidate["sha256"], "immutable Rust consumer")
    report = {
        "baseline": baseline, "candidate": candidate, "commands": commands, "rounds": rounds,
        "mode": "verify" if args.verify else "observe-only", "cases": list(fixture["cases"]),
        "materials": {str(path.relative_to(REPO_ROOT)): file_hash(path) for path in (
            FIXTURE, MODEL, PI, TOOLS / "pi_runtime.mjs", RUST, AUTHORIZE, Path(__file__).resolve(),
            Path(__file__).with_name("compare_agent_ai_shared.py").resolve(),
        )},
    }
    write(output / "report.json", report)
    if args.verify:
        stable = None
        for rows in rounds:
            normalized = {name: compare(name, fixture, pair) for name, pair in rows.items()}
            if stable is not None:
                require(normalized, stable, "repeatable normalized trajectory")
            stable = normalized
        encoded = json.dumps(stable, sort_keys=True, ensure_ascii=False).encode("utf-8")
        verified = {"normalized_sha256": hashlib.sha256(encoded).hexdigest(),
                    "paired_cases": args.repeat * len(fixture["cases"]),
                    "rejected_mutations": verify_mutations(rounds, fixture)}
        write(output / "verification.json", verified)
        print(json.dumps(verified), flush=True)


if __name__ == "__main__":
    main()
