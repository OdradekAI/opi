"""Exercise default Faux and Codex retention through both released SDK entry points."""

from __future__ import annotations

import argparse
import collections
import concurrent.futures
import json
import subprocess
import urllib.request
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, runtime_environment
from streaming.replay_overflow import Checks
from lifecycle.replay_telemetry import require, verify_baseline


SCRIPT = REPO_ROOT / DIFFERENTIAL_PATH / "tools/performance/observe_session_retention.mjs"
TEST = "session_retention::observe_retention"
SOURCES = tuple("packages/ai/src/" + path for path in (
    "providers/faux.ts", "session-resources.ts", "models.ts", "index.ts",
    "providers/openai-codex.ts", "api/openai-codex-responses.ts",
))
DIST = tuple(("ai", path + ".js") for path in (
    "providers/faux", "session-resources", "models", "index", "providers/openai-codex",
    "api/openai-codex-responses",
))

FAUX_FRESH = 10_001
POOL_FRESH = 96
FALLBACK_FRESH = 1_025
PROMPT_CAPACITY = 1_024
POOL_CAPACITY = 64
FALLBACK_CAPACITY = 1_024


def plan():
    result = []
    sdk = "faux"

    def step(op, key, **fields):
        result.append({"sdk": sdk, "op": op, "key": key, **fields})

    def call(key, session=None, turn=1, **fields):
        step("call", key, session=session or key, turn=turn, **fields)

    call("faux-target")
    call("faux-control")
    call("faux-hit", "faux-target")
    call("faux-off", "faux-target", disabled=True)
    call("faux-off-keeps-hit", "faux-target")
    step("cleanup", "faux-target-clear", session="faux-target")
    call("faux-after-target", "faux-target")
    call("faux-untouched", "faux-control")
    step("cleanup", "faux-all-clear")
    call("faux-after-all", "faux-control")
    step("cleanup", "faux-before-fill")
    for index in range(FAUX_FRESH):
        call(f"faux-fill-{index}")
    call("faux-newest", f"faux-fill-{FAUX_FRESH - 1}")
    call("faux-edge", f"faux-fill-{FAUX_FRESH - PROMPT_CAPACITY}")
    call("faux-evicted-edge", f"faux-fill-{FAUX_FRESH - PROMPT_CAPACITY - 1}")
    call("faux-earliest", "faux-fill-0")
    step("cleanup", "faux-before-expiry")
    call("faux-ttl-expire")
    call("faux-ttl-keep")
    step("advance", "faux-near-deadline", ms=299_999)
    call("faux-before-ttl", "faux-ttl-keep")
    step("advance", "faux-at-deadline", ms=1)
    call("faux-after-ttl", "faux-ttl-expire")
    call("faux-after-refresh", "faux-ttl-keep")
    step("cleanup", "faux-finish")

    sdk = "codex"
    for index in range(POOL_FRESH):
        call(f"pool-fill-{index}")
        if index + 1 in (63, 64, 65, 96):
            step("peer", f"pool-size-{index + 1}")
    call("pool-hot", "pool-fill-95", turn=2)
    call("pool-edge", "pool-fill-32", turn=2)
    call("pool-evicted-edge", "pool-fill-31", turn=2)
    call("pool-earliest", "pool-fill-0", turn=2)
    step("cleanup", "pool-clear-one", session="pool-fill-95")
    step("peer", "pool-size-after-one")
    call("pool-untouched", "pool-fill-32", turn=3)
    call("pool-reopen-one", "pool-fill-95", turn=3)
    step("cleanup", "pool-clear-all")
    step("peer", "pool-size-after-all")
    call("pool-reopen-all", "pool-fill-32", turn=3)
    step("cleanup", "pool-clear-before-ttl")
    call("pool-ttl-expire")
    call("pool-ttl-keep")
    step("advance", "pool-near-deadline", ms=299_999)
    step("peer", "pool-before-expiry")
    call("pool-before-ttl", "pool-ttl-keep", turn=2)
    step("advance", "pool-at-deadline", ms=2)
    step("peer", "pool-after-expiry")
    call("pool-after-ttl", "pool-ttl-expire", turn=2)
    call("pool-after-refresh", "pool-ttl-keep", turn=3)
    step("cleanup", "pool-finish")
    step("peer", "pool-finish-size")

    call("fallback-target")
    call("fallback-control")
    call("fallback-sticky", "fallback-target", turn=2)
    step("cleanup", "fallback-clear-one", session="fallback-target")
    call("fallback-after-one", "fallback-target", turn=2)
    call("fallback-untouched", "fallback-control", turn=2)
    step("cleanup", "fallback-clear-all")
    call("fallback-after-all-target", "fallback-target", turn=3)
    call("fallback-after-all-control", "fallback-control", turn=3)
    step("cleanup", "fallback-before-debug-reset")
    step("reset-pi-debug", "fallback-debug-reset")
    call("fallback-after-debug-reset", "fallback-control", turn=3)
    step("cleanup", "fallback-before-fill")
    for index in range(FALLBACK_FRESH):
        call(f"fallback-fill-{index}")
    call("fallback-freshest", f"fallback-fill-{FALLBACK_FRESH - 1}", turn=2)
    call("fallback-edge", f"fallback-fill-{FALLBACK_FRESH - FALLBACK_CAPACITY}", turn=2)
    call("fallback-earliest", "fallback-fill-0", turn=2)
    step("cleanup", "fallback-fill-clear")
    step("reset-pi-debug", "fallback-fill-debug-reset")

    call("fallback-ttl")
    step("advance", "fallback-near-deadline", ms=299_999)
    call("fallback-before-ttl", "fallback-ttl", turn=2)
    step("advance", "fallback-at-deadline", ms=1)
    call("fallback-after-ttl", "fallback-ttl", turn=3)
    step("cleanup", "fallback-finish")
    step("reset-pi-debug", "fallback-finish-debug-reset")
    step("peer", "final-peer-size")
    return result


