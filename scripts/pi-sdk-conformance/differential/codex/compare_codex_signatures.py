#!/usr/bin/env python3
"""Check the published SDK and Rust release histories at the Codex loopback peer."""

import argparse
import copy
import json
from collections import Counter
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash
from codex.compare_codex_ws_frames import USAGE, check_headers, event, expected_text
from codex.replay_codex_continuation import signatures_fixture
from codex.replay_codex_transport import body
from sdk.replay_schema_corpus import write


DELTAS = {
    ("legacy-equivalent-prefix", "next"): ("warm", 1),
    ("structured-equivalent-prefix", "next"): ("warm", 1),
    ("empty-id-at-index-zero", "next"): ("warm", 1),
    ("return-to-original-model", "next"): ("return", 1),
    ("protocol-detour", "return"): ("warm", 3),
    ("uncached-detour", "next"): ("warm", 3),
    ("continuation-rejection", "next"): ("warm", 1),
    ("cancel-signed-history", "cancel"): ("warm", 1),
}

# Published-package values for the cases where the input and replay ID differ.
SAVED = {
    "structured 65 ASCII units": ("msg_ywyart11dvi9y", "commentary"),
    "legacy 65 UTF-16 units": ("msg_mqr7hkicc7n6", None),
    "structured commentary": ("msg_commentary", "commentary"),
    "structured final answer": ("msg_final", "final_answer"),
    "structured no phase": ("msg_no_phase", None),
    "structured unknown phase": ("msg_future_phase", None),
    "structured non-string phase": ("msg_numeric_phase", None),
    "structured empty ID": (None, "commentary"),
    "other API": (None, None),
    "no wire provenance": (None, None),
}


def target(step):
    if step.get("protocol") == "chat":
        return ["openai", "openai-completions", "gpt-4o"]
    return ["openai-codex", "openai-codex-responses", step.get("model", "gpt-5.4")]


def reply(step, action, side):
    key = step["step"]
    if action == "reject-signature":
        return [event("error")], [], [], "error", None
    events, text, signatures, stop, response = expected_text(
        key, "complete" if action == "reject-signature-after-text" else action, side)
    if action == "reject-signature-after-text":
        events[-1] = event("error")
        stop = "error"
    if action in {"complete", "reject-signature-after-text"}:
        if step.get("protocol") == "chat":
            signatures = [None]
        else:
            signatures[0]["id"] = step.get("text_id", f"msg_{key}")
            if step.get("text_phase", "final_answer") is None:
                del signatures[0]["phase"]
            elif "text_phase" in step:
                signatures[0]["phase"] = step["text_phase"]
    return events, text, signatures, stop, response


def history_items(name, step, turns):
    chat = step.get("protocol") == "chat"
    result = [{"role": "system" if chat else "developer", "content": "system prompt"}]
    message_index = 0
    for part in step["history"]:
        if isinstance(part, str):
            result.append({"role": "user", "content": part if chat else [{"type": "input_text", "text": part}]})
            message_index += 1
            continue
        if "saved" in part:
            blocks = [(block["text"], *SAVED.get(block["text"], (block["signature"], None)))
                      for block in part["saved"] if "text" in block]
        elif "assistant" in part:
            source, stop, text, signatures = turns[part["assistant"]]
            if stop != "stop":
                continue
            ids = [(sig["id"], sig.get("phase")) if sig else (None, None) for sig in signatures]
            if target(source) != target(step) or name == "removed-signature-forces-full":
                ids = [(None, None)] * len(text)
            elif name == "edited-phase-forces-full":
                ids = [("msg_warm_0", "final_answer"), ("msg_warm_1", None)]
            elif name == "edited-id-forces-full":
                ids = [("msg_edited", "final_answer")]
            blocks = [(text, identifier, phase) for text, (identifier, phase) in zip(text, ids, strict=True)]
        else:
            assert part == {"user": []}, part
            continue
        if not blocks:
            continue
        if chat:
            result.append({"role": "assistant", "content": "".join(text for text, _, _ in blocks)})
        else:
            for index, (text, identifier, phase) in enumerate(blocks):
                fallback = f"msg_pi_{message_index}" + (f"_{index}" if index else "")
                result.append({"type": "message", "role": "assistant", "status": "completed",
                               "id": identifier or fallback,
                               "content": [{"type": "output_text", "text": text, "annotations": []}],
                               **({"phase": phase} if phase else {})})
        message_index += 1
    return result


def payload(name, step, turns, side):
    history = history_items(name, step, turns)
    session = f"{name}-{step['session']}"
    if step.get("protocol") == "chat":
        return {"model": "gpt-4o", "messages": history, "stream": True, "stream_options": {"include_usage": True},
                "store": False, "max_completion_tokens": 4096, "temperature": 0.2,
                "tools": [{"type": "function", "function": {"name": "read", "description": "Read a file",
                                                           "parameters": {"type": "object"}}}],
                **({"prompt_cache_key": session} if side == "rust" else {})}
    return {**body(session, []), "model": target(step)[2], "input": history}


