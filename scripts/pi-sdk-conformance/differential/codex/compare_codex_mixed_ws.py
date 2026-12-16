#!/usr/bin/env python3
"""Verify wire, arrival, decode, SDK and continuation order for mixed Codex messages."""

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
from codex.compare_codex_continuation import EXPECTED_TOOL, full_body
from codex.compare_codex_ws_frames import USAGE, assistant_items, check_headers, event, expected_text
from codex.replay_codex_continuation import mixed_ws_fixture
from sdk.replay_schema_corpus import write


BOM = b"\xef\xbb\xbf"
BROKEN_UTF8 = b"\xff\xe2\x82"
MALFORMED = {"mixed-bad-first", "mixed-bad-after", "mixed-burst-bad", "mixed-double-bom",
             "mixed-double-text-bom", "mixed-whitespace"}


def identity(kind, index=None, item=None, part=None, delta=None, response=None):
    return [f"response.{kind}", index, item, part, delta, response]


def wire_expectation(key, action):
    created = identity("created", response=f"resp_{key}")
    terminal = identity("completed", response=f"resp_{key}")
    item = f"msg_{key}"
    plain = [created, identity("output_item.added", 0, item), identity("content_part.added", 0, part=0),
             identity("output_text.delta", 0, part=0, delta=f"answer-{key}"),
             identity("output_item.done", 0, item), terminal]
    tool = [identity("output_item.added", 1, "fc_1"),
            identity("function_call_arguments.delta", 1, delta='{"path":"README.md"}'),
            identity("output_item.done", 1, "fc_1")]
    if action in {"mixed-ordered", "mixed-hold-fragment", "mixed-hold-text"}:
        a, b = f"{item}_0", f"{item}_1"
        prefix = [created, identity("output_item.added", 0, a), identity("content_part.added", 0, a, 0),
                  identity("output_text.delta", 0, a, 0, "A-1"), identity("output_item.added", 1, b),
                  identity("content_part.added", 1, b, 0), identity("output_text.delta", 1, b, 0, "B-1")]
        tail = [identity("output_text.delta", 0, a, 0, "A-2🙂"), identity("content_part.added", 1, b, 1),
                identity("refusal.delta", 1, b, 1, "(refusal)"), identity("output_text.delta", 1, b, 0, "B-2")]
        tool = [[kind, 2, *rest] for kind, _, *rest in tool]
        if action == "mixed-hold-fragment":
            return "2 1 2 1 2 1 2 b9", prefix
        if action == "mixed-hold-text":
            return "2 1 2 1 2 1 2 1 2 1 2", prefix + tail
        return ("2 1 2 t90 2 1 2 1 2 b90 2 1 2 1 2 1 2",
                prefix + tool[:2] + tail + [identity("output_item.done", 1, b), tool[2],
                                            identity("output_item.done", 0, a), terminal])
    return {
        "complete": ("111111", plain),
        "mixed-bom": ("2 11111", plain),
        "mixed-text-bom": ("1 11111", plain),
        "mixed-empty": ("12211 11111", [["empty", ""], ["empty", ""], ["empty", BOM.hex()],
                                         ["empty", BOM.hex()]] + plain),
        "mixed-replacement": ("1 1 1 222", plain[:3] + [identity("output_text.delta", 0, part=0, delta="a��b")]
                              + plain[4:]),
        "mixed-burst-deltas": ("1 1 1 212", plain[:3] + [identity("output_text.delta", 0, part=0, delta=text)
                                                       for text in ("first-", "second")] + [terminal]),
        "mixed-burst-tool": ("1 1 1 1 1 2221", plain[:-1] + tool + [terminal]),
        "mixed-burst-tool-end": ("1 1 1 1 1 1 1 21", plain[:-1] + tool + [terminal]),
        "mixed-burst-terminal": ("1 1 1 1 21", plain[:4] + [terminal,
                                                           identity("output_text.delta", 0, part=0, delta=" late")]),
        "mixed-bad-first": ("2", [["invalid", "{"]]),
        "mixed-bad-after": ("1 1 1 1 2", plain[:4] + [["invalid", "{"]]),
        "mixed-burst-bad": ("1 1 1 211", plain[:3] + [["invalid", "{"], plain[3], terminal]),
        "mixed-double-bom": ("2", [["invalid", "\ufeff"]]),
        "mixed-double-text-bom": ("1", [["invalid", "\ufeff"]]),
        "mixed-whitespace": ("2", [["invalid", " \t\n"]]),
    }[action]


