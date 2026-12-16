"""Assert request, event and ownership equivalence with explicit retained differences."""
import argparse
from copy import deepcopy
import json
from pathlib import Path
from uuid import UUID
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from agent.replay_agent_strict_cleanup import fixture, write


STATUS = {"ok": 200, "hold": 200, "stream-error": 200, "grammar": 400, "count": 400,
          "union": 400, "wrong": 400, "different-case": 400, "validation-422": 422,
          "validation-403": 403, "throttle": 429, "transient": 503, "conflict": 409}
BEGIN = ["agent_start", "turn_start", "message_start:user", "message_end:user"]
UPDATES = ["text_start", "text_delta", "text_end"]


def expected_tool_names(step):
    initial = ["require", "ordinary"] if step["requireOnly"] else ["prefer", "require", "ordinary"]
    return initial + [f"prefer_{index}" for index in range(step["extraPrefer"])]


def expected_tools(step, preferred):
    tools = []
    for name in expected_tool_names(step):
        strict = name == "require" or (name.startswith("prefer") and preferred)
        keys = ["query"]
        if name == "prefer" and step["optionalFields"]:
            keys = [f"query_{index}" for index in range(step["optionalFields"])]
        schema = {"type": "object", "properties": {key: {"type": "string"} for key in keys}}
        if strict:
            schema.update(required=keys, additionalProperties=False)
            schema["properties"] = {key: {"anyOf": [{"type": "string"}, {"type": "null"}]} for key in keys}
        definition = {"name": name, "description": name}
        if strict:
            definition["strict"] = True
        if step["route"] == "anthropic":
            schema.setdefault("required", [])
            definition.update(input_schema=schema, eager_input_streaming=True)
        else:
            definition["inputSchema"] = {"json": schema}
        tools.append(definition)
    return tools


def expected_body(step, spec, tools):
    model = spec["models"][step["route"]]
    if step["route"] == "anthropic":
        return "/v1/messages?beta=true", {
            "model": model, "stream": True, "max_tokens": spec["maxTokens"],
            "thinking": {"type": "disabled"}, "tools": tools,
            "messages": [{"role": "user", "content": [{"type": "text", "text": spec["prompt"]}]}],
        }
    return f"/model/{model}/converse-stream", {
        "messages": [{"role": "user", "content": [{"text": spec["prompt"]}]}],
        "inferenceConfig": {"maxTokens": spec["maxTokens"]},
        "toolConfig": {"tools": [{"toolSpec": tool} for tool in tools]},
    }


def oracle(step, side):
    strict, payload = list(step["strict"]), list(step["payload"])
    replies, downgrade = list(step["replies"][:len(strict)]), step["diagnostics"]
    if side == "rust" and step["id"] in ("missing-and-empty-6", "missing-and-empty-7"):
        strict = payload = [False]
    if side == "pi" and step["replies"][0] == "validation-403":
        strict = payload = [True, False]
        replies, downgrade = list(step["replies"]), True
    if side == "pi" and step["route"] == "anthropic" and step["session"] == "auth":
        strict = payload = [False]
    return strict, payload, replies, downgrade


def stream_events(step, side, replies):
    events = []
    if replies[-1] == "ok":
        events = ["start", *UPDATES, "done"]
    elif replies[-1] in ("hold", "stream-error"):
        events = ["start", *UPDATES[:2], "error"]
    else:
        events = ["error"]
    if side == "rust" and step["entry"] == "agent":
        events = [event for event in events if event in UPDATES]
    return events


def attempt_numbers(strict):
    number = 0
    previous = object()
    for variant in strict:
        number = number + 1 if variant == previous else 1
        previous = variant
        yield number


def phases(step, payload, strict, replies, side):
    observed = []
    prior = object()
    for flags, reply in zip(strict, replies, strict=True):
        if flags != prior:
            observed.append("payload")
        observed.append(f"response:{STATUS[reply]}")
        prior = flags
    effect = step["effect"]
    if effect == "cleanup-rejection":
        observed.insert(2, "cleanup")
    if effect in ("abort-variant", "abort-adaptive"):
        observed += ["payload"] * (len(payload) - observed.count("payload"))
    if effect == "abort-rejection":
        observed += ["cancel", "observer-released" if side == "pi" else "observer-dropped"]
    return observed


