"""Run S04/S05 against the public Pi 1.6.1 and release Rust SDKs on Linux."""

from __future__ import annotations

import argparse
from contextlib import ExitStack, suppress
import gzip
import itertools
import json
import platform
import signal
import subprocess
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from performance.measure_tool_arguments_q05 import FIXTURE as LONG_FIXTURE, argument_text
from lifecycle.replay_telemetry import require, verify_baseline

POLICY = FIXTURE_DIR / "resource-soak.json"
PEER = DIFFERENTIAL_PATH / "tools/performance/peer_resource_soak.mjs"
PI = DIFFERENTIAL_PATH / "tools/performance/observe_resource_soak.mjs"
TEST = "observe_resource_soak"
RUNTIMES = ("pi", "rust")


class Child:
    def __init__(self, command, name, output, stack):
        self.name = name
        stderr = stack.enter_context((output / f"{name}.stderr").open("x", encoding="utf-8"))
        self.process = subprocess.Popen(
            command, cwd=REPO_ROOT, env=runtime_environment(), stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=stderr, encoding="utf-8",
        )
        stack.callback(self.close)

    def send(self, command=None):
        signal.alarm(120)
        try:
            if command is not None:
                self.process.stdin.write(json.dumps(command) + "\n")
                self.process.stdin.flush()
            for line in self.process.stdout:
                if "SOAK " in line:
                    return json.loads(line.split("SOAK ", 1)[1])
            raise RuntimeError(f"{self.name} exited awaiting {(command or {}).get('op', 'ready')}")
        finally:
            signal.alarm(0)

    def finish(self):
        require(self.send({"op": "finish"}), {"finished": True}, self.name)
        self.process.stdin.close()
        require(self.process.wait(timeout=10), 0, f"{self.name} exit")
        if self.name == "rust":
            require("1 passed; 0 failed" in self.process.stdout.read(), True, TEST)

    def close(self):
        if self.process.poll() is None:
            self.process.kill()
            self.process.wait()
        with suppress(BrokenPipeError):
            self.process.stdin.close()
        self.process.stdout.close()


def check_cleanup(resources, baseline, runtime):
    for field in ("fd", "sockets"):
        if baseline is not None:
            require(resources[field], baseline[field], f"{runtime} {field} baseline")
    field = "sockets" if runtime == "pi" else "tcp_sockets"
    require(resources[field], 0, f"{runtime} transport sockets")
    require(resources["live"], {}, f"{runtime} live request objects")
    if runtime == "pi":
        require(resources["listeners"], 0, "Pi retained abort listeners")
        require(resources["pending"], {}, "Pi scoped native async resources")
        require(resources["gc_passes"] >= 4, True, "GC across independent turns")
    else:
        require(resources["tasks"], 0, "Rust live Tokio tasks")


def expected_summary(command, policy, runtime):
    mode = command["mode"]
    chunks = policy["text_chunks"]
    if mode in ("stop", "unread") and not command["replay"]:
        return {"status": 200, "raw": chunks + 1, "delivery": "abandoned"}
    if mode in ("error", "cancel"):
        return {"status": 418 if mode == "error" else 200, "raw": int(mode == "cancel"),
                "deltas": int(mode == "cancel"), "stop": "error" if mode == "error" else "aborted",
                "usage": [0] * 5, "delivery": "fulfilled-message" if runtime == "pi" else "typed-error"}
    if mode == "long":
        count = (len(command["args"]) + command["slice_chars"] - 1) // command["slice_chars"]
        return {"status": 200, "raw": count + 2, "deltas": count, "stop": "tool_use", "usage": [1, 1, 0, 0, 2],
                "delivery": "success"}
    return {"status": 200, "raw": chunks + 1, "deltas": chunks, "stop": "stop", "usage": [11, 5, 0, 0, 16],
            "delivery": "success"}


