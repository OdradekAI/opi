"""Check reply arguments, non-execution, and real tool-result replay."""

import argparse
from collections import Counter
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import re


RAW_FAMILIES = {"chat", "responses", "anthropic", "bedrock"}
FAILED = {"aborted", "error"}
REDACTED = "[REDACTED]"
NOTE = "[opi:tool-call-not-executed:v1] "
LIMIT = 'Tool call "write" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.'


def decode(text):
    try:
        return json.loads(text)
    except (TypeError, ValueError):
        return None


def verdict(test, family, side):
    mode = test["mode"]
    if mode == "cancel":
        return "aborted"
    if mode.startswith("length"):
        return "length"
    if mode in {"eof", "eof-open", "transport-loss"} or test.get("ignoredEnd") or test.get("mixedEnd"):
        return "error"
    if mode == "missing-close":
        return "tool_use" if side == "pi" and family != "responses" else "error"
    if mode == "terminal-backfill":
        return "tool_use" if side == "rust" and test["name"] == "terminal-backfill" else "error"
    return "tool_use"


def block_closes(test, family, side, stop):
    mode = test["mode"]
    if test.get("ignoredEnd"):
        return side == "pi"  # Pi displays a second block for the unindexed close.
    if test.get("mixedEnd"):
        return False
    if mode in {"closed", "length"}:
        return True
    if mode == "terminal-backfill":
        return stop == "tool_use"
    if mode == "eof":
        return family != "chat" or side == "pi"
    if mode == "eof-open":
        return family == "mistral" or (family == "chat" and side == "pi")
    if mode == "length-open":
        return family in {"chat", "mistral"}
    return mode == "cancel" and family == "chat" and side == "pi"


def tool_id(family, index=0):
    return {"anthropic": "toolu_1", "bedrock": "tool_1", "responses": f"call_{index + 1}|fc_{index + 1}"}.get(
        family, "call_1"
    )


def fragments(test, family, side):
    parts = list(test["parts"])
    if test["mode"] == "cancel":
        parts = parts[:test.get("cancelAt", len(parts))]
    if test["name"] == "done-suffix":
        parts.append(test["forceDone"][len(parts[0]):])
    if (side == "rust" and family in {"chat", "responses"}) or (side == "pi" and family == "faux"):
        parts = [piece for piece in parts if piece]
    if family == "mistral" or (family == "chat" and side == "pi"):
        parts.insert(0, "")
    indexes = [index % 2 if test.get("interleave") else int(family == "bedrock") for index in range(len(parts))]
    return list(zip(indexes, parts, strict=True))


def trace_events(check, test, trace, family, side, stop, follow):
    agent = test["agent"]
    events = trace["events"]
    reasoning = ["thinking_start", "thinking_delta", "thinking_end"] if family == "bedrock" else []
    ids = [tool_id(family)]
    if test.get("interleave"):
        ids.append(tool_id(family, 1))
    if test.get("ignoredEnd") and side == "pi":
        ids.append(tool_id(family))
    indexes = list(range(int(family == "bedrock"), int(family == "bedrock") + len(ids)))
    start_ids = [value.split("|")[0] for value in ids] if family == "responses" and side == "rust" else ids
    check([event[1:] for event in events if event[0] == "tool_call_start"],
          [[index, call_id, "write"] for index, call_id in zip(indexes, start_ids, strict=True)], "started tools")
    pieces = fragments(test, family, side)
    payloads = [[index, REDACTED if side == "rust" and agent else part] for index, part in pieces]
    check([event[1:] for event in events if event[0] == "tool_call_delta"], payloads, "exact delta bytes or Agent redaction")
    closed = block_closes(test, family, side, stop)
    end_indexes = indexes[::-1] if test.get("interleave") else indexes[-1:]
    if not closed:
        end_indexes = []
    ends = [event[1:] for event in events if event[0] == "tool_call_end"]
    check([index for index, _ in ends], end_indexes, "ordered block ends")

    types = ([] if agent else ["start"]) + reasoning + ["tool_call_start"] * len(ids)
    if test.get("ignoredEnd") and side == "pi":
        types.pop()
    types += ["tool_call_delta"] * len(pieces)
    if test.get("ignoredEnd") and side == "pi":
        types.append("tool_call_start")
    types += ["tool_call_end"] * len(ends)
    if not agent:
        terminal = "error" if stop in FAILED else "done"
        types += [terminal]
        check(events[-1], [terminal, stop], "one SDK terminal after tool display")
    if follow:
        types.extend(["text_start", "text_delta", "text_end"])
    check([event[0] for event in events], types, "complete event order")
    return ends


