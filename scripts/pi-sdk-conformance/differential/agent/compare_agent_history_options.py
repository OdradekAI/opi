"""Compare Agent lifecycle and transport observations against the shared SDK corpus."""

from __future__ import annotations

from collections import Counter, defaultdict
from copy import deepcopy
import hashlib
import json
import re

from streaming import replay_request_utilities as options
from streaming import replay_transcript as transcript
from common import require


START = ["agent_start", "turn_start"]
TEXT = ["message_start", "message_update:text_start", "message_update:text_delta",
        "message_update:text_end", "message_end", "turn_end"]
FAIL = ["message_start", "message_end", "turn_end"]
HOOKS = ["transform_context", "convert_to_llm"]
CONSTRUCTION = {"chat-unknown-window-zero": "context_window must be greater than zero",
                "chat-sampling-stack": "does not support thinking level",
                "responses-sampling-stack": "does not support thinking level",
                "anthropic-budget-unsupported-level": "does not support thinking level"}
PROVIDER = {"chat": "openai", "responses": "openai", "anthropic": "anthropic", "gemini": "google"}


def kind(label):
    return re.sub(r"(?<!^)(?=[A-Z])", "_", label).lower().replace("tool_call_", "toolcall_")


def group(lane, post_key):
    requests = defaultdict(list)
    for request in lane["requests"]:
        requests[request[post_key]].append(request)
    return {row["id"]: row for row in lane["observed"]["rows"]}, requests


def value(row, rust, pi, default=None):
    return row.get(rust, row.get(pi, default))


def call(block):
    block = block.get("tool_call", block)
    arguments = block["arguments"]
    return [block["id"], block["name"], json.loads(arguments) if isinstance(arguments, str) else arguments,
            block.get("namespace"), value(block, "signature", "thoughtSignature")]


def blocks(content):
    if isinstance(content, str):
        return [["text", content, None]]
    result = []
    for block in content:
        block_type = block["type"]
        if block_type in ("toolCall", "tool_call"):
            result.append(["toolcall", *call(block)])
        elif block_type == "redacted_thinking" or block.get("redacted"):
            result.append(["redacted_thinking", value(block, "data", "thinkingSignature")])
        elif block_type == "thinking":
            result.append(["thinking", block["thinking"], value(block, "signature", "thinkingSignature")])
        elif block_type == "text":
            result.append(["text", block["text"], value(block, "signature", "textSignature")])
        elif block_type == "image":
            result.append(["image", value(block, "media_type", "mimeType"), block.get("source", block)["data"]])
        else:
            raise ValueError(f"unexpected fixture content block {block_type}")
    return result


def message(row):
    role = row["role"]
    if role == "system":
        return [role, row["content"], list(row.get("sections", {}).items()), [
            [tool["name"], tool["description"], value(tool, "input_schema", "parameters")]
            for tool in value(row, "tools_added", "toolsAdded", [])
        ], value(row, "tools_removed", "toolsRemoved", [])]
    content = blocks(row["content"])
    if role == "user":
        return [role, content]
    if role in ("toolResult", "tool_result"):
        return ["tool_result", value(row, "tool_call_id", "toolCallId"),
                value(row, "tool_name", "toolName"), content, value(row, "is_error", "isError")]
    require(role, "assistant", "canonical history role")
    stop = value(row, "stop_reason", "stopReason").replace("toolUse", "tool_use")
    return [role, row["provider"], row["model"], row.get("wire", row["api"]), stop, content]


def event_sequence(rows):
    return [kind(row["type"]) + (":" + kind(value(row, "assistant_event", "assistantMessageEvent")["type"])
                                if kind(row["type"]) == "message_update" else "") for row in rows]


def timeline_for(row):
    return ["event:" + kind(part[6:]) if part.startswith("event:") else part for part in row["timeline"]]


def public_rust_message(row):
    view = message(row)
    if view[0] == "assistant":
        for block in view[-1]:
            if block[0] in ("text", "toolcall"):
                block[-1] = None
    return view