def inspect_wire(packets):
    layout, arrivals, records, pings, boms = [], [], [], [], []
    fragmented, split_codepoint, replacement_count = None, 0, 0
    for packet in packets:
        group = ""
        bytes_ = base64.b64decode(packet, validate=True)
        assert bytes_, "missing raw packet bytes"
        while bytes_:
            first, second = bytes_[:2]
            fin, opcode = bool(first & 128), first & 15
            assert not (first & 0x70 or second & 0x80), "no negotiated extensions or server masking"
            width = {126: 2, 127: 8}.get(second, 0)
            size = int.from_bytes(bytes_[2:2 + width]) if width else second
            assert len(bytes_) >= 2 + width + size, "complete frame bytes in the peer write"
            payload, bytes_ = bytes_[2 + width:2 + width + size], bytes_[2 + width + size:]
            group += str(opcode) if fin else {1: "t", 2: "b"}[opcode]
            if opcode == 9:
                assert fin and size <= 125
                pings.append(payload.decode("ascii"))
                continue
            if not fin:
                assert fragmented is None and opcode in (1, 2)
                fragmented = (opcode, payload)
                split_codepoint += int(payload.endswith(b"\xf0\x9f"))
                continue
            if opcode == 0:
                assert fragmented is not None
                opcode, prefix = fragmented
                payload = prefix + payload
                fragmented = None
            else:
                assert fragmented is None and opcode in (1, 2)
            replacement_count += int(BROKEN_UTF8 in payload)
            without_bom = payload.removeprefix(BOM)
            if without_bom != payload:
                boms.append([opcode, 2 if without_bom.startswith(BOM) else 1])
            arrivals.append(["text", len(without_bom)] if opcode == 1 else ["blob", len(payload)])
            text = without_bom.decode("utf-8", "strict" if opcode == 1 else "replace")
            if text == "":
                records.append(["empty", payload.hex()])
                continue
            try:
                obj = json.loads(text)
            except json.JSONDecodeError:
                records.append(["invalid", "\ufeff" if text.startswith("\ufeff") else text])
                continue
            records.append([obj["type"], obj.get("output_index"), obj.get("item_id", obj.get("item", {}).get("id")),
                            obj.get("content_index"), obj.get("delta"), obj.get("response", {}).get("id")])
        layout.append(group)
    return " ".join(layout), records, arrivals, pings, boms, split_codepoint, replacement_count, fragmented is not None


def decoded_records(action, wire, side):
    if side == "pi":
        if action == "mixed-burst-deltas":
            return wire[:3] + [wire[4], wire[3], wire[5]]
        if action in {"mixed-burst-tool", "mixed-burst-tool-end"}:
            return wire[:5 if action == "mixed-burst-tool" else 7] + wire[-1:]
        if action == "mixed-burst-terminal":
            return wire[:4] + [wire[5], wire[4]]
        if action == "mixed-burst-bad":
            return wire[:3] + wire[4:]
    if action == "mixed-burst-terminal":
        return wire[:-1]
    if action == "mixed-burst-bad":
        return wire[:3]
    return [row for row in wire if row[0].startswith("response.")]