def write_json(path, value):
    path.write_text(json.dumps(value, separators=(",", ":")) + "\n", encoding="utf-8")


def observe(runtime, output, install, executable, actions):
    env = runtime_environment()
    peer_command = ["node", str(SCRIPT), "peer", str(install)]
    with (output / f"{runtime}-peer.stderr").open("wb") as stderr, subprocess.Popen(
        peer_command, stdout=subprocess.PIPE, stderr=stderr, env=env,
    ) as peer:
        try:
            # Supply the local server a fixed real deadline, including startup failures.
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as reader:
                pending = reader.submit(peer.stdout.readline)
                try:
                    base = pending.result(timeout=10).decode().strip()
                except TimeoutError:
                    peer.kill()
                    raise
            if not base.startswith("http://127.0.0.1:"):
                raise ValueError(f"invalid peer address {base!r}")
            write_json(output / f"{runtime}-peer.json", {"command": peer_command, "base": base})
            if runtime == "pi":
                command = ["node", str(SCRIPT), "pi", str(install), str(actions), base]
            else:
                command = [str(executable), TEST, "--exact", "--ignored", "--nocapture"]
                env.update(OPI_RETENTION_PEER=base, OPI_RETENTION_PLAN=str(actions))
            child = subprocess.run(command, env=env, cwd=REPO_ROOT, capture_output=True, timeout=105, check=False)
            (output / f"{runtime}.stdout").write_bytes(child.stdout)
            (output / f"{runtime}.stderr").write_bytes(child.stderr)
            write_json(output / f"{runtime}-command.json", {"command": command, "exit": child.returncode})
            child.check_returncode()
            if runtime == "pi":
                trace = json.loads(child.stdout)
            else:
                marker = b"OPI_RETENTION_TRACE="
                rows = [line.removeprefix(marker) for line in child.stdout.splitlines() if line.startswith(marker)]
                require(len(rows), 1, "exact Rust observer")
                require(b"1 passed; 0 failed" in child.stdout, True, "Rust observer result")
                trace = json.loads(rows[0])
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            with opener.open(base + "/wire", timeout=10) as response:
                wire = json.load(response)
            write_json(output / f"{runtime}-trace.json", trace)
            write_json(output / f"{runtime}-wire.json", wire)
            return trace, wire
        finally:
            peer.terminate()
            peer.wait(timeout=10)