class Compare:
    def __init__(self):
        self.checks = Counter()
        self.differences = []

    def check(self, case, field, actual, expected):
        self.checks[case] += 1
        if type(actual) is not type(expected) or actual != expected:
            self.differences.append({"case": case, "field": field, "actual": actual, "expected": expected})

    def before(self, case, side, timeline, first, second):
        self.check(case, f"{side} {first} before {second}",
                   first in timeline and second in timeline and timeline.index(first) < timeline.index(second), True)

    def lifecycle(self, case, side, row, sequence, stop, model):
        events = row["events"]
        actual = event_sequence(events)
        self.check(case, f"{side} Agent event sequence", actual, sequence)
        timeline = timeline_for(row)
        self.check(case, f"{side} event and callback log agreement",
                   [part[6:] for part in timeline if part.startswith("event:")], actual)
        if not events:
            return {"events": actual, "error": row["construction"]["category"]}
        message_ends = [message(event["message"]) for event in events if kind(event["type"]) == "message_end"]
        self.check(case, f"{side} lifecycle ends once", actual.count("agent_end"), 1)
        self.check(case, f"{side} new messages in notification order",
                   [message(item) for item in value(events[-1], "new_messages", "messages", [])
                    ] if side == "pi" or "new_messages" in events[-1] else [],
                   message_ends)
        before, history = row["before"], row["history"]
        self.check(case, f"{side} seeded history unchanged", history[:len(before)], before)
        expected = [] if side == "rust" and row["error"] else message_ends
        self.check(case, f"{side} durable history append", [message(item) for item in history[len(before):]], expected)
        if side == "rust":
            self.check(case, "Rust AgentEnd applies signature redaction to in-run history",
                       [message(item) for item in events[-1]["messages"]],
                       [public_rust_message(item) for item in row["runMessages"]])
        assistant = [item for item in message_ends if item[0] == "assistant"]
        self.check(case, f"{side} assistant terminal count", len(assistant), int(stop is not None))
        if assistant and stop is not None:
            self.check(case, f"{side} assistant identity and stop reason", assistant[-1][:5],
                       ["assistant", *model, stop])
            if stop == "stop":
                signature = '{"v":1,"id":"msg_fixture"}' if side == "pi" and model[2] == "openai-responses" else None
                self.check(case, f"{side} resulting text and signature", assistant[-1][-1],
                           [["text", "fixture answer", signature]])
        if "auth" in timeline:
            self.before(case, side, timeline, "transform_context", "convert_to_llm")
            self.before(case, side, timeline, "convert_to_llm", "auth")
        return {"events": actual, "terminal": assistant[-1] if assistant else None,
                "seed": [message(item) for item in before]}


def selected_headers(post):
    return options.selected_headers(post) | {
        name: fields for name, fields in post["headers"].items()
        if name in ("x-goog-api-key", "anthropic-beta", "anthropic-version")
    }


def same_transport(compare, case, side, agent_posts, ai_posts):
    def selected(post):
        return [post["method"], post["path"], selected_headers(post), post["body"]]

    compare.check(case, f"{side} Agent and SDK actual wire requests",
                  list(map(selected, agent_posts)), list(map(selected, ai_posts)))


def phases(row):
    return [step for step in row["timeline"] if not step.startswith(("event:", "exec:", "ready:")) and step not in HOOKS]


def compare_transcript(compare, fixture, pair):
    normalized = {"pi": {}, "rust": {}}
    ai = {side: group(lane, "case") for side, lane in pair["ai"].items()}
    agent = {side: group(lane, "case") for side, lane in pair["agent"].items()}
    ids = [case["id"] for case in fixture["cases"]]
    for side, (rows, requests) in agent.items():
        compare.check("transcript", f"{side} Agent case order", list(rows), ids)
        compare.check("transcript", f"{side} Agent total assigned POSTs", sum(map(len, requests.values())),
                      len(pair["agent"][side]["requests"]))
    for spec in fixture["cases"]:
        name = spec["id"]
        api, model, _ = transcript.route(spec)
        for side, (rows, posts) in agent.items():
            row, requests = rows[name], posts[name]
            direct, direct_posts = ai[side]
            same_transport(compare, name, side, requests, direct_posts[name])
            compare.check(name, f"{side} Agent and SDK callback stages", phases(row), direct[name]["stages"])
            rejected = side == "rust" and spec.get("rejected")
            if rejected:
                compare.check(name, "Rust strict preflight phase",
                              row["timeline"], ["event:AgentStart", "event:TurnStart", *HOOKS, "event:AgentEnd"])
                compare.check(name, "Rust Agent and SDK preflight category", row["error"]["category"], direct[name]["category"])
            else:
                compare.check(name, f"{side} success error", row["error"], None)
            sequence = [*START, *([] if rejected else TEXT), "agent_end"]
            normalized[side][name] = compare.lifecycle(name, side, row, sequence, None if rejected else "stop",
                                                       (PROVIDER[spec["route"]], model, api)) | {
                "phases": phases(row), "bodies": [post["body"] for post in requests],
            }
        compare.check(name, "restored canonical history in both Agents",
                      normalized["rust"][name]["seed"], normalized["pi"][name]["seed"])
    return normalized


