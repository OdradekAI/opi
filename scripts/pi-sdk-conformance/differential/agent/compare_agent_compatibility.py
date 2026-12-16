"""Validate the compatibility trace with explicit transport and lifecycle expectations."""
from copy import deepcopy
from uuid import UUID

from agent.compare_agent_strict_cleanup import (BEGIN, STATUS, attempt_numbers, check_agent, expected_body,
                                          expected_tools, stream_events)


def oracle(step, side):
    strict = list(step["strict"])
    stop = step["terminal"]
    if step["effect"] == "native-retry-budget" and side == "rust":
        strict, stop = [True], "error"
    if step["effect"] == "missing-provider":
        strict, stop = ([True], "stop") if side == "pi" else ([], "error")
    return strict, list(step["replies"][:len(strict)]), stop


def body_for(step, spec, strict):
    route = step["route"]
    selected = step["model"] or spec["models"][route]
    source = {**spec, "models": {route: selected}}
    path, body = expected_body(step, source, expected_tools(step, strict))
    if route == "anthropic" and step["compat"] not in ("simple", "complete-simple", "agent"):
        del body["thinking"]
    target = body if route == "anthropic" else body["inferenceConfig"]
    max_key = "max_tokens" if route == "anthropic" else "maxTokens"
    if step["options"] == "neutral":
        target.update(temperature=0.25)
        target[max_key] = 41
    if step["options"] == "native":
        target.update(temperature=0.25)
        if route == "anthropic":
            body["tool_choice"] = {"type": "auto"}
        else:
            body["toolConfig"]["toolChoice"] = {"auto": {}}
            body["requestMetadata"] = {"fixture": "native"}
    if step["omitMax"]:
        if "anthropic.claude" in selected:
            target[max_key] = 128000
        else:
            del target[max_key]
    return path, body


def check_request_sequence(step, spec, side, row, sends, strict, replies, equal, label):
    injected = step["compat"] in ("direct", "complete-direct")
    credential = "injected" if injected else "explicit" if step["effect"] == "missing-provider" else "resolver"
    equal([req["reply"] for req in sends], replies, f"{label}/POST order")
    attempts = list(attempt_numbers(strict))
    previous = None
    for send, expected, attempt in zip(sends, strict, attempts):
        path, body = body_for(step, spec, expected)
        equal(send["path"], path, f"{label}/POST path")
        equal(send["body"], body, f"{label}/POST payload")
        equal(send["status"], STATUS[send["reply"]], f"{label}/HTTP response status")
        equal(send["auth"], "sigv4" if step["route"] == "bedrock" else "api-key", f"{label}/authentication")
        equal(send["credential"], credential, f"{label}/credential selection")
        if step["route"] == "bedrock":
            invocation = send["invocation"]
            equal(str(UUID(invocation)), invocation, f"{label}/invocation format")
            equal(invocation == previous, attempt > 1, f"{label}/invocation boundary")
            equal(send["attempt"], f"attempt={attempt}; max=2", f"{label}/Smithy send number")
            previous = invocation
    variants = [flag for flag, attempt in zip(strict, attempts) if attempt == 1]
    pi_bedrock_pre_cancel = side == "pi" and step["route"] == "bedrock" and step["effect"] == "pre-cancel"
    if pi_bedrock_pre_cancel:
        variants = [True]
    equal(row["payloads"], [expected_tools(step, flag) for flag in variants], f"{label}/payload callbacks")
    wanted = []
    for reply, attempt in zip(replies, attempts):
        if attempt == 1:
            wanted.append("payload")
        wanted.append(f"response:{STATUS[reply]}")
    if step["effect"] == "pre-cancel":
        wanted = ["cancel", "payload"] if pi_bedrock_pre_cancel else ["cancel"]
    if step["effect"] == "abort-backoff":
        wanted.append("cancel")
    if step["effect"] == "abort-rejection":
        wanted += ["cancel", "observer-released" if side == "pi" else "observer-dropped"]
    if step["effect"] == "abort-body":
        wanted.append("cancel")
    timeline = row["phases"]
    observed = [p for p in timeline if not p.startswith(("agent:", "stream:"))]
    equal(observed, wanted, f"{label}/payload response cancel order")
    return attempts