def compare(observation, spec):
    cases = spec["cases"]
    failed = []
    checked = 0
    normalized = {"pi": {}, "rust": {}}
    counts = {side: {"calls": 0, "posts": 0, "payloads": 0, "cleanup": 0, "held": 0}
              for side in normalized}

    def equal(actual, expected, label):
        nonlocal checked
        checked += 1
        if actual != expected:
            failed.append([label, actual, expected])

    for side, report in normalized.items():
        check_ids = set()
        equal(set(observation[side]) == set(cases), True, f"{side}/scenario set")
        for case, steps in cases.items():
            rows = observation[side][case]
            equal([row["id"] for row in rows], [step["id"] for step in steps], f"{side}/{case}/step list")
            for step, row in zip(steps, rows, strict=True):
                name = step["id"]
                label = f"{side}/{name}"
                if "route" not in step:
                    expected = "EmptySessionId" if side == "rust" and step["session"] == "" else "ok"
                    equal(row.get("cleanup"), expected, f"{label}/cleanup")
                    counts[side]["cleanup"] += 1
                    report[name] = row
                    continue
                counts[side]["calls"] += 1
                requests = observation["wire"][side].get(name, [])
                counts[side]["posts"] += len(requests)
                counts[side]["payloads"] += len(row["payloads"])
                strict, payload, replies, downgrade = oracle(step, side)
                bedrock = step["route"] == "bedrock"
                sent = [[request["reply"], request["status"]] for request in requests]
                equal(sent, [[reply, STATUS[reply]] for reply in replies], f"{label}/POST order")
                equal(row["payloads"], [expected_tools(step, flags) for flags in payload], f"{label}/payload tools")
                cap = min(step["retries"] + 1, step["hostAttempts"]) if bedrock else step["retries"] + 1
                attempts = list(attempt_numbers(strict))
                previous = None
                for index, (request, flags, attempt) in enumerate(zip(requests, strict, attempts)):
                    path, body = expected_body(step, spec, expected_tools(step, flags))
                    equal([request["path"], request["body"], request["auth"]],
                          [path, body, "sigv4" if bedrock else "api-key"], f"{label}/POST {index + 1} body and route")
                    if bedrock:
                        invocation = request["invocation"]
                        equal(str(UUID(invocation)), invocation, f"{label}/invocation format")
                        equal(request["attempt"], f"attempt={attempt}; max={cap}", f"{label}/attempt {index + 1}")
                        if attempt == 1:
                            equal(invocation in check_ids, False, f"{label}/new command ID")
                            check_ids.add(invocation)
                        else:
                            equal(invocation, previous, f"{label}/frozen command ID")
                        previous = invocation
                raw_phases = row["phases"]
                primary = [phase for phase in raw_phases if phase == "payload" or
                           phase.startswith(("response:", "observer-")) or phase == "cleanup" or
                           (phase == "cancel" and step["effect"] == "abort-rejection")]
                equal(primary, phases(step, payload, strict, replies, side), f"{label}/payload, response and cleanup order")
                equal(row["executes"], 0, f"{label}/executions")
                expected_stream = stream_events(step, side, replies)
                equal(row["stream"], expected_stream, f"{label}/stream events")
                check_terminal(row, step, side, downgrade, replies, equal, label)
                check_agent(row, step, side, attempts, cap, expected_stream, replies, equal, label)
                report[name] = {**row, "sent": sent, "attempts": requests and
                                [request["attempt"] for request in requests]}
        equal(set(observation["wire"][side]) == {key for key, row in report.items() if row.get("sent")},
              True, f"{side}/unowned requests")
    held_ids = sorted(step["id"] for steps in cases.values() for step in steps if step.get("effect") == "abort-body")
    check_resources(observation["resources"], counts, held_ids, equal)
    return {"assertions": checked, "mismatches": failed, "counts": counts, "observations": normalized}