def route_plan(step, connection, upgrades):
    """Expected peer states, with a new numbered connection after release or retry."""
    if step["transport"] == "sse":
        rejected = bool(step.get("reject_id"))
        return [("post", None, 400 if rejected else 200,
                 "reject-signature" if rejected else step["sse"][0]["action"])], connection, upgrades
    requests = []
    for action in step["ws"]:
        if connection is None:
            upgrades += 1
            connection = upgrades
            requests.append(("upgrade", connection, 101, None))
        if step.get("reject_id"):
            action = "reject-signature-after-text" if step.get("reject_after_text") else "reject-signature"
        requests.append(("create", connection, None, action))
        if action in {"metadata-missing", "interleaved-hold"} or action.startswith("reject-signature"):
            connection = None
    return requests, connection, upgrades


def check_call(check, name, step, row, side, requests, full, totals):
    key = step["step"]
    outcome = row["result"]
    check([(r["kind"], r.get("connection"), r.get("status"), r.get("action")) for r in row["requests"]],
          requests, "wire order, connection, status and peer action")
    check(outcome["identity"], target(step), "public message provenance")
    check(outcome["payloads"], [full], "full payload callback including ordered history")
    delta = DELTAS.get((name, key))
    if (name, key, side) == ("default-transport", "next", "rust"):
        delta = ("warm", 1)
    frames = []
    for request in row["requests"]:
        kind = request["kind"]
        totals[kind] += 1
        if kind != "create":
            if step.get("protocol") == "chat":
                check((request["method"], request["path"], request["headers"].get("authorization")),
                      ("POST", "/v1/chat/completions", "Bearer fixture-chat"), "Chat route and bearer")
            else:
                check_headers(check, request, step, f"{name}-{step['session']}", side, name)
        if kind == "upgrade":
            continue
        if kind == "create":
            expected = {"type": "response.create", **full}
            if delta:
                previous, length = delta
                expected = {**expected, "previous_response_id": f"resp_{previous}", "input": full["input"][-length:]}
            check(request["body"], expected, "actual WebSocket body and continuation")
            totals["delta" if request["body"].get("previous_response_id") else "fullWs"] += 1
            delta = None
        else:
            check(request["body"], full, "actual HTTP body and history")
        frames.extend(request.get("sent", []))
    check(outcome["rawFrames"], frames, "raw callback frame order and identity")
    events, text, signatures, stop, response_id = reply(step, requests[-1][-1], side)
    check(outcome["events"], events, "public event sequence")
    check(outcome["text"], text, "terminal or partial message text order")
    check([json.loads(sig) if sig is not None else None for sig in outcome["signatures"]],
          signatures, "stored signature ID and phase")
    check(outcome["stop"], stop, "terminal reason")
    check(outcome["responseId"], response_id, "response ID")
    check(outcome["tools"], [], "no unexpected tool calls")
    check(outcome["usage"], USAGE if stop == "stop" else [0, 0, 0, 0 if side == "pi" else None], "usage")
    order = outcome["order"]
    callbacks = ["payload"] + [f"response:{status}" for kind, _, status, _ in requests if kind == "post"]
    if stop == "aborted":
        callbacks.append("cancel:text")
    check([mark for mark in order if not mark.startswith(("event:", "raw:"))], callbacks, "callback order")
    check([mark for mark in order if mark.startswith("event:")],
          [f"event:{kind}" for kind, _, _ in events], "event markers through terminal")
    check(order[0], "payload", "payload precedes transport")
    check(order[-1], f"event:{events[-1][0]}", "terminal is last")
    if callbacks[1:2] and callbacks[1].startswith("response:"):
        check(order.index(callbacks[1]) if callbacks[1] in order else -1, 1, "HTTP status before streaming callbacks")
    if stop == "aborted":
        check(order[-3:], ["event:text_delta", "cancel:text", "event:error"], "cancel after the selected delta")
        released = row["released"] or {}
        check((released.get("step"), released.get("action"), released.get("early")),
              (key, "interleaved-hold", True), "physical release before reopen")
        check(0 < released.get("ms", 0) < 1500, True, "bounded peer release")
    else:
        check(row["released"], None, "no held socket")
    if stop == "error":
        marker = ("fixture rejected historical text item ID" if side == "pi" else
                  "400" if step["transport"] == "sse" else "openai responses stream error")
        check(marker in (outcome["error"] or ""), True, "error identity without retries")
        if step["transport"] != "sse":
            check("raw:error" in order and order.index("raw:error") < len(order) - 1, True,
                  "wire rejection precedes terminal")
    elif stop == "stop":
        check(outcome["error"], None, "success without error")
    totals.update(calls=1, events=len(outcome["events"]), rawFrames=len(outcome["rawFrames"]),
                  errors=int(outcome["stop"] == "error"), aborted=int(outcome["stop"] == "aborted"))
    return step, stop, text, signatures