def public_result(key, action, side):
    events, texts, signatures, stop, _ = expected_text(key, "complete", side)
    tools = []
    tool_name = "toolcall" if side == "pi" else "tool_call"
    tool_stop = "toolUse" if side == "pi" else "tool_use"
    has_usage = True
    if action == "mixed-ordered":
        events, texts, signatures, stop, _ = expected_text(key, "interleaved-tool", side)
        tools = [EXPECTED_TOOL]
    elif action.startswith("mixed-hold-"):
        events, texts, signatures, stop, _ = expected_text(key, "interleaved-hold", side)
        if action == "mixed-hold-fragment":
            events, texts = events[:5] + [event("error")], ["A-1", "B-1"]
        has_usage = False
    elif action in {"mixed-burst-tool", "mixed-burst-tool-end"}:
        if side == "rust" or action == "mixed-burst-tool-end":
            events = events[:-1] + [event(f"{tool_name}_start", 1),
                                    event(f"{tool_name}_delta", 1, '{"path":"README.md"}')]
            tools = [EXPECTED_TOOL]
            if side == "rust":
                events += [event(f"{tool_name}_end", 1), event("done")]
                stop = tool_stop
            else:
                events += [event("error")]
                stop = "error"
    elif action in {"mixed-burst-terminal", "mixed-burst-deltas"}:
        if action == "mixed-burst-terminal":
            deltas = [f"answer-{key}"] + ([" late"] if side == "pi" else [])
        else:
            deltas = ["second", "first-"] if side == "pi" else ["first-", "second"]
        texts, signatures = ["".join(deltas)], [None]
        events = events[:2] + [event("text_delta", 0, delta) for delta in deltas]
        if side == "rust":
            events.append(event("text_end", 0, texts[0]))
        events.append(event("done"))
    elif action == "mixed-replacement":
        texts = ["a��b"]
        events[2:4] = [event(name, 0, texts[0]) for name in ("text_delta", "text_end")]
    elif action in MALFORMED:
        if action == "mixed-burst-bad" and side == "pi":
            events, signatures = events[:3] + [event("done")], [None]
        else:
            prefix = 3 if action == "mixed-bad-after" else 2 if action == "mixed-burst-bad" else 0
            events = events[:prefix] + [event("error")]
            texts = texts if prefix == 3 else [""] if prefix == 2 else []
            signatures, stop, has_usage = [None] * len(texts), "error", False
    blocks = [["text", text, signature] for text, signature in zip(texts, signatures, strict=True)]
    for tool in tools:
        index = 1 if action.startswith("mixed-burst-tool") else 2
        blocks.insert(index, ["toolCall", tool["id"], tool["name"], tool["args"]])
    return (events, blocks, stop, f"resp_{key}" if events[0][0] == "start" else None,
            USAGE if has_usage else [0, 0, 0, 0 if side == "pi" else None])


def expected_payload(name, step, side):
    filtered = {**step, "history": [item for item in step["history"] if item not in (
        {"assistant": "bad"}, {"assistant": "cancel"})]}
    body = full_body(filtered, f"{name}-target")
    output = []
    for item in body["input"]:
        if item.get("id") == "msg_warm" and name != "burst-tool-before-terminal":
            output.extend(assistant_items("warm"))
            continue
        output.append(item)
        if item.get("id") == "msg_warm" and side == "rust":
            output.extend([
                {"type": "function_call", "name": "read", "id": "fc_1", "call_id": "call_1",
                 "status": "completed", "arguments": '{"path":"README.md"}'},
                {"type": "function_call_output", "call_id": "call_1", "output": (
                    "[tool_error] Result unavailable: no result was recorded for tool call 'call_1|fc_1' ('read'); "
                    "this request did not execute the tool and its execution effect is unknown.")},
            ])
    return {**body, "input": output}


