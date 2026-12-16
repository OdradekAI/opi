#!/usr/bin/env python3
"""Grade the Codex upgrade and interleaved text traces from the §117 peer."""

import argparse
import base64
import copy
import json
from collections import Counter
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash
from codex.compare_codex_continuation import EXPECTED_TOOL, full_body, uuid_v7
from codex.replay_codex_continuation import ws_frames_fixture
from sdk.replay_schema_corpus import write


A = "A-1A-2🙂"
B = "B-1B-2(refusal)"
USAGE = [7, 4, 2, 13]
TYPED_REJECTIONS = {"revoked-bearer": 401, **{f"upgrade-{status}": status for status in (403, 408, 429, 504)}}


def bearer(kind):
    account = "acct-2" if kind == "other" else "acct-1"
    claims = json.dumps({"https://api.openai.com/auth": {"chatgpt_account_id": account}}, separators=(",", ":"))
    token = base64.urlsafe_b64encode(claims.encode()).decode().rstrip("=")
    return f"Bearer {'revoked' if kind == 'revoked' else 'fixture'}.{token}.fixture", account


def signature(step, index):
    return {"v": 1, "id": f"msg_{step}_{index}", "phase": "commentary" if index == 0 else "final_answer"}


def assistant_items(step):
    return [{"type": "message", "role": "assistant", "status": "completed", "id": sig["id"],
             "phase": sig["phase"], "content": [{"type": "output_text", "text": text, "annotations": []}]}
            for sig, text in zip((signature(step, 0), signature(step, 1)), (A, B), strict=True)]


def expected_body(step, session, interleaved_turns):
    result = full_body(step, session)
    if "connect_ms" in step:
        del result["max_output_tokens"]
    inputs = []
    for item in result["input"]:
        turn = item.get("id", "").removeprefix("msg_")
        if turn in interleaved_turns:
            inputs.extend(assistant_items(turn))
        else:
            inputs.append(item)
    return {**result, "input": inputs}


def connection(name, step):
    if name == "account-isolation" and step == "other":
        return 2
    if name == "cancel-interleaved":
        return {"reopen": 2, "after": 3}.get(step, 1)
    return 1


def expected_route(name, step, side):
    key = step["step"]
    if name == "missing-account" or (side == "rust" and name.startswith("managed-")):
        return []
    if name in TYPED_REJECTIONS and key == "reject":
        return [("upgrade", TYPED_REJECTIONS[name])] + (
            [("post", TYPED_REJECTIONS[name])] if side == "pi" else [])
    if name == "revoked-bearer" and side == "pi":
        return [("post", 200)]
    if step.get("upgrade") == "hold":
        return [("upgrade", None)] + ([("post", 200)] if name == "connect-deadline" and side == "pi" else [])
    if name == "upgrade-not-supported":
        return [("upgrade", 426), ("post", 200)]
    if step["transport"] == "sse":
        return [("post", 200)]
    reused = {"account-isolation": {"primary"}, "cancel-interleaved": {"cancel"},
              "previous-turn-terminal": {"next"}, "interleaved-fragments": {"delta", "full"},
              "interleaved-tool": {"delta", "full"}}
    return ([] if key in reused.get(name, ()) else [("upgrade", 101)]) + [("create", None)]


