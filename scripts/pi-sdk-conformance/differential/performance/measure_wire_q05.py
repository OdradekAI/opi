"""Replay and score the Pi 1.6.1 public chat protocols against a Rust release."""

from __future__ import annotations

import argparse
from contextlib import ExitStack, suppress
import json
import math
import os
from pathlib import Path
import platform
import signal
import subprocess
import time
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from performance.measure_faux_q05 import process_clock, score_pairs, validate_batch, write_json
from lifecycle.replay_telemetry import require, verify_baseline
from performance.wire_q05_compare import compare


HERE = Path(__file__).resolve().parents[1]
FIXTURE = FIXTURE_DIR / "wire-q05.json"
PEER = HERE / "tools/performance/peer_wire_q05.mjs"
OBSERVER = HERE / "tools/performance/observe_wire_q05.mjs"
TEST = "observe_wire_q05"
PREFIX = "WIRE_Q05 "
TLS = REPO_ROOT / "crates/opi-ai/tests/fixtures/adc-external"
EVENTS = ("start", "text_start", "text_delta", "text_end", "tool_call_start", "tool_call_delta",
          "tool_call_end", "done", "error")


def timeout(_number, _frame):
    raise TimeoutError("Q05 child did not respond within 45 seconds")


class Child:
    def __init__(self, name, command, cpu, output, stack, *, env=None):
        self.name = name
        self.command = ["taskset", "--cpu-list", str(cpu), *command]
        stderr = stack.enter_context((output / f"{name}.stderr").open("x", encoding="utf-8"))
        self.process = subprocess.Popen(
            self.command, cwd=REPO_ROOT, env=runtime_environment() | {"AWS_MAX_ATTEMPTS": "1"} | (env or {}),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=stderr, encoding="utf-8",
        )
        stack.callback(self.close)
        self.clock = process_clock(self.process.pid)
        self.step = math.ceil(time.clock_getres(self.clock) * 1e9)

    def exchange(self, command=None):
        signal.alarm(45)
        try:
            if command is not None:
                self.process.stdin.write(json.dumps(command) + "\n")
                self.process.stdin.flush()
            for line in self.process.stdout:
                marker = line.find(PREFIX)
                if marker >= 0:
                    return json.loads(line[marker + len(PREFIX):])
            raise EOFError("child exited")
        except (TimeoutError, EOFError, BrokenPipeError) as error:
            raise ValueError(f"{self.name} awaiting {(command or {}).get('op', 'ready')}: {error}") from error
        finally:
            signal.alarm(0)

    def finish(self):
        require(self.exchange({"op": "finish"}), {"finished": True}, f"{self.name} finished")
        self.process.stdin.close()
        try:
            require(self.process.wait(timeout=10), 0, f"{self.name} exit")
        except subprocess.TimeoutExpired as error:
            raise ValueError(f"{self.name} failed to exit after acknowledging finish") from error
        if self.name == "rust":
            require("1 passed; 0 failed" in self.process.stdout.read(), True, "Rust test executed")

    def close(self):
        if self.process.poll() is None:
            self.process.kill()
            self.process.wait()
        # A child that exited during a write can leave buffered input behind.
        # Closing the pipe must preserve the already reported child failure.
        with suppress(BrokenPipeError):
            self.process.stdin.close()
        self.process.stdout.close()


def observe(peer, client, fixture, workload, concurrency, requests, trace):
    parameters = {"workload": workload, "concurrency": concurrency, "requests": requests, "trace": trace}
    chunks = fixture["chunks"] if workload == "text" else fixture["chunks"][:1]
    require(peer.exchange({"op": "prepare", **parameters, "route": fixture["route"], "chunks": chunks}),
            {"prepared": True}, "peer ready")
    require(client.exchange({"op": "prepare", **parameters}), {"prepared": True}, "consumer ready")
    before = time.clock_gettime_ns(client.clock)
    interval = client.exchange({"op": "run"})
    elapsed = time.clock_gettime_ns(client.clock) - before
    samples = client.exchange({"op": "samples"})
    wire = peer.exchange({"op": "observed"})
    return {**interval, **samples, "cpu_ns": elapsed, "peer": wire}