def check_call(check, name, step, row, side, totals):
    key, action = step["step"], step["ws"][0]
    result = row["result"]
    requests = row["requests"]
    new = key not in {"cancel", "delta", "full", "again"}
    conn = 2 if key in {"reopen", "again"} else 1
    check([req["kind"] for req in requests], (["upgrade"] if new else []) + ["create"],
          "upgrade, reuse and no fallback or retry")
    for req in requests:
        check([req["step"], req.get("connection")], [key, conn], "request owner and connection")
        if req["kind"] == "upgrade":
            check(req["status"], 101, "upgrade status")
            check_headers(check, req, step, f"{name}-target", side, name)
    body = expected_payload(name, step, side)
    check(result["payloads"], [body], "full payload callback and ordered history")
    if key in {"cancel", "delta", "again"}:
        count = 1 if key == "again" or (name == "burst-tool-before-terminal" and side == "pi") else 2
        body = {**body, "input": body["input"][-count:],
                "previous_response_id": "resp_reopen" if key == "again" else "resp_warm"}
    create = requests[-1] if requests and requests[-1]["kind"] == "create" else {}
    check(create.get("body"), {"type": "response.create", **body}, "actual create body and continuation")
    check(create.get("clientOpcode"), 1, "client sends a text request")
    check(create.get("action"), action, "peer program")
    layout, records = wire_expectation(key, action)
    try:
        actual, decoded_wire, arrivals, pings, boms, splits, replacements, unfinished = inspect_wire(create.get("wire", []))
    except (AssertionError, ValueError, KeyError, TypeError):
        actual, decoded_wire, arrivals, pings, boms, splits, replacements, unfinished = (None,) * 8
    check(actual, layout, "actual frame opcodes, FIN and write grouping")
    check(decoded_wire, records, "wire message content, IDs, indexes and order")
    expected_pings = {"mixed-ordered": ["split-text", "split-binary"],
                      "mixed-hold-fragment": ["cancel-fragment"]}.get(action, [])
    check(pings, expected_pings, "Ping positions on the wire")
    check(create.get("pongs"), expected_pings, "peer receives the expected Pong")
    expected_boms = {"mixed-bom": [[2, 1]], "mixed-text-bom": [[1, 1]], "mixed-empty": [[2, 1], [1, 1]],
                     "mixed-double-bom": [[2, 2]], "mixed-double-text-bom": [[1, 2]]}
    check(boms, expected_boms.get(action, []), "actual BOM bytes and opcode")
    check(splits, int(action in {"mixed-ordered", "mixed-hold-fragment"}), "binary split inside UTF-8 scalar")
    check(replacements, 2 if action == "mixed-replacement" else 0, "replacement originates in binary bytes")
    check(unfinished, action == "mixed-hold-fragment", "unfinished frame during cancellation")
    if side == "pi":
        check(row["arrivals"], arrivals, "native text and Blob arrivals before SDK decode")
    raw = decoded_records(action, records, side)
    check(result["rawFrames"], raw, "SDK decoded event order and owner")
    events, blocks, stop, response_id, usage = public_result(key, action, side)
    check(result["events"], events, "public events, indexes and terminal order")
    check([[kind, text, json.loads(sig) if sig else None] if kind == "text" else [kind, text, sig, *rest]
           for kind, text, sig, *rest in result["content"]], blocks, "interleaved result and history item ownership")
    check(result["stop"], stop, "stop reason")
    check(result["responseId"], response_id, "response owner")
    check(result["usage"], usage, "final or missing usage")
    order = result["order"]
    check([x for x in order if x.startswith("raw:")], [f"raw:{item[0]}" for item in raw], "raw callback sequence")
    check([x for x in order if x.startswith("event:")], [f"event:{item[0]}" for item in events], "public callback sequence")
    check([x for x in order if not x.startswith(("event:", "raw:"))],
          ["payload", "cancel:text"] if step.get("cancel") == "text" else ["payload"], "other callback sequence")
    check(order[:1], ["payload"], "payload before frame delivery")
    check(order[-1:], [f"event:{events[-1][0]}"], "terminal after delivery")
    if raw and events[0][0] == "start":
        check(0 <= order.index(f"raw:{raw[0][0]}") < order.index("event:start")
              if "event:start" in order and f"raw:{raw[0][0]}" in order else False,
              True, "first raw event precedes public start")
    for raw_types, public_type in (({"output_text.delta", "refusal.delta"}, "text_delta"),
                                   ({"function_call_arguments.delta"}, "toolcall_delta" if side == "pi" else "tool_call_delta")):
        source = [index for index, mark in enumerate(order) if mark.removeprefix("raw:response.") in raw_types]
        delivered = [index for index, mark in enumerate(order) if mark == f"event:{public_type}"]
        check(len(source) == len(delivered) and all(a < b for a, b in zip(source, delivered)), True,
              f"each {public_type} follows its decoded delta")
    if step.get("cancel") == "text":
        check(order[-3:], ["event:text_delta", "cancel:text", "event:error"], "cancel after public binary delta")
    error = result["error"] or ""
    if stop == "error":
        expected = ("unfinished tool call" if action == "mixed-burst-tool-end" else "Invalid Codex WebSocket JSON")
        check((expected if side == "pi" else "malformed streaming data") in error, True, "failure classification")
    elif stop == "aborted":
        check("abort" in error if side == "pi" else error == "cancelled", True, "cancellation failure channel")
    else:
        check(result["error"], None, "success without a failure")
    released = row["released"]
    check((released["step"], released["action"], released["early"]) if released else None,
          (key, action, True) if stop == "aborted" else None, "peer confirms release before reopening")
    if stop == "aborted":
        check(bool(released and 0 < released["ms"] < 1_500), True, "bounded physical release")
    totals.update(calls=1, upgrades=int(new), creates=1, continuations=int("previous_response_id" in body),
                  wire_messages=len(decoded_wire or []), wire_frames=sum(map(len, (actual or "").split())),
                  decoded=len(result["rawFrames"]), public=len(result["events"]),
                  errors=int(result["stop"] == "error"), aborted=int(result["stop"] == "aborted"))