def check_previews(check, test, family, pi, rust):
    points = test["checkpoints"] + test.get("observedOnly", [])
    inputs = [row for row in fragments(test, family, "rust") if row[1]]
    expected = [[point, inputs[point - 1][0]] for point in points]
    for trace in [pi, rust]:
        check([row[:2] for row in trace["previews"]], expected, "preview checkpoint and slot")
    for (point, index, value, _), (_, _, rust_value, raw) in zip(pi["previews"], rust["previews"], strict=True):
        original = "".join(part for slot, part in inputs[:point] if slot == index)
        if "previews" in test:
            check(value, test["previews"][point - 1], "frozen §19 checkpoint")
        if test["name"].startswith("long"):
            final = test["otherFinal"] if test.get("interleave") and index == 1 else test["final"]
            check(value["path"], final["path"], "streamed path")
            content = value.get("content", "")
            if not test.get("interleave") or point > 2:
                check(bool(content) and final["content"].startswith(content), True, "streamed content prefix")
            if point == len(inputs):
                check(value, final, "complete long preview")
        if test["agent"]:
            if family in RAW_FAMILIES and decode(original) is None:
                expected_value = REDACTED
            else:
                expected_value = value | ({"path": REDACTED} if "path" in value and value["path"] else {})
            check(rust_value, expected_value, "public Agent preview")
            check(decode(raw), expected_value, "preview JSON serialization")
        else:
            check(rust_value, value, "typed preview")
            if family in RAW_FAMILIES:
                check(raw, original, "SDK snapshot raw prefix")
            else:
                check(decode(raw), value, "SDK snapshot serialized preview")
    if points:
        check(rust["retained"], rust["previews"][0][3], "retained Rust event-time snapshot")
        if test["name"].startswith("long"):
            final = test["otherFinal"] if test.get("interleave") and expected[0][1] == 1 else test["final"]
            check(pi["retained"], final, "retained Pi event follows the live reply")
    else:
        check([pi["retained"], rust["retained"]], [None, None], "no retained preview")


def finalized(check, test, family, side, trace, ends, stop):
    proposal = trace["finished"][0] if test["agent"] else trace["result"]
    check(proposal["stop"], stop, "first reply stop reason")
    route = test["route"] or {"model": "faux-1", "provider": "faux"}
    provider = route.get("rust_result_provider", route["provider"]) if side == "rust" else route["provider"]
    check((proposal["provider"], proposal["model"], proposal["text"]), (provider, route["model"], ""), "first reply route")
    expected_values = [test["final"]]
    if test.get("interleave"):
        expected_values.append(test["otherFinal"])
    calls = proposal["calls"]
    if side == "pi" and family == "pi" and stop in FAILED:
        check(calls, [], "Pi Messages failure discards received content")
        if ends:
            check(ends[0][1][:4], ["call_1", "write", test["final"], False], "tool end preceded the failure")
        return
    # A lost stream may retain a partial (or, in Pi Messages, discard it).
    # ToolCallEnd and the tool-use/length result are graded wherever present.
    authoritative = stop == "tool_use" or bool(ends) or stop == "length"
    if not authoritative:
        expected_count = 0 if side == "pi" and family == "pi" else 1
        check(len(calls), expected_count, "partial remains distinct from a closed call")
        return
    ghosts = test.get("ignoredEnd") and side == "pi"
    if ghosts:
        expected_values.append(test["final"])
    check(len(calls), len(expected_values), "first reply tool count")
    for slot, (call, value) in enumerate(zip(calls, expected_values, strict=True)):
        call_id, name, args, invalid, raw = call
        expected_id = tool_id(family, 0 if ghosts else slot)
        if family == "responses" and side == "rust" and stop == "error" and not ends:
            expected_id = expected_id.split("|")[0]
        check((call_id, name), (expected_id, "write"), "final tool identity")
        expected_invalid = bool(test.get("invalid")) or (
            family in {"chat", "mistral"} and test["name"] in {"length-open", "cancel-prefix", "eof-prefix"}
        )
        check(invalid, expected_invalid, "strict final argument validity")
        if expected_invalid:
            if side == "pi" or family == "pi":
                check(args, {}, "invalid call's structured placeholder")
            else:
                check(raw, test.get("forceDone", "".join(test["parts"])), "invalid raw proposal retained")
            continue
        incomplete = test["name"] in {"length-open", "missing-close-prefix"}
        if incomplete:
            if side == "rust" and family in RAW_FAMILIES:
                check(raw, "".join(test["parts"]), "unfinished tool's raw snapshot")
                continue
            value = {"path": "memory"}
        check(args, value, "authoritative value")
        if side == "rust" and test["name"].startswith("long"):
            parts = (test["interleave"][("first", "second")[slot]]
                     if test.get("interleave") else test["parts"])
            check(raw, "".join(parts), "complete JSON text and serialization contract")
    if not test["agent"]:
        for index, call in ends:
            check(call, calls[index - int(family == "bedrock")], "block end and result give the same final tool")


