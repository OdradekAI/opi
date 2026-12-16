#!/usr/bin/env python3
"""Check both Codex consumers against the loopback script and public contract."""

import argparse
import copy
import json
from collections import Counter
from pathlib import Path
from uuid import UUID
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from codex.replay_codex_continuation import fixture
from codex.replay_codex_transport import BEARER, body, write_json


TEXT = ["text_start", "text_delta", "text_end"]
TOOL = ["tool_call_start", "tool_call_delta", "tool_call_end"]
RAW_TEXT = ["raw:response.created", "raw:response.output_item.added", "raw:response.content_part.added",
            "raw:response.output_text.delta", "raw:response.output_item.done"]
RAW_TOOL = ["raw:response.output_item.added", "raw:response.function_call_arguments.delta",
            "raw:response.output_item.done"]
EXPECTED_TOOL = {"id": "call_1|fc_1", "name": "read", "args": {"path": "README.md"}}
DELTA_CASES = {"continue-auto", "continue-websocket-cached", "continuation-miss",
               "done-only-text", "missing-exhausted", "missing-after-text", "limit-after-metadata",
               "limit-then-missing", "limit-fallback-history", "mixed-budget-fallback", "cancel-retry-ws"}


def full_body(step, session):
    expected = body(session, [])
    if session is None:
        del expected["prompt_cache_key"]
    items = [{"role": "developer", "content": step.get("system", "system prompt")}]
    for part in step["history"]:
        if isinstance(part, str):
            items.append({"role": "user", "content": [{"type": "input_text", "text": part}]})
        elif "tool" in part:
            items.append({"type": "function_call_output", "call_id": "call_1", "output": "fixture tool result"})
        else:
            turn = part["assistant"]
            tool_seed = {"tool": turn} in step["history"]
            items.append({"type": "message", "role": "assistant", "status": "completed",
                          "content": [{"type": "output_text", "text": f"answer-{turn}", "annotations": []}],
                          "id": f"msg_{turn}", "phase": "commentary" if tool_seed else "final_answer"})
            if tool_seed:
                items.append({"type": "function_call", "name": "read", "id": "fc_1", "call_id": "call_1",
                              "status": "completed", "arguments": '{"path":"README.md"}'})
    return {**expected, "input": items}


def frame(expected, previous):
    if previous == "warm":
        count = 2 if expected["input"][-2].get("type") == "function_call_output" else 1
        expected = {**expected, "input": expected["input"][-count:], "previous_response_id": "resp_warm"}
    elif previous == "follow":
        expected = {**expected, "input": expected["input"][-1:], "previous_response_id": "resp_follow"}
    return {"type": "response.create", **expected}


def uuid_v7(value):
    try:
        return UUID(value).version == 7
    except (ValueError, TypeError, AttributeError):
        return False


def expected_sends(name, step, side):
    ws, sse = step["ws"], step["sse"]
    if step["step"] == "after" and ws and sse:
        return ([], sse) if side == "pi" else (ws, [])
    if side == "rust" and name == "missing-after-text":
        ws = ws[:1] if step["step"] == "follow" else ws
    if side == "rust" and name == "fallback-auth":
        sse = sse[:1]
    return ws, sse


