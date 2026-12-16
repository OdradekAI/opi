"""Compare first local SDK completions in new Linux processes, then score Q05."""

from __future__ import annotations

import argparse
from contextlib import ExitStack
import json
import math
import os
from pathlib import Path
import platform
import random
import shutil
import signal
import socket
from statistics import median
import subprocess
import time
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from performance.measure_wire_q05 import (
    HERE, PEER, FIXTURE as WIRE_FIXTURE, Child, append, checked_peer, route_fixture, write_json,
)
from lifecycle.replay_telemetry import require, verify_baseline
from performance.wire_q05_compare import normalized_request


POLICY = FIXTURE_DIR / "cold-start-q05.json"
CATALOG = REPO_ROOT / "crates/opi-ai/resources/catalog/providers/anthropic.json"
OBSERVER = HERE / "tools/performance/observe_cold_start_q05.mjs"
LAUNCHER = HERE / "tools/performance/launch_cold_start_q05.c"
RUNTIMES = ("pi", "rust")
SOURCE_STEMS = ("models", "providers/faux", "providers/anthropic", "providers/all",
                "api/anthropic-messages.lazy", "api/anthropic-messages")


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def sample_order(index):
    return list(RUNTIMES if index % 2 == 0 else reversed(RUNTIMES))


def clock_resolution():
    first = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
    ticks = []
    for _ in range(4096):
        tick = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
        if tick > first:
            ticks.append(tick - first)
        first = tick
    return max(min(ticks), math.ceil(time.clock_getres(time.CLOCK_MONOTONIC) * 1e9))


def run_sample(command, workdir, env):
    with subprocess.Popen(
        command, cwd=workdir, env=env, start_new_session=True,
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    ) as process:
        try:
            stdout, stderr = process.communicate(timeout=15)
        finally:
            if process.returncode is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.communicate()
    if process.returncode or stderr:
        raise ValueError(f"observer exit {process.returncode}, stdout={stdout!r}, stderr={stderr!r}")
    answer, metrics = stdout.splitlines()
    return {"answer": json.loads(answer), "process": json.loads(metrics)}


def check_result(sample, configuration, expected, fixture, runtime):
    answer = sample["answer"]
    require(answer["configuration"], configuration, "observer configuration")
    if runtime == "rust":
        require(answer["release"], True, "release executable")
    providers = answer["providers"]
    require(providers, sorted(set(providers)), "sorted unique registered providers")
    require(len(providers), expected["providers"], "registered provider count")
    require(expected["provider"] in providers, True, "selected provider registered")
    raw = answer["reply"]
    for key in ("provider", "api", "model"):
        require(raw[key], expected[key], f"result {key}")
    require(raw["text"], fixture["text"], "first local completion")
    require(raw["stop"], "stop", "first completion success")
    usage = raw["usage"]
    if configuration == "minimum":
        require(raw["raw_stop"], None, "Faux does not report a native stop reason")
        require(raw["response_id"], None, "Faux response identity")
        tokens = math.ceil(len("user:" + fixture["prompt"]) / 4), math.ceil(len(fixture["text"]) / 4)
        require(usage, [*tokens, 0, 0, sum(tokens)], "Faux usage")
        require(raw["cost"], [0] * 5, "free local Faux")
    else:
        require(raw["raw_stop"], "end_turn", "Anthropic native stop reason")
        require(raw["response_id"], "q05_response", "SSE response identity")
        require(usage[:4], [10, 5, 0, 0], "Anthropic usage buckets")
        # Same retained difference as §93: no total on the Anthropic wire.
        require(usage[4], 15 if runtime == "pi" else None, "reported versus derived Anthropic total")
    return providers, raw | {"usage": [*usage[:4], sum(usage[:4])]}


def check_pair(row, expected, fixture, stage):
    configuration = row["configuration"]
    results = {}
    requests = {}
    for runtime in RUNTIMES:
        sample = row[runtime]
        results[runtime] = check_result(sample, configuration, expected, fixture, runtime)
        wire = sample["peer"]
        count = int(configuration != "minimum")
        if count:
            checked_peer(sample, fixture["route"], "text", 1)
        else:
            require(wire, {"faults": [], "requests": 0, "routes": {}, "upgrades": 0,
                           "released": 0, "open": 0, "bytes": 0, "wire": []}, "Faux stays offline")
        if stage == "preflight" and count:
            request, = wire["wire"]
            requests[runtime] = normalized_request(request, fixture, "text", runtime)
            require(requests[runtime]["messages"],
                    [{"role": "user", "content": [{"type": "text", "text": fixture["prompt"]}]}],
                    "actual Anthropic prompt")
        else:
            require(wire["wire"], [], "scoring stores only peer counters")
    require(results["rust"], results["pi"], "registered providers and first result")
    require(requests.get("rust"), requests.get("pi"), "decoded request parity")
    return results["pi"]