def batch(check, test, trace, family, side, stop, follow):
    if not test["agent"]:
        check((trace["proposals"], trace["values"], trace["history"], trace["finished"]), ([], [], [], []), "SDK has no executor")
        return
    failed = stop in FAILED
    forbidden = failed or stop == "length" or test.get("invalid") or test["name"] == "schema-reject"
    expected = [] if forbidden else [test["final"]]
    if test.get("interleave"):
        expected.append(test["otherFinal"])
    if test["name"] == "missing-close-prefix" and not failed:
        expected = [{"path": "memory"}]
    validated = [value | ({"count": int(value["count"])} if "count" in value else {}) for value in expected]
    key = lambda value: value["path"]
    check(sorted(trace["proposals"], key=key), sorted(validated, key=key), "authorization sees only validated arguments")
    check(sorted(trace["values"], key=key), sorted(validated, key=key), "execution sees exactly the authorized value")
    steps = trace["steps"]
    history = trace["history"]
    check(history[:2], [["system", ["write"]], ["user", "write"]], "ordered declaration and user history")
    boundary = ["assistant_end:" + stop]
    nresults = (2 if test.get("interleave") else 1) if follow else 0
    notices = ["tool_start"] * nresults + ["validated", "execute"] * len(validated)
    notices += ["tool_end:" + str(bool(forbidden)).lower()] * nresults + ["history_result"] * nresults
    end = ["finish:" + stop, "turn_end"]
    if follow:
        end += ["turn_start", "payload" if test["route"] else "followup_request", "assistant_end:stop", "finish:stop", "turn_end"]
    end.append("agent_end")
    check(steps[-len(end):], end, "tool results precede finish and any follow-up payload")
    pivot = steps.index(boundary[0])
    prefix = ["turn_start"] + (["payload"] if test["route"] else [])
    observed = [step for step in steps[len(prefix):pivot] if step != "cancel"]
    previews = ["preview:" + str(row[0]) for row in trace["previews"]]
    blocks = ["block_end:" + str(event[1]) for event in trace["events"] if event[0] == "tool_call_end"]
    check(steps[:len(prefix)], prefix, "payload before any display")
    check(observed, previews + blocks, "preview and block ends before assistant terminal")
    check(steps.count("cancel"), int(stop == "aborted"), "cancel issued through public entry")
    if stop == "aborted":
        check(steps.index("cancel"), len(prefix) + len(previews), "cancel follows the selected preview")
    actual_notices = steps[pivot + 1:-len(end)]
    if nresults == 2:
        check(Counter(actual_notices), Counter(notices), "both interleaved calls notify exactly once")
        check(max(i for i, step in enumerate(actual_notices) if step == "validated") <
              actual_notices.index("execute"), True, "both validations finish before execution")
        check(actual_notices[-2:], ["history_result", "history_result"], "results recorded after both executions")
    else:
        check(actual_notices, notices, "exact single-tool authority and result order")
    expected_roles = ["system", "user"]
    if not failed or side == "pi":
        expected_roles.append("assistant")
    if follow:
        expected_roles += ["result"] * nresults + ["assistant"]
    check([entry[0] for entry in history], expected_roles, "durable history and failure rollback")
    if side == "rust":
        check(trace["runError"], failed, "public run outcome")
        if follow:
            check(trace["runHistory"], history, "successful run history commits the same messages")
        else:
            check(trace["runHistory"][:2], history[:2], "failed run reports original declarations and input")
            check([entry[0] for entry in trace["runHistory"][2:]] in ([], ["assistant"]), True,
                  "failed public run contains at most one partial assistant")
    if follow:
        check(trace["finished"][-1]["text"], "received", "follow-up reply after recorded results")
        results = [entry[1:] for entry in history if entry[0] == "result"]
        check([(call_id, error) for call_id, error, _ in results],
              [(tool_id(family, index), bool(forbidden)) for index in range(nresults)], "result IDs/order in durable history")
        for _, error, text in results:
            if not error or stop == "length":
                check(text, LIMIT if error else "recorded", "durable result content")
            else:
                check(bool(text) and text != "recorded", True, "failed proposal produced a diagnostic")
    if family == "faux":
        check(trace["calls"], 1 + int(follow), "Faux provider invocation count")
        if follow:
            expected_history = history[:-1]
            check(trace["fauxHistory"], expected_history, "Faux factory received the durable pair in order")
        else:
            check(trace["fauxHistory"], [], "no Faux continuation after cancel")


