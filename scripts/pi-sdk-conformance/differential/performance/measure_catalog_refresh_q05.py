"""Compare and score public SDK refreshes of independent custom providers."""

from __future__ import annotations

import argparse
import gzip
import json
import math
import os
import platform
import random
import signal
import statistics
import subprocess
import sys
import time
from contextlib import ExitStack
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from performance.measure_cold_start_q05 import clock_resolution, sample_order
from performance.measure_faux_q05 import nearest_rank, process_clock, timed_out, write_json
from lifecycle.replay_telemetry import require, verify_baseline


POLICY = FIXTURE_DIR / "catalog-refresh-q05.json"
TOOLS = REPO_ROOT / DIFFERENTIAL_PATH / "tools"
SOURCES = ["packages/ai/src/models.ts", "packages/ai/src/models-store.ts",
           "packages/ai/test/models-runtime.test.ts"]
DIST = [("ai", "index.js"), ("ai", "models.js"), ("ai", "models-store.js")]
RUNTIMES = ("pi", "rust")
METRICS = ("wall_ns_per_refresh", "cpu_ns_per_refresh")


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def workload(policy):
    require(policy["provider_count"], 10, "Q05 fixture provider count")
    require(policy["models_per_provider"], 100, "Q05 fixture model count")
    providers = [f"q05-{i:02d}" for i in range(policy["provider_count"])]
    require(policy["exceptional_provider"], providers[0], "the first provider holds or fails")
    fixture = {"exceptional_provider": providers[0]}
    for version in ("old", "fresh"):
        fixture[version] = {
            provider: [{
                "type": "chat", "provider": provider, "id": f"{provider}-{version}-{i:03d}",
                "name": f"{provider} {version} {i:03d}", "api": "openai-completions",
                "baseUrl": f"https://{provider}.invalid/v1",
                "input": ["text", "image"] if i % 2 else ["text"],
                "reasoning": i % 3 == 0, "contextWindow": 64000 + 8 * i, "maxTokens": 2048 + i,
                "cost": {"input": 0.75 + i / 8, "output": 1.375, "cacheRead": 0.125, "cacheWrite": 0.625},
            } for i in range(policy["models_per_provider"])]
            for provider in providers
        }
    return fixture


def verify_view(runtime, view, fixture, fresh, old, window=None):
    providers = list(fixture["fresh"])
    require(sorted(view["store"]), providers, f"{runtime} stored providers")
    require(sorted(view["visible"]), providers, f"{runtime} visible providers")
    for provider in providers:
        rows = fixture["fresh" if provider in fresh else "old"][provider]
        require(view["visible"][provider] == rows, True, f"{runtime} visible rows for {provider}")
        stored = view["store"][provider]
        require(set(stored), {"models", "checkedAt"}, f"{runtime} fields for {provider}")
        require(stored["models"] == rows, True, f"{runtime} stored rows for {provider}")
        timestamp = stored["checkedAt"]
        require(type(timestamp), int, f"{runtime} checkedAt type for {provider}")
        if old is not None and provider not in fresh:
            require(timestamp, old["store"][provider]["checkedAt"], f"{runtime} retained checkedAt")
        if window is not None and provider in fresh:
            require(window[0] <= timestamp <= window[1], True, f"{runtime} fresh checkedAt")


def validate_trace(row, fixture):
    scenario = row["scenario"]
    providers = list(fixture["fresh"])
    exceptional = fixture["exceptional_provider"]
    unaffected = [provider for provider in providers if provider != exceptional]
    fresh = unaffected if scenario in ("failed", "held-cancel") else providers
    for runtime in RUNTIMES:
        trace = row[runtime]
        seed = trace["seed"]
        verify_view(runtime, seed, fixture, [], None)
        verify_view(runtime, trace, fixture, fresh, seed, trace["elapsed_wall_ms"])
        require(sorted(trace["attempts"]), providers, f"{runtime} actually fetched each provider once")
        require(trace["aborted"], scenario == "held-cancel", f"{runtime} terminal status")
        message = "synthetic catalog failure" if runtime == "pi" else "provider error: [REDACTED]"
        errors = {exceptional: message} if scenario == "failed" else {}
        require(trace["errors"], errors, f"{runtime} error owner and public description")
        if runtime == "pi":
            require(sorted(trace["seed_writes"]), providers, "Pi seed writes")
            require(sorted(trace["writes"]), fresh, "Pi exactly one write per successful provider")
        else:
            require(seed["revision"], len(providers), "Rust seed write count")
            require(trace["revision"] - seed["revision"], len(fresh), "Rust provider write count")
        if scenario.startswith("held-"):
            prefix = trace["prefix"]
            require(sorted(prefix["attempts"]), providers, f"{runtime} all providers entered before release")
            verify_view(runtime, prefix, fixture, unaffected, seed, trace["elapsed_wall_ms"])
            if runtime == "pi":
                require(sorted(prefix["writes"]), unaffected, "Pi successful peer writes before release")
            else:
                require(prefix["revision"] - seed["revision"], len(unaffected),
                        "Rust successful peer writes before release")
        else:
            require(trace["prefix"], None, f"{runtime} no barrier")


