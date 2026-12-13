"""Replay Agent tool declarations and custom API IDs through one loopback peer."""

from __future__ import annotations

import argparse
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from queue import Queue
import subprocess
from threading import Thread

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, runtime_environment
from replay_telemetry import require, verify_baseline

TEST = "pi_1_6_1::observe_agent_contract"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/observe_agent_public.mjs"
SOURCES = [
    "packages/agent/src/agent.ts",
    "packages/agent/src/agent-loop.ts",
    "packages/agent/src/proxy.ts",
    "packages/ai/src/models.ts",
    "packages/ai/src/types.ts",
    "packages/ai/src/utils/transcript.ts",
]
ALPHA = {"name": "alpha", "description": "Alpha fixture"}
BETA = {"name": "beta", "description": "Beta fixture"}
CASES = {
    "dynamic": {
        "systemPrompt": "Fixture system",
        "initialTools": [ALPHA],
        "steps": [
            {"prompt": "one"},
            {"prompt": "two", "tools": [BETA]},
            {"prompt": "three"},
            {"prompt": "four", "tools": []},
        ],
    },
    "registered-custom": {
        "api": " Fixture/β-v2 ",
        "registered": True,
        "steps": [{"prompt": "one"}, {"prompt": "two", "reload": True}],
    },
    "proxy-custom": {
        "api": "OpenAi",
        "steps": [{"prompt": "one"}, {"prompt": "two", "reload": True}, {"prompt": "truncated", "eof": True}],
    },
    "pending-and-continue": {
        "steps": [
            {"prompt": "late registration", "tools": [ALPHA]},
            {"prompt": "replace with sections", "tools": [BETA], "pendingSystem": True},
            {"prompt": "same name, new description", "tools": [{**BETA, "description": "Revised beta"}]},
            {"prompt": "resume stored input", "tools": [], "continue": True},
        ],
    },
}
USAGE = {"input": 3, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 4,
         "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}}
EVENTS = {
    "AgentStart": "agent_start",
    "TurnStart": "turn_start",
    "MessageStart": "message_start",
    "MessageUpdate": "message_update",
    "MessageEnd": "message_end",
    "TurnEnd": "turn_end",
    "AgentEnd": "agent_end",
}


class Peer(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append({
            "method": self.command,
            "path": self.path,
            "bearer": self.headers["Authorization"] == "Bearer fixture-token",
            "body": body,
        })
        frames = [
            {"type": "start"},
            {"type": "text_start", "contentIndex": 0},
            {"type": "text_delta", "contentIndex": 0, "delta": "fixture reply"},
            {"type": "text_end", "contentIndex": 0},
            {"type": "done", "reason": "stop", "usage": USAGE},
        ]
        step = self.server.steps[len(self.server.requests) - 1]
        if step.get("eof"):
            frames.pop()
        payload = [f"data: {json.dumps(frame)}\n\n".encode() for frame in frames]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        if step.get("eof"):
            # Let the final frame's acknowledgement arrive before the peer
            # closes. A declared length lets HTTP signal EOF before that ack.
            self.send_header("Connection", "close")
        else:
            self.send_header("Content-Length", str(sum(map(len, payload))))
        self.end_headers()
        for frame, data in zip(frames, payload, strict=True):
            self.wfile.write(data)
            self.wfile.flush()
            if self.server.pace and frame["type"] != "done":
                received = self.server.acks.get(timeout=5)
                require(received, frame["type"], "frame delivered before next write")

    def do_GET(self):
        scope, _, kind = self.path.rpartition("/")
        require(scope, "/observed", "listener checkpoint route")
        self.server.observed.append(kind)
        self.server.acks.put(kind)
        self.send_response(204)
        self.end_headers()


def tool(tool):
    return {
        "name": tool["name"],
        "description": tool["description"],
        "parameters": tool.get("parameters", tool.get("input_schema")),
    }


def message(entry):
    role = entry["role"]
    timestamp = entry.get("timestamp", entry.get("timestamp_ms"))
    if role == "system":
        return {
            "role": role, "content": entry["content"], "sections": entry.get("sections", {}),
            "added": [tool(t) for t in entry.get("toolsAdded", entry.get("tools_added", []))],
            "removed": entry.get("toolsRemoved", entry.get("tools_removed", [])),
            "fixedTimestamp": timestamp if timestamp in (0, 1, 2) else None,
        }
    if role == "user":
        content = entry["content"]
        return {"role": role, "content": [{"type": "text", "text": content}]
                if isinstance(content, str) else content}
    require(role, "assistant", "fixture message role")
    api = entry["api"]
    if isinstance(api, dict):
        api = api["Custom"]
    elif entry.get("wire") is not None:
        api = entry["wire"]
    return {
        "role": role, "api": api, "provider": entry["provider"], "model": entry["model"],
        "stop": entry.get("stopReason", entry.get("stop_reason")),
        "content": [{"type": block["type"], "text": block["text"]} for block in entry["content"]],
    }


def event(entry):
    kind = EVENTS.get(entry["type"], entry["type"])
    row = [kind]
    if "message" in entry:
        row.append(message(entry["message"]))
    if kind == "message_update":
        stream = entry.get("assistantMessageEvent", entry.get("assistant_event"))
        row.append(stream["type"])
    if kind == "agent_end":
        row.append([message(m) for m in entry.get("new_messages", entry["messages"])])
    return row


def wire(row):
    body = row["body"]
    messages = []
    for value in body["context"]["messages"]:
        entry = {k: v for k, v in value.items() if k not in ("timestamp", "durationMs")}
        if value["timestamp"] in (0, 1, 2):
            entry["timestamp"] = value["timestamp"]
        if entry.get("thinkingLevel") == "off":
            del entry["thinkingLevel"]
        if entry["role"] == "user":
            entry["content"] = message(entry)["content"]
        messages.append(entry)
    return {**row, "body": {**body, "context": {**body["context"], "messages": messages}}}


def compare(case, pi, rust, before=False):
    steps = CASES[case]["steps"]
    if before and case == "proxy-custom":
        steps = steps[:2]
    for observation in (pi, rust):
        if before and "setupError" in observation["trace"]:
            continue
        require(len(observation["requests"]), len(steps), f"{case} sends")
        for request in observation["requests"]:
            require((request["method"], request["path"], request["bearer"]),
                    ("POST", "/api/stream", True), "model peer request")
    if before and case != "dynamic":
        require(rust["trace"]["setupError"],
                "invalid provider configuration: Pi stream proxy model API is not recognized",
                "custom API baseline rejection")
        require(rust["requests"], [], "no model sends")
        return
    left, right = pi["trace"], rust["trace"]
    if before:
        require(right["initial"], [], "missing Rust initial system declaration")
        require(not any(m["role"] == "system" for m in right["rounds"][1]["history"]),
                True, "missing Rust declaration history")
        require([t["name"] for t in rust["requests"][1]["body"]["context"]["messages"][0]["toolsAdded"]],
                ["beta"], "Rust prepends the current tools instead of preserving chronology")
        return
    require([message(m) for m in right["initial"]], [message(m) for m in left["initial"]],
            f"{case} initial history")
    expected_frames = ["start", "text_start", "text_delta", "text_end"] * len(steps)
    require(pi["observed"], expected_frames, f"{case} Pi subscriber checkpoints")
    require(rust["observed"], expected_frames, f"{case} Rust subscriber checkpoints")
    for index, (p, r, step) in enumerate(zip(left["rounds"], right["rounds"], steps, strict=True), 1):
        failed = step.get("eof", False)
        require(r["failed"], failed, f"{case} Rust run {index} status")
        require(p["failed"], failed, f"{case} Pi run {index} status")
        require([event(e) for e in r["events"]], [event(e) for e in p["events"]],
                f"{case} run {index} events")
        expected_history = [message(m) for m in p["history"]]
        if failed:
            # Pi keeps the error assistant in durable state. Rust exposes it
            # in events and rolls back the failed reply.
            error = expected_history.pop()
            require((error["role"], error["stop"], error["api"]),
                    ("assistant", "error", CASES[case]["api"]), "failed assistant identity")
        require([message(m) for m in r["history"]], expected_history,
                f"{case} run {index} history")
    require([wire(r) for r in rust["requests"]], [wire(r) for r in pi["requests"]],
            f"{case} peer request bodies")


def execute(command, input, peer, log):
    peer.requests.clear()
    peer.observed.clear()
    peer.steps = input["case"]["steps"]
    peer.pace = input["pace"]
    run = subprocess.run(
        command, cwd=REPO_ROOT, env=runtime_environment() | {"OPI_PAIRED_AGENT_INPUT": json.dumps(input)},
        capture_output=True, timeout=25,
    )
    log.write_bytes(run.stdout + run.stderr)
    run.check_returncode()
    stdout = run.stdout.decode("utf-8")
    if "AGENT_PAIR " in stdout:
        require(stdout.count("1 passed; 0 failed; 0 ignored;"), 1, "named Rust test count")
        record, = (line.split("AGENT_PAIR ", 1)[1] for line in stdout.splitlines() if "AGENT_PAIR " in line)
    else:
        record = stdout
    return {"trace": json.loads(record), "requests": peer.requests.copy(),
            "observed": peer.observed.copy(), "logSha256": file_hash(log)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--test-binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--before", action="store_true", help="reproduce the two known divergences")
    args = parser.parse_args()
    if args.snapshot.name != "pi-1.6.1" or args.rounds < 1:
        parser.error("expected pi-1.6.1 and a positive round count")
    snapshot = args.snapshot.resolve(strict=True)
    baseline = verify_baseline(snapshot, SOURCES, ())
    binary = args.test_binary.resolve(strict=True)
    digest = file_hash(binary)
    commands = {
        "pi": ["node", str(OBSERVER), str(snapshot.parent)],
        "rust": [str(binary), "--ignored", "--exact", "--nocapture", TEST],
    }
    model_file = REPO_ROOT / DIFFERENTIAL_PATH.parent / "fixtures/agent_stream_proxy/model.json"
    model = json.loads(model_file.read_bytes())
    args.output.mkdir()
    rounds = []
    with ThreadingHTTPServer(("127.0.0.1", 0), Peer) as peer:
        peer.requests = []
        peer.observed = []
        peer.acks = Queue()
        thread = Thread(target=peer.serve_forever, daemon=True)
        thread.start()
        try:
            for number in range(1, args.rounds + 1):
                rows = {}
                for case, scenario in CASES.items():
                    if args.before and case == "pending-and-continue":
                        continue
                    if args.before and case == "proxy-custom":
                        scenario = {**scenario, "steps": scenario["steps"][:2]}
                    input = {
                        "model": {**model, "api": scenario.get("api", model["api"])},
                        "endpoint": f"http://127.0.0.1:{peer.server_port}",
                        "case": scenario,
                        "pace": not args.before,
                    }
                    if scenario.get("registered"):
                        del input["model"]["headers"]
                    rows[case] = {
                        side: execute(command, input, peer, args.output / f"{number}-{case}-{side}.log")
                        for side, command in commands.items()
                    }
                    compare(case, **rows[case], before=args.before)
                rounds.append(rows)
                print(f"round {number}: {len(rows)} paired Agent cases", flush=True)
        finally:
            peer.shutdown()
            thread.join()
    require(file_hash(binary), digest, "immutable Rust binary")
    report = {"baseline": baseline, "candidateSha256": digest, "before": args.before,
              "commands": commands, "rounds": rounds, "runnerSha256": file_hash(Path(__file__)),
              "observerSha256": file_hash(OBSERVER), "modelFixtureSha256": file_hash(model_file)}
    (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
