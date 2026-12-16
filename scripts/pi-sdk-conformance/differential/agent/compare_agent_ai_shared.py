"""Compare the public history, event, and wire observations for the shared Agent path."""

from __future__ import annotations

from copy import deepcopy
import json

from agent.replay_agent_public import EVENTS, USAGE, message as input_message, wire
from common import require


KINDS = EVENTS | {
    "ToolExecutionStart": "tool_execution_start", "ToolExecutionEnd": "tool_execution_end",
    "QueueUpdate": "queue_update",
}
TEXT = ["start", "text_start", "text_delta", "text_end"]
TOOL = ["start", "toolcall_start", "toolcall_delta", "toolcall_end"]
INVENTORY = ["route-lower", "route-upper"]


def field(row, rust, pi):
    return row[rust] if rust in row else row[pi]


def tool_call(row):
    arguments = row["arguments"]
    return {
        "type": "toolCall", "id": row["id"], "name": row["name"],
        "arguments": json.loads(arguments) if isinstance(arguments, str) else arguments,
    }


def usage(row):
    cost = row["cost"]
    return {
        "input": field(row, "input_tokens", "input"),
        "output": field(row, "output_tokens", "output"),
        "cacheRead": field(row, "cache_read_tokens", "cacheRead"),
        "cacheWrite": field(row, "cache_write_tokens", "cacheWrite"),
        "totalTokens": field(row, "total_tokens", "totalTokens"),
        "cost": {key: float(cost.get(f"{rust}_cost", cost.get(key))) for key, rust in (
            ("input", "input"), ("output", "output"), ("cacheRead", "cache_read"), ("cacheWrite", "cache_write"),
        )} | {"total": float(cost["total"])},
    }


def message(row, role=None):
    role = row.get("role", role)
    if role in ("system", "user"):
        return input_message(row)
    if role in ("tool_result", "toolResult"):
        return {
            "role": "toolResult", "id": field(row, "tool_call_id", "toolCallId"),
            "name": field(row, "tool_name", "toolName"), "content": row["content"],
            "error": field(row, "is_error", "isError"), "details": row["details"],
        }
    require(role, "assistant", "fixture message role")
    api = row["api"]
    stop = field(row, "stop_reason", "stopReason")
    return {
        "role": role, "api": api["Custom"] if isinstance(api, dict) else api,
        "provider": row["provider"], "model": row["model"],
        "stop": "toolUse" if stop == "tool_use" else stop, "usage": usage(row["usage"]),
        "content": [
            tool_call(block.get("tool_call", block)) if block["type"] in ("tool_call", "toolCall") else block
            for block in row["content"]
        ],
    }


def stream(event, side):
    kind = event["type"].replace("tool_call_", "toolcall_")
    result = [kind]
    if "partial" in event:
        result.append(message(event["partial"], "assistant"))
    if "content_index" in event or "contentIndex" in event:
        result.append(field(event, "content_index", "contentIndex"))
    if kind == "toolcall_delta":
        # Public Agent observation redacts the raw delta; compare the parsed
        # arguments in both snapshot fields above and in message_update.
        require(event["delta"], "[REDACTED]" if side == "rust" else '{"n":7}', f"{side} tool delta")
    elif "delta" in event:
        result.append(event["delta"])
    if kind == "text_end":
        result.append(event["content"])
    if kind == "toolcall_end":
        result.append(tool_call(field(event, "tool_call", "toolCall")))
    if kind in ("done", "error"):
        result.append(message(event["message" if kind == "done" else "error"], "assistant"))
    return result


def agent_event(event, side):
    kind = KINDS.get(event["type"], event["type"])
    result = [kind]
    if "message" in event:
        result.append(message(event["message"]))
    if kind == "message_update":
        result.append(stream(field(event, "assistant_event", "assistantMessageEvent"), side))
    if kind == "turn_end":
        result.append([message(row, "toolResult") for row in field(event, "tool_results", "toolResults")])
    if kind == "agent_end":
        result.append([message(row) for row in event.get("new_messages", event["messages"])])
    if kind in ("tool_execution_start", "tool_execution_end"):
        result.extend([field(event, "tool_call_id", "toolCallId"), field(event, "tool_name", "toolName")])
        if kind == "tool_execution_start":
            result.append(event["args"])
        else:
            content = event["result"]
            details = content["details"] if isinstance(content, dict) else event["details"]
            result.extend([
                content["content"] if isinstance(content, dict) else content,
                details, field(event, "is_error", "isError"),
            ])
    return result


def dispatches(name):
    if name in ("forward", "reverse"):
        return [
            ["upper", "v1", "v1", "route-upper"], ["upper", "v1", "v1", "route-upper"],
            ["upper", "v1", "v1", "detached-upper"],
            ["lower", "v1", "v1", "route-lower"], ["lower", "v1", "v1", "route-lower"],
            ["lower", "v1", "v1", "detached-lower"],
            ["upper", "v1", "v1", "route-upper"], ["lower", "v1", "v1", "route-lower"],
            ["upper", "v1", "v1", "route-upper"],
        ]
    if name == "upsert":
        return [
            ["upper", "v1", "v1", "route-upper"], ["upper", "v2", "v2", "route-upper"],
            ["lower", "v1", "v2", "route-lower"],
        ]
    count = {"dynamic": 6, "declaration-steering": 1, "missing-api": 0}[name]
    return [["upper", "v1", "v1", "route-upper"]] * count