def text_parts(content):
    return content if isinstance(content, str) else "".join(part["text"] for part in content)


def request(check, fixture, test, post, side):
    route = test["route"]
    family = route["family"]
    check((post["method"], post["path"]), ("POST", route["path"]), "actual route")
    auth = post["headers"]
    if family == "bedrock":
        check(bool(re.fullmatch(
            r"AWS4-HMAC-SHA256 Credential=Q05FIXTUREACCESS/\d{8}/us-west-2/bedrock/aws4_request, "
            r"SignedHeaders=[\w;-]+, Signature=[\da-f]{64}", auth["authorization"],
        )), True, "actual signed identity")
        check(auth["x-amz-security-token"], "q05-fixture-session", "actual AWS session")
    elif family == "anthropic":
        check(auth, {"x-api-key": route["key"], "anthropic-version": "2023-06-01"}, "actual API key and version")
    else:
        check(auth, {"authorization": "Bearer " + route["key"]}, "actual bearer key")
    body = deepcopy(post["body"])
    if family == "pi":
        messages = body["context"].pop("messages")
        check(body["options"], {"maxTokens": fixture["maxTokens"], "cacheRetention": "none"}, "gateway options")
    else:
        messages = body.pop("input" if family == "responses" else "messages")
        if family == "bedrock":
            check(body["inferenceConfig"], {"maxTokens": fixture["maxTokens"]}, "Bedrock limit")
        else:
            field = {"responses": "max_output_tokens", "chat": "max_completion_tokens"}.get(family, "max_tokens")
            check((body[field], body["stream"]), (fixture["maxTokens"], True), "output limit and stream flag")
    if family != "bedrock":
        check(body["model"], route["model"], "model in actual request")

    definition = {"name": "write", "description": "Record a synthetic value"}
    schema = fixture["schema"]
    declared = test["agent"]
    if family == "pi":
        if declared:
            system = messages.pop(0)
            check(system, {"role": "system", "content": "", "timestamp": 0,
                           "toolsAdded": [definition | {"parameters": schema}]}, "gateway declaration before user")
    elif family == "bedrock":
        tool = definition | {"inputSchema": {"json": schema}}
        check(body.pop("toolConfig", None), {"tools": [{"toolSpec": tool}]} if declared else None,
              "actual Bedrock tool declaration")
    else:
        tool = definition | {"parameters": schema}
        if family in {"chat", "mistral"}:
            tool = {"type": "function", "function": tool}
            if family == "mistral":
                tool["function"]["strict"] = False
        elif family == "responses":
            tool["type"] = "function"
        else:
            tool = definition | {"input_schema": schema, "eager_input_streaming": True}
        check(body.pop("tools", None), [tool] if declared else None, "actual tool declaration")
    prompt = messages.pop(0)
    if family in {"chat", "responses", "mistral", "pi"} and side == "rust":
        expected_prompt = fixture["prompt"]
    else:
        part = {"text": fixture["prompt"]}
        if family != "bedrock":
            part["type"] = "input_text" if family == "responses" else "text"
        expected_prompt = [part]
    check(prompt, {"role": "user", "content": expected_prompt} | ({"timestamp": 0} if family == "pi" else {}),
          "user survives declaration in real request")
    return body, messages


