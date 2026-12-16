"""Pair full-call cumulative allocation on Pi 1.6.1 and a Rust release."""

from __future__ import annotations

import argparse
from contextlib import ExitStack, suppress
from hashlib import sha256
from itertools import zip_longest
import json
from math import ceil
import os
from pathlib import Path
import platform
from queue import Empty, Queue
import random
from statistics import mean, median
import subprocess
import sys
from threading import Thread

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from lifecycle.replay_telemetry import require, verify_baseline
from performance.wire_q05_compare import normalized_request


HERE = Path(__file__).resolve().parents[1]
FIXTURE = FIXTURE_DIR / "tool-arguments-q05.json"
WIRE = FIXTURE_DIR / "wire-q05.json"
OBSERVER = HERE / "tools/performance/observe_tool_arguments_q05.mjs"
TEST = "observe_tool_arguments_q05"
MARKER = "TOOL_ARGUMENTS_Q05 "
RUNTIMES = ("pi", "rust")
INTERLEAVED_ROUTES = (
    "openai-responses-sse", "azure-responses-sse", "codex-responses-sse", "codex-responses-websocket",
)


class Child:
    def __init__(self, name, command, cpu, output, stack):
        self.name = name
        stderr = stack.enter_context((output / f"{name}.stderr").open("x", encoding="utf-8"))
        pin = ["taskset", "--cpu-list", str(cpu)] if cpu is not None else []
        self.process = subprocess.Popen(
            [*pin, *command], cwd=REPO_ROOT,
            env=runtime_environment() | {"AWS_MAX_ATTEMPTS": "1"},
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=stderr, encoding="utf-8",
        )
        self.lines = Queue()
        self.reader = Thread(target=self.read, daemon=True)
        self.reader.start()
        stack.callback(self.close)
        require(self.exchange(), {"ready": True}, f"{name} ready")

    def read(self):
        try:
            for line in self.process.stdout:
                self.lines.put(line)
        finally:
            self.lines.put(None)

    def exchange(self, command=None):
        try:
            if command is not None:
                self.process.stdin.write(json.dumps(command) + "\n")
                self.process.stdin.flush()
            while (line := self.lines.get(timeout=90)) is not None:
                marker = line.find(MARKER)
                if marker >= 0:
                    return json.loads(line[marker + len(MARKER):])
            raise EOFError("child exited; see its stderr file")
        except (BrokenPipeError, EOFError, Empty) as error:
            label = command.get("op", "initialization") if command else "ready"
            message = "90-second timeout" if isinstance(error, Empty) else str(error)
            raise ValueError(f"{self.name} awaiting {label}: {message}") from error

    def finish(self):
        require(self.exchange({"op": "finish"}), {"finished": True}, f"{self.name} acknowledged exit")
        self.process.stdin.close()
        require(self.process.wait(timeout=10), 0, f"{self.name} exit")
        self.reader.join()
        if self.name == "rust":
            require(any("1 passed; 0 failed" in line for line in iter(self.lines.get, None)), True,
                    "Rust test executed")

    def close(self):
        if self.process.poll() is None:
            self.process.kill()
            self.process.wait()
        with suppress(BrokenPipeError):
            self.process.stdin.close()
        self.reader.join()
        self.process.stdout.close()


def argument_text(policy):
    content = "".join(f'const line{line} = "value {line}"; // \\ done\n' for line in range(20000))
    serialized = []
    for sample in policy["samples"]:
        raw = json.dumps({"path": "/src/file.ts", "content": content[:sample["chars"]]}, separators=(",", ":"))
        require(len(raw.encode("ascii")), sample["json_bytes"], "original JSON bytes")
        require(sha256(raw.encode()).hexdigest(), sample["sha256"], "original JSON digest")
        require(ceil(len(raw) / policy["slice_chars"]), sample["deltas"], "original slice count")
        serialized.append(raw)
    return serialized


def emits_empty_delta(label, runtime):
    return label == "mistral-conversations-sse" or (label == "openai-chat-sse" and runtime == "pi")