def configuration_samples(rows, name, policy, fixture, clock_ns, preflight_only):
    stages = {"preflight": policy["preflight_pairs"]}
    if not preflight_only:
        stages.update(warmup=policy["warmup_pairs"], scored=policy["scored_pairs"])
    scored = []
    prior_end = 0
    for stage, count in stages.items():
        group = [row for row in rows if row["stage"] == stage]
        require(len(group), count, f"{name} {stage} pair count")
        for index, row in enumerate(group):
            require(row["pair"], index, "consecutive pair indices")
            require(row["order"], sample_order(index), "alternating runtime order")
            check_pair(row, policy["configurations"][name], fixture, stage)
            for runtime in row["order"]:
                metrics = row[runtime]["process"]
                for key in ("start_ns", "first_result_ns", "peak_rss_kib", "pid"):
                    require(type(metrics[key]), int, f"integer measurement {key}")
                    if metrics[key] <= 0:
                        raise ValueError(f"nonpositive measurement {key}")
                if metrics["start_ns"] <= prior_end:
                    raise ValueError("process samples overlapped or were reused")
                prior_end = metrics["first_result_ns"]
                latency = prior_end - metrics["start_ns"]
                if latency < policy["minimum_clock_units"] * clock_ns:
                    raise ValueError("first-result timing is below the clock floor")
            if stage == "scored":
                scored.append(row)
    require(len(rows), sum(stages.values()), "only known sampling stages")
    return scored


def score(rows, policy):
    require(policy["startup_aggregate"], "median", "startup statistic")
    require(policy["peak_rss_aggregate"], "max", "peak RSS statistic")
    rng = random.Random(policy["bootstrap_seed"])
    selections = [rng.choices(range(len(rows)), k=len(rows)) for _ in range(policy["bootstrap_resamples"])]
    rank = math.ceil(len(selections) * policy["confidence"]) - 1
    result = {}
    for name, aggregate in (("startup_ns", median), ("peak_rss_kib", max)):
        def read(process):
            return (process["first_result_ns"] - process["start_ns"]
                    if name == "startup_ns" else process["peak_rss_kib"])

        pi, rust = (tuple(read(row[runtime]["process"]) for row in rows) for runtime in RUNTIMES)
        upper = sorted(
            aggregate(rust[i] for i in indices) / aggregate(pi[i] for i in indices)
            for indices in selections
        )[rank]
        result[name] = {
            "pi": aggregate(pi), "rust": aggregate(rust),
            "ratio": aggregate(rust) / aggregate(pi), "upper_95": upper,
            "pass": upper <= policy["max_rust_pi"],
        }
    return result


def regrade(output, policy, preflight_only):
    manifest = read_json(output / "manifest.json")
    require(manifest["policy_sha256"], file_hash(POLICY), "frozen benchmark policy")
    require(manifest["wire_fixture_sha256"], file_hash(WIRE_FIXTURE), "frozen wire fixture")
    fixture = route_fixture(read_json(WIRE_FIXTURE), manifest["route"], manifest["origin"])
    results = {}
    with (output / "pairs.jsonl").open(encoding="utf-8") as log:
        rows = [json.loads(line) for line in log]
    require(sorted({r["configuration"] for r in rows}), sorted(policy["configurations"]), "configuration matrix")
    pids = {row[runtime]["process"]["pid"] for row in rows for runtime in RUNTIMES}
    require(len(pids), len(rows) * len(RUNTIMES), "independent processes")
    for name in policy["configurations"]:
        scored = configuration_samples([r for r in rows if r["configuration"] == name], name,
                                       policy, fixture, manifest["clock_ns"], preflight_only)
        if scored:
            results[name] = score(scored, policy)
    return results