def transcript(request):
    return request["body"]["context"]["messages"]


def declarations(request):
    return [(message(row)["added"], message(row)["removed"])
            for row in transcript(request) if row["role"] == "system"]


def observable(name, side, fixture, observed):
    trace = observed["trace"]
    routes = {row["id"]: row["api"] for row in fixture["routes"]}
    sends = dispatches(name)
    inventory = ["route-upper"] if name in ("dynamic", "declaration-steering") else INVENTORY
    require(trace["before"], inventory, f"{side} {name} initial catalog")
    require(trace["after"], inventory, f"{side} {name} final catalog")
    require(len(observed["requests"]), len(sends), f"{side} {name} request count")
    for request, (adapter, revision, credential, model_id) in zip(observed["requests"], sends, strict=True):
        require(
            (request["method"], request["path"], request["authorization"], request["body"]["model"]["id"],
             request["body"]["model"]["api"], request["body"]["options"]),
            ("POST", f"/{adapter}/{revision}/api/stream", "Bearer fixture-" + credential, model_id,
             routes[adapter], {"transport": "auto"}),
            f"{side} {name} actual API dispatch",
        )
    frames = (TOOL + TEXT) * 2 + TEXT * 2 if name == "dynamic" else TEXT * len(sends)
    require(observed["observed"], frames, f"{side} {name} public stream checkpoints")
    expected_auth = [credential for _, _, credential, _ in sends]
    if name == "missing-api" and side == "pi":
        expected_auth = ["v1"] * len(fixture["missing"])
    require(trace["auth"], expected_auth, f"{side} {name} auth stage")

    calls = []
    for call in trace["calls"]:
        events = [stream(event, side) for event in call["events"]]
        outcome = message(call["result"], "assistant")
        require(outcome, events[-1][1], f"{side} {name} result agrees with terminal")
        if name == "missing-api":
            index = len(calls)
            api = fixture["missing"][index]
            require([event[0] for event in events], ["error"], f"{side} missing API terminal sequence")
            require(call["auth"], ["v1"] if side == "pi" else [], f"{side} missing API auth stage")
            require((outcome["api"], outcome["provider"], outcome["model"], outcome["stop"], outcome["content"]),
                    (api, "fixture", "route-upper", "error", []), f"{side} missing API identity")
            require(outcome["usage"].pop("totalTokens"), 0 if side == "pi" else None,
                    f"{side} missing API distinguishes reported and absent totals")
            events[-1][1]["usage"].pop("totalTokens")
            error = field(call["result"], "error_message", "errorMessage")
            diagnostic = (f'Provider fixture has no API implementation for "{api}"' if side == "pi"
                          else f"provider 'fixture' has no chat api '{api}' for wire 'pi-messages'")
            require(diagnostic in error, True, f"{side} missing API diagnostic")
        else:
            adapter, _, credentials, model_id = sends[len(calls)]
            require([event[0] for event in events], TEXT + ["done"], f"{side} {name} direct event sequence")
            require((outcome["api"], outcome["model"], outcome["content"], outcome["usage"]),
                    (routes[adapter], model_id, [{"type": "text", "text": "fixture reply"}], USAGE),
                    f"{side} {name} direct response")
            require(call["auth"], [credentials], f"{side} {name} captured auth")
        calls.append([call["entry"], call["prompt"], events, outcome])
    require(len(calls), {"forward": 6, "reverse": 6, "upsert": 3, "missing-api": 4}.get(name, 0),
            f"{side} {name} direct call inventory")

    runs = []
    for run in trace["agentRuns"]:
        require(run.get("failed"), False, f"{side} {name} Agent run")
        raw = run["events"]
        queues = [index for index, e in enumerate(raw) if KINDS.get(e["type"]) == "queue_update"]
        if name == "declaration-steering" and side == "rust":
            require(queues, [6], "Rust steering notification after initial prompt")
            require(raw[6]["steering"], ["queued by declaration"], "Rust delivered steering")
            require(raw[6]["follow_up"], [], "Rust delivered follow ups")
        else:
            require(queues, [], f"{side} {name} queue notification count")
        events = [agent_event(e, side) for index, e in enumerate(raw) if index not in queues]
        history = [message(row) for row in run["history"]]
        require(events[0], ["agent_start"], f"{side} {name} Agent start")
        require(events[-1][0], "agent_end", f"{side} {name} Agent end")
        require([e[1] for e in events if e[0] == "message_end"], events[-1][1], f"{side} {name} Agent end messages")
        if side == "rust":
            require([message(row) for row in raw[-1]["messages"]], history, f"Rust {name} full Agent end history")
        runs.append({"events": events, "history": history})
    require(len(runs), {"forward": 3, "reverse": 3, "dynamic": 4, "declaration-steering": 1}.get(name, 0),
            f"{side} {name} Agent run count")

    requests = observed["requests"]
    timeline = observed["timeline"]
    expected_timeline = [["post", row["path"]] for row in requests]
    declaration_pair = [["declaration", "message_start"], ["declaration", "message_end"]]
    if name == "dynamic":
        expected_timeline[2:2] = declaration_pair
        expected_timeline[-1:-1] = declaration_pair
        system = [declarations(request) for request in requests]
        require([len(decls) for decls in system], [1, 1, 2, 2, 2, 3], f"{side} declaration history per request")
        require(system[1], system[0], f"{side} in-flight continuation keeps the original tools")
        require(system[4], system[3], f"{side} pure reorder keeps the replay order")
        require(([tool["name"] for tool in system[2][-1][0]], system[2][-1][1]),
                (["added", "lookup"], [{"name": "lookup"}, {"name": "retired"}]), f"{side} replacement order")
        require(system[2][-1][0][1]["parameters"], {
            "type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"],
        }, f"{side} replacement schema")
        require(system[-1][-1], ([], [{"name": "added"}, {"name": "lookup"}]), f"{side} final removal")
        require(trace["executions"], [
            {"id": "lookup-old", "args": {"n": 7}, "name": "lookup", "description": "Old lookup"},
            {"id": "lookup-new", "args": {"n": 7}, "name": "lookup", "description": "Revised lookup"},
        ], f"{side} old and new tool implementations execute exactly once")
        for index, label in ((1, "old"), (3, "new")):
            replay = transcript(requests[index])[-2:]
            require([row["role"] for row in replay], ["assistant", "toolResult"], f"{side} continuation history")
            require([replay[0]["content"][0]["id"], replay[1]["toolCallId"]],
                    ["lookup-" + label] * 2, f"{side} replayed tool IDs")
        require(trace["checkpoints"], {"staged": True, "steered": False}, f"{side} replacement was staged in-stream")
    if name == "declaration-steering":
        expected_timeline[0:0] = declaration_pair
        require([row["role"] for row in transcript(requests[0])], ["system", "user", "user"], f"{side} first request")
        users = [message(row)["content"][0]["text"] for row in transcript(requests[0])[1:]]
        require(users, ["trigger declaration", "queued by declaration"], f"{side} first-request steering order")
        require(trace["checkpoints"], {"staged": False, "steered": True}, f"{side} declaration callback checkpoint")
    if name in ("forward", "reverse"):
        for index, route_ids in enumerate(([], ["upper"], ["upper", "lower"])):
            request = requests[6 + index]
            require([row["api"] for row in transcript(request) if row["role"] == "assistant"],
                    [routes[id] for id in route_ids], f"{side} carried API history")
    require(timeline, expected_timeline, f"{side} {name} listener delivery relative to POST")
    return {
        "calls": calls, "runs": runs, "requests": [wire(row) for row in requests],
        "timeline": timeline, "executions": trace["executions"],
    }