def check_terminal(row, step, side, downgrade, replies, equal, label):
    terminal = row["terminal"]
    stopped = step["terminal"]
    rollback = side == "rust" and step["entry"] == "agent" and stopped == "aborted"
    visible_text = "ready" if replies[-1] in ("ok", "hold", "stream-error") else ""
    equal(terminal["stop"], stopped, f"{label}/terminal")
    equal(terminal["text"], "" if rollback else visible_text, f"{label}/terminal text")
    equal(terminal["leakedCredential"], False, f"{label}/credential protection")
    if side == "rust":
        equal(terminal["canary"], False, f"{label}/rejection redaction")
        if step["replies"][0] == "validation-403":
            equal(terminal.get("category"), "Auth", f"{label}/auth failure")
    elif downgrade:
        equal(terminal["canary"], True, f"{label}/Pi diagnostic carries body")
    expected = [f"{step['route']}_strict_tools_fallback"] if downgrade and not rollback else []
    equal(terminal["downgrade"], expected, f"{label}/terminal downgrade")
    if step["entry"] == "agent":
        equal(row.get("assistantEnd"), visible_text, f"{label}/delivered assistant text")
        if side == "rust":
            equal(row["agentDiagnostics"].count("provider_strict_downgrade"), int(downgrade),
                  f"{label}/Agent downgrade diagnostic")
    timeline = row["phases"]
    positions = [index for index, phase in enumerate(timeline) if phase.startswith("response:")]
    stream = [index for index, phase in enumerate(timeline) if phase.startswith("stream:")]
    equal(not stream or (positions and stream[0] > positions[-1]), True, f"{label}/response before stream")
    if step["terminal"] == "aborted":
        equal(timeline.count("cancel"), 1, f"{label}/one cancellation")
        if "cancel" in timeline:
            before = {"abort-body": "stream:text_delta", "abort-rejection": "response:400",
                      "abort-variant": "payload", "abort-adaptive": "payload"}[step["effect"]]
            cancel = timeline.index("cancel")
            equal(before in timeline[:cancel] and cancel > positions[-1], True, f"{label}/cancellation timing")
            if side == "rust" and step["entry"] == "agent":
                equal("agent:agent_end" in timeline[cancel + 1:], True, f"{label}/Agent settles after cancel")
            else:
                equal("stream:error" in timeline[cancel + 1:], True, f"{label}/stream settles after cancel")


def check_agent(row, step, side, attempts, cap, events, replies, equal, label):
    if step["entry"] != "agent":
        equal(row["agent"], [], f"{label}/no Agent lifecycle")
        return
    updates = ["message_update:assistant"] * sum(event in UPDATES for event in events)
    core = [*BEGIN, "message_start:assistant", *updates, "message_end:assistant", "turn_end", "agent_end"]
    lifecycle = [event.removesuffix(":assistant") if event == "turn_end:assistant" else event
                 for event in row["agent"] if not event.startswith(("retry:", "retry_end:"))]
    equal(lifecycle, core, f"{label}/Agent lifecycle")
    history = ["system", "user"]
    if side == "pi" or step["terminal"] == "stop":
        history.append("assistant")
    equal(row["history"], history, f"{label}/durable history")
    retry = []
    for attempt, reply in zip(attempts, replies, strict=True):
        if attempt > 1 and side == "rust":
            retry.append(f"agent:retry:{attempt - 1}:{cap - 1}")
        retry.append(f"response:{STATUS[reply]}")
    actual = [phase for phase in row["phases"] if phase.startswith(("agent:retry:", "response:"))]
    equal(actual, retry, f"{label}/retry in response order")
    ends = []
    if side == "rust" and max(attempts) > 1 and step["terminal"] != "aborted":
        ends = [f"retry_end:{max(attempts) - 1}:{str(step['terminal'] == 'stop').lower()}"]
    equal([event for event in row["agent"] if event.startswith("retry_end:")], ends, f"{label}/retry settlement")