def check_call(data, label, runtime, sample, scored):
    require(data["deltas"], sample["deltas"], "one event per 32-character slice")
    if sample.get("read_previews"):
        view = data.get("view") or {}
        require(view.get("tools"), 2 * sample["deltas"], "both arguments read at every delta")
        if runtime == "rust" and "materialized_rust_units" in sample:
            require(view.get("units"), sample["materialized_rust_units"], "event-time raw prefixes read")
        else:
            require(0 < view.get("units", 0) <= 2 * sample["chars"] * sample["deltas"], True,
                    "visible decoded argument lengths")
    else:
        require(data.get("view"), None, "preview is not materialized during drain")
    # Bedrock also publishes three events for its redacted reasoning block.
    if scored:
        overhead = 6 if sample.get("interleaved") else 7 if label == "bedrock-converse-stream" else 4
        overhead += int(emits_empty_delta(label, runtime))
        require(data["event_count"], data["deltas"] + overhead, "all start, block and terminal events drained")
        require(data["trace"], None, "scored events are discarded during iteration")
        require(type(data["bytes"]) is int and data["bytes"] > 0, True, "nonzero cumulative bytes")
        if "net" in data:
            require(data["bytes"], data["net"] + data["collected"], "V8 allocation accounting")
            require(data["collections"] >= 0, True, "V8 collection count")
    else:
        require(data["bytes"], None, "preflight is uninstrumented")
        require(len(data["trace"]["events"]), data["event_count"], "full preflight event sequence")