def expected_result(step, ws, sse):
    codes = {"missing": ["raw:error"], "limit": ["raw:error"], "eof": [],
             "metadata-missing": ["raw:response.created", "raw:error"],
             "metadata-limit": ["raw:response.created", "raw:error"],
             "text-missing": RAW_TEXT + ["raw:error"],
             "seed": RAW_TEXT + RAW_TOOL + ["raw:response.completed"],
             "done-text": ["raw:response.created", "raw:response.output_item.done", "raw:response.completed"],
             "complete": RAW_TEXT + ["raw:response.completed"]}
    observed = ["payload"]
    for action in ws:
        observed.extend(codes[action])
    for attempt in sse:
        if "status" in attempt:
            observed.append(f"response:{attempt['status']}")
        if attempt.get("action") == "complete":
            observed.extend(codes["complete"])
    terminal = sse[-1].get("action") if sse else next(reversed(ws), None)
    success = terminal in ("seed", "done-text", "complete")
    cancelled = "cancel" in step
    stop = ("tool_use" if terminal == "seed" else "stop") if success else ("aborted" if cancelled else "error")
    opened = success or step.get("cancel") == "start" or any(x.startswith(("metadata-", "text-")) for x in ws)
    events = ["start"] if opened else []
    text = []
    if "text-missing" in ws:
        events.extend(TEXT)
        text.append("partial before rejection")
    if success:
        events.extend(["text_start", "text_end"] if terminal == "done-text" else TEXT)
        text.append(f"answer-{step['step']}")
    if terminal == "seed":
        events.extend(TOOL)
    events.append("done" if success else "error")
    response_id = (f"resp_{step['step']}" if success else
                   f"resp_{step['step']}_rejected" if terminal in ("metadata-limit", "text-missing") else None)
    return observed, events, stop, response_id, text, [EXPECTED_TOOL] if terminal == "seed" else []