def replay_entries(check, messages, family, side):
    """Extract ordered associations while checking the route's own envelope."""
    entries = []
    for entry in messages:
        role = entry.get("role")
        if family == "responses":
            if entry["type"] == "function_call":
                check(entry["status"], "completed", "Responses history item status")
                entries.append(("call", entry["call_id"] + "|" + entry["id"], entry["name"], entry["arguments"]))
            else:
                check(entry["type"], "function_call_output", "Responses linked output")
                entries.append(("result", entry["call_id"], None, entry["output"]))
        elif family in {"chat", "mistral"}:
            if role == "assistant":
                check(entry.get("prefix") if family == "mistral" else entry.get("content"),
                      False if family == "mistral" else None, "assistant tool history shape")
                for call in entry["tool_calls"]:
                    check(call["type"], "function", "function history")
                    entries.append(("call", call["id"], call["function"]["name"], call["function"]["arguments"]))
            else:
                check(role, "tool", "model sees a linked tool result")
                entries.append(("result", entry["tool_call_id"], None, text_parts(entry["content"])))
        elif family == "pi":
            if role == "assistant":
                for call in entry["content"]:
                    check(call["type"], "toolCall", "Pi Messages assistant call")
                    entries.append(("call", call["id"], call["name"], call["arguments"]))
            else:
                check(role, "toolResult", "Pi Messages linked tool result")
                entries.append(("result", entry["toolCallId"], entry["isError"], text_parts(entry["content"])))
        else:
            for block in entry["content"]:
                if family == "bedrock":
                    if "reasoningContent" in block:
                        check((role, block["reasoningContent"]), ("assistant", {"redactedContent": "AQID"}), "opaque reasoning replay")
                        entries.append(("reasoning",))
                    elif "toolUse" in block:
                        call = block["toolUse"]
                        check(role, "assistant", "Bedrock tool call owner")
                        entries.append(("call", call["toolUseId"], call["name"], call["input"]))
                    elif "toolResult" in block:
                        result = block["toolResult"]
                        check((role, result["status"] in {"success", "error"}), ("user", True), "Bedrock tool result owner")
                        entries.append(("result", result["toolUseId"], result["status"] == "error", text_parts(result["content"])))
                    else:
                        check(role, "user", "Bedrock failure explanation owner")
                        entries.append(("note", block["text"]))
                elif block["type"] == "tool_use":
                    check(role, "assistant", "Anthropic tool call owner")
                    entries.append(("call", block["id"], block["name"], block["input"]))
                elif block["type"] == "tool_result":
                    check(role, "user", "Anthropic tool result owner")
                    entries.append(("result", block["tool_use_id"], block["is_error"], text_parts(block["content"])))
                else:
                    check((role, block["type"]), ("user", "text"), "Anthropic failure explanation owner")
                    entries.append(("note", block["text"]))
    return entries