class Consumer:
    def __init__(self, label, command, cpu, directory, stack):
        self.command = ["taskset", "-c", str(cpu), *command]
        self.label = label
        self.stderr = directory / f"{label}.stderr"
        sink = stack.enter_context(self.stderr.open("x", encoding="utf-8"))
        self.proc = subprocess.Popen(
            self.command, cwd=directory, env=runtime_environment(),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=sink, text=True, encoding="utf-8",
        )
        stack.callback(self.close)
        self.clock = process_clock(self.proc.pid)
        self.cpu_tick = math.ceil(time.clock_getres(self.clock) * 1e9)

    def exchange(self, op, **arguments):
        signal.alarm(45)
        try:
            self.proc.stdin.write(json.dumps({"op": op, **arguments}) + "\n")
            self.proc.stdin.flush()
            line = self.proc.stdout.readline()
            if not line:
                raise ValueError(f"{self.label} exited during {op}: {self.stderr.read_text()[-1000:]}")
            return json.loads(line)
        finally:
            signal.alarm(0)

    def measure(self, count):
        require(self.exchange("prepare", count=count), {"prepared": count}, "prepared operations")
        before = time.clock_gettime_ns(self.clock)
        elapsed = self.exchange("run")
        cpu_ns = time.clock_gettime_ns(self.clock) - before
        require(self.exchange("verify"), {"verified": count}, "validated public outputs")
        return dict(elapsed, cpu_ns=cpu_ns, verified=count)

    def finish(self):
        require(self.exchange("finish"), {"finished": True}, f"{self.label} finish")
        require(self.proc.wait(timeout=8), 0, f"{self.label} exit")
        require(self.stderr.stat().st_size, 0, f"{self.label} stderr")

    def close(self):
        if self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait()
        self.proc.stdin.close()
        self.proc.stdout.close()


def score(rows, policy):
    count = policy["scored_pairs"]
    require(len(rows) == count and count >= 30, True, "complete paired batches")
    rounds = policy["refreshes_per_batch"]
    rng = random.Random(policy["bootstrap_seed"])
    draws = [rng.choices(range(count), k=count) for _ in range(policy["bootstrap_resamples"])]
    results = {}
    for metric in METRICS:
        key = metric.removesuffix("_per_refresh")
        pi, rust = ([row[runtime][key] / rounds for row in rows] for runtime in RUNTIMES)
        require(min(pi + rust) > 0, True, "positive timings")
        pi_mean, rust_mean = statistics.mean(pi), statistics.mean(rust)
        upper = nearest_rank([
            sum(rust[i] for i in draw) / sum(pi[i] for i in draw) for draw in draws
        ], policy["confidence"])
        results[metric] = {
            "pi": pi_mean, "rust": rust_mean, "rust_pi": rust_mean / pi_mean, "upper_95": upper,
            "pass": upper <= policy["max_rust_pi"],
        }
    return results


def regrade(directory, policy, preflight_only):
    manifest = read_json(directory / "manifest.json")
    require(manifest["policy_sha256"], file_hash(POLICY), "frozen policy")
    fixture = workload(policy)
    workload_file = directory / "workload.json"
    require(file_hash(workload_file), manifest["fixture_sha256"], "recorded workload digest")
    require(read_json(workload_file) == fixture, True, "generated shared workload")
    with gzip.open(directory / "traces.jsonl.gz", "rt", encoding="utf-8") as source:
        traces = [json.loads(line) for line in source]
    trace_order = [(scenario, index, sample_order(index)) for scenario in policy["scenarios"]
                   for index in range(policy["preflight_pairs"])]
    require([(row["scenario"], row["index"], row["order"]) for row in traces],
            trace_order, "complete preflight coverage")
    for trace in traces:
        validate_trace(trace, fixture)
    rows = [json.loads(line) for line in (directory / "pairs.jsonl").read_text().splitlines()]
    if preflight_only:
        require(rows, [], "preflight-only batch count")
        return {}
    warmups = policy["warmup_pairs"]
    total = warmups + policy["scored_pairs"]
    require(len(rows), total, "warmup and scored pair count")
    for index, row in enumerate(rows):
        require((row["index"], row["warmup"], row["order"]),
                (index, index < warmups, sample_order(index)), "paired execution order")
        for runtime in RUNTIMES:
            sample = row[runtime]
            require(sample["verified"], policy["refreshes_per_batch"], "validated refreshes")
            for key, tick in (("wall_ns", manifest["wall_tick_ns"]),
                              ("cpu_ns", manifest["cpu_tick_ns"][runtime])):
                require(type(tick) is int and tick > 0, True, f"{runtime} clock resolution")
                value = sample[key]
                require(type(value) is int and value >= tick * policy["minimum_clock_units"],
                        True, f"{runtime} {key} resolution floor")
    return score(rows[warmups:], policy)