def benchmark(args, policy):
    require(platform.system(), "Linux", "Linux process RSS unit")
    require([name for _index, name in socket.if_nameindex()], ["lo"], "loopback-only network namespace")
    if args.cpu == args.peer_cpu:
        raise ValueError("observer and peer CPUs must be distinct")
    bench = args.bench.resolve()
    require(file_hash(bench / "observe.mjs"), file_hash(OBSERVER), "staged Pi observer")
    require(file_hash(bench / "launch.c"), file_hash(LAUNCHER), "staged launcher source")
    require(file_hash(bench / "anthropic.json"), file_hash(CATALOG), "staged single-provider catalog")
    snapshot = args.snapshot.resolve()
    install = snapshot.parent
    baseline = verify_baseline(
        snapshot,
        ["packages/ai/package.json", "packages/ai/test/lazy-module-load.test.ts",
         *(f"packages/ai/src/{stem}.ts" for stem in SOURCE_STEMS)],
        [*(("ai", stem + ".js") for stem in SOURCE_STEMS),
         ("ai", "providers/data/anthropic.json")],
    )
    node = Path(shutil.which("node")).resolve()
    require(baseline["node"], "v24.13.0", "calibrated Node version")
    wire_policy = read_json(WIRE_FIXTURE)
    route = wire_policy["routes"]["anthropic-messages-sse"]
    args.output.mkdir(parents=True)
    with ExitStack() as stack:
        peer = Child("peer", [str(node), str(PEER), str(install)], args.peer_cpu, args.output, stack)
        origin = peer.exchange()["origin"]
        fixture = route_fixture(wire_policy, route, origin)
        env = runtime_environment() | {"ANTHROPIC_API_KEY": fixture["route"]["key"]}
        clock_ns = clock_resolution()
        write_json(args.output / "manifest.json", {
            "baseline": baseline, "platform": platform.platform(), "cpu": args.cpu, "peer_cpu": args.peer_cpu,
            "controller_affinity": sorted(os.sched_getaffinity(0)),
            "clock_ns": clock_ns, "route": route, "origin": origin,
            "policy_sha256": file_hash(POLICY), "wire_fixture_sha256": file_hash(WIRE_FIXTURE),
            "artifacts": {str(path): file_hash(path) for path in [
                node, *(bench / name for name in (*policy["configurations"], "observe.mjs", "launch", "anthropic.json")),
            ]},
        })
        prefix = ["taskset", "--cpu-list", str(args.cpu), str(bench / "launch")]
        stages = [("preflight", policy["preflight_pairs"])]
        if not args.preflight_only:
            stages += [("warmup", policy["warmup_pairs"]), ("scored", policy["scored_pairs"])]
        with (args.output / "pairs.jsonl").open("x", encoding="utf-8") as log:
            # Complete the three-way behavioral preflight before warming any profile.
            for stage, count in stages:
                for name, config in policy["configurations"].items():
                    inputs = [config["model"], fixture["prompt"], fixture["text"], str(fixture["max_tokens"])]
                    commands = {
                        "pi": [*prefix, str(node), "--experimental-import-meta-resolve", str(bench / "observe.mjs"),
                               str(install), name, origin, *inputs],
                        "rust": [*prefix, str(bench / name), origin, str(bench / "anthropic.json"), *inputs],
                    }
                    for index in range(count):
                        order = sample_order(index)
                        row = {"configuration": name, "stage": stage, "pair": index, "order": order}
                        for runtime in order:
                            require(peer.exchange({"op": "prepare", "route": fixture["route"],
                                                   "chunks": fixture["chunks"], "workload": "text",
                                                   "trace": stage == "preflight"}), {"prepared": True}, "peer ready")
                            sample = run_sample(commands[runtime], bench, env)
                            row[runtime] = sample | {"peer": peer.exchange({"op": "observed"})}
                        append(log, row)
                        check_pair(row, config, fixture, stage)
                    print(f"{name} {stage}: {count} pairs", flush=True)
        peer.finish()
    results = regrade(args.output, policy, args.preflight_only)
    write_json(args.output / "scores.json", results)
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path)
    parser.add_argument("--bench", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--cpu", type=int, default=4)
    parser.add_argument("--peer-cpu", type=int, default=8)
    parser.add_argument("--preflight-only", action="store_true")
    parser.add_argument("--regrade", action="store_true")
    args = parser.parse_args()
    if not args.regrade and not (args.snapshot and args.bench):
        parser.error("measurement requires --snapshot and --bench")
    policy = read_json(POLICY)
    try:
        results = regrade(args.output, policy, args.preflight_only) if args.regrade else benchmark(args, policy)
    except (ValueError, OSError, AssertionError, KeyError, subprocess.SubprocessError) as error:
        parser.exit(2, f"Q05 cold-start measurement invalid: {error}\n")
    print(json.dumps(results, indent=2))
    return int(any(not metric["pass"] for configuration in results.values() for metric in configuration.values()))


if __name__ == "__main__":
    raise SystemExit(main())
