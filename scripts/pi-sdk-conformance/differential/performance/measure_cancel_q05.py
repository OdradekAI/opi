"""Measure cancellation until release of an armed Faux timer or an active SSE socket."""

from __future__ import annotations

import argparse
import json
import math
import os
import platform
import random
import signal
import statistics
import subprocess
import time
from contextlib import ExitStack
from datetime import datetime, timezone
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from performance.measure_faux_q05 import nearest_rank, timed_out, write_json
from hosts.replay_faux import DIST, SOURCES
from lifecycle.replay_telemetry import require, verify_baseline


POLICY = FIXTURE_DIR / "cancel-q05.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/performance/observe_cancel_q05.mjs"
RUST_TEST = REPO_ROOT / "crates/opi-ai/tests/cancel_q05.rs"
WIRE = "openai_chat_sse"
FAUX = "faux_factory"
RUNTIMES = ("pi", "rust")
PREFIX = "CANCEL_Q05 "
INPUTS = (POLICY, OBSERVER, RUST_TEST, RUST_TEST.with_suffix("") / "wire.rs", Path(__file__).resolve())


def expected_trace(fixture, scenario, runtime):
    wire = scenario == WIRE
    pi = runtime == "pi"
    prefix = fixture["prefix"]
    events = [] if not wire else [["start"], ["text_start", 0], ["text_delta", 0, prefix],
                                  ["text_end", 0, prefix]]
    prompt = fixture["prompt"]
    return {
        "response_status": 200, "events": [*events, ["error", "aborted"]], "eof": True,
        "delivery": "fulfilled-message" if pi else "typed-Cancelled", "stop": "aborted",
        "api": ("openai-completions" if pi else "OpenAi") if wire else (
            "faux:q05-cancel" if pi else {"Custom": "faux:q05-cancel"}),
        "provider": "openai" if wire else "faux", "model": "gpt-4o" if wire else "faux-1",
        "response_id": "cancel-q05" if wire else None,
        "text": [prefix] if wire else [], "usage": [0] * 5, "cost": [0] * 5,
        # The wire sends no usage. Rust retains the unknown total, while Pi
        # exposes the zero-initialized total. Faux reports a real zero estimate.
        "raw_total_tokens": None if wire and not pi else 0,
        "error": "cancelled" if wire and not pi else "Request was aborted",
        "wire": None if not wire else {
            "method": "POST", "path": "/v1/chat/completions",
            "authorization": "Bearer " + fixture["api_key"],
            "body": {
                "model": "gpt-4o", "messages": [{"role": "user", "content": (
                    [{"type": "text", "text": prompt}] if pi else prompt
                )}], "stream": True, "stream_options": {"include_usage": True},
                "store": False, "max_completion_tokens": fixture["max_tokens"],
            },
        },
    }


def validate_batch(raw, policy, scenario, runtime, requests, trace, clock_ns):
    label = f"{runtime} {scenario}"
    require(len(raw["latencies_ns"]), requests, label + " sample count")
    require(all(type(ns) is int and ns >= clock_ns * policy["clock_units_minimum"]
                for ns in raw["latencies_ns"]), True, label + " clock resolution")
    terminal, result = (raw[key] for key in ("release_before_terminal", "release_before_result"))
    require(0 <= terminal <= result <= requests, True, label + " release order counts")
    if scenario == FAUX:
        require((terminal, result), (requests, requests), label + " timer release before error")
    expected = [expected_trace(policy, scenario, runtime)] * requests if trace else []
    require(raw["traces"], expected, label + " request, events, EOF, result and usage")