COMMON_HITS = {
    "faux-hit", "faux-off-keeps-hit", "faux-untouched", "faux-newest", "faux-edge",
    "faux-before-ttl", "faux-after-refresh",
}
PI_ONLY_HITS = {
    "faux-after-target", "faux-after-all", "faux-evicted-edge", "faux-earliest", "faux-after-ttl",
}
COMMON_DELTA = {"pool-hot", "pool-edge", "pool-untouched", "pool-before-ttl", "pool-after-refresh"}
PI_ONLY_DELTA = {"pool-evicted-edge", "pool-earliest"}
RUST_WS_AGAIN = {
    "fallback-after-one", "fallback-after-all-target", "fallback-after-all-control",
    "fallback-earliest", "fallback-after-ttl",
}


def peer_checkpoints(is_pi):
    def members(indices):
        return sorted(f"pool-fill-{index}" for index in indices)

    sockets = {
        f"pool-size-{count}": members(range(0 if is_pi else max(0, count - POOL_CAPACITY), count))
        for count in (63, 64, 65, 96)
    }
    after_one = range(95) if is_pi else [0, 31, 32, *range(35, 95)]
    return {
        **sockets, "pool-size-after-one": members(after_one), "pool-size-after-all": [],
        "pool-before-expiry": ["pool-ttl-expire", "pool-ttl-keep"],
        "pool-after-expiry": ["pool-ttl-keep"], "pool-finish-size": [], "final-peer-size": [],
    }


def compare_wire(check, wire, is_pi):
    open_connections, closed, requested = {}, set(), set()
    upgrades, sse_seeds = set(), []
    for row in wire:
        kind, key, *detail = row
        if kind == "reject":
            check(key in upgrades, False, key + " duplicate rejected upgrade")
            upgrades.add(key)
            sse_seeds.append(key)
        elif kind == "open":
            connection, = detail
            check(connection in open_connections, False, key + " unique connection")
            open_connections[connection] = key
        elif kind in {"ws", "close"}:
            connection = detail[0]
            check(open_connections.get(connection), key, key + " owns connection")
            check(connection in closed, False, key + " no frame after close")
            if kind == "close":
                check(connection in requested, True, key + " close follows create")
                closed.add(connection)
            else:
                requested.add(connection)
        else:
            check(kind, "sse", key + " peer operation")
    check(sorted(closed), sorted(open_connections), "every opened socket confirmed closed")
    check(sse_seeds, ["fallback-target", "fallback-control", *(
        f"fallback-fill-{index}" for index in range(FALLBACK_FRESH)
    ), "fallback-ttl"], "only first upgrade rejected for each fallback session")
    reasons = collections.Counter(f"{row[3]}:{row[4]}" for row in wire if row[0] == "close")
    expected_total = 102 if is_pi else 109
    check(len(open_connections), expected_total, "connection count across reconnects")
    check(reasons, {"1000:idle_timeout": 1, "1000:debug_close" if is_pi else "1000:": expected_total - 1},
          "close code, TTL reason and explicit/eviction reason")
    expiry_close = [row[1] for row in wire if row[0] == "close" and row[4] == "idle_timeout"]
    check(expiry_close, ["pool-ttl-expire"], "idle TTL closes only the expired socket")