def compare_options(compare, fixture, parallel, pair):
    normalized = {"pi": {}, "rust": {}}
    ai = {side: group(lane, "id") for side, lane in pair["ai"].items()}
    agent = {side: group(lane, "id") for side, lane in pair["agent"].items()}
    cases = [case for case in fixture["requests"] if not case.get("nativeBudgets")]
    for side, (rows, requests) in agent.items():
        compare.check("options", f"{side} Agent case order", list(rows), [case["id"] for case in (*cases, parallel)])
        compare.check("options", f"{side} Agent total assigned POSTs", sum(map(len, requests.values())),
                      len(pair["agent"][side]["requests"]))
    for test in cases:
        name = test["id"]
        for side, (rows, posts) in agent.items():
            direct, direct_posts = ai[side]
            row, requests, source = rows[name], posts[name], direct[name]
            if side == "rust" and name in CONSTRUCTION:
                compare.check(name, "Rust exact constructor validation category",
                              row["construction"]["category"], "InvalidNextTurnCandidate")
                compare.check(name, "Rust constructor reason", CONSTRUCTION[name] in row["construction"]["message"], True)
                compare.check(name, "Rust constructor performs no work",
                              [row["timeline"], row["events"], requests, row["payload"], row["http"]], [[], [], [], [], []])
                normalized[side][name] = row["construction"]
                continue
            same_transport(compare, name, side, requests, direct_posts[name])
            compare.check(name, f"{side} Agent and SDK callback order", phases(row), source["stages"])
            compare.check(name, f"{side} Agent and SDK payload inputs", row["payload"], source["payload"])
            compare.check(name, f"{side} Agent and SDK response records", row["http"], source["http"])
            stop = source["stop"]
            if side == "rust" and stop != "stop":
                compare.check(name, "Rust Agent and SDK failure category", row["error"]["category"], source["category"])
            elif stop == "stop":
                compare.check(name, f"{side} success error", row["error"], None)
            retry = name in options.SECOND_SEND and side == "rust"
            if side == "rust" and name == "chat-pre-aborted":
                sequence, terminal = ["agent_start", "agent_end"], None
                compare.check(name, "Rust cancellation prevents context work", row["timeline"], ["event:AgentStart", "event:AgentEnd"])
            elif side == "rust" and name == "chat-missing-auth":
                sequence, terminal = [*START, "agent_end"], None
            else:
                sequence = [*START, *(["auto_retry_start"] if retry else []), *(TEXT if stop == "stop" else FAIL),
                            *(["auto_retry_end"] if retry else []), "agent_end"]
                terminal = stop
            api, model, _ = transcript.route(test)
            normalized[side][name] = compare.lifecycle(name, side, row, sequence, terminal,
                                                       (PROVIDER[test["route"]], model, api)) | {
                "phases": phases(row), "statuses": [status["status"] for status in row["http"]],
                "wire": [(post["path"], selected_headers(post), post["body"]) for post in requests],
            }
            timeline = timeline_for(row)
            if stop == "stop" or test.get("fail") == "raw":
                compare.before(name, side, timeline, "response:200:exit", "event:message_start")
            if stop == "stop":
                delta = {"chat": "chat:text", "anthropic": "content_block_delta", "responses": "response.output_text.delta"}[test["route"]]
                compare.before(name, side, timeline, f"raw:{delta}:exit", "event:message_update:text_delta")
            if retry:
                compare.before(name, side, timeline, "response:429:exit", "event:auto_retry_start")
                compare.before(name, side, timeline, "event:auto_retry_start", "response:200:enter")
                first = next(event for event in row["events"] if event["type"] == "AutoRetryStart")
                last = next(event for event in row["events"] if event["type"] == "AutoRetryEnd")
                compare.check(name, "Rust announced retry count and success",
                              [first["attempt"], first["max_attempts"], last["attempt"], last["success"]], [1, 1, 1, True])
                compare.check(name, "Rust uses server-advised delay",
                              first["delay_ms"], 40 if name.endswith("unlimited") else 1)
    series = {side: verify_parallel(compare, parallel, rows[parallel["id"]], posts[parallel["id"]], side)
              for side, (rows, posts) in agent.items()}
    compare.check(parallel["id"], "both Agents parallel completion and request history", series["rust"], series["pi"])
    return normalized | {"parallel": series}