def compare(trace, cases, sides):
    issues = []
    metrics = {side: Counter() for side in sides}
    assert set(trace) == set(cases), "scenario inventory"
    for name, steps in cases.items():
        assert set(trace[name]) == set(sides), "runtime inventory"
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
            check(list(run["calls"]), [step["step"] for step in steps], "ordered calls")
            for step in steps:
                key = step["step"]
                check_call(check, name, step, run["calls"][key], side, totals)
                if len(sides) == 2 and side == "rust":
                    def wire(runtime):
                        return [req["wire"] for req in trace[name][runtime]["calls"][key]["requests"] if "wire" in req]
                    check(wire("rust"), wire("pi"), "both peers write the same bytes")
            key = "scenario"
            check(run["allSocketsReleased"], True, "all connections released before teardown")
            check(run["cleanupRequests"], [], "global cleanup is local")
            first_code = 1006 if side == "rust" and steps[0]["ws"][0] in MALFORMED else 1000
            closes = [(1, first_code)] + ([(2, 1000)] if any(item["step"] == "reopen" for item in steps) else [])
            check([(row["connection"], row["code"]) for row in run["closes"]], closes, "physical socket retirements")
            if name.startswith("cancel-"):
                check(run["closes"][0]["step"] if run["closes"] else None, "cancel", "retired during cancellation")
    return issues, metrics


def negative_controls(trace, cases):
    controls = [
        ("ordered-mixed-continuation", "warm", "rust", "actual frame opcodes, FIN and write grouping",
         lambda row: row["requests"][-1]["wire"].reverse()),
        ("ordered-mixed-continuation", "warm", "rust", "peer receives the expected Pong",
         lambda row: row["requests"][-1]["pongs"].pop()),
        ("ordered-mixed-continuation", "warm", "rust", "interleaved result and history item ownership",
         lambda row: row["result"]["content"].reverse()),
        ("ordered-mixed-continuation", "delta", "rust", "actual create body and continuation",
         lambda row: row["requests"][-1]["body"].pop("previous_response_id")),
        ("ordered-mixed-continuation", "full", "rust", "actual create body and continuation",
         lambda row: row["requests"][-1]["body"]["input"].reverse()),
        ("burst-deltas", "apply", "pi", "native text and Blob arrivals before SDK decode",
         lambda row: row["arrivals"].pop(3)),
        ("burst-deltas", "apply", "pi", "SDK decoded event order and owner",
         lambda row: row["result"]["rawFrames"].reverse()),
        ("bad-binary-before-text-terminal", "bad", "rust", "public events, indexes and terminal order",
         lambda row: row["result"]["events"].append(event("done"))),
        ("cancel-fragment", "cancel", "rust", "peer confirms release before reopening",
         lambda row: row.update(released=None)),
    ]
    for name, step, side, label, mutate in controls:
        changed = copy.deepcopy(trace[name][side])
        mutate(changed["calls"][step])
        issues, _ = compare({name: {side: changed}}, {name: cases[name]}, (side,))
        assert any(row["step"] == step and row["check"] == label for row in issues), label
    return len(controls)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--diagnostic", action="store_true", help="allow a subset or fewer rounds")
    args = parser.parse_args()
    report = json.loads((args.capture / "report.json").read_bytes())
    cases = json.loads((args.capture / "cases.json").read_bytes())
    assert report["suite"] == "mixed-ws", "incorrect suite"
    current = mixed_ws_fixture()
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