def validate_trace(data, raw, slice_chars, label, route, runtime):
    expected = json.loads(raw)
    parts = [raw[offset:offset + slice_chars] for offset in range(0, len(raw), slice_chars)]
    trace = data["trace"]
    bedrock = label == "bedrock-converse-stream"
    responses = label == "openai-responses-sse"
    tool_id = {"anthropic-messages-sse": "toolu_1", "bedrock-converse-stream": "tool_1",
               "openai-responses-sse": "call_1|fc_1"}.get(label, "call_1")
    start_id = "call_1" if responses and runtime == "rust" else tool_id
    index = int(bedrock)
    tool = [tool_id, "write", expected]
    reasoning = ([["thinking_start", 0], ["thinking_delta", 0, "[Reasoning redacted]"],
                  ["thinking_end", 0, "[Reasoning redacted]"]] if bedrock else [])
    empty = [["tool_call_delta", index, ""]] if emits_empty_delta(label, runtime) else []
    require(trace["events"], [["start"], *reasoning, ["tool_call_start", index, start_id, "write"],
                             *empty, *[["tool_call_delta", index, part] for part in parts],
                             ["tool_call_end", index, tool], ["done", "tool_use"]],
            f"{runtime} ordered events, wire fragments and tool result")
    provider = route.get("rust_result_provider", route["provider"]) if runtime == "rust" else route["provider"]
    require(trace["result"], {"provider": provider, "model": route["model"], "reason": "tool_use",
                              "content": [*([["redacted", "AQID"]] if bedrock else []), ["tool", tool]]},
            f"{runtime} exact result after EOF")
    require([point for point, _ in trace["previews"]], [2, len(parts) // 2, len(parts)], "preview checkpoints")
    previous = 0
    for _, value in trace["previews"]:
        args = value["args"]
        prefix = args.get("content", "")
        require(args["path"], expected["path"], "partial path")
        require(len(prefix) >= previous and expected["content"].startswith(prefix), True, "ordered preview prefix")
        previous = len(prefix)
    require(trace["previews"][-1][1]["args"], expected, "last preview covers full arguments")
    if runtime == "rust":
        require(trace["retained"], trace["previews"][0][1], "Rust retained event-time snapshot")


def wire_fact(request, route, policy, runtime):
    expected = ("upgrade", "GET") if route.get("transport") == "websocket" else ("http", "POST")
    require((request["kind"], request["method"], request["path"]), (*expected, route["path"]),
            "one request on selected route and transport")
    if policy["samples"][0].get("mixed_custom"):
        body = request["body"].copy()
        function, custom = body.pop("tools")
        require((function["type"], function["name"]), ("function", "write"), "structured function tool")
        require(function["parameters"], {"type": "object", "properties": {key: {"type": "string"}
                for key in ("path", "content")}, "required": ["path", "content"], "additionalProperties": False},
                "structured input schema")
        require(custom, {"name": "write_grammar", "type": "custom", "description": "Fixture grammar input",
                         "format": {"type": "grammar", "syntax": "lark", "definition": "start: /(.|\\n)+/"}},
                "custom grammar tool")
        request = request | {"body": body}
    return normalized_request(request, {"route": route, "prompt": policy["prompt"],
                                        "max_tokens": policy["max_tokens"]}, "text", runtime)


def validate_interleaved_trace(data, texts, slice_chars, route, runtime, mixed=False):
    values = list(map(json.loads, texts))
    wire = (texts[0], values[1]["source"]) if mixed else texts
    parts = [[raw[offset:offset + slice_chars] for offset in range(0, len(raw), slice_chars)] for raw in wire]
    ids = ["call_1|fc_1", "call_2|ctc_2" if mixed else "call_2|fc_2"]
    names = ["write", "write_grammar" if mixed else "write"]
    tools = [[id_, name, value] for id_, name, value in zip(ids, names, values, strict=True)]
    starts = [id_.split("|")[0] if runtime == "rust" else id_ for id_ in ids]
    if mixed:
        parts[1] = [json.dumps(fragment)[1:-1] for fragment in parts[1]]
        parts[1][0] = '{"source":"' + parts[1][0]
    deltas = [["tool_call_delta", index, part] for pair in zip_longest(*parts) for index, part in enumerate(pair)
              if part is not None]
    if mixed:
        deltas.append(["tool_call_delta", 1, '"}'])
    trace = data["trace"]
    require(trace["events"], [["start"], *[["tool_call_start", index, id_, names[index]] for index, id_ in enumerate(starts)],
                              *deltas, ["tool_call_end", 1, tools[1]], ["tool_call_end", 0, tools[0]],
                              ["done", "tool_use"]], f"{runtime} ordered interleaved events")
    provider = route.get("rust_result_provider", route["provider"]) if runtime == "rust" else route["provider"]
    require(trace["result"], {"provider": provider, "model": route["model"], "reason": "tool_use",
                              "content": [["tool", tool] for tool in tools]}, f"{runtime} exact interleaved result")
    for point, value in trace["previews"]:
        index = deltas[point - 1][1]
        tool = tools[index][2]
        if mixed and index == 1:
            require(tool["source"].startswith(value["args"]["source"]), True, "grammar preview prefix")
        else:
            require(value["args"]["path"], tool["path"], "preview stays with its tool")
            require(tool["content"].startswith(value["args"].get("content", "")), True, "interleaved preview prefix")
    require(trace["previews"][-1][1]["args"], tools[1][2], "last preview covers the second tool")
    if runtime == "rust":
        require(trace["retained"], trace["previews"][0][1], "Rust retained interleaved event-time snapshot")


def grade(rows, policy):
    config = policy["scoring"]
    require(len(rows), config["paired_batches"], "complete scored batches")
    for index, row in enumerate(rows):
        require(row["batch"], index, "consecutive unique batch ids")
        require(row["order"], list(RUNTIMES[::1 if index % 2 == 0 else -1]), "alternating runtime order")
    rng = random.Random(config["bootstrap_seed"])
    indices = range(len(rows))
    resampled = [rng.choices(indices, k=len(rows)) for _ in range(config["bootstrap_resamples"])]
    one_sided = ceil(len(resampled) * config["confidence"]) - 1
    json_bytes = policy["samples"][1]["json_bytes"]
    scores = {}
    for runtime in RUNTIMES:
        small, large = zip(*(tuple(sample["bytes"] for sample in row[runtime]) for row in rows), strict=True)
        if len(small) != len(rows) or min(*small, *large) <= 0:
            raise ValueError(f"{runtime} missing or invalid cumulative allocation sample")
        small_mean, large_mean = mean(small), mean(large)
        large_small = []
        large_json = []
        for selection in resampled:
            sum_small = sum(small[index] for index in selection)
            sum_large = sum(large[index] for index in selection)
            large_small.append(sum_large / sum_small)
            large_json.append(sum_large / (len(selection) * json_bytes))
        a, b = sorted(large_small)[one_sided], sorted(large_json)[one_sided]
        scores[runtime] = {
            "small_bytes_mean": small_mean, "large_bytes_mean": large_mean,
            "large_small": large_mean / small_mean, "large_json": large_mean / json_bytes,
            "large_small_upper": a, "large_json_upper": b,
            "large_small_pass": a < config["max_large_small_exclusive"],
            "large_json_pass": b < config["max_large_json_exclusive"],
        }
    return scores


def write_json(file, value):
    file.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def median_call_times(rows):
    return {runtime: [median(row[runtime][index]["elapsed_ns"] for row in rows) for index in range(2)]
            for runtime in RUNTIMES}


def run_route(args, label, route, output, policy, texts):
    output.mkdir()
    observer = ["node", str(OBSERVER)]
    fixture = {"route": route, "args": texts, "prompt": policy["prompt"],
               "max_tokens": policy["max_tokens"], "slice_chars": policy["slice_chars"],
               "transport": route.get("transport", "sse") if route else "sse"}
    second = None
    if args.interleaved:
        second = ([json.dumps({"source": json.loads(text)["content"]}, separators=(",", ":")) for text in texts]
                  if args.mixed_custom else [text.replace("/src/file.ts", "/src/next.ts", 1) for text in texts])
        fixture["second"] = second
        fixture["mixed_custom"] = args.mixed_custom
    expected_route = route or {"provider": "faux", "model": "faux-1"}
    with ExitStack() as stack:
        peer = Child("peer", [*observer, "peer", str(args.snapshot.parent)], args.peer_cpu, output, stack) if route else None
        if peer:
            base = f"http://127.0.0.1:{peer.exchange(fixture)['port']}"
        clients = {
            "pi": Child("pi", [*observer, "observe", str(args.snapshot.parent)], args.cpu, output, stack),
            "rust": Child("rust", [str(args.rust), "--ignored", "--exact", TEST,
                                  "--nocapture", "--test-threads=1"], args.cpu, output, stack),
        }
        for runtime, child in clients.items():
            actual_route = route
            if route:
                suffix = route.get("rust_suffix", route["suffix"]) if runtime == "rust" else route["suffix"]
                actual_route = {**route, "base": base + suffix}
            require(child.exchange({**fixture, "route": actual_route}), {"initialized": True}, f"{runtime} setup")

        def run_one(runtime, sample, trace):
            if peer:
                require(peer.exchange({"op": "prepare", "sample": sample}), {"prepared": True}, "wire peer prepared")
            data = clients[runtime].exchange({"op": "run", "sample": sample, "trace": trace,
                                              "materialize": args.materialize or args.apply_changes,
                                              "apply_changes": args.apply_changes})
            if peer:
                request, = peer.exchange({"op": "observed"})["requests"]
                if trace:
                    data["request"] = request
            check_call(data, label, runtime, policy["samples"][sample], not trace)
            return data

        preflight = []
        for sample, raw in enumerate(texts):
            pair = {runtime: run_one(runtime, sample, True) for runtime in RUNTIMES}
            # Store observations even when a comparison fails.
            preflight.append(pair)
            write_json(output / "preflight.json", preflight)
            for runtime, data in pair.items():
                if second:
                    validate_interleaved_trace(data, (raw, second[sample]), policy["slice_chars"], expected_route,
                                               runtime, args.mixed_custom)
                else:
                    validate_trace(data, raw, policy["slice_chars"], label, expected_route, runtime)
            if peer:
                require(wire_fact(pair["rust"]["request"], route, policy, "rust"),
                        wire_fact(pair["pi"]["request"], route, policy, "pi"), "equivalent decoded request")
        scores = None
        if not args.preflight_only:
            config = policy["scoring"]
            for phase, count in [("warmup", config["warmup_batches"]), ("batches", config["paired_batches"])]:
                rows = []
                with (output / f"{phase}.jsonl").open("x", encoding="utf-8") as log:
                    for batch in range(count):
                        order = list(RUNTIMES[::1 if batch % 2 == 0 else -1])
                        row = {"batch": batch, "order": order, "sample_order": [batch % 2, 1 - batch % 2]}
                        for runtime in order:
                            samples = {i: run_one(runtime, i, False) for i in row["sample_order"]}
                            row[runtime] = [samples[0], samples[1]]
                        rows.append(row)
                        log.write(json.dumps(row) + "\n")
                        log.flush()
                if phase == "batches":
                    scores = grade(rows, policy)
                    write_json(output / "score.json", scores)
                    if all("elapsed_ns" in call for row in rows for call in row["rust"] + row["pi"]):
                        write_json(output / "median-call-ns.json", median_call_times(rows))
        for child in clients.values():
            child.finish()
        if peer:
            peer.finish()
        return scores


def regrade(output, policy, labels):
    scores = {}
    for label in labels:
        folder = output / label
        rows = [json.loads(line) for line in (folder / "batches.jsonl").read_text(encoding="utf-8").splitlines()]
        for row in rows:
            require(row["sample_order"], [row["batch"] % 2, 1 - row["batch"] % 2], "alternating sample order")
            for runtime in RUNTIMES:
                for call, sample in zip(row[runtime], policy["samples"], strict=True):
                    check_call(call, label, runtime, sample, True)
        score = grade(rows, policy)
        require(score, json.loads((folder / "score.json").read_text(encoding="utf-8")), "regraded score")
        times = folder / "median-call-ns.json"
        if times.is_file():
            require(median_call_times(rows), json.loads(times.read_bytes()), "regraded median call durations")
        scores[label] = score
    return scores


def baseline(snapshot, routes):
    units = ["index", "models", "providers/faux", "utils/streaming-json",
             "api/openai-responses-shared", *(f"api/{route['api']}" for route in routes.values() if route)]
    proof = verify_baseline(snapshot, [*(f"packages/ai/src/{entry}.ts" for entry in units),
                                       *(f"packages/ai/test/{entry}.ts" for entry in (
                                           "streaming-tool-arguments.test", "bedrock-stream-state.test", "memory-helpers",
                                       ))], [("ai", f"{entry}.js") for entry in units])
    require(proof["node"], "v24.13.0", "locked Node runtime")
    if any(route and route.get("transport") == "websocket" for route in routes.values()):
        module = snapshot.parent / "node_modules/ws"
        proof["ws"] = {name: file_hash(module / name)
                       for name in ("package.json", "wrapper.mjs", "lib/websocket-server.js")}
    return proof


def budget_failures(scores):
    return {label: {runtime: [key for key in ("large_small", "large_json") if not row[f"{key}_pass"]]
                    for runtime, row in pair.items() if not (row["large_small_pass"] and row["large_json_pass"])}
            for label, pair in scores.items() if any(not (row["large_small_pass"] and row["large_json_pass"])
                                                     for row in pair.values())}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path)
    parser.add_argument("--rust", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--regrade", type=Path)
    parser.add_argument("--route", action="append")
    parser.add_argument("--cpu", type=int, default=4)
    parser.add_argument("--peer-cpu", type=int, default=8)
    parser.add_argument("--preflight-only", action="store_true")
    parser.add_argument("--interleaved", action="store_true", help="measure two interleaved Responses tool calls")
    parser.add_argument("--mixed-custom", action="store_true", help="interleave a function and a grammar custom tool")
    view_group = parser.add_mutually_exclusive_group()
    view_group.add_argument("--materialize", action="store_true", help="read both tool previews at each delta")
    view_group.add_argument("--apply-changes", action="store_true", help="update both tool previews from Rust JSON changes")
    args = parser.parse_args()
    if args.mixed_custom:
        args.interleaved = True
        if args.materialize or args.apply_changes:
            parser.error("mixed measurements use the unmaterialized drain")
    policy = json.loads(FIXTURE.read_text(encoding="utf-8"))
    labels = args.route or (["openai-responses-sse"] if args.interleaved else policy["routes"])
    admitted = INTERLEAVED_ROUTES if args.interleaved else policy["routes"]
    if len(set(labels)) != len(labels) or set(labels) - set(admitted):
        parser.error("routes must be unique entries of the frozen fixture")
    read_previews = args.materialize or args.apply_changes
    if read_previews and not args.interleaved:
        parser.error("preview measurement requires two interleaved tools")
    texts = argument_text(policy)
    if args.interleaved:
        for sample, text in zip(policy["samples"], texts, strict=True):
            size = sample["json_bytes"]
            if args.mixed_custom:
                raw = json.loads(text)["content"]
                sample.update(interleaved=True, mixed_custom=True,
                              json_bytes=size + len(json.dumps({"source": raw}, separators=(",", ":"))),
                              deltas=sample["deltas"] + ceil(len(raw) / policy["slice_chars"]) + 1)
            else:
                sample.update(interleaved=True, json_bytes=2 * size, deltas=2 * sample["deltas"])
            if read_previews:
                sample["read_previews"] = True
            if args.materialize:
                slices = range(policy["slice_chars"], size, policy["slice_chars"])
                sample["materialized_rust_units"] = 4 * sum(slices) + 3 * size
    if read_previews:
        policy["scoring"].update(warmup_batches=3, paired_batches=10)
    if args.regrade:
        scores = regrade(args.regrade, policy, labels)
        print(json.dumps({"scores": scores, "over_budget": budget_failures(scores)}, indent=2))
        return int(not read_previews and bool(budget_failures(scores)))
    if not (args.rust and args.snapshot and args.output and platform.system() in {"Linux", "Windows"}):
        parser.error("measurements need --snapshot, --rust and --output on Linux or Windows")
    if platform.system() == "Windows":
        args.cpu = args.peer_cpu = None
    wire = json.loads(WIRE.read_text(encoding="utf-8"))["routes"]
    soak_fixture = FIXTURE_DIR / "transport-soak.json"
    codex_key = json.loads(soak_fixture.read_bytes())["synthetic_codex_key"]
    routes = {label: ({**wire[label], "key": codex_key if wire[label]["auth"] == "codex" else "q05-tool-fixture-key",
                       "family": "mistral" if label == "mistral-conversations-sse" else wire[label]["family"]}
                      if label != "faux" else None) for label in labels}
    args.output.mkdir()
    proof = baseline(args.snapshot, routes)
    require(proof["revision"], policy["pi_revision"], "Pi revision")
    files = [FIXTURE, WIRE, soak_fixture, OBSERVER, OBSERVER.parents[1] / "tool_arguments_q05_frames.mjs", Path(__file__),
             REPO_ROOT / "Cargo.lock", REPO_ROOT / "crates/opi-ai/tests/tool_arguments_q05.rs",
             REPO_ROOT / "crates/opi-ai/tests/tool_arguments_q05/allocator.rs",
             REPO_ROOT / "crates/opi-ai/tests/wire_q05/route.rs", HERE / "performance/wire_q05_compare.py"]
    write_json(args.output / "environment.json", {
        "platform": platform.platform(), "baseline": proof,
        "rust": {"executable": str(args.rust), "sha256": file_hash(args.rust)},
        "inputs": {str(path.relative_to(REPO_ROOT)): file_hash(path) for path in files},
        "consumer_cpu": args.cpu, "peer_cpu": args.peer_cpu,
        "interleaved": args.interleaved,
        "mixed_custom": args.mixed_custom,
        "materialize": args.materialize,
        "apply_changes": args.apply_changes,
        "scoring": policy["scoring"],
    })
    if args.cpu is not None:
        os.sched_setaffinity(0, os.sched_getaffinity(0) - {args.cpu, args.peer_cpu, args.cpu ^ 1, args.peer_cpu ^ 1})
    scores = {}
    errors = {}
    for label, route in routes.items():
        print(f"Replaying {label}", flush=True)
        try:
            result = run_route(args, label, route, args.output / label, policy, texts)
            if result:
                scores[label] = result
        except (ValueError, OSError, subprocess.TimeoutExpired) as error:
            # Avoid echoing entire argument bodies from failed preflight assertions.
            errors[label] = str(error)[:350]
            print(f"{label}: {errors[label]}", file=sys.stderr, flush=True)
    write_json(args.output / "errors.json", errors)
    over_budget = budget_failures(scores)
    write_json(args.output / "over-budget.json", over_budget)
    return 2 if errors else int(not read_previews and bool(over_budget))


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, OSError) as error:
        print(error, file=sys.stderr)
        sys.exit(2)