def check_side(check, name, steps, data, side, *, endpoint="/fixture/codex/responses"):
    check(list(data["calls"]), [step["step"] for step in steps], "step inventory")
    check(data["allSocketsReleased"], True, "peer confirmed all socket closes before teardown")
    check(data["cleanupRequests"], [], "final cleanup sends no model request")
    if side == "rust":
        check(set(data["finalCleanup"]), {"closed", "cleared", "cancelled"}, "typed final cleanup report")
    else:
        check(data["finalCleanup"], None, "Pi cleanup return")
    connection = 0
    pooled = False
    close_reasons = {}
    held_actions = []
    for step in steps:
        label = step["step"]
        row = data["calls"].get(label)
        if row is None:
            continue
        if step.get("op") == "cleanup":
            check(row["requests"], [], f"{label} is model-I/O-free")
            pooled = False
            if side == "rust":
                check(row["result"]["cleared"], int(name not in ("cancel-retry-ws", "cancel-proxy-upgrade")),
                      "targeted marker release")
                check(row["result"]["closed"], 0, "no idle socket on cancel/definitive fallback")
            else:
                check(row["result"], None, "Pi scoped cleanup return")
            continue
        session = f"{name}-{step['session']}" if step["session"] else None
        expected = full_body(step, session)
        ws, sse = expected_sends(name, step, side)
        sends = [("upgrade", None, None, None, None)] if step.get("upgrade") == "hold" else []
        for index, action in enumerate(ws):
            previous = None
            if not pooled:
                connection += 1
                sends.append(("upgrade", connection, 101, None, None))
            elif index == 0 and name in DELTA_CASES:
                if label in ("follow", "cancel"):
                    previous = "warm"
                elif label == "again":
                    previous = "follow"
            sends.append(("create", connection, None, action, frame(expected, previous)))
            pooled = action in ("seed", "done-text", "complete") and session is not None
            close_reasons[connection] = ((1006, "") if action == "eof" else
                (1000, "done") if action not in ("seed", "complete", "done-text") or session is None else
                (1000, "debug_close" if side == "pi" else ""))
        sends.extend(("post", None, attempt.get("status"), attempt.get("action"), expected) for attempt in sse)
        actual = row["requests"]
        check([(q["kind"], q.get("connection"), q.get("status"), q.get("action")) for q in actual],
              [q[:4] for q in sends], f"{label} exact attempts, connection reuse and status")
        post_affinity = None
        for request, (kind, _, _, _, payload) in zip(actual, sends):
            if request["kind"] != kind:
                continue
            check(request["step"], label, "request owner")
            check(request.get("body"), payload, f"{label} {kind} full/delta payload")
            if kind == "create":
                continue
            headers = request["headers"]
            check(request["path"], endpoint, "wire endpoint")
            check(request["method"], "GET" if kind == "upgrade" else "POST", "wire method")
            check(headers.get("authorization"), BEARER, "synthetic bearer")
            check(headers.get("chatgpt-account-id"), "acct-1", "account ID")
            check(headers.get("originator"), "pi" if side == "pi" else "opi", "originator")
            affinity = [headers.get("session-id"), headers.get("x-client-request-id")]
            if session:
                check(affinity, [session, session], "explicit affinity")
            elif kind == "upgrade":
                check(uuid_v7(affinity[0]) and affinity[0] == affinity[1], True, "temporary upgrade affinity")
            elif side == "pi":
                check(affinity, [None, None], "Pi sessionless SSE omits affinity")
            else:
                check(all(uuid_v7(value) for value in affinity), True, "Rust generated sessionless affinity")
                if post_affinity is not None:
                    check(affinity, post_affinity, "Rust reuses generated affinity within the fallback")
                post_affinity = affinity
            if kind == "upgrade":
                check(headers.get("upgrade"), "websocket", "upgrade header")
                check(headers.get("openai-beta"), "responses_websockets=2026-02-06", "WS beta")
            else:
                check(headers.get("accept"), "text/event-stream", "SSE Accept")
                check(headers.get("openai-beta"), "responses=experimental", "SSE beta")
                check(headers.get("content-encoding"), "zstd" if side == "pi" else None, "SSE encoding")
        result = row["result"]
        callbacks, events, stop, response_id, text, tools = expected_result(step, ws, sse)
        order = result["order"]
        check(result["payloads"], [expected], f"{label} one full payload callback")
        check([x for x in order if x == "payload" or x.startswith(("raw:", "response:"))],
              callbacks, f"{label} callback order")
        check([x.removeprefix("event:").replace("toolcall_", "tool_call_") for x in order if x.startswith("event:")],
              events, f"{label} terminal and public event order")
        check(order[0], "payload", f"{label} starts with payload callback")
        check(order[-1], f"event:{events[-1]}", f"{label} terminal is last")
        check([x for x in order if x.startswith("cancel:")],
              [f"cancel:{step['cancel']}"] if step.get("cancel") in ("start", "backoff", "missing") else [],
              f"{label} cancellation gate")
        if "event:start" in order and "response:200" in order and "metadata-missing" not in ws:
            check(order.index("response:200") < order.index("event:start"), True, "first successful head precedes Start")
        if "event:start" in order and (not sse or "metadata-missing" in ws):
            first = next((index for index, event in enumerate(order)
                          if event.startswith("raw:") and event != "raw:error"), None)
            check(first is not None and first < order.index("event:start"), True, "WS raw event precedes Start")
        check(result["stop"].replace("toolUse", "tool_use"), stop, f"{label} stop reason")
        check(result["responseId"], response_id, f"{label} response ID")
        check(result["text"], text, f"{label} final text")
        check(result["tools"], tools, f"{label} final tool ID and arguments")
        succeeded = stop in ("stop", "tool_use")
        check(bool(result["error"]), not succeeded, f"{label} error presence")
        check(result["usage"], [7, 4, 2, 13] if succeeded else [0, 0, 0, 0 if side == "pi" else None],
              f"{label} usage")
        if side == "rust":
            check(result["retryAdmissions"], [15, 15] if name == "explicit-sse" else [],
                  f"{label} advanced SSE admissions")
            check(result["cancelledInScheduler"], False, f"{label} WS-family cancellation is source-owned")
            if name == "fallback-auth":
                check("credential revoked" in result["error"], True, "typed credential revocation")
        if name.endswith("-quota"):
            check("usage limit" in (result.get("detail") or ""), True, "terminal quota diagnostic")
            check("fixture-private-body" in (result.get("detail") or ""), False, "no vendor body in result")
        if name == "fallback-network" and len(actual) == len(sends):
            check(actual[-1]["ms"] - actual[-2]["ms"] >= 900, True, "no-hint backoff near one second or longer")
        if (ws or step.get("proxy_refusal")) and sse:
            transport_diagnostic = "provider_transport_failure" if side == "pi" else "codex_websocket_fallback"
            check([fact.get("type", fact.get("kind")) for fact in result["diagnostics"]],
                  [transport_diagnostic], "fallback diagnostic survives result")
        action = "hold-upgrade" if step.get("upgrade") == "hold" else sse[-1].get("action") if sse else None
        if action and action.startswith("hold-"):
            held_actions.append(action)
            released = row["released"] or {}
            check((released.get("step"), released.get("action"), released.get("early")),
                  (label, action, True), "peer acknowledged premature response release")
            check(released.get("ms", float("inf")) < 1_500, True, "held response released before the 4s timeout")
        else:
            check(row["released"], None, "absent response hold")
    observed_closes = {row["connection"]: (row["code"], row["reason"]) for row in data["closes"]}
    check(len(data["closes"]), len(close_reasons), "one peer close per connection")
    check(observed_closes, close_reasons, "peer close codes/reasons")
    check([item["action"] for item in data["held"]], held_actions, "held response dispositions")