def verify_parallel(compare, spec, row, requests, side):
    name = spec["id"]
    events = row["events"]
    labels = event_sequence(events)
    first_turn = labels.index("turn_end")
    tool_phases = ["tool_execution_start", "tool_execution_start", "tool_execution_end", "tool_execution_end",
                   "message_start", "message_end", "message_start", "message_end", "turn_end"]
    compare.check(name, f"{side} parallel completion event order", labels[first_turn - 8:first_turn + 1], tool_phases)
    completed = [value(item, "tool_call_id", "toolCallId") for item in events if kind(item["type"]) == "tool_execution_end"]
    started = [value(item, "tool_call_id", "toolCallId") for item in events if kind(item["type"]) == "tool_execution_start"]
    results = [message(item["message"]) for item in events if kind(item["type"]) == "message_end"
               and item["message"]["role"] in ("tool_result", "toolResult")]
    intended = [["tool_result", "call_a", "alpha", [["text", "result-1", None]], False],
                ["tool_result", "call_b", "beta", [["text", "result-2", None]], False]]
    compare.check(name, f"{side} parallel launch IDs", started, ["call_a", "call_b"])
    compare.check(name, f"{side} parallel completion IDs", completed, ["call_b", "call_a"])
    compare.check(name, f"{side} completed messages order", results, intended)
    compare.check(name, f"{side} turnEnd results order",
                  [message(item | {"role": "tool_result"}) for item in value(events[first_turn], "tool_results", "toolResults")],
                  intended)
    compare.check(name, f"{side} durable tool results order",
                  [message(item) for item in row["history"] if item["role"] in ("toolResult", "tool_result")], intended)
    compare.check(name, f"{side} durable tail and success", [message(row["history"][-1])[-1], row["error"]],
                  [[["text", "fixture answer", None]], None])
    compare.check(name, f"{side} exact parallel requests",
                  [(post["method"], post["path"], post["attempt"]) for post in requests],
                  [("POST", options.wire_path(spec), 1), ("POST", options.wire_path(spec), 2)])
    compare.check(name, f"{side} parallel response observations",
                  [entry["status"] for entry in row["http"]], [200, 200])
    first, second = [post["body"] for post in requests]
    compare.check(name, f"{side} wire assistant call order",
                  [tool["id"] for tool in second["messages"][-3]["tool_calls"]], ["call_a", "call_b"])
    compare.check(name, f"{side} next POST ordered tool results",
                  [(item["tool_call_id"], item["content"]) for item in second["messages"][-2:]],
                  [("call_a", "result-1"), ("call_b", "result-2")])
    compare.check(name, f"{side} first/second POST has callback replacement and tool order",
                  [(body["fixture_marker"], [tool["function"]["name"] for tool in body["tools"]]) for body in (first, second)],
                  [("replaced", ["alpha", "beta"])] * 2)
    timeline = timeline_for(row)
    ends = [index for index, item in enumerate(timeline) if item == "event:tool_execution_end"]
    compare.check(name, f"{side} B listener releases A before A notifies",
                  timeline[ends[0] - 1:ends[1] + 1],
                  ["ready:call_b", "event:tool_execution_end", "ready:call_a", "event:tool_execution_end"])
    turns = [index for index, part in enumerate(timeline) if part == "event:turn_start"]
    compare.check(name, f"{side} POST2 payload after turn1 completion",
                  timeline[turns[1] - 1:turns[1] + 7],
                  ["event:turn_end", "event:turn_start", *HOOKS, "auth", "payload:enter", "payload:exit", "response:200:enter"])
    return {"events": labels, "started": started, "completed": completed, "results": results,
            "bodies": [first, second], "headers": [selected_headers(post) for post in requests]}