def check_resources(resources, counts, held_ids, equal):
    for stage in ("pi", "final"):
        row = resources[stage]
        equal((row["live"], row["jobs"]), (0, 0), f"{stage}/peer baseline")
        equal(row["accepted"], row["closed"], f"{stage}/accepted TLS sockets all closed")
    for side in counts:
        held = [run for run in resources["final"]["held"] if run["side"] == side]
        equal(sorted(run["id"] for run in held), held_ids, f"{side}/held responses")
        for run in held:
            equal((run["released"], run["finished"], run.get("acknowledged")),
                  (True, False, True), f"{side}/{run['id']}/released in process")
        counts[side]["held"] = len(held)


def controls(observation, spec):
    case = "bedrock-agent-retry"
    first = f"{case}-0"
    held = "pi/anthropic-cancel-2"

    def swap_responses(copy):
        phases = copy["rust"][case][0]["phases"]
        first, second = phases.index("response:429"), phases.index("response:400")
        phases[first], phases[second] = phases[second], phases[first]

    def lose_strict_requirement(copy):
        tools = copy["rust"]["bedrock-adaptive-cancel"][0]["payloads"][1]
        tools[1].pop("strict")

    mutations = [
        ("bedrock-agent-retry", "missing retry send", f"rust/{first}/POST order",
         lambda copy: copy["wire"]["rust"][first].pop(1)),
        ("bedrock-agent-retry", "reuse old invocation", f"rust/{first}/new command ID",
         lambda copy: copy["wire"]["rust"][first][2].update(invocation=copy["wire"]["rust"][first][0]["invocation"])),
        ("bedrock-adaptive-cancel", "erase required strict flag", "rust/bedrock-adaptive-cancel-0/payload tools", lose_strict_requirement),
        ("bedrock-agent-retry", "swap response callbacks", f"rust/{first}/payload, response and cleanup order", swap_responses),
        ("named-and-global", "clear unrelated session", "rust/named-and-global-7/payload tools",
         lambda copy: copy["rust"]["named-and-global"][7]["payloads"][0][0].update(strict=True)),
        ("anthropic-failed-limits", "lose pre-start downgrade diagnostic", "rust/anthropic-failed-limits-6/terminal downgrade",
         lambda copy: copy["rust"]["anthropic-failed-limits"][6]["terminal"].update(downgrade=[])),
        ("anthropic-cancel", "open socket", f"{held}/released in process",
         lambda copy: copy["resources"]["final"]["held"][0].update(released=False)),
        ("bedrock-cancel", "commit cancelled assistant", "rust/bedrock-cancel-6/durable history",
         lambda copy: copy["rust"]["bedrock-cancel"][6]["history"].append("assistant")),
    ]
    results = []
    for group, name, expected_failure, mutate in mutations:
        if group not in spec["cases"]:
            continue
        modified = deepcopy(observation)
        mutate(modified)
        labels = [row[0] for row in compare(modified, spec)["mismatches"]]
        if expected_failure not in labels:
            raise ValueError(f"negative control {name} escaped its assertion: {labels}")
        results.append({"name": name, "assertion": expected_failure})
    return results


def verify(output, spec):
    rounds = sorted(path for path in output.glob("round-*.json") if path.stem[6:].isdigit())
    reference = None
    for trace in rounds:
        observation = json.loads(trace.read_bytes())
        report = compare(observation, spec)
        write(trace.with_suffix(".comparison.json"), report)
        if report["mismatches"]:
            print(f"{trace.name}: {len(report['mismatches'])} mismatches")
            for label, _, _ in report["mismatches"][:20]:
                print(f"  {label}")
            return 1
        if reference is not None and report != reference:
            print(f"{trace.name}: normalized observations changed")
            return 1
        reference = report
        print(f"{trace.name}: {report['assertions']} assertions; {report['counts']}")
    if reference is None:
        raise ValueError("no raw rounds")
    verified = controls(observation, spec)
    write(output / "comparison.json", {**reference, "controls": verified, "rounds": len(rounds)})
    print(f"{len(verified)} deliberate mutations rejected")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path)
    args = parser.parse_args()
    raw = json.loads(args.trace.read_bytes())
    spec = json.loads(args.trace.with_name("cases.json").read_bytes())
    report = compare(raw, spec)
    print(json.dumps({key: value for key, value in report.items() if key != "observations"}, indent=2))
    return int(bool(report["mismatches"]))


if __name__ == "__main__":
    raise SystemExit(main())