def benchmark(args, policy):
    os.sched_setaffinity(0, {policy["controller_cpu"]})
    signal.signal(signal.SIGALRM, timed_out)
    output = args.output.resolve()
    output.mkdir(parents=True)
    snapshot = args.snapshot.resolve(strict=True)
    dist = snapshot.parent / "node_modules/@earendil-works/pi-ai/dist"
    rust = args.rust.resolve(strict=True)
    observer = TOOLS / "performance/observe_catalog_refresh_q05.mjs"
    baseline = verify_baseline(snapshot, SOURCES, DIST)
    fixture = workload(policy)
    write_json(output / "workload.json", fixture)
    commands = {
        "pi": ["node", str(observer), str(dist), str(output / "workload.json")],
        "rust": [str(rust), str(output / "workload.json")],
    }
    with ExitStack() as stack:
        clients = {key: Consumer(key, command, policy["consumer_cpu"], output, stack)
                   for key, command in commands.items()}
        require(clients["pi"].exchange("hello"), {"runtime": "pi", "node": "v24.13.0"}, "Pi runtime")
        require(clients["rust"].exchange("hello"), {"runtime": "rust", "release": True}, "Rust runtime")
        write_json(output / "manifest.json", {
            "baseline": baseline, "policy_sha256": file_hash(POLICY), "fixture_sha256": file_hash(output / "workload.json"),
            "runner_sha256": file_hash(Path(__file__)), "observer_sha256": file_hash(observer), "rust_sha256": file_hash(rust),
            "commands": {key: client.command for key, client in clients.items()},
            "cpu_tick_ns": {key: client.cpu_tick for key, client in clients.items()},
            "wall_tick_ns": clock_resolution(), "controller_cpu": policy["controller_cpu"],
            "consumer_cpu": policy["consumer_cpu"], "system": platform.platform(),
        })
        with gzip.open(output / "traces.jsonl.gz", "xt", encoding="utf-8") as traces:
            for scenario in policy["scenarios"]:
                for index in range(policy["preflight_pairs"]):
                    order = sample_order(index)
                    row = {"scenario": scenario, "index": index, "order": order}
                    for runtime in order:
                        row[runtime] = clients[runtime].exchange("trace", scenario=scenario)
                    traces.write(json.dumps(row, separators=(",", ":")) + "\n")
                    validate_trace(row, fixture)
        with (output / "pairs.jsonl").open("x", encoding="utf-8") as pairs:
            if not args.preflight_only:
                for index in range(policy["warmup_pairs"] + policy["scored_pairs"]):
                    order = sample_order(index)
                    row = {"index": index, "warmup": index < policy["warmup_pairs"], "order": order}
                    for runtime in order:
                        row[runtime] = clients[runtime].measure(policy["refreshes_per_batch"])
                    pairs.write(json.dumps(row) + "\n")
                    pairs.flush()
        for client in clients.values():
            client.finish()
    results = regrade(output, policy, args.preflight_only)
    write_json(output / "scores.json", results)
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path)
    parser.add_argument("--rust", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--preflight-only", action="store_true")
    parser.add_argument("--regrade", action="store_true")
    args = parser.parse_args()
    if not args.regrade and not (args.snapshot and args.rust):
        parser.error("--snapshot and --rust are required for a new run")
    policy = read_json(POLICY)
    try:
        require(policy["score_scenario"], "success", "scored scenario")
        require(policy["aggregate"], "ratio of equal-weight batch means", "aggregate")
        results = (regrade(args.output, policy, args.preflight_only) if args.regrade
                   else benchmark(args, policy))
        print(json.dumps(results, indent=2))
        return 0 if all(metric["pass"] for metric in results.values()) else 1
    except (AssertionError, KeyError, ValueError, TypeError, OSError, TimeoutError) as error:
        print(f"catalog Q05 evidence rejected: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
