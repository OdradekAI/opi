"""Score the frozen local Faux Q05 workload using two public SDK consumers."""

from __future__ import annotations

import argparse
import ctypes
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
from decimal import Decimal
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from hosts.replay_faux import DIST, SOURCES
from lifecycle.replay_telemetry import require, verify_baseline


POLICY = FIXTURE_DIR / "faux-q05.json"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/performance/observe_faux_q05.mjs"
RUST_OBSERVER = REPO_ROOT / "crates/opi-ai/tests/test_support/faux_q05.rs"
TEST = "faux_q05::observe_faux_q05"
PREFIX = "FAUX_Q05 "
METRICS = ("p95_ns", "p99_ns", "cpu_ns_per_request", "requests_per_second")


def write_json(path, value):
    with path.open("x", encoding="utf-8") as handle:
        json.dump(value, handle, indent=2, allow_nan=False)
        handle.write("\n")


def nearest_rank(values, quantile):
    return sorted(values)[math.ceil(len(values) * Decimal(str(quantile))) - 1]


def workload(policy):
    text = policy["text_pattern"] * policy["text_repetitions"]
    require(len(text), 1000, "fixture character count")
    require(text.isascii(), True, "same UTF-8 and UTF-16 chunk boundaries")
    return {"prompt": policy["prompt"], "text": text, "token_size": policy["token_size"]}


def expected_trace(fixture, mode):
    text = fixture["text"]
    size = fixture["token_size"] * 4
    incoming = math.ceil(len("user:" + fixture["prompt"]) / 4)
    outgoing = math.ceil(len(text) / 4)
    message = {
        "text": text, "reason": "stop", "api": "faux:q05", "provider": "faux", "model": "faux-1",
        "usage": [incoming, outgoing, 0, 0, incoming + outgoing], "cost": [0] * 5,
    }
    events = []
    if mode == "stream":
        events = [["start"], ["text_start", 0]]
        events.extend(["text_delta", 0, text[i:i + size]] for i in range(0, len(text), size))
        events.extend([["text_end", 0, text], ["done", "stop", message]])
    return {"events": events, "result": message}


def validate_batch(raw, requests, wall_step, cpu_step, clock_units):
    samples = raw["latencies_ns"]
    require(len(samples), requests, "number of completed requests")
    require(all(type(value) is int and value >= wall_step * clock_units for value in samples),
            True, "per-request clock resolution")
    require(raw["wall_ns"] >= wall_step * clock_units, True, "batch wall clock resolution")
    require(raw["cpu_ns"] >= cpu_step * clock_units, True, "batch process CPU clock resolution")


def batch_metrics(raw):
    times = raw["latencies_ns"]
    return (
        nearest_rank(times, 0.95), nearest_rank(times, 0.99),
        raw["cpu_ns"] / len(times), len(times) * 1e9 / raw["wall_ns"],
    )


def score_pairs(rows, policy):
    """Bootstrap equal-weight batch statistics, drawing each Pi/Rust pair together."""
    count = policy["paired_batches"]
    if len(rows) != count or count < 30:
        raise ValueError("an incomplete Q05 pair set cannot be scored")
    pi = [batch_metrics(row["pi"]) for row in rows]
    rust = [batch_metrics(row["rust"]) for row in rows]
    if any(value <= 0 for row in pi + rust for value in row):
        raise ValueError("timing statistics must be strictly positive")
    randomizer = random.Random(policy["bootstrap_seed"])
    ratios = [[] for _ in METRICS]
    columns = tuple(zip(zip(*pi), zip(*rust), ratios, strict=True))
    for _ in range(policy["bootstrap_resamples"]):
        draw = randomizer.choices(range(count), k=count)
        for pi_values, rust_values, samples in columns:
            samples.append(sum(rust_values[i] for i in draw) / sum(pi_values[i] for i in draw))
    scores = {}
    confidence = Decimal(str(policy["confidence"]))
    for name, (pi_values, rust_values, samples) in zip(METRICS, columns, strict=True):
        pi_mean = statistics.mean(pi_values)
        rust_mean = statistics.mean(rust_values)
        throughput = name == "requests_per_second"
        limit = policy["min_rust_pi_throughput"] if throughput else policy["max_rust_pi"]
        bound = nearest_rank(samples, 1 - confidence if throughput else confidence)
        scores[name] = {
            "pi_mean": pi_mean, "rust_mean": rust_mean, "rust_pi": rust_mean / pi_mean,
            "lower_95" if throughput else "upper_95": bound, "limit": limit,
            "pass": bound >= limit if throughput else bound <= limit,
        }
    return scores