def signature(events):
    value = 0
    for kind, *_ in events:
        value = (value * 31 + EVENTS.index(kind) + 1) & 0xFFFFFFFF
    return value


def checked_peer(raw, route, workload, requests):
    wire = raw["peer"]
    ws = route.get("transport") == "websocket"
    endpoint = f"upgrade GET {route['path']}" if ws else f"http POST {route['path']}"
    require(wire["faults"], [], "peer decoder failures")
    require(wire["requests"], requests, "actual model request count, including retries/fallbacks")
    require(wire["routes"], {endpoint: requests}, "actual request methods and paths")
    if route.get("http2"):
        require(wire.get("http2"), requests, "TLS ALPN HTTP/2 requests")
    require(wire["upgrades"], requests if ws else 0, "sessionless WS upgrades")
    require(wire["released"], requests if workload == "cancel" or ws else 0, "peer-observed release count")
    require(wire["open"], 0, "no held requests before the next batch")


def append(file, record):
    file.write(json.dumps(record, separators=(",", ":")) + "\n")
    file.flush()


def route_fixture(policy, route, origin):
    seed = policy["text_pattern"]
    count, width = policy["text_chars"], policy["text_chunk_chars"]
    text = (seed * math.ceil(count / len(seed)))[:count]
    chunks = [text[index:index + width] for index in range(0, count, width)]
    require(all(chunk.isascii() and len(chunk) == width for chunk in chunks), True, "fixed text chunks")
    claims = "eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdC1xMDUifX0"
    key = f"fixture.{claims}.fixture" if route["auth"] == "codex" else "q05-synthetic-key"
    return {
        "route": route | {"base": origin + route["suffix"], "key": key},
        "prompt": policy["prompt"], "max_tokens": policy["max_tokens"], "text": text,
        "chunks": chunks, "first_chunk": chunks[0],
        "transport": route.get("transport", "sse"), "cancel_on_start": route.get("cancel_on_start", False),
    }


def preflight(observers, peer, fixture, settings, log, capture_only):
    if capture_only:
        workloads, concurrencies, rounds = settings["modes"], [1], 1
    else:
        workloads, concurrencies, rounds = settings["modes"], settings["concurrencies"], settings["preflight_rounds"]
    signatures = {}
    for workload in workloads:
        for concurrency in concurrencies:
            for index in range(rounds):
                row = {"workload": workload, "concurrency": concurrency, "round": index}
                for name, client in observers.items():
                    row[name] = observe(peer, client, fixture, workload, concurrency, concurrency, True)
                append(log, row)
                if not capture_only:
                    check_preflight(row, fixture)
                    group = signatures.setdefault((workload, concurrency), {})
                    for name in observers:
                        observed = set(row[name]["signatures"])
                        require(len(observed), 1, "ordered event signature per runtime")
                        value, = observed
                        require(group.setdefault(name, value), value, "ordered event signature across repeats")
    return signatures


def check_preflight(row, fixture):
    # Compare complete consumer-visible traces before admitting a scored batch.
    for name in ("pi", "rust"):
        raw = row[name]
        checked_peer(raw, fixture["route"], row["workload"], row["concurrency"])
        require(len(raw["traces"]), row["concurrency"], f"{name} trace count")
        require(raw["signatures"], [signature(trace["events"]) for trace in raw["traces"]], f"{name} signatures")
    compare(row, fixture)


def score_rows(rows, signatures, policy, clocks, route):
    scores = []
    require(len(rows), len(signatures) * (policy["warmup_batches"] + policy["paired_batches"]),
            "total batch count")
    for (workload, concurrency), expected in signatures.items():
        subset = [row for row in rows if (row["workload"], row["concurrency"]) == (workload, concurrency)]
        count = policy["warmup_batches"] + policy["paired_batches"]
        require(len(subset), count, "warm-up and scored batch count")
        for index, row in enumerate(subset):
            require((row["index"], row["order"], row["warmup"]),
                    (index, order(index), index < policy["warmup_batches"]), "alternating pair identity")
            for name in ("pi", "rust"):
                checked_peer(row[name], route, workload, policy["requests_per_batch"])
                require(row[name]["traces"], [], "no trace retention during scoring")
                require(row[name]["signatures"], [expected[name]] * policy["requests_per_batch"], "timed event signature")
                validate_batch(row[name], policy["requests_per_batch"], clocks["wall"],
                               clocks[name], policy["clock_units_minimum"])
        scores.append({"workload": workload, "concurrency": concurrency,
                       "metrics": score_pairs([row for row in subset if not row["warmup"]], policy)})
    return scores