def compare(name, fixture, pair):
    left = observable(name, "pi", fixture, pair["pi"])
    right = observable(name, "rust", fixture, pair["rust"])
    for field in left:
        require(right[field], left[field], f"{name} paired {field}")
    return left


def verify_mutations(rounds, fixture):
    results = []

    def reject(label, name, mutate, expected):
        if name not in fixture["cases"]:
            return
        pair = deepcopy(rounds[0][name])
        mutate(pair["rust"])
        try:
            compare(name, fixture, pair)
        except ValueError as error:
            require(expected in str(error), True, label)
            results.append(label)
        else:
            raise ValueError(f"comparison accepted mutation: {label}")

    def misroute(row):
        row["requests"][0]["body"]["model"]["api"] = fixture["routes"][1]["api"]

    def omit_removal(row):
        last = transcript(row["requests"][-1])
        next(item for item in reversed(last) if item["role"] == "system")["toolsRemoved"].pop()

    def reorder_events(row):
        events = row["trace"]["agentRuns"][1]["events"]
        events[2], events[3] = events[3], events[2]

    def alter_history(row):
        row["trace"]["agentRuns"][-1]["history"][-1]["api"]["Custom"] = "other"

    def move_past_send(row):
        timeline = row["timeline"]
        timeline[1], timeline[2] = timeline[2], timeline[1]

    def add_auth(row):
        row["trace"]["auth"].append("v1")

    reject("exact-api", "forward", misroute, "actual API dispatch")
    reject("removed-tool", "dynamic", omit_removal, "final removal")
    reject("declaration-event-order", "dynamic", reorder_events, "paired runs")
    reject("persisted-api", "reverse", alter_history, "full Agent end history")
    reject("declaration-after-send", "declaration-steering", move_past_send, "relative to POST")
    reject("unknown-api-auth", "missing-api", add_auth, "auth stage")
    return results