def score_pairs(rows, policy):
    count = policy["paired_batches"]
    if len(rows) != count or count < 30 or policy["requests_per_batch"] < 1000:
        raise ValueError("Q05 requires at least 30 pairs and 1,000 samples per batch")
    if any(len(row[label]["latencies_ns"]) != policy["requests_per_batch"]
           for row in rows for label in RUNTIMES):
        raise ValueError("incomplete cancellation samples")
    batch_p99 = {label: [nearest_rank(row[label]["latencies_ns"], 0.99) for row in rows]
                 for label in RUNTIMES}
    pooled = {label: [ns for row in rows for ns in row[label]["latencies_ns"]] for label in RUNTIMES}
    pooled_p99 = {label: nearest_rank(times, 0.99) for label, times in pooled.items()}
    maximum = {label: max(times) for label, times in pooled.items()}
    limit = max(policy["p99_floor_ns"], pooled_p99["pi"] * policy["pi_multiplier"])
    randomizer = random.Random(policy["bootstrap_seed"])
    margins = []
    for _ in range(policy["bootstrap_resamples"]):
        draw = randomizer.choices(range(count), k=count)
        pi, rust = (statistics.mean(batch_p99[label][i] for i in draw) for label in RUNTIMES)
        margins.append(rust - max(policy["p99_floor_ns"], pi * policy["pi_multiplier"]))
    upper = nearest_rank(margins, policy["confidence"])
    return {
        "samples_per_runtime": len(pooled["pi"]), "pooled_p99_ns": pooled_p99, "max_ns": maximum,
        "release_before_terminal": {label: sum(row[label]["release_before_terminal"] for row in rows)
                                    for label in RUNTIMES},
        "release_before_result": {label: sum(row[label]["release_before_result"] for row in rows)
                                  for label in RUNTIMES},
        "p99_limit_ns": limit, "paired_p99_margin_upper_95_ns": upper,
        "single_sample_limit_ns": policy["single_sample_limit_ns"],
        "pass": pooled_p99["rust"] <= limit and upper <= 0 and maximum["rust"] <= policy["single_sample_limit_ns"],
    }


class Observer:
    def __init__(self, label, command, cpu, path, stack):
        self.label = label
        self.command = ["taskset", "--cpu-list", str(cpu), *command]
        stderr = stack.enter_context(path.with_name(path.name + "-" + label + ".stderr").open("x", encoding="utf-8"))
        self.process = subprocess.Popen(
            self.command, cwd=REPO_ROOT, env=runtime_environment(), stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=stderr, encoding="utf-8",
        )
        stack.callback(self.close)

    def exchange(self, command):
        signal.alarm(45)
        operation = command.get("op", "fixture")
        try:
            self.process.stdin.write(json.dumps(command) + "\n")
            self.process.stdin.flush()
            for line in self.process.stdout:
                marker = line.find(PREFIX)
                if marker >= 0:
                    return json.loads(line[marker + len(PREFIX):])
            raise ValueError(f"{self.label} exited before replying to {operation}")
        except TimeoutError as error:
            raise TimeoutError(f"{self.label} awaiting {operation}: {error}") from error
        finally:
            signal.alarm(0)

    def finish(self):
        require(self.exchange({"op": "finish"}), {"finished": True}, self.label + " acknowledgment")
        require(self.process.wait(timeout=15), 0, self.label + " exit code")
        if self.label == "rust":
            require("1 passed; 0 failed" in self.process.stdout.read(), True, "Rust observer executed")

    def close(self):
        if self.process.poll() is None:
            self.process.kill()
            self.process.wait()
        self.process.stdin.close()
        self.process.stdout.close()


def write_row(stream, row):
    stream.write(json.dumps(row, separators=(",", ":")) + "\n")
    stream.flush()


def observe_batch(observers, order, scenario, concurrency, requests, trace, index, warmup):
    command = {"op": "batch", "scenario": scenario, "concurrency": concurrency, "requests": requests, "trace": trace}
    row = {"scenario": scenario, "concurrency": concurrency, "index": index, "warmup": warmup, "order": list(order)}
    for label in order:
        row[label] = observers[label].exchange(command)
    return row


def order(index):
    return RUNTIMES if index % 2 == 0 else RUNTIMES[::-1]