def check_headers(check, row, step, session, side, name):
    ws = row["kind"] == "upgrade"
    check(row["method"], "GET" if ws else "POST", "HTTP method")
    check(row["httpVersion"], "1.1", "HTTP version")
    check(row["path"], "/fixture/codex/responses", "request path")
    headers = row["headers"]
    check(headers["host"].startswith("127.0.0.1:"), True, "loopback authority")
    token, account = bearer(step.get("auth"))
    check(headers.get("authorization"), token, "resolved Bearer")
    check(headers.get("chatgpt-account-id"), account, "resolved account ID")
    originator = "fixture-shadow" if name == "managed-transform-headers" else ("pi" if side == "pi" else "opi")
    check(headers.get("originator"), originator, "originator")
    check(headers.get("x-fixture"), "transformed" if name == "upgrade-headers" else None, "caller header transform")
    if ws and session is None:
        check(uuid_v7(headers.get("session-id")), True, "generated handshake ID")
        session = headers.get("session-id")
    check([headers.get("session-id"), headers.get("x-client-request-id")], [session, session], "affinity headers")
    if ws:
        check(headers.get("openai-beta"), "responses_websockets=2026-02-06", "WebSocket beta header")
        check(headers.get("upgrade"), "websocket", "Upgrade token")
        check(headers.get("connection", "").lower(), "upgrade", "Connection token")
        check(headers.get("sec-websocket-version"), "13", "WebSocket version")
        try:
            nonce = base64.b64decode(headers.get("sec-websocket-key", ""), validate=True)
        except ValueError:
            nonce = b""
        check(len(nonce), 16, "WebSocket nonce size")
        params = "; client_no_context_takeover" if side == "rust" else ""
        check(headers.get("sec-websocket-extensions"), f"permessage-deflate{params}; client_max_window_bits",
              "permessage-deflate offer")
        check(headers.get("sec-websocket-protocol"), None, "no subprotocol")
        check([headers.get("accept"), headers.get("content-type")], ["*/*", None], "Upgrade media headers")
    else:
        check(headers.get("openai-beta"), "responses=experimental", "SSE beta header")
        check([headers.get("accept"), headers.get("content-type")], ["text/event-stream", "application/json"],
              "SSE media headers")
        check(headers.get("content-encoding"), "zstd" if side == "pi" else None, "SSE body encoding")


def event(kind, index=None, content=None):
    return [kind, index, content]


def expected_text(step, action, side):
    if action == "old-terminal" and side == "pi":
        return [event("start"), event("done")], [], [], "stop", "resp_warm"
    if action == "complete":
        text = f"answer-{step}"
        return ([event("start"), event("text_start", 0), event("text_delta", 0, text),
                 event("text_end", 0, text), event("done")], [text],
                [{"v": 1, "id": f"msg_{step}", "phase": "final_answer"}], "stop", f"resp_{step}")

    events = [event("start"), event("text_start", 0), event("text_delta", 0, "A-1"),
              event("text_start", 1), event("text_delta", 1, "B-1")]
    tool = "toolcall" if side == "pi" else "tool_call"
    if action == "interleaved-tool":
        events.extend([event(f"{tool}_start", 2), event(f"{tool}_delta", 2, '{"path":"README.md"}')])
    events.extend([event("text_delta", 0, "A-2🙂"), event("text_delta", 1, "(refusal)"), event("text_delta", 1, "B-2")])
    if action == "interleaved-hold":
        return events + [event("error")], [A, "B-1(refusal)B-2"], [None, None], "aborted", f"resp_{step}"
    events.append(event("text_end", 1, B))
    stop = "stop"
    if action == "interleaved-tool":
        events.append(event(f"{tool}_end", 2))
        stop = "toolUse" if side == "pi" else "tool_use"
    events.extend([event("text_end", 0, A), event("done")])
    return events, [A, B], [signature(step, 0), signature(step, 1)], stop, f"resp_{step}"


def expected_error(name, side):
    if side == "pi":
        if name == "upgrade-429":
            return "ChatGPT usage limit"
        return f"{TYPED_REJECTIONS[name]}" if name in TYPED_REJECTIONS else "accountId"
    if name in ("revoked-bearer", "upgrade-403"):
        return "credential revoked"
    if name in ("connect-deadline", "upgrade-408", "upgrade-504"):
        return "timed out"
    if name == "upgrade-429":
        return "rate limited"
    if name == "missing-account":
        return "missing its account id"
    return "reserved" if name == "managed-request-headers" else "header transform output is invalid"