def check_delivery(step, spec, side, row, strict, replies, stop, equal, label):
    entry, effect = step["compat"], step["effect"]
    terminal = row["terminal"]
    agent = entry == "agent"
    complete = entry.startswith("complete-")
    delivery = "agent" if agent else "result" if complete else "stream"
    if side == "pi" and effect == "missing-api":
        delivery = "promise-rejection" if complete else "sync-throw"
    equal(row["compatibility"]["delivery"], delivery, f"{label}/delivery phase")
    text = "ready" if replies and replies[-1] in ("ok", "hold") else ""
    rolled_back = side == "rust" and agent and stop == "aborted"
    equal(terminal["stop"], stop, f"{label}/terminal")
    equal(terminal["text"], "" if rolled_back else text, f"{label}/terminal text")
    equal(terminal["leakedCredential"], False, f"{label}/credential protection")
    if side == "rust":
        equal(terminal["canary"], False, f"{label}/response redaction")
        resolver_calls = int(bool(strict) and entry not in ("direct", "complete-direct"))
        equal(row["compatibility"]["resolverCalls"], resolver_calls, f"{label}/resolver calls")
        if not agent and (stop == "aborted" or effect in ("missing-api", "missing-provider")):
            category = "Cancelled" if stop == "aborted" else "Config"
            equal(terminal.get("category"), category, f"{label}/typed failure")
    downgrade = [f"{step['route']}_strict_tools_fallback"] if step["diagnostics"] and not rolled_back else []
    equal(terminal["downgrade"], downgrade, f"{label}/terminal downgrade")
    if not agent and stop == "stop":
        equal(terminal["model"], step["model"] or spec["models"][step["route"]], f"{label}/terminal model")
    if complete or delivery in ("sync-throw", "promise-rejection"):
        events = []
    elif not replies:
        events = ["error"]
    else:
        events = stream_events(step, side, replies)
    equal(row["stream"], events, f"{label}/stream events")
    timeline = row["phases"]
    stream = [i for i, value in enumerate(timeline) if value.startswith("stream:")]
    responses = [i for i, value in enumerate(timeline) if value.startswith("response:")]
    if responses and stream:
        equal(responses[-1] < stream[0], True, f"{label}/response before stream")
    if stop == "aborted":
        terminal_phase = "agent:agent_end" if agent else "stream:error"
        if agent or stream:
            equal(timeline.index("cancel") < timeline.index(terminal_phase), True, f"{label}/cancel before terminal")