def compare_steps(check, steps, trace, wire, is_pi):
    check([row[0] for row in trace], [step["key"] for step in steps], "action count and order")
    values = dict(trace)
    network = iter(row for row in wire if row[0] in {"ws", "sse"})
    sessions = {}
    hits = COMMON_HITS | (PI_ONLY_HITS if is_pi else set())
    delta = COMMON_DELTA | (PI_ONLY_DELTA if is_pi else set())
    checkpoints = peer_checkpoints(is_pi)
    rust_closes = {
        "pool-clear-one": 1, "pool-clear-all": POOL_CAPACITY, "pool-clear-before-ttl": 1, "pool-finish": 2,
        "fallback-clear-all": 1, "fallback-before-debug-reset": 2, "fallback-before-fill": 1,
        "fallback-fill-clear": 1, "fallback-finish": 1,
    }
    rust_fallbacks = {"fallback-clear-one": 1, "fallback-clear-all": 1, "fallback-fill-clear": FALLBACK_CAPACITY}
    pi_fallbacks = {
        "fallback-clear-one": 2, "fallback-clear-all": 2, "fallback-before-debug-reset": 2,
        "fallback-fill-clear": FALLBACK_FRESH, "fallback-finish": 1,
    }
    for step in steps:
        key, op = step["key"], step["op"]
        value = values.get(key)
        if op == "call" and step["sdk"] == "faux":
            expected = [3, 0, 0] if step.get("disabled") else ([0, 3, 0] if key in hits else [0, 0, 3])
            input_tokens, read, write = expected
            check(value, {
                "events": ["start", "text_start", "text_delta", "text_end", "done"], "text": "ok", "id": None,
                "input": input_tokens, "output": 1, "read": read, "write": write, "faux": True,
            }, key + " Faux result and usage")
        elif op == "call":
            session, turn = step["session"], step["turn"]
            ws = key.startswith("pool-") or key == "fallback-after-debug-reset" or (not is_pi and key in RUST_WS_AGAIN)
            transport = "ws" if ws else "sse"
            check(value, {
                "events": ["start", "done"], "text": "", "id": f"resp_{transport}_{turn}",
                "input": 2, "output": 1, "read": 0, "write": 0, "faux": False,
            }, key + " Codex result and usage")
            row = next(network, None)
            check(row[:2] if row else None, [transport, session], key + " selected transport and session")
            if row:
                incremental = key in delta
                expected = {
                    "input": [f"turn-{index}" for index in range(turn if incremental else 1, turn + 1)],
                    "previous": f"resp_ws_{turn - 1}" if incremental else None,
                    "store": False,
                }
                check(row[-1], expected, key + " full or continuation payload")
                if row[0] == "ws":
                    check(row[2] == sessions.get(session), incremental, key + " actual socket reuse")
                    sessions[session] = row[2]
        elif op == "peer":
            check(value, checkpoints[key], key + " exact peer socket membership")
        elif op == "cleanup":
            expected = {"activeDebugFallbacks": pi_fallbacks.get(key, 0)} if is_pi else {
                "closed": rust_closes.get(key, 0), "fallback": rust_fallbacks.get(key, 0), "cancelled": 0,
            }
            check(value, expected, key + " cleanup result")
        else:
            expected = {"activeDebugFallbacks": 0} if is_pi and op == "reset-pi-debug" else None
            check(value, expected, key + " clock or Pi debug reset")
    check(next(network, None), None, "no additional model requests")


def grade(output):
    steps = json.loads((output / "plan.json").read_text(encoding="utf-8"))
    require(steps, plan(), "frozen replay steps")
    require(len({step["key"] for step in steps}), len(steps), "unique action keys")
    traces = {}
    for runtime in ("pi", "rust"):
        trace = json.loads((output / f"{runtime}-trace.json").read_text(encoding="utf-8"))
        wire = json.loads((output / f"{runtime}-wire.json").read_text(encoding="utf-8"))
        check = Checks()
        compare_steps(check, steps, trace, wire, runtime == "pi")
        compare_wire(check, wire, runtime == "pi")
        traces[runtime] = {
            "actions": len(trace), "wire": dict(collections.Counter(row[0] for row in wire)),
            "checkpoints": {step: len(value) for step, value in trace if isinstance(value, list)},
            "checks": check.count, "failures": check.differences,
        }
    return traces


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path)
    parser.add_argument("--rust-executable", type=Path)
    outputs = parser.add_mutually_exclusive_group(required=True)
    outputs.add_argument("--output", type=Path)
    outputs.add_argument("--regrade", type=Path)
    args = parser.parse_args()
    if args.output:
        if not args.snapshot or not args.rust_executable:
            parser.error("--output requires --snapshot and --rust-executable")
        snapshot, binary, output = (path.resolve() for path in (args.snapshot, args.rust_executable, args.output))
        output.mkdir()
        actions = output / "plan.json"
        write_json(actions, plan())
        baseline = verify_baseline(snapshot, SOURCES, DIST)
        write_json(output / "identity.json", {
            "pi": baseline, "binary": str(binary), "binary_sha256": file_hash(binary),
            "plan_sha256": file_hash(actions), "observer_sha256": file_hash(SCRIPT),
        })
        for runtime in ("pi", "rust"):
            observe(runtime, output, snapshot.parent, binary, actions)
    else:
        output = args.regrade.resolve()
    report = grade(output)
    write_json(output / ("regrade.json" if args.regrade else "report.json"), report)
    print(json.dumps({
        runtime: {**summary, "failures": len(summary["failures"])} for runtime, summary in report.items()
    }, indent=2))
    return int(any(summary["failures"] for summary in report.values()))


if __name__ == "__main__":
    raise SystemExit(main())
