"""Replay streaming tool argument fixtures through the selected Pi build and release Rust."""
import argparse
import json
from pathlib import Path
import platform
from statistics import median
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import REPO_ROOT, file_hash, require, run_json, runtime_environment
from performance.measure_tool_arguments_q05 import FIXTURE as LONG, WIRE, argument_text
from providers.replay_provider_wire import PARTIAL
from pi_source import agent_arguments, agent_target, check_agent_target, selected_cases
from rust_probe import build_probe

HERE = Path(__file__).resolve().parents[1]
TOOLS = HERE / "tools"
OBSERVER = TOOLS / "agent/observe_agent_partial_json.mjs"
RUST = OBSERVER.with_suffix(".rs")
SCHEMA = {"type": "object", "properties": {
    "path": {"type": "string"}, "count": {"type": "integer"}, "content": {"type": "string"},
}, "required": ["path"]}
EXTERNS = frozenset({"opi_ai", "opi_agent", "serde", "serde_json", "futures_util", "tokio", "tokio_util"})


def expand():
    long = json.loads(LONG.read_bytes())
    short = json.loads(PARTIAL.read_bytes())
    q05 = json.loads(WIRE.read_bytes())["routes"]
    long_args = argument_text(long)
    cases = []
    for label in long["routes"]:
        route = None if label == "faux" else dict(q05[label])
        if route:
            route.update(base=route["suffix"], key="q05-tool-fixture-key")
            if label == "mistral-conversations-sse":
                route["family"] = "mistral"

        def add(name, parts, final, *, agent=False, mode="closed", **kwargs):
            if route is None:
                raw = json.dumps(final, ensure_ascii=False, separators=(",", ":"))
                size = long["slice_chars"]
                parts = [raw[index:index + size] for index in range(0, len(raw), size)]
            if mode == "cancel" and route is None:
                kwargs["cancelAt"] = 1
            nonempty = [index for index, part in enumerate(parts, 1) if part]
            checkpoints = nonempty if len(parts) < 50 else [2, len(parts) // 2, len(parts)]
            if "cancelAt" in kwargs:
                checkpoints = [index for index in checkpoints if index <= kwargs["cancelAt"]]
            cases.append({"id": f"{label}-{len(cases)}", "route": route, "label": label,
                          "name": name, "parts": parts, "checkpoints": checkpoints, "final": final,
                          "agent": agent, "mode": mode, **kwargs})

        for raw, sample in zip(long_args, long["samples"], strict=True):
            size = long["slice_chars"]
            parts = [raw[index:index + size] for index in range(0, len(raw), size)]
            add(f"long-{sample['chars']}", parts, json.loads(raw))
            # Run the same long history and real tool callback for every route.
            add(f"long-{sample['chars']}", parts, json.loads(raw), agent=True)
        if route:
            for name, rows in short.items():
                add(name, [row["delta"] for row in rows], rows[-1]["final"],
                    invalid=rows[-1]["invalid"],
                    previews=[row["typed"] for row in rows if row["delta"]])

        good = ['{"path":"memory","count":', '"7"}']
        final = {"path": "memory", "count": "7"}
        for name, parts, value, mode in (
            ("coercion", good, final, "closed"),
            ("schema-reject", ['{"count":', "7}"], {"count": 7}, "closed"),
            ("length", good, final, "length"),
            ("cancel", good, final, "cancel"),
        ):
            if mode == "cancel" and route is None:
                value = final | {"content": "12345678" * 12}
            add(name, parts, value, agent=True, mode=mode)
            if mode in {"length", "cancel"}:
                add(name, parts, value, mode=mode)
        if route:
            for name, parts, value, mode, invalid in (
                ("syntax-reject", ['{"path":"memory"', ',"count":7'], {}, "closed", True),
                ("repair", ['{"path":"line\n', 'two","count":"7"}'], {"path": "line\ntwo", "count": "7"}, "closed", False),
                ("eof", good, final, "eof", False),
            ):
                add(name, parts, value, agent=True, mode=mode, invalid=invalid)
                if mode == "eof":
                    add(name, parts, value, mode=mode)
            if route["family"] in {"anthropic", "bedrock", "pi", "responses"}:
                for agent in (False, True):
                    add("missing-close", good, final, agent=agent, mode="missing-close")
                    add("missing-close-prefix", good[:1], final, agent=agent, mode="missing-close")
            for agent in (False, True):
                add("eof-prefix", good[:1], final, agent=agent, mode="eof-open")
                add("transport-loss", good[:1], final, agent=agent, mode="transport-loss")
                add("length-open", good[:1], final, agent=agent, mode="length-open")
                add("cancel-prefix", good[:1], final, agent=agent, mode="cancel")
        if route and route["family"] == "responses":
            raw_three = '{"path":"memory","count":"3"}'
            raw_seven = '{"path":"memory","count":"7"}'
            for agent in (False, True):
                add("done-suffix", good[:1], final, agent=agent, forceDone=raw_seven, observedOnly=[2])
                add("done-replace", [raw_three], final, agent=agent, forceDone=raw_seven, placeholder=True)
                add("done-invalid", ['{"path":"memory"}'], {}, agent=agent, invalid=True, forceDone='{"path":"memory"')
                add("done-late", good, final, agent=agent, late=True)
                add("done-only", [], final, agent=agent, doneOnly=True)
                add("terminal-backfill", good, final, agent=agent, mode="terminal-backfill")
                add("terminal-open-item", good, final, agent=agent, mode="terminal-backfill", backfillStatus="in_progress")
                add("terminal-wrong-item", good, final, agent=agent, mode="terminal-backfill", backfillConflict=True)
                add("unindexed-arguments", [raw_three], json.loads(raw_three), agent=agent, ignoredFrames=True)
                add("unindexed-close", good, final, agent=agent, ignoredEnd=True)
                add("wrong-kind-close", good, final, agent=agent, mixedEnd=True)
                add("conflicting-close-identity", [raw_three], final, agent=agent, forceDone=raw_seven, conflictEnd=True)
                alternate = ['{"path":"alternate","count":', '"3"}']
                add("interleaved", [good[0], alternate[0], good[1], alternate[1]], final, agent=agent,
                    interleave={"first": good, "second": alternate}, otherFinal=json.loads("".join(alternate)))
        if label == "openai-responses-sse":
            for raw, sample in zip(long_args, long["samples"], strict=True):
                other = raw.replace("/src/file.ts", "/src/next.ts", 1)
                size = long["slice_chars"]
                first, second = ([text[offset:offset + size] for offset in range(0, len(text), size)]
                                 for text in (raw, other))
                parts = [part for pair in zip(first, second, strict=True) for part in pair]
                for agent in (False, True):
                    add(f"long-interleaved-{sample['chars']}", parts, json.loads(raw), agent=agent,
                        interleave={"first": first, "second": second}, otherFinal=json.loads(other))
    return {"cases": cases, "prompt": long["prompt"], "maxTokens": long["max_tokens"], "schema": SCHEMA}


EVENT_ROUTES = ("azure-responses-sse", "codex-responses-sse", "codex-responses-websocket")


def event_cost_fixture(labels=EVENT_ROUTES[:2]):
    long = json.loads(LONG.read_bytes())
    routes = json.loads(WIRE.read_bytes())["routes"]
    codex_key = json.loads((WIRE.parent / "transport-soak.json").read_bytes())["synthetic_codex_key"]
    width = long["slice_chars"]
    cases = []
    for label in labels:
        route = routes[label]
        key = codex_key if route["auth"] == "codex" else "q05-tool-fixture-key"
        for raw, sample in zip(argument_text(long), long["samples"], strict=True):
            final = json.loads(raw)
            source = final["content"]
            first, second = [[text[i:i + width] for i in range(0, len(text), width)] for text in (raw, source)]
            cases.append({"id": f"{label}-{sample['chars']}", "route": route | {"base": route["suffix"], "key": key},
                          "name": "long-mixed", "mode": "closed", "agent": True, "eventCost": True,
                          "final": final, "parts": first, "interleave": {"first": first, "second": second},
                          "checkpoints": [], "expectedDeltas": len(first) + len(second) + 1})
    return {"cases": cases, "prompt": long["prompt"], "maxTokens": long["max_tokens"], "schema": SCHEMA}


def event_cost_score(output, fixture, hashes):
    all_metrics = []
    for index, digest in enumerate(hashes, 1):
        path = output / f"round-{index}.json"
        require(file_hash(path), digest, "agent event trace pin")
        trace = json.loads(path.read_bytes())
        metrics = {}
        for side in ("rust", "pi"):
            for case, row in zip(fixture["cases"], trace[side]["rows"], strict=True):
                name = case["id"]
                require(row["id"], name, "Agent sequence case")
                expected = sorted([case["final"], {"source": case["final"]["content"]}], key=lambda value: sorted(value))
                require(sorted(row["values"], key=lambda value: sorted(value)), expected, "both executed arguments")
                require(sorted(row["proposals"], key=lambda value: sorted(value)), expected, "both authorized arguments")
                require(row["result"]["stop"], "tool_use", "first turn completes both tools")
                require(row["finished"][-1]["text"], "received", "continuation consumes both results")
                requests = trace[side]["requests"][name]["wire"]
                method = "GET" if case["route"].get("transport") == "websocket" else "POST"
                require([(request["method"], request["path"]) for request in requests],
                        [(method, case["route"]["path"])] * 2, "Agent sends initial request and continuation")
                declaration = next(tool for tool in requests[0]["body"]["tools"] if tool["name"] == "write_grammar")
                require(declaration.get("format"), {"type": "grammar", "syntax": "lark", "definition": "start: /(.|\\n)+/"},
                        "registered grammar is projected")
                results = sorted(item["type"] for item in requests[1]["body"]["input"]
                                 if item.get("type") in ("custom_tool_call_output", "function_call_output"))
                require(results, ["custom_tool_call_output", "function_call_output"], "typed result round trip")
                serial = row["serial"]
                samples = serial["updates"]
                events = row["events"]
                require(len(samples), case["expectedDeltas"], "serialized all mixed tool deltas")
                require([entry[1] for entry in events if entry[0] == "tool_call_end"], [1, 0], "interleaved close order")
                require(all(bytes_ > 0 and ns >= 0 for bytes_, ns in serial["all"]), True, "serialization samples")
                metrics.setdefault(name, {})[side] = {
                    "events": len(serial["all"]), "tool_deltas": len(samples),
                    "tool_delta_bytes": sum(row[0] for row in samples),
                    "tool_delta_ns": sum(row[1] for row in samples),
                    "tool_delta_p50_ns": median(row[1] for row in samples),
                    "event_bytes": sum(row[0] for row in serial["all"]),
                    "event_ns": sum(row[1] for row in serial["all"]), "prompt_ns": serial["prompt_ns"],
                }
        all_metrics.append(metrics)
    return {"rounds": all_metrics, "observations": sum(len(row) for row in all_metrics)}


def case_id(row):
    return row["label"] + "/" + row["name"]


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, epilog="Run %(prog)s --list-cases alone to list case IDs and SDK or Agent entry points."
    )
    if "--list-cases" in sys.argv[1:]:
        if len(sys.argv) != 2:
            parser.error("use --list-cases alone")
        groups = {}
        for row in expand()["cases"]:
            groups.setdefault(case_id(row), set()).add("Agent" if row["agent"] else "SDK")
        for name, layers in groups.items():
            print(name, ",".join(layer for layer in ("SDK", "Agent") if layer in layers), sep="\t")
        return

    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--observe-only", action="store_true")
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--case", action="append", help="route/scenario, including both SDK and Agent when available")
    selection.add_argument("--event-cost", action="store_true", help="measure full Agent JSON on mixed Responses streams")
    parser.add_argument("--event-route", action="append", choices=EVENT_ROUTES)
    args = agent_arguments(parser)
    if args.repeat < (1 if args.observe_only else 3):
        parser.error("verification needs at least three paired rounds")
    output = args.output.resolve()
    labels = args.event_route or EVENT_ROUTES[:2]
    if args.event_route and (not args.event_cost or len(set(labels)) != len(labels)):
        parser.error("use unique --event-route selections with --event-cost")
    fixture = event_cost_fixture(labels) if args.event_cost else expand()
    if args.case:
        groups = dict.fromkeys(case_id(row) for row in fixture["cases"])
        selected = selected_cases(groups, args.case)
        fixture["cases"] = [row for row in fixture["cases"] if case_id(row) in selected]
        fixture["selection"] = list(selected)
    modules = ["index", "models", "providers/faux", "api/openai-responses-shared",
               "utils/json-parse", "utils/streaming-json", "utils/validation"]
    modules += sorted({f"api/{case['route']['api']}" for case in fixture["cases"] if case["route"]})
    install, baseline = agent_target(args,
        [f"packages/ai/src/{module}.ts" for module in modules] + [
            f"packages/ai/test/{test}.test.ts" for test in (
                "json-parse", "streaming-json", "streaming-tool-arguments", "bedrock-stream-state",
            )
        ] + ["packages/agent/src/agent-loop.ts", "packages/agent/src/agent.ts"],
        [("ai", f"{module}.js") for module in modules])
    if args.snapshot and args.event_cost and "codex-responses-websocket" in labels:
        for entry in ("package.json", "wrapper.mjs", "lib/websocket.js", "lib/websocket-server.js"):
            baseline["dist"][f"ws/{entry}"] = file_hash(install / "node_modules/ws" / entry)
    output.mkdir()
    path = output / "cases.json"
    path.write_text(json.dumps(fixture, ensure_ascii=False), encoding="utf-8")
    candidate = build_probe(args.cargo_log, output, source=RUST, release=True, externs=EXTERNS,
                            stem="observe-agent-partial-json")
    command = ["node", "--experimental-import-meta-resolve", str(OBSERVER), str(install),
               candidate["exe"], str(path), baseline["version"]]
    utility = run_json(["node", "--experimental-import-meta-resolve", str(TOOLS / "streaming/observe_partial_json.mjs"),
                        str(install), str(PARTIAL), baseline["version"]], REPO_ROOT)
    rust = run_json([candidate["exe"], "--utility", str(PARTIAL)], REPO_ROOT)
    (output / "utility.json").write_text(json.dumps({"pi": utility, "rust": rust}, ensure_ascii=False), encoding="utf-8")
    if not args.observe_only:
        require(rust["trace"], utility["trace"], "helper, incremental preview and strict final values")
    rounds = []
    for index in range(args.repeat):
        target = output / f"round-{index + 1}.json"
        # Stream traces go straight to the archive file rather than the console.
        with target.open("xb") as stdout, target.with_suffix(".stderr").open("xb") as stderr:
            process = subprocess.run(command, cwd=REPO_ROOT, env=runtime_environment() | {"AWS_MAX_ATTEMPTS": "1"},
                                     stdout=stdout, stderr=stderr, timeout=420)
        require(process.returncode, 0, f"loopback trace (see {target.with_suffix('.stderr')})")
        rounds.append(file_hash(target))
        print(f"round {index + 1}: {len(fixture['cases'])} paired cases", flush=True)
    check_agent_target(install, baseline)
    require(file_hash(Path(candidate["exe"])), candidate["sha256"], "unchanged consumer")
    paths = (RUST, OBSERVER, TOOLS / "pi_runtime.mjs", HERE / "agent/replay_agent_partial_json.py",
             HERE / "agent/compare_agent_partial_json.py", TOOLS / "tool_arguments_q05_frames.mjs",
             TOOLS / "wire_q05_frames.mjs", TOOLS / "streaming/observe_partial_json.mjs", PARTIAL, LONG, WIRE,
             REPO_ROOT / "crates/opi-ai/tests/wire_q05/route.rs", REPO_ROOT / "Cargo.lock")
    (output / "report.json").write_text(json.dumps({"baseline": baseline, "candidate": candidate,
        "platform": platform.platform(), "command": command, "rounds": rounds,
        "mode": "observe-only" if args.observe_only else "verify", "selection": fixture.get("selection"),
        "cases_sha256": file_hash(path), "sources": {str(p.relative_to(REPO_ROOT)): file_hash(p) for p in paths},
        "utility_checkpoints": utility["trace"]["checkpoints"]}, indent=2), encoding="utf-8")
    if not args.observe_only:
        if args.event_cost:
            metrics = event_cost_score(output, fixture, rounds)
            (output / "event-cost.json").write_text(json.dumps(metrics, indent=2) + "\n", encoding="utf-8")
            print(f"{metrics['observations']} mixed Agent measurements passed", flush=True)
            return 0
        from agent.compare_agent_partial_json import verify
        return verify(output, fixture)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