def check_pair(row, baselines, policy):
    command = row["command"]
    count = command["count"]
    for runtime in RUNTIMES:
        client = row[runtime]["client"]
        wire = row[runtime]["peer"]
        check_cleanup(client["resources"], baselines.get(runtime), runtime)
        require(client["count"], count, f"{runtime} client count")
        require(client["peak"], min(count, command["concurrency"]), f"{runtime} concurrent calls")
        require(client["witnesses"]["request_callbacks"], count, f"{runtime} callback objects")
        if runtime == "pi":
            require(client["witnesses"]["stream"], count, "Pi stream objects")
            if command["mode"] == "long":
                for marker, number in (("tool_preview", 3), ("tool_snapshot", 3), ("final_arguments", 1)):
                    require(client["witnesses"][marker], number * count, f"Pi {marker} witnesses")
        require(client["sample"], expected_summary(command, policy, runtime), f"{runtime} event and result checks")
        for field, expected in (("requests", count), ("exact_keys", True), ("released", count),
                                ("open", 0), ("sockets", 0), ("faults", []),
                                ("interrupted", count if command["mode"] == "cancel" else 0)):
            require(wire[field], expected, f"{runtime} peer {field}")
        # A cancelled call can return before the peer receives the final
        # disconnect. Keep the peer peak and check release independently.
        require(0 < wire["peak"] <= count, True, "simultaneous peer responses")
    require(row["rust"]["peer"]["wire"], row["pi"]["peer"]["wire"], "actual request body")


def planned(policy, short, long_args, slice_chars):
    cells = list(itertools.product(policy["scenarios"], policy["concurrencies"]))
    for index in range(policy["preflight_rounds"]):
        for mode, concurrency in cells:
            yield "preflight", {"mode": mode, "concurrency": concurrency, "count": concurrency, "replay": True,
                                "key_prefix": f"preflight/{index}/{mode}/{concurrency}"}
    for index, args in enumerate(long_args):
        for trial in range(policy["preflight_rounds"]):
            yield "long", {"mode": "long", "count": 1, "concurrency": 1, "replay": False,
                            "key_prefix": f"long/{index}/{trial}", "args": args, "slice_chars": slice_chars}
    if not short:
        for mode, concurrency in cells:
            per_cell = policy["requests_per_cell"]
            batch_size = policy["requests_per_checkpoint"]
            for offset in range(0, per_cell, batch_size):
                yield "soak", {"mode": mode, "concurrency": concurrency, "count": min(batch_size, per_cell - offset),
                               "key_prefix": f"soak/{mode}/{concurrency}/{offset}", "replay": False}