def compare(trace, cases, sides):
    issues = []
    metrics = {side: Counter() for side in sides}
    assert set(trace) == set(cases), "scenario inventory"
    for name, steps in cases.items():
        assert set(trace[name]) == set(sides), (name, "runtime inventory")
        for side in sides:
            run = trace[name][side]
            totals = metrics[side]
            key = "scenario"

            def check(actual, expected, label):
                totals["assertions"] += 1
                if actual != expected:
                    issues.append({"case": name, "step": key, "side": side, "check": label,
                                   "expected": expected, "actual": actual})

            totals["scenarios"] += 1
            check(list(run["calls"]), [step["step"] for step in steps], "call inventory and order")
            turns = {}
            connection, upgrades = None, 0
            for step in steps:
                key = step["step"]
                row = run["calls"][key]
                if step.get("op") == "cleanup":
                    check(row["requests"], [], "targeted cleanup is local")
                    connection = None
                    continue
                expected, connection, upgrades = route_plan(step, connection, upgrades)
                turns[key] = check_call(check, name, step, row, side, expected, payload(name, step, turns, side), totals)
            key = "scenario"
            check(run["allSocketsReleased"], True, "all sockets settled before teardown")
            check(run["cleanupRequests"], [], "global cleanup is local")
            check(sorted((close["connection"], close["code"]) for close in run["closes"]),
                  [(i, 1000) for i in range(1, upgrades + 1)], "one normal Close per accepted connection")
    return issues, metrics


def negative_controls(trace, cases):
    controls = [
        ("persisted-formats", "apply-ws", "full payload callback including ordered history",
         lambda call: call["result"]["payloads"][0]["input"][5].pop("phase")),
        ("legacy-literals", "apply", "actual WebSocket body and continuation",
         lambda call: call["requests"][-1]["body"]["input"][2].update(id="msg_future")),
        ("structured-equivalent-prefix", "next", "actual WebSocket body and continuation",
         lambda call: call["requests"][-1]["body"].pop("previous_response_id")),
        ("edited-phase-forces-full", "next", "actual WebSocket body and continuation",
         lambda call: call["requests"][-1]["body"]["input"].reverse()),
        ("empty-id-rebased", "warm", "stored signature ID and phase",
         lambda call: call["result"]["signatures"].__setitem__(0, None)),
        ("protocol-detour", "chat", "actual HTTP body and history",
         lambda call: call["requests"][0]["body"]["messages"][2].update(phase="commentary")),
        ("rejected-id-after-text", "rejected", "public event sequence",
         lambda call: call["result"]["events"].append(event("done"))),
        ("continuation-rejection", "next", "wire order, connection, status and peer action",
         lambda call: call["requests"].pop(1)),
        ("cancel-signed-history", "cancel", "physical release before reopen",
         lambda call: call.update(released=None)),
    ]
    for name, key, expected, mutate in controls:
        changed = copy.deepcopy(trace[name]["rust"])
        mutate(changed["calls"][key])
        issues, _ = compare({name: {"rust": changed}}, {name: cases[name]}, ("rust",))
        assert any(error["step"] == key and error["check"] == expected for error in issues), expected
    return len(controls)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--diagnostic", action="store_true", help="allow a subset or fewer rounds")
    args = parser.parse_args()
    report = json.loads((args.capture / "report.json").read_bytes())
    cases = json.loads((args.capture / "cases.json").read_bytes())
    assert report["suite"] == "signatures", "incorrect suite"
    current = signatures_fixture()
    assert all(current[name] == steps for name, steps in cases.items()), "fixture changed since capture"
    if not args.diagnostic:
        assert cases == current and len(report["rounds"]) >= 3, "formal replay requires three full rounds"
    sides = ("pi", "rust") if report["candidate"] else ("pi",)
    counts = {side: Counter() for side in sides}
    results = []
    for entry in report["rounds"]:
        path = args.capture / entry["trace"]
        assert file_hash(path) == entry["sha256"], "trace digest changed"
        trace = json.loads(path.read_bytes())
        issues, totals = compare(trace, cases, sides)
        for side in sides:
            counts[side].update(totals[side])
        controls = negative_controls(trace, cases) if not issues and not args.diagnostic and "rust" in sides else 0
        results.append({**entry, "metrics": totals, "failures": issues, "negativeControls": controls})
    failures = sum(len(row["failures"]) for row in results)
    receipt = {"status": "failed" if failures else "passed", "failures": failures, "metrics": counts,
               "negativeControls": sum(row["negativeControls"] for row in results), "rounds": results}
    write(args.output, receipt)
    print(json.dumps({key: value for key, value in receipt.items() if key != "rounds"}))
    return int(bool(failures))


if __name__ == "__main__":
    raise SystemExit(main())