def wire(check, fixture, test, observer, trace, family, side, follow):
    check(len(observer["wire"]), 1 + int(follow), "real POST count")
    check(observer["acknowledged"], test["checkpoints"], "fixture checkpoints synchronized with the caller")
    check(observer["closed"], int(test["mode"] in {"cancel", "transport-loss"}), "held socket closed")
    envelope, first = request(check, fixture, test, observer["wire"][0], side)
    check(first, [], "first payload has no tool history")
    if not follow:
        return envelope
    next_envelope, messages = request(check, fixture, test, observer["wire"][1], side)
    check(next_envelope, envelope, "continuation preserves request options and declaration")
    project_note = side == "rust" and family in {"anthropic", "bedrock"} and (
        test.get("invalid") or test["name"] == "length-open"
    )
    entries = replay_entries(check, messages, family, side)
    if family == "bedrock":
        check(entries.pop(0), ("reasoning",), "Bedrock preserves reasoning before tool")
    if project_note:
        reason = "output_limit" if test["name"] == "length-open" else "invalid_json"
        check([entry[0] for entry in entries], ["note"], "object wire has no invented call or orphan result")
        note = entries[0][1]
        check(note.startswith(NOTE), True, "explicit non-execution note")
        check(decode(note[len(NOTE):]), {"calls": [{"batch_call": 0, "tool_name": "write", "reason_code": reason}]},
              "original failure reason survives object projection")
        return envelope
    calls = trace["finished"][0]["calls"]
    results = [entry[1:] for entry in trace["history"] if entry[0] == "result"]
    n = len(calls)
    check([entry[0] for entry in entries], ["call"] * n + ["result"] * n, "wire calls precede paired results in source order")
    for call_entry, result_entry, call, outcome in zip(entries[:n], entries[n:], calls, results, strict=True):
        _, wire_id, wire_name, arguments = call_entry
        session_id, name, value, _, raw = call
        result_id, is_error, text = outcome
        check(wire_name, name, "wire tool name")
        if family == "mistral" and side == "rust":
            check(bool(re.fullmatch("[a-zA-Z0-9]{9}", wire_id)), True, "stable Mistral wire ID shape")
        else:
            check(wire_id, session_id, "wire tool ID matches finalized history")
        _, mapped_result, error_flag, carried = result_entry
        check(result_id, session_id, "durable result matches the producer call")
        check(mapped_result, wire_id.split("|")[0], "wire result targets the same tool call")
        if family in {"chat", "responses", "mistral"}:
            if side == "rust":
                check(arguments, raw, "string wire preserves original argument text")
            else:
                check(decode(arguments), value, "Pi string wire carries original parsed proposal")
        else:
            check(arguments, value, "object-argument wire carries original proposal")
        if error_flag is not None:
            check(error_flag, is_error, "wire tool failure flag")
        prefix = ""
        if is_error and family == "mistral":
            prefix = "[tool error] "
        if is_error and family in {"chat", "responses"} and side == "rust":
            prefix = "[tool_error] "
        check(carried, prefix + text, "exact durable result content reaches the model")
    return envelope


class CaseChecks:
    def __init__(self, label):
        self.label = label
        self.count = 0

    def __call__(self, actual, expected, label):
        self.count += 1
        if type(actual) is not type(expected) or actual != expected:
            def excerpt(value):
                result = repr(value)
                return result if len(result) <= 300 else result[:297] + "..."
            raise ValueError(f"{self.label} {label}: expected {excerpt(expected)}, got {excerpt(actual)}")


def grade_case(fixture, test, pair, captures):
    name = test["id"] + " " + test["name"] + (" Agent" if test["agent"] else " SDK")
    check = CaseChecks(name)
    family = (test["route"] or {"family": "faux"})["family"]
    first_envelopes = []
    for side in ("pi", "rust"):
        trace = pair[side]
        stop = verdict(test, family, side)
        follow = test["agent"] and stop not in FAILED
        check(trace["id"], test["id"], side + " scenario")
        check(trace["result"]["stop"], stop, side + " public terminal")
        ends = trace_events(check, test, trace, family, side, stop, follow)
        finalized(check, test, family, side, trace, ends, stop)
        batch(check, test, trace, family, side, stop, follow)
        if test["route"]:
            first_envelopes.append(wire(check, fixture, test, captures[side], trace, family, side, follow))
        else:
            check(captures[side], None, side + " no network for Faux")
    if first_envelopes:
        check(first_envelopes[0], first_envelopes[1], "paired non-history request fields")
    check_previews(check, test, family, pair["pi"], pair["rust"])
    return check.count


def select(data, index, case_id):
    return ({side: data[side]["rows"][index] for side in ("pi", "rust")},
            {side: data[side]["requests"].get(case_id) for side in ("pi", "rust")})