def compare(trace, specs):
    result = {"assertions": 0, "failures": []}

    def record(actual, expected, label):
        result["assertions"] += 1
        if actual != expected:
            result["failures"].append({"label": label, "actual": repr(actual), "expected": repr(expected)})

    record(list(trace), list(specs), "scenario inventory")
    for name, steps in specs.items():
        record(set(trace.get(name, {})), {"pi", "rust"}, f"{name} paired runtimes")
        for side, data in trace.get(name, {}).items():
            check_side(lambda got, want, label: record(got, want, f"{name}/{side}/{label}"), name, steps, data, side)
    return result


def negative_controls(trace, specs):
    def at(value, name, step):
        return value[name]["rust"]["calls"][step]

    mutations = {
        "different_continuation_id": lambda t: at(t, "continue-auto", "follow")["requests"][0]["body"]
            .update(previous_response_id="resp_other"),
        "missing_tool_result": lambda t: at(t, "limit-fallback-history", "follow")["requests"][-1]["body"]["input"].pop(4),
        "one_fewer_retries": lambda t: at(t, "fallback-exhausted", "fault")["requests"].pop(),
        "unexpected_send_after_cancellation": lambda t: at(t, "cancel-fallback-backoff", "cancel")["requests"]
            .append(at(t, "cancel-fallback-backoff", "cancel")["requests"][-1]),
        "second_terminal": lambda t: at(t, "continuation-miss", "follow")["result"]["order"].append("event:done"),
        "unreleased_sse": lambda t: at(t, "cancel-fallback-headers", "cancel")["released"].update(early=False),
        "cleanup_sends": lambda t: t["continue-auto"]["rust"]["cleanupRequests"].append({"kind": "post"}),
    }
    for name, mutate in mutations.items():
        altered = copy.deepcopy(trace)
        mutate(altered)
        if not compare(altered, specs)["failures"]:
            raise ValueError(f"negative control accepted: {name}")
    return list(mutations)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("replay", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--observe-only", action="store_true")
    args = parser.parse_args()
    specs = json.loads((args.replay / "cases.json").read_bytes())
    if not args.observe_only and specs != fixture():
        parser.error("formal comparison needs the current full scenario matrix")
    traces = sorted(args.replay.glob("round-*.json"))
    if len(traces) < (1 if args.observe_only else 3):
        parser.error("missing required paired rounds")
    rounds = {}
    totals = {"pi": Counter(), "rust": Counter()}
    for path in traces:
        trace = json.loads(path.read_bytes())
        comparison = compare(trace, specs)
        rounds[path.name] = comparison
        for sides in trace.values():
            for side, data in sides.items():
                for step in data["calls"].values():
                    totals[side].update(q["kind"] for q in step["requests"])
                    if step["result"] and "order" in step["result"]:
                        totals[side]["calls"] += 1
                        totals[side]["events"] += sum(x.startswith("event:") for x in step["result"]["order"])
                totals[side]["held_responses"] += len(data["held"])
    failures = sum(len(row["failures"]) for row in rounds.values())
    assertions = sum(row["assertions"] for row in rounds.values())
    controls = negative_controls(trace, specs) if not failures and specs == fixture() else []
    write_json(args.output, {"rounds": rounds, "failures": failures, "assertions": assertions,
                             "negativeControls": controls, "counts": totals})
    print(f"{len(traces)} rounds, {assertions} assertions, {failures} mismatches, {len(controls)} rejected mutations")
    return int(bool(failures) and not args.observe_only)


if __name__ == "__main__":
    raise SystemExit(main())