def compare(observation, spec):
    diffs = []
    checked = 0
    counts = {side: {"calls": 0, "posts": 0, "cleanup": 0, "held": 0, "payloads": 0, "agent": 0} for side in ("pi", "rust")}
    summary = {}

    def equal(actual, expected, label):
        nonlocal checked
        checked += 1
        if actual != expected:
            diffs.append([label, actual, expected])

    for side, count in counts.items():
        equal(set(observation[side]), set(spec["cases"]), f"{side}/scenario inventory")
        sent_ids, held_ids = set(), set()
        summary[side] = {}
        for group, cases in spec["cases"].items():
            rows = observation[side][group]
            equal([row["id"] for row in rows], [step["id"] for step in cases], f"{side}/{group}/order")
            for row, step in zip(rows, cases):
                id_ = step["id"]
                label = f"{side}/{id_}"
                if "route" not in step:
                    count["cleanup"] += 1
                    equal(row, {"id": id_, "cleanup": "ok"}, f"{label}/cleanup")
                    continue
                strict, replies, stop = oracle(step, side)
                sends = observation["wire"][side].get(id_, [])
                count["calls"] += 1
                count["posts"] += len(sends)
                count["payloads"] += len(row["payloads"])
                count["agent"] += int(step["entry"] == "agent")
                if sends:
                    sent_ids.add(id_)
                if step["effect"] == "abort-body":
                    held_ids.add(id_)
                attempts = check_request_sequence(step, spec, side, row, sends, strict, replies, equal, label)
                check_delivery(step, spec, side, row, strict, replies, stop, equal, label)
                if step["entry"] == "agent":
                    if step["effect"] == "abort-backoff" and side == "rust":
                        equal(row["agent"], [*BEGIN, "retry:1:1", "agent_end"], f"{label}/Agent backoff terminal")
                        equal(row["history"], ["system", "user"], f"{label}/Agent backoff history")
                        equal(row["agentDiagnostics"], ["provider_strict_downgrade", "provider_retry_attempt", "agent_cancelled"],
                              f"{label}/Agent backoff diagnostics")
                        equal(row["phases"][-4:], ["response:429", "agent:retry:1:1", "cancel", "agent:agent_end"],
                              f"{label}/Agent backoff order")
                    else:
                        check_agent(row, step, side, attempts, 2, row["stream"], replies, equal, label)
                equal(row["executes"], 0, f"{label}/no tool execution")
                summary[side][id_] = {**row, "posts": [{k: v for k, v in item.items() if k != "invocation"} for item in sends]}
        equal(set(observation["wire"][side]), sent_ids, f"{side}/peer request inventory")
        held = [record for record in observation["resources"]["final"]["held"] if record["side"] == side]
        equal(sorted(item["id"] for item in held), sorted(held_ids), f"{side}/held response inventory")
        for item in held:
            equal((item["released"], item["finished"], item["acknowledged"]), (True, False, True),
                  f"{side}/{item['id']}/peer closed before process exit")
        count["held"] = len(held)
    for stage, row in observation["resources"].items():
        equal((row["live"], row["jobs"], row["accepted"] - row["closed"]), (0, 0, 0), f"{stage}/peer baseline")
    return {"assertions": checked, "mismatches": diffs, "counts": counts, "observations": summary}


def controls(observation, spec):
    mutations = (
        ("bedrock-selection", "wrong model", "rust/bedrock-selection-2/POST path",
         lambda raw: raw["wire"]["rust"]["bedrock-selection-2"][0].update(path="/wrong-model")),
        ("bedrock-retry", "lost retry", "rust/bedrock-retry-2/POST order",
         lambda raw: raw["wire"]["rust"]["bedrock-retry-2"].pop(1)),
        ("bedrock-backoff-cancel", "erased cancellation diagnostic", "rust/bedrock-backoff-cancel-5/terminal downgrade",
         lambda raw: raw["rust"]["bedrock-backoff-cancel"][5]["terminal"].update(downgrade=[])),
        ("anthropic-selection", "resolved injection", "rust/anthropic-selection-4/resolver calls",
         lambda raw: raw["rust"]["anthropic-selection"][4]["compatibility"].update(resolverCalls=1)),
        ("anthropic-failures", "late missing API", "pi/anthropic-failures-2/delivery phase",
         lambda raw: raw["pi"]["anthropic-failures"][2]["compatibility"].update(delivery="stream")),
        ("bedrock-backoff-cancel", "lost post-cleanup strict flag", "rust/bedrock-backoff-cancel-9/POST payload",
         lambda raw: raw["wire"]["rust"]["bedrock-backoff-cancel-9"][0]["body"]["toolConfig"]["tools"][0]["toolSpec"].pop("strict")),
        ("anthropic-cancel", "socket released by process exit", "pi/anthropic-cancel-0/peer closed before process exit",
         lambda raw: raw["resources"]["final"]["held"][0].update(acknowledged=False)),
    )
    results = []
    for group, name, label, mutate in mutations:
        if group not in spec["cases"]:
            continue
        raw = deepcopy(observation)
        mutate(raw)
        if label not in {row[0] for row in compare(raw, spec)["mismatches"]}:
            raise ValueError(f"negative control escaped {name}: {label}")
        results.append({"name": name, "assertion": label})
    return results