def timed_out(_sig, _frame):
    raise TimeoutError("a Q05 consumer did not respond within 45 seconds")


def process_clock(pid):
    get_clock = ctypes.CDLL(None).clock_getcpuclockid
    get_clock.argtypes = (ctypes.c_int, ctypes.POINTER(ctypes.c_int))
    get_clock.restype = ctypes.c_int
    clock = ctypes.c_int()
    error = get_clock(pid, ctypes.byref(clock))
    if error:
        raise OSError(error, os.strerror(error))
    return clock.value


class Consumer:
    def __init__(self, label, command, cpu, output, stack):
        self.label = label
        self.command = ["taskset", "--cpu-list", str(cpu), *command]
        stderr = stack.enter_context((output / f"{label}.stderr").open("x", encoding="utf-8"))
        self.process = subprocess.Popen(
            self.command, cwd=REPO_ROOT, env=runtime_environment(),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=stderr, text=True, encoding="utf-8",
        )
        stack.callback(self.close)
        self.clock = process_clock(self.process.pid)
        self.cpu_step = math.ceil(time.clock_getres(self.clock) * 1e9)

    def exchange(self, command):
        signal.alarm(45)
        try:
            self.process.stdin.write(json.dumps(command) + "\n")
            self.process.stdin.flush()
            for line in self.process.stdout:
                marker = line.find(PREFIX)
                if marker >= 0:
                    return json.loads(line[marker + len(PREFIX):])
            raise ValueError(f"{self.label} exited before replying to {command.get('op', 'fixture')}")
        finally:
            signal.alarm(0)

    def batch(self, mode, concurrency, requests, trace=False):
        require(self.exchange({"op": "prepare", "mode": mode, "concurrency": concurrency,
                               "requests": requests, "trace": trace}), {"prepared": True}, "prepare")
        before = time.clock_gettime_ns(self.clock)
        clock = self.exchange({"op": "run"})
        elapsed = time.clock_gettime_ns(self.clock) - before
        samples = self.exchange({"op": "samples"})
        return {**clock, **samples, "cpu_ns": elapsed}

    def finish(self):
        require(self.exchange({"op": "finish"}), {"finished": True}, f"{self.label} finish")
        require(self.process.wait(timeout=15), 0, f"{self.label} exit code")

    def close(self):
        if self.process.poll() is None:
            self.process.kill()
            self.process.wait()
        self.process.stdin.close()
        self.process.stdout.close()


def preflight(consumers, policy, fixture, output):
    checks = []
    for mode in policy["modes"]:
        expected = expected_trace(fixture, mode)
        for concurrency in policy["concurrencies"]:
            representatives = {}
            for round_index in range(policy["preflight_rounds"]):
                for label, consumer in consumers.items():
                    traces = consumer.batch(mode, concurrency, concurrency, trace=True)["traces"]
                    require(len(traces), concurrency, f"{label} preflight request count")
                    for index, trace in enumerate(traces):
                        require(trace, expected, f"{label} {mode} x{concurrency} round {round_index} lane {index}")
                    representatives[label] = traces[0]
            checks.append({"mode": mode, "concurrency": concurrency,
                           "verified_requests_per_runtime": policy["preflight_rounds"] * concurrency,
                           "representative_traces": representatives})
    write_json(output / "preflight.json", checks)
    print("Pi and Rust matched the expected output and consumption in all six configurations.", flush=True)