def run(args):
    output = args.output
    output.mkdir(parents=True, exist_ok=False)
    policy = json.loads(POLICY.read_text(encoding="utf-8"))
    long_policy = json.loads(LONG_FIXTURE.read_text(encoding="utf-8"))
    long_args = argument_text(long_policy)
    sources = ("index", "models", "utils/event-stream", "api/lazy", "api/openai-completions")
    manifest = {
        "pi": verify_baseline(args.snapshot, tuple(f"packages/ai/src/{name}.ts" for name in sources),
                              tuple(("ai", f"{name}.js") for name in sources)),
        "rust_sha256": file_hash(args.rust),
        "rust": subprocess.check_output(["rustc", "-Vv"], text=True).strip(),
        "platform": platform.platform(),
        "short": args.short,
        "policy_sha256": file_hash(POLICY),
        "long_fixture_sha256": file_hash(LONG_FIXTURE),
        "cargo_lock_sha256": file_hash(REPO_ROOT / "Cargo.lock"),
    }
    (output / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    with ExitStack() as stack:
        clients = {
            "pi": Child(["node", "--expose-gc", "--experimental-import-meta-resolve", str(PI),
                         str(args.snapshot.parent)], "pi", output, stack),
            "rust": Child([str(args.rust), "--ignored", "--exact", TEST, "--nocapture", "--test-threads=1"],
                          "rust", output, stack),
        }
        peers = {runtime: Child(["node", str(PEER)], f"peer-{runtime}", output, stack) for runtime in RUNTIMES}
        require(clients["rust"].send(), {"release": True}, "optimized Rust test")
        entry = clients["pi"].send()["entry"]
        require(Path(entry.removeprefix("file://")).resolve(),
                (args.snapshot.parent / "node_modules/@earendil-works/pi-ai/dist/index.js").resolve(), "Pi public import")
        for runtime in RUNTIMES:
            origin = peers[runtime].send()["origin"]
            if runtime == "rust":
                origin = origin.removesuffix("/v1")  # Rust's native OpenAI route appends /v1.
            require(clients[runtime].send({"op": "configure", "origin": origin, **policy}), {"ready": True}, "configure")
        log = stack.enter_context(gzip.open(output / "checkpoints.jsonl.gz", "wt", encoding="utf-8"))

        def observe(phase, command, order):
            row = {"phase": phase, "command": command, "order": order}
            for runtime in order:
                require(peers[runtime].send({**policy, **command, "op": "prepare"}), {"ready": True}, "peer setup")
                client = clients[runtime].send({**command, "op": "sample"})
                peer = peers[runtime].send({"op": "settle", "count": command["count"]})
                row[runtime] = {"client": client, "peer": peer}
                log.write(json.dumps({"partial": runtime, **row}) + "\n")
                log.flush()
            log.write(json.dumps(row) + "\n")
            log.flush()
            return row

        warmup = observe("warmup", {"mode": "normal", "count": 1, "concurrency": 1, "replay": False,
                                    "key_prefix": "warmup"}, RUNTIMES)
        check_pair(warmup, {}, policy)
        baselines = {runtime: clients[runtime].send({"op": "baseline"}) for runtime in RUNTIMES}
        (output / "baselines.json").write_text(json.dumps(baselines, indent=2) + "\n", encoding="utf-8")
        for index, (phase, command) in enumerate(planned(policy, args.short, long_args, long_policy["slice_chars"])):
            order = RUNTIMES if index % 2 == 0 else RUNTIMES[::-1]
            check_pair(observe(phase, command, order), baselines, policy)
            if phase != "soak" or index % 10 == 0:
                print(f"{phase} {command['key_prefix']}: pass", flush=True)
        for child in [*clients.values(), *peers.values()]:
            child.finish()
        (output / "finish.json").write_text(json.dumps({child.name: 0 for child in
            [*clients.values(), *peers.values()]}) + "\n", encoding="utf-8")
    regrade(output)


def regrade(output):
    policy = json.loads(POLICY.read_text(encoding="utf-8"))
    long_policy = json.loads(LONG_FIXTURE.read_text(encoding="utf-8"))
    manifest = json.loads((output / "manifest.json").read_text(encoding="utf-8"))
    require(manifest["policy_sha256"], file_hash(POLICY), "policy seal")
    require(manifest["long_fixture_sha256"], file_hash(LONG_FIXTURE), "long fixture seal")
    require(json.loads((output / "finish.json").read_text(encoding="utf-8")),
            {"pi": 0, "rust": 0, "peer-pi": 0, "peer-rust": 0}, "observer and peer exits")
    baselines = json.loads((output / "baselines.json").read_text(encoding="utf-8"))
    expected = [("warmup", {"mode": "normal", "count": 1, "concurrency": 1, "replay": False, "key_prefix": "warmup"}),
                *planned(policy, manifest["short"], argument_text(long_policy), long_policy["slice_chars"])]
    count = 0
    cells = {}
    peaks = {runtime: {} for runtime in RUNTIMES}
    with gzip.open(output / "checkpoints.jsonl.gz", "rt", encoding="utf-8") as stream:
        for line in stream:
            row = json.loads(line)
            if "partial" in row:
                continue
            require((row["phase"], row["command"]), expected[count], "complete checkpoint identity")
            check_pair(row, baselines if row["phase"] != "warmup" else {}, policy)
            if row["phase"] == "soak":
                command = row["command"]
                key = f"{command['mode']}/{command['concurrency']}"
                cells[key] = cells.get(key, 0) + command["count"]
                for runtime in RUNTIMES:
                    peer = row[runtime]["peer"]
                    peaks[runtime][key] = max(peaks[runtime].get(key, 0), peer["peak"])
            count += 1
    require(count, len(expected), "complete checkpoint count")
    (output / "result.json").write_text(json.dumps({"checkpoint_pairs": count, "lifecycle_requests_per_cell_per_runtime": cells,
                                                   "total_soak_requests_per_runtime": sum(cells.values()),
                                                   "peer_response_peaks": peaks,
                                                   "result": "preflight-pass" if manifest["short"] else "pass"}, indent=2) + "\n")


def timeout(_sig, _frame):
    raise TimeoutError("resource observer did not respond within 120 seconds")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--snapshot", type=Path)
    parser.add_argument("--rust", type=Path)
    parser.add_argument("--short", action="store_true")
    parser.add_argument("--regrade", action="store_true")
    args = parser.parse_args()
    if not hasattr(signal, "SIGALRM"):
        parser.error("resource soak requires a host with SIGALRM")
    signal.signal(signal.SIGALRM, timeout)
    if args.regrade:
        regrade(args.output)
    else:
        run(args)