def order(index):
    return ["pi", "rust"] if index % 2 == 0 else ["rust", "pi"]


def measure(observers, peer, fixture, settings, signatures, clocks, log):
    rows = []
    for (workload, concurrency), expected in signatures.items():
        for index in range(settings["warmup_batches"] + settings["paired_batches"]):
            row = {"workload": workload, "concurrency": concurrency, "index": index,
                   "order": order(index), "warmup": index < settings["warmup_batches"]}
            for name in row["order"]:
                row[name] = observe(peer, observers[name], fixture, workload, concurrency, settings["requests_per_batch"], False)
            append(log, row)
            for name in observers:
                checked_peer(row[name], fixture["route"], workload, settings["requests_per_batch"])
                require(row[name]["signatures"], [expected[name]] * settings["requests_per_batch"], "timed order")
            rows.append(row)
        print(f"Recorded {settings['paired_batches']} scored pairs for {workload} x{concurrency}", flush=True)
    return score_rows(rows, signatures, settings, clocks, fixture["route"])


def regrade(output, policy):
    settings = policy["scoring"]
    observed = {}
    for path in sorted(output.glob("*/score.json")):
        out = path.parent
        run = json.loads((out / "run.json").read_text(encoding="utf-8"))
        require(run["policy_sha256"], file_hash(FIXTURE), "scoring policy pin")
        with (out / "preflight.jsonl").open(encoding="utf-8") as log:
            preflight_rows = [json.loads(line) for line in log]
        expected_groups = [(workload, concurrency, index) for workload in settings["modes"]
                           for concurrency in settings["concurrencies"] for index in range(settings["preflight_rounds"])]
        require([(row["workload"], row["concurrency"], row["round"]) for row in preflight_rows], expected_groups,
                "preflight workload and repetition coverage")
        signatures = {}
        for row in preflight_rows:
            check_preflight(row, run["fixture"])
            key = row["workload"], row["concurrency"]
            group = signatures.setdefault(key, {})
            for name in ("pi", "rust"):
                value = row[name]["signatures"][0]
                require(row[name]["signatures"], [value] * row["concurrency"], "paired preflight signatures")
                require(group.setdefault(name, value), value, "paired preflight repeats")
        with (out / "batches.jsonl").open(encoding="utf-8") as log:
            rows = [json.loads(line) for line in log]
        result = score_rows(rows, signatures, settings, run["clocks_ns"], run["fixture"]["route"])
        require(result, json.loads(path.read_text(encoding="utf-8")), "original paired score")
        observed[out.name] = sum(not metric["pass"] for group in result for metric in group["metrics"].values())
    require(bool(observed), True, "measured protocols for regrade")
    return observed


def run_route(args, output, policy, route):
    settings = policy["scoring"]
    with ExitStack() as stack:
        install = str(args.snapshot.parent)
        tls = route.get("http2", False)
        peer_options = [str(TLS / name) for name in ("server.pem", "server.key")] if tls else []
        peer = Child("peer", ["node", str(PEER), install, *peer_options], args.peer_cpu, output, stack)
        origin = peer.exchange()["origin"]
        fixture = route_fixture(policy, route, origin)
        if tls:
            fixture["route"]["tls_root"] = str(TLS / "ca.pem")
        rust_base = origin + route.get("rust_suffix", route["suffix"])
        observers = {
            "pi": Child("pi", ["node", str(OBSERVER), install], args.cpu, output, stack,
                        env={"NODE_EXTRA_CA_CERTS": str(TLS / "ca.pem")} if tls else None),
            "rust": Child("rust", [str(args.rust), TEST, "--exact", "--ignored", "--nocapture"], args.cpu, output, stack),
        }
        clocks = {"wall": math.ceil(time.clock_getres(time.CLOCK_MONOTONIC) * 1e9)}
        for name, observer in observers.items():
            settings_for_runtime = fixture if name == "pi" else fixture | {"route": fixture["route"] | {"base": rust_base}}
            require(observer.exchange(settings_for_runtime), {"ready": True}, f"{name} initialization")
            clocks[name] = observer.step
        write_json(output / "run.json", {
            "fixture": fixture, "rust_base": rust_base, "clocks_ns": clocks, "executable": str(args.rust),
            "executable_sha256": file_hash(args.rust), "policy_sha256": file_hash(FIXTURE),
            "commands": {child.name: child.command for child in [peer, *observers.values()]},
            **({"tls_sha256": {name: file_hash(TLS / name) for name in ("ca.pem", "server.pem", "server.key")}}
               if tls else {}),
        })
        with (output / "preflight.jsonl").open("x", encoding="utf-8") as log:
            signatures = preflight(observers, peer, fixture, settings, log, args.capture_only)
        if not (args.capture_only or args.preflight_only):
            with (output / "batches.jsonl").open("x", encoding="utf-8") as log:
                scores = measure(observers, peer, fixture, settings, signatures, clocks, log)
            write_json(output / "score.json", scores)
        for child in [*observers.values(), peer]:
            child.finish()
    return signatures