def measure(consumers, ready, policy, log):
    groups = []
    warmups = policy["warmup_batches"]
    requests = policy["requests_per_batch"]
    for mode in policy["modes"]:
        for concurrency in policy["concurrencies"]:
            rows = []
            for index in range(warmups + policy["paired_batches"]):
                order = ("pi", "rust") if index % 2 == 0 else ("rust", "pi")
                batch = {"mode": mode, "concurrency": concurrency, "index": index,
                         "warmup": index < warmups, "order": order}
                for label in order:
                    consumer = consumers[label]
                    raw = consumer.batch(mode, concurrency, requests)
                    require(raw.pop("traces"), [], "no event retention during scoring")
                    batch[label] = raw
                log.write(json.dumps(batch, separators=(",", ":")) + "\n")
                log.flush()
                if not batch["warmup"]:
                    for label, consumer in consumers.items():
                        validate_batch(batch[label], requests, ready[label]["timer_step_ns"],
                                       consumer.cpu_step, policy["clock_units_minimum"])
                    rows.append(batch)
            print(f"Recorded {len(rows)} scored pairs for {mode} x{concurrency}.", flush=True)
            groups.append((mode, concurrency, rows))
    # Keep the scorer's CPU and memory allocations outside all timed work.
    return groups


def run(args):
    if platform.system() != "Linux":
        raise ValueError("Q05 uses the Linux clock for total CPU time of a live process")
    cpu = args.cpu
    allowed = os.sched_getaffinity(0)
    if cpu not in allowed or len(allowed) < 2:
        raise ValueError("choose an allowed CPU with a second CPU available to the controller")
    os.sched_setaffinity(0, allowed - {cpu})
    policy = json.loads(POLICY.read_text(encoding="utf-8"))
    fixture = workload(policy)
    snapshot = args.snapshot.resolve(strict=True)
    candidate = args.rust_executable.resolve(strict=True)
    baseline = verify_baseline(snapshot, SOURCES, DIST)
    require(baseline["node"], policy["node"], "locked Node version")
    output = args.output.resolve()
    output.mkdir()
    signal.signal(signal.SIGALRM, timed_out)
    with ExitStack() as stack:
        consumers = {
            "pi": Consumer("pi", ["node", "--experimental-import-meta-resolve", str(OBSERVER),
                                  str(snapshot)], cpu, output, stack),
            "rust": Consumer("rust", [str(candidate), TEST, "--ignored", "--exact", "--nocapture"],
                             cpu, output, stack),
        }
        ready = {label: consumer.exchange(fixture) for label, consumer in consumers.items()}
        require(ready["rust"]["debug_assertions"], False, "Rust release build")
        for state in ready.values():
            require(state["ready"], True, "observer initialization")
        write_json(output / "run.json", {
            "started_utc": datetime.now(timezone.utc).isoformat(), "platform": platform.platform(),
            "cpu": cpu, "host_cpu": Path("/proc/cpuinfo").read_text().split("model name", 1)[1].splitlines()[0]
            .split(":", 1)[1].strip(),
            "controller_affinity": sorted(os.sched_getaffinity(0)),
            "before_load": os.getloadavg(),
            "pi_release": baseline, "rust_executable_sha256": file_hash(candidate),
            "cargo_lock_sha256": file_hash(REPO_ROOT / "Cargo.lock"),
            "inputs_sha256": {str(path.relative_to(REPO_ROOT)): file_hash(path)
                              for path in (POLICY, Path(__file__).resolve(), OBSERVER, RUST_OBSERVER)},
            "policy": policy, "fixture": fixture, "ready": ready,
            "commands": {label: consumer.command for label, consumer in consumers.items()},
            "process_clock_resolution_ns": {label: consumer.cpu_step for label, consumer in consumers.items()},
        })
        preflight(consumers, policy, fixture, output)
        groups = []
        if not args.preflight_only:
            with (output / "batches.jsonl").open("x", encoding="utf-8") as log:
                groups = measure(consumers, ready, policy, log)
        for consumer in consumers.values():
            consumer.finish()
    if args.preflight_only:
        return 0
    combinations = [{"mode": mode, "concurrency": concurrency, "metrics": score_pairs(rows, policy)}
                    for mode, concurrency, rows in groups]
    passed = all(metric["pass"] for group in combinations for metric in group["metrics"].values())
    write_json(output / "score.json", {"pass": passed, "after_load": os.getloadavg(),
                                      "combinations": combinations})
    print("Faux Q05 passed." if passed else "Faux Q05 exceeded or could not establish the budget.", flush=True)
    return 0 if passed else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--rust-executable", type=Path, required=True)
    parser.add_argument("--cpu", type=int, required=True, help="the same Linux CPU for both consumers")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--preflight-only", action="store_true")
    args = parser.parse_args()
    try:
        return run(args)
    except (ValueError, OSError, TimeoutError, subprocess.SubprocessError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    raise SystemExit(main())