def negative_controls(fixture, data):
    def overwrite_preview(pair, _):
        pair["rust"]["previews"][0][3] = '{"wrong":true}'

    def clear_final_error(pair, _):
        pair["rust"]["result"]["calls"][0][3] = False

    def run_after_cancel(pair, _):
        pair["rust"]["values"].append({"path": "unexpected"})

    def miss_release(_, captures):
        captures["rust"]["closed"] = 0

    def reverse_results(_, captures):
        history = captures["rust"]["wire"][1]["body"]["input"]
        history[-2:] = history[-2:][::-1]

    def publish_after_request(pair, _):
        steps = pair["rust"]["steps"]
        steps.remove("history_result")
        steps.insert(len(steps) - 1, "history_result")

    controls = [
        ("openai-chat-sse", "long-25000", False, overwrite_preview, "SDK snapshot raw prefix"),
        ("openai-responses-sse", "done-invalid", False, clear_final_error, "strict final argument validity"),
        ("openai-chat-sse", "cancel-prefix", True, run_after_cancel, "execution sees exactly the authorized value"),
        ("anthropic-messages-sse", "cancel-prefix", True, miss_release, "held socket closed"),
        ("openai-responses-sse", "interleaved", True, reverse_results, "wire result targets the same tool call"),
        ("openai-chat-sse", "coercion", True, publish_after_request, "tool results precede finish"),
    ]
    caught = []
    for label, name, agent, mutate, expected in controls:
        if "selection" in fixture and label + "/" + name not in fixture["selection"]:
            continue
        index, case = next((index, case) for index, case in enumerate(fixture["cases"])
                           if (case["label"], case["name"], case["agent"]) == (label, name, agent))
        pair, captures = deepcopy(select(data, index, case["id"]))
        mutate(pair, captures)
        try:
            grade_case(fixture, case, pair, captures)
        except ValueError as error:
            if expected not in str(error):
                raise
            caught.append(mutate.__name__)
        else:
            raise ValueError(f"comparison accepted mutation {mutate.__name__}")
    return caught


def grade(fixture, data):
    counts = Counter()
    proof = sha256()
    cases = fixture["cases"]
    wanted_requests = {case["id"] for case in cases if case["route"]}
    for side in ("pi", "rust"):
        if len(data[side]["rows"]) != len(cases) or data[side]["requests"].keys() != wanted_requests:
            raise ValueError(f"{side}: incomplete SDK/Agent observations or unexpected requests")
    for index, case in enumerate(cases):
        pair, captures = select(data, index, case["id"])
        counts["assertions"] += grade_case(fixture, case, pair, captures)
        counts["pairs"] += 1
        counts["agent_pairs"] += int(case["agent"])
        counts["preview_pairs"] += len(pair["pi"]["previews"])
        for side in ("pi", "rust"):
            counts[side + "_posts"] += len(captures[side]["wire"]) if case["route"] else 0
            counts[side + "_tool_executes"] += len(pair[side]["values"])
            counts[side + "_held_connections_closed"] += captures[side]["closed"] if case["route"] else 0
        # Exclude provider timestamps and SigV4 signatures. The detailed
        # wire, JSON and phase checks above run independently on every round.
        facts = {side: {field: row[field] for field in
                        ("id", "events", "previews", "result", "proposals", "history", "retained")}
                 for side, row in pair.items()}
        # The parallel lane only constrains preflight and commit order.
        if case.get("interleave"):
            for row in facts.values():
                row["proposals"] = sorted(row["proposals"], key=lambda args: args["path"])
        proof.update(json.dumps(facts, ensure_ascii=True, sort_keys=True).encode())
    return dict(counts) | {"verified_trace_sha256": proof.hexdigest()}


def verify(output, fixture):
    paths = sorted(output.glob("round-*.json"), key=lambda path: int(path.stem.split("-")[-1]))
    if len(paths) < 3:
        raise ValueError("verification requires at least three paired rounds")
    expected = None
    for path in paths:
        data = json.loads(path.read_bytes())
        result = grade(fixture, data)
        if expected is None:
            expected = result
        elif result != expected:
            raise ValueError(f"{path}: paired observations changed between rounds, expected {expected}, got {result}")
        del data
    data = json.loads(paths[-1].read_bytes())
    result["controls"] = negative_controls(fixture, data)
    result["rounds"] = len(paths)
    (output / "graded.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(result, ensure_ascii=False), flush=True)
    return 0


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    raise SystemExit(verify(args.output, json.loads((args.output / "cases.json").read_bytes())))