def baseline(snapshot, policy):
    units = sorted({f"api/{route['api']}" for route in policy["routes"].values()})
    units += ["index", "models", "utils/transcript"]
    proof = verify_baseline(snapshot, [f"packages/ai/src/{name}.ts" for name in units],
                            [("ai", f"{name}.js") for name in units])
    require(proof["node"], "v24.13.0", "locked Node runtime")
    peer_install = snapshot.parent / "node_modules/ws"
    proof["peer_ws"] = {name: file_hash(peer_install / name)
                        for name in ("package.json", "wrapper.mjs", "lib/websocket.js", "lib/websocket-server.js",
                                     "lib/receiver.js", "lib/sender.js")}
    return proof


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path)
    parser.add_argument("--rust", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--regrade", type=Path)
    parser.add_argument("--cpu", type=int, default=4)
    parser.add_argument("--peer-cpu", type=int, default=8)
    parser.add_argument("--protocol", action="append")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--preflight-only", action="store_true")
    modes.add_argument("--capture-only", action="store_true")
    args = parser.parse_args()
    policy = json.loads(FIXTURE.read_text(encoding="utf-8"))
    if args.regrade is not None:
        print(json.dumps(regrade(args.regrade, policy), indent=2))
        return 0
    if not (args.snapshot and args.rust and args.output):
        parser.error("measurements need --snapshot, --rust and --output")
    if platform.system() != "Linux":
        parser.error("Q05 requires Linux process CPU clocks")
    labels = args.protocol or list(policy["routes"])
    routes = policy["routes"] | {"bedrock-http2": policy["routes"]["bedrock-converse-stream"] | {"http2": True}}
    if set(labels) - routes.keys() or len(set(labels)) != len(labels):
        parser.error("protocol names must be unique entries in the Q05 fixture")
    args.output.mkdir()
    write_json(args.output / "environment.json", {"platform": platform.platform(), "baseline": baseline(args.snapshot, policy)})
    controller_cpus = os.sched_getaffinity(0) - {args.cpu, args.peer_cpu, args.cpu ^ 1, args.peer_cpu ^ 1}
    os.sched_setaffinity(0, controller_cpus)
    signal.signal(signal.SIGALRM, timeout)
    failures = {}
    over_budget = {}
    for label in labels:
        output = args.output / label
        output.mkdir()
        print(f"Replaying {label}", flush=True)
        try:
            run_route(args, output, policy, routes[label])
            if not (args.capture_only or args.preflight_only):
                scores = json.loads((output / "score.json").read_text(encoding="utf-8"))
                over_budget[label] = sum(not metric["pass"] for group in scores for metric in group["metrics"].values())
                print(f"{label}: {48 - over_budget[label]}/48 metric bounds met", flush=True)
        except (ValueError, AssertionError) as error:
            failures[label] = str(error)
            print(f"{label}: {error}", flush=True)
    write_json(args.output / "failures.json", failures)
    write_json(args.output / "over-budget.json", over_budget)
    return 2 if failures else int(any(over_budget.values()))


if __name__ == "__main__":
    raise SystemExit(main())