def validate_rows(rows, policy, scenarios, clock_ns, preflight=False):
    warmups = 0 if preflight else policy["warmup_batches"]
    count = policy["preflight_rounds"] if preflight else warmups + policy["paired_batches"]
    plan = [(scenario, concurrency, index) for scenario in scenarios
            for concurrency in policy["concurrencies"] for index in range(count)]
    require(len(rows), len(plan), "recorded pair count")
    for row, (scenario, concurrency, index) in zip(rows, plan, strict=True):
        require((row["scenario"], row["concurrency"], row["index"]), (scenario, concurrency, index), "pair identity")
        require(row["order"], list(order(index)), "alternating execution order")
        require(row["warmup"], index < warmups, "warmup marker")
        requests = concurrency if preflight else policy["requests_per_batch"]
        for label in RUNTIMES:
            validate_batch(row[label], policy, scenario, label, requests, preflight, clock_ns)


def score(output):
    run = json.loads((output / "run.json").read_text(encoding="utf-8"))
    policy = run["policy"]
    require(policy, json.loads(POLICY.read_text(encoding="utf-8")), "frozen policy")
    scenarios = run["scenarios"]
    def rows_from(filename):
        with (output / filename).open(encoding="utf-8") as stream:
            return [json.loads(line) for line in stream]

    validate_rows(rows_from("preflight.jsonl"), policy, scenarios, run["clock_resolution_ns"], preflight=True)
    rows = rows_from("batches.jsonl")
    validate_rows(rows, policy, scenarios, run["clock_resolution_ns"])
    groups = []
    for scenario in scenarios:
        for concurrency in policy["concurrencies"]:
            group = [row for row in rows if row["scenario"] == scenario and row["concurrency"] == concurrency]
            scored = score_pairs([row for row in group if not row["warmup"]], policy)
            warmup_max = {label: max(ns for row in group if row["warmup"] for ns in row[label]["latencies_ns"])
                          for label in RUNTIMES}
            scored["warmup_max_ns"] = warmup_max
            scored["pass"] = scored["pass"] and warmup_max["rust"] <= policy["single_sample_limit_ns"]
            groups.append({"scenario": scenario, "concurrency": concurrency, **scored})
    return {"pass": all(group["pass"] for group in groups), "combinations": groups}