def check_call(check, name, step, row, side, interleaved_turns):
    key = step["step"]
    requests = row["requests"]
    if step.get("op") == "cleanup":
        check(requests, [], "targeted cleanup is local")
        check(row["released"], None, "cleanup has no held model attempt")
        return

    result = row["result"]
    route = expected_route(name, step, side)
    check([(x["kind"], x.get("status")) for x in requests], route, "route order and statuses")
    session = f"{name}-{step['session']}" if step["session"] else None
    body = expected_body(step, session, interleaved_turns)
    callbacks = ["transform-headers"] if step.get("transform_headers") else []
    if route:
        callbacks.append("payload")
    check(result["payloads"], [body] if route else [], "full payload before transport selection")
    action, frames = None, []
    for request in requests:
        check(request["step"], key, "logical call owner")
        if request["kind"] in ("upgrade", "post"):
            check_headers(check, request, step, session, side, name)
        if request["kind"] == "upgrade" and request["status"] == 101:
            check(request.get("connection"), connection(name, key), "new connection identity")
        if request["kind"] == "post":
            callbacks.append(f"response:{request['status']}")
            check(request["body"], body, "SSE model request")
            if request["status"] == 200:
                action = "interleaved" if name == "interleaved-sse" else "complete"
        if request["kind"] == "create":
            check(request["connection"], connection(name, key), "create connection identity")
            action = step["ws"][0] if step["ws"] else None
            expected = {"type": "response.create", **body}
            if key in {"delta", "next", "primary"} or (name == "cancel-interleaved" and key == "cancel"):
                count = 2 if name == "interleaved-tool" else 1
                expected = {**expected, "input": expected["input"][-count:], "previous_response_id": "resp_warm"}
            check(request["body"], expected, "actual WebSocket create body")
            check(request.get("pong"), "split-text" if action == "interleaved-fragmented" else None, "fragment Ping reply")
        if "sent" in request:
            check(request["action"], action, "peer frame program")
            frames.extend(request["sent"])

    if action == "old-terminal":
        frames = frames[:2] if side == "pi" else frames[:1] + frames[2:]
    check(result["rawFrames"], frames, "raw frame IDs, indexes, deltas and order")
    if action:
        check(bool(frames), True, "at least one inbound frame")
        events, text, sig, stop, response_id = expected_text(key, action, side)
    else:
        events, text, sig, stop, response_id = [event("error")], [], [], "aborted" if step.get("cancel") else "error", None

    if step.get("cancel") == "text":
        callbacks.append("cancel:text")
    order = result["order"]
    check([mark for mark in order if not mark.startswith(("event:", "raw:"))], callbacks, "callback order")
    if frames:
        first_raw = order.index("raw:" + frames[0][0]) if "raw:" + frames[0][0] in order else -1
        check("payload" in order and first_raw > order.index("payload"), True, "raw frame follows payload callback")
        if "response:200" in order:
            check(order.index("response:200") < first_raw, True, "SSE headers precede raw frame")
        else:
            check(0 <= first_raw < order.index("event:start") if "event:start" in order else False,
                  True, "first WS raw frame precedes start")
    if "cancel:text" in order:
        check(order.index("cancel:text") == len(order) - 2 and order[-3] == "event:text_delta", True,
              "public text delta precedes cancellation and terminal")
    check(result["events"], events, "public event type, content index and payload order")
    check(result["text"], text, "final or partial text in message order")
    check([json.loads(sig) if sig is not None else None for sig in result["signatures"]], sig, "text item IDs and phases")
    check(result["tools"], [EXPECTED_TOOL] if action == "interleaved-tool" else [], "tool identity and arguments")
    check(result["responseId"], response_id, "response owner ID")
    check(result["stop"], stop, "terminal reason")
    reported_usage = USAGE if stop not in ("error", "aborted") else [0, 0, 0, 0 if side == "pi" else None]
    check(result["usage"], reported_usage, "usage")
    if stop == "aborted":
        check("abort" in result["error"].lower() if side == "pi" else result["error"] == "cancelled", True,
              "cancellation failure channel")
    elif stop == "error":
        check(expected_error(name, side) in (result["error"] or ""), True, "failure classification")
    else:
        check(result["error"], None, "success with no error")

    released = row["released"]
    held_action = "hold-upgrade" if step.get("upgrade") == "hold" else (
        "interleaved-hold" if action == "interleaved-hold" else None)
    check(released and (released["step"], released["action"], released["early"]),
          (key, held_action, True) if held_action else None, "physical release before reopen or teardown")
    if held_action and released:
        check(0 < released["ms"] < 1_500, True, "bounded physical release")
        if name == "connect-deadline":
            check(released["ms"] >= step["connect_ms"] - 20, True, "connect budget elapsed before release")