def compare_round(fixtures, parallel, run, parallel_only=False):
    checks = Compare()
    if parallel_only:
        pair = run["options"]["agent"]
        series = {}
        for side in ("pi", "rust"):
            row, = pair[side]["observed"]["rows"]
            checks.check(parallel["id"], f"{side} case", row["id"], parallel["id"])
            series[side] = verify_parallel(checks, parallel, row, pair[side]["requests"], side)
        checks.check(parallel["id"], "both Agents parallel completion and request history", series["rust"], series["pi"])
        return checks, series
    for suite, function in (("transcript", transcript.compare), ("options", options.compare)):
        pi, rust = (run[suite]["ai"][side] for side in ("pi", "rust"))
        result = function(fixtures[suite], pi["observed"], rust["observed"], pi["requests"], rust["requests"])
        differences = result if suite == "transcript" else result["differences"]
        checks.differences.extend({"lane": f"{suite}-sdk", **item} for item in differences)
        if suite == "options":
            checks.checks["sdk-options"] += result["checks"]
    normalized = {"transcript": compare_transcript(checks, fixtures["transcript"], run["transcript"]),
                  "options": compare_options(checks, fixtures["options"], parallel, run["options"])}
    return checks, normalized


def verify_mutations(fixtures, parallel, clean, parallel_only=False):
    def options_row(run, name):
        return group(run["options"]["agent"]["rust"], "id")[0][name]

    def next_post(run):
        return group(run["options"]["agent"]["rust"], "id")[1][parallel["id"]][1]

    def reverse_completions(run):
        ends = [event for event in options_row(run, parallel["id"])["events"] if event["type"] == "ToolExecutionEnd"]
        ends[0]["tool_call_id"], ends[1]["tool_call_id"] = (ends[1]["tool_call_id"], ends[0]["tool_call_id"])

    def move_response_past_start(run):
        timeline = options_row(run, "chat-default")["timeline"]
        timeline.remove("response:200:exit")
        timeline.insert(timeline.index("event:MessageStart") + 1, "response:200:exit")

    def reverse_wire_results(run):
        messages = next_post(run)["body"]["messages"]
        messages[-2:] = messages[-2:][::-1]

    mutations = {
        "next POST ordered tool results": reverse_wire_results,
        "parallel completion IDs": reverse_completions,
    }
    if not parallel_only:
        mutations.update({
            "response:200:exit before event:message_start": move_response_past_start,
            "Agent and SDK payload inputs": lambda run: options_row(run, "chat-sampling-supported")["payload"][0].pop("replace"),
            "strict preflight phase": lambda run: group(run["transcript"]["agent"]["rust"], "case")[0]["strict-thinking"]["timeline"].append("auth"),
            "durable history append": lambda run: options_row(run, "chat-payload-error")["history"].append(
                options_row(run, "chat-payload-error")["runMessages"][-1]),
        })
    for label, mutate in mutations.items():
        run = deepcopy(clean)
        mutate(run)
        checks, _ = compare_round(fixtures, parallel, run, parallel_only)
        require(any(label in error.get("field", "") for error in checks.differences), True, f"rejected mutation {label}")
    return list(mutations)


def verify(fixtures, parallel, rounds, *, parallel_only=False):
    def digest(tree):
        return hashlib.sha256(json.dumps(tree, sort_keys=True, ensure_ascii=False).encode("utf-8")).hexdigest()

    results = []
    for index, recorded in enumerate(rounds, 1):
        checks, normalized = compare_round(fixtures, parallel, recorded, parallel_only)
        results.append({
            "round": index, "sha256": digest(normalized), "checks": checks.checks.total(),
            "differences": checks.differences, "cases": {
                f"{suite}-{lane}": len(pair["pi"]["observed"]["rows"])
                for suite, pairings in recorded.items() for lane, pair in pairings.items()
            },
            "posts": {side: sum(len(pair[side]["requests"]) for suite in recorded.values() for pair in suite.values())
                      for side in ("pi", "rust")},
        })
    hashes = {row["sha256"] for row in results}
    differences = [{"round": row["round"], **error} for row in results for error in row["differences"]]
    if len(hashes) != 1:
        differences.append({"field": "repeatable normalized trajectories", "actual": sorted(hashes)})
    return {"rounds": results, "differences": differences,
            "mutations": [] if differences else verify_mutations(fixtures, parallel, rounds[0], parallel_only)}