def run(args):
    if platform.system() != "Linux":
        raise ValueError("the paired measurement uses Linux CPU affinity and its monotonic clock")
    cpu = args.cpu
    allowed = os.sched_getaffinity(0)
    if cpu not in allowed or len(allowed) < 2:
        raise ValueError("choose an allowed CPU with a second CPU available to the controller")
    os.sched_setaffinity(0, allowed - {cpu})
    policy = json.loads(POLICY.read_text(encoding="utf-8"))
    scenarios = [args.scenario] if args.scenario else list(policy["profiles"])
    binaries = {FAUX: args.rust_core, WIRE: args.rust_chat}
    if any(binaries[scenario] is None for scenario in scenarios):
        raise ValueError("supply the selected Rust release executable or both executables for a full run")
    snapshot = args.snapshot.resolve(strict=True)
    baseline = verify_baseline(snapshot, (*SOURCES, "packages/ai/src/api/openai-completions.ts"),
                               (*DIST, ("ai", "api/openai-completions.js")))
    require(baseline["node"], policy["node"], "locked Node version")
    output = args.output.resolve()
    output.mkdir()
    signal.signal(signal.SIGALRM, timed_out)
    clock_ns = math.ceil(time.clock_getres(time.CLOCK_MONOTONIC) * 1e9)
    candidates = {scenario: binaries[scenario].resolve(strict=True) for scenario in scenarios}
    write_json(output / "run.json", {
        "started_utc": datetime.now(timezone.utc).isoformat(), "platform": platform.platform(),
        "cpu": cpu, "controller_affinity": sorted(os.sched_getaffinity(0)), "before_load": os.getloadavg(),
        "clock_resolution_ns": clock_ns, "pi_release": baseline, "scenarios": scenarios,
        "policy": policy, "cargo_lock_sha256": file_hash(REPO_ROOT / "Cargo.lock"),
        "rust": {scenario: {"executable": str(path), "sha256": file_hash(path),
                            "selected_features": policy["profiles"][scenario]}
                 for scenario, path in candidates.items()},
        "inputs_sha256": {str(path.relative_to(REPO_ROOT)): file_hash(path) for path in INPUTS},
    })
    with ExitStack() as stack, (output / "preflight.jsonl").open("x", encoding="utf-8") as preflight:
        processes = {}
        for scenario, candidate in candidates.items():
            observers = {
                "pi": Observer("pi", ["node", "--experimental-import-meta-resolve", str(OBSERVER), str(snapshot)],
                               cpu, output / scenario, stack),
                "rust": Observer("rust", [str(candidate), "observe_cancel_q05", "--ignored", "--exact", "--nocapture"],
                                 cpu, output / scenario, stack),
            }
            ready = {label: observer.exchange(policy) for label, observer in observers.items()}
            for state in ready.values():
                require(state["ready"], True, "observer initialization")
            require(ready["rust"]["debug_assertions"], False, "Rust release build")
            require(ready["rust"][WIRE], scenario == WIRE, "isolated Rust feature profile")
            write_json(output / f"{scenario}-observers.json", {"ready": ready, "commands": {
                label: observer.command for label, observer in observers.items()
            }})
            processes[scenario] = observers
            for concurrency in policy["concurrencies"]:
                for index in range(policy["preflight_rounds"]):
                    row = observe_batch(observers, order(index), scenario, concurrency, concurrency, True, index, False)
                    write_row(preflight, row)
                    for label in RUNTIMES:
                        validate_batch(row[label], policy, scenario, label, concurrency, True, clock_ns)
            print(f"{scenario}: request and cancellation preflight passed.", flush=True)
        if not args.preflight_only:
            with (output / "batches.jsonl").open("x", encoding="utf-8") as batches:
                warmups = policy["warmup_batches"]
                for scenario, observers in processes.items():
                    for concurrency in policy["concurrencies"]:
                        for index in range(warmups + policy["paired_batches"]):
                            requests = policy["requests_per_batch"]
                            row = observe_batch(observers, order(index), scenario, concurrency, requests, False,
                                                index, index < warmups)
                            write_row(batches, row)
                            for label in RUNTIMES:
                                validate_batch(row[label], policy, scenario, label, requests, False, clock_ns)
                        print(f"{scenario} x{concurrency}: {policy['paired_batches']} pairs recorded.", flush=True)
        for observers in processes.values():
            for observer in observers.values():
                observer.finish()
    if args.preflight_only:
        return 0
    scored = score(output)
    write_json(output / "score.json", scored)
    print("Cancellation Q05 passed." if scored["pass"] else "Cancellation Q05 did not meet the budget.", flush=True)
    return 0 if scored["pass"] else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path)
    parser.add_argument("--rust-core", type=Path)
    parser.add_argument("--rust-chat", type=Path)
    parser.add_argument("--scenario", choices=(FAUX, WIRE))
    parser.add_argument("--cpu", type=int)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--preflight-only", action="store_true")
    parser.add_argument("--regrade", type=Path)
    args = parser.parse_args()
    try:
        if args.regrade:
            scored = score(args.regrade)
            require(scored, json.loads((args.regrade / "score.json").read_text(encoding="utf-8")), "regrade")
            print(json.dumps(scored, indent=2))
            return 0 if scored["pass"] else 1
        if None in (args.snapshot, args.cpu, args.output):
            parser.error("--snapshot, --cpu, and --output are required for live runs")
        return run(args)
    except (ValueError, KeyError, OSError, TimeoutError, subprocess.SubprocessError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    raise SystemExit(main())