def compare(capture, cases, sides):
    issues = []
    metrics = {side: Counter() for side in sides}
    assert set(capture) == set(cases), "scenario inventory"
    for name, steps in cases.items():
        interleaved_turns = {step["step"] for step in steps if any(
            action.startswith("interleaved") and action != "interleaved-hold" for action in step.get("ws", []))}
        assert set(capture[name]) == set(sides), (name, "runtime inventory")
        for side in sides:
            data = capture[name][side]
            count = metrics[side]
            key = "scenario"

            def check(actual, expected, label):
                count["assertions"] += 1
                if actual != expected:
                    issues.append({"case": name, "side": side, "step": key, "check": label,
                                   "expected": expected, "actual": actual})

            count["scenarios"] += 1
            check(list(data["calls"]), [step["step"] for step in steps], "call inventory and order")
            check(data["allSocketsReleased"], True, "accepted sockets closed before peer teardown")
            check(data["cleanupRequests"], [], "global cleanup is local")
            accepted = []
            held = []
            for step in steps:
                key = step["step"]
                row = data["calls"][key]
                check_call(check, name, step, row, side, interleaved_turns)
                if not step.get("op"):
                    count["calls"] += 1
                    count["events"] += len(row["result"]["events"])
                    count["rawFrames"] += len(row["result"]["rawFrames"])
                for request in row["requests"]:
                    count[request["kind"]] += 1
                    if request["kind"] == "upgrade" and request["status"] == 101:
                        accepted.append(request["connection"])
                if row["released"]:
                    held.append(row["released"])
                    count["released"] += 1
            key = "scenario"
            check(sorted(close["connection"] for close in data["closes"]), sorted(accepted), "exactly one Close per accepted socket")
            check(data["held"], held, "held releases were observed before each next call")
    return issues, metrics


def negative_controls(capture, cases):
    def check_mutation(name, step, label, mutate):
        changed = copy.deepcopy(capture[name])
        mutate(changed["rust"]["calls"][step])
        issues, _ = compare({name: changed}, {name: cases[name]}, ("pi", "rust"))
        assert any(row["case"] == name and row["side"] == "rust" and row["check"] == label for row in issues), label

    controls = [
        ("upgrade-headers", "warm", "resolved Bearer", lambda x: x["requests"][0]["headers"].pop("authorization")),
        ("account-isolation", "other", "resolved account ID",
         lambda x: x["requests"][0]["headers"].update({"chatgpt-account-id": "acct-1"})),
        ("upgrade-headers", "warm", "route order and statuses", lambda x: x["requests"].append(x["requests"][-1])),
        ("interleaved-fragments", "warm", "raw frame IDs, indexes, deltas and order",
         lambda x: x["result"]["rawFrames"][3].__setitem__(1, 1)),
        ("interleaved-fragments", "warm", "public event type, content index and payload order",
         lambda x: x["result"]["events"][4].__setitem__(1, 0)),
        ("interleaved-fragments", "delta", "actual WebSocket create body",
         lambda x: x["requests"][0]["body"].update(previous_response_id="wrong")),
        ("interleaved-tool", "full", "actual WebSocket create body",
         lambda x: x["requests"][0]["body"]["input"].reverse()),
        ("cancel-upgrade", "cancel", "physical release before reopen or teardown", lambda x: x.update(released=None)),
        ("cancel-interleaved", "cancel", "public event type, content index and payload order",
         lambda x: x["result"]["events"].append(event("done"))),
    ]
    for control in controls:
        check_mutation(*control)
    return len(controls)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--diagnostic", action="store_true", help="allow a subset or fewer rounds")
    args = parser.parse_args()
    report = json.loads((args.capture / "report.json").read_bytes())
    specs = json.loads((args.capture / "cases.json").read_bytes())
    current = ws_frames_fixture()
    assert report["suite"] == "ws-frames", "incorrect suite"
    assert all(current[name] == steps for name, steps in specs.items()), "fixture changed since capture"
    if not args.diagnostic:
        assert specs == current and len(report["rounds"]) >= 3, "full replay requires three complete rounds"
    sides = ("pi", "rust") if report["candidate"] else ("pi",)
    results = []
    counts = {side: Counter() for side in sides}
    for entry in report["rounds"]:
        path = args.capture / entry["trace"]
        assert file_hash(path) == entry["sha256"], "trace digest changed"
        data = json.loads(path.read_bytes())
        issues, metrics = compare(data, specs, sides)
        for side in sides:
            counts[side].update(metrics[side])
        controls = (negative_controls(data, specs) if not issues and not args.diagnostic and "rust" in sides else 0)
        results.append({**entry, "metrics": metrics, "failures": issues, "negativeControls": controls})
    failures = sum(len(row["failures"]) for row in results)
    receipt = {"status": "failed" if failures else "passed", "failures": failures, "metrics": counts,
               "negativeControls": sum(row["negativeControls"] for row in results), "rounds": results}
    write(args.output, receipt)
    print(json.dumps({key: value for key, value in receipt.items() if key != "rounds"}))
    return int(bool(failures))


if __name__ == "__main__":
    raise SystemExit(main())
