"""Check paired Agent tool traces and the exact tool-related request fields."""

from __future__ import annotations

from collections import Counter
from copy import deepcopy
import json
import re
from sdk.replay_schema_corpus import equal_json


def snake(name):
    return re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower().replace("toolcall", "tool_call")


def event_key(event):
    name = snake(event["type"])
    if name.startswith("message_"):
        name += ":" + snake(event["message"]["role"])
    if name.startswith("message_update"):
        name += ":" + snake((event.get("assistant_event") or event["assistantMessageEvent"])["type"])
    return name


def entries(body, family):
    """Select the full declaration envelopes rather than just their names."""
    if family == "bedrock":
        return body.get("toolConfig")
    if family == "google":
        return [body.get("tools"), body.get("toolConfig")]
    if family == "pi":
        return [m["toolsAdded"] for m in body["context"]["messages"] if "toolsAdded" in m]
    return body.get("tools")


def blocks(body, family):
    """Yield call and result blocks in the order seen by the peer."""
    if family == "responses":
        return body["input"]
    if family == "google":
        return [part for m in body["contents"] for part in m["parts"]]
    messages = body["context"]["messages"] if family == "pi" else body["messages"]
    if family == "chat":
        return [part for msg in messages for part in msg.get("tool_calls", [msg])]
    return [part for msg in messages for part in (
        [msg] if family == "pi" and msg["role"] == "toolResult"
        else msg.get("content", []) if isinstance(msg.get("content"), list) else []
    )]


def call_and_result(body, family):
    calls, results = [], []
    for index, value in enumerate(blocks(body, family)):
        kind = value.get("type")
        role = value.get("role")
        if kind in {"function", "function_call", "tool_use", "toolCall"} or any(
            name in value for name in ("functionCall", "toolUse")
        ):
            data = value.get("function", value.get("functionCall", value.get("toolUse", value)))
            args = data.get("arguments", data.get("args", data.get("input")))
            call_id = data.get("call_id", data.get("toolUseId", data.get("id", value.get("id"))))
            calls.append((index, call_id, data["name"], json.loads(args) if isinstance(args, str) else args))
        if kind in {"function_call_output", "tool_result"} or role in {"tool", "toolResult"} or any(
            name in value for name in ("functionResponse", "toolResult")
        ):
            data = value.get("functionResponse", value.get("toolResult", value))
            call_id = next((data[k] for k in ("call_id", "tool_use_id", "tool_call_id", "toolCallId", "toolUseId", "id") if k in data), None)
            output = data.get("response", data.get("output", data.get("content")))
            error = data.get("is_error", data.get("isError", data.get("status") == "error"))
            if family == "google":
                error = "error" in output
                output = output["error" if error else "output"]
            results.append((index, call_id, error, output))
    return calls, results


def visible_text(output):
    if isinstance(output, str):
        return output
    return "\n".join(part["text"] for part in output if part.get("type", "text") in {"text", "input_text"})


def first_tool(body, route):
    family = route["family"]
    if family == "bedrock":
        tool = body["toolConfig"]["tools"][0]["toolSpec"]
        return tool["inputSchema"]["json"], tool.get("strict")
    if family == "google":
        tool = body["tools"][0]["functionDeclarations"][0]
        mode = body.get("toolConfig", {}).get("functionCallingConfig", {}).get("mode")
        return tool["parametersJsonSchema"], mode == "VALIDATED"
    if family == "pi":
        return entries(body, family)[0][0]["parameters"], None
    tool = body["tools"][0]
    if family == "anthropic":
        return tool["input_schema"], tool.get("strict")
    if family == "chat":
        function = tool["function"]
        return function["parameters"], function.get("strict", tool.get("strict"))
    return tool["parameters"], tool.get("strict")


def strict_schema(definition):
    """Oracle for the fixture's shallow object root and its optional fields."""
    schema = deepcopy(definition["input_schema"])
    required = set(schema.get("required", []))
    ordered = sorted(schema.get("properties", {}), key=lambda key:
                     (0, int(key)) if key.isascii() and key.isdecimal() else (1, 0))
    for key in ordered:
        if key not in required:
            schema["properties"][key] = {"anyOf": [schema["properties"][key], {"type": "null"}]}
    schema["required"] = ordered
    schema["additionalProperties"] = False
    return schema


def compare(cases, rows):
    expected_ids = [case["id"] for case in cases]
    if [row["id"] for row in rows] != expected_ids or len(set(expected_ids)) != len(expected_ids):
        raise ValueError("scenario IDs, count, or order do not match the fixture")
    defects, evidence, retained = [], [], Counter()
    for case, row in zip(cases, rows):
        name = case["id"].split("/")[-1]
        route = case["route"]
        family = route["family"]
        pi, rust = row["pi"], row["rust"]
        category = case["expected"]

        def check(actual, expected, label):
            if type(actual) is not type(expected) or not equal_json(actual, expected):
                defects.append({"id": case["id"], "check": label, "expected": expected, "actual": actual})

        record = {"id": case["id"]}
        for side, lane in (("pi", pi), ("rust", rust)):
            wire, observed = lane["wire"], lane["observed"]
            calls = [entry for entry in observed["trace"] if entry[0] in {"authorize", "execute", "after"}]
            events = [event_key(entry[1]) for entry in observed["trace"] if entry[0] == "event"]
            count = {"text": 1, "provider-reject": 0, "remote-reject": 1}.get(category, 2)
            if name == "remote-prefer-fallback":
                count = 3
            if side == "rust" and category in {"duplicate", "registration-schema"}:
                count = 0
            check(len(wire), count, side + " model request count")
            check(len(lane["upgrades"]), count if route["auth"] == "codex" else 0, side + " upgrade count")
            check(bool(observed.get("registration_error")), category == "duplicate" and side == "rust",
                  side + " constructor rejection")
            check(bool(observed.get("failure")), category in {"provider-reject", "remote-reject"}
                  or (category == "registration-schema" and side == "rust"), side + " run outcome")
            phases = [entry[0] for entry in calls]
            executed = count > 1 and (
                category in {"execute", "duplicate"} or name == "legacy-recursive"
            )
            authorized = executed or category == "deny" or (category == "veto" and side == "pi")
            check(phases, ["authorize", "execute", "after"] if executed else ["authorize"] if authorized else [],
                  side + " authorization, execution, and after-hook order")
            if calls and authorized:
                check(calls[0][1], case["converted"], side + " exact authorized arguments")
                check(calls[0][2], "fixture-7" if side == "pi" and name == "reject-replacement" else "fixture-0",
                      side + " authorized registration")
            if executed and len(calls) >= 2:
                check(calls[1][2], case["converted"], side + " exact executed arguments")
                check(calls[1][3], "Rejected replacement A" if side == "pi" and name == "reject-replacement"
                      else "Fixture lookup", side + " executed definition")
                order = [event_key(entry[1]) if entry[0] == "event" else entry[0] for entry in observed["trace"]]
                names = ["tool_execution_start", "authorize", "execute", "tool_execution_update", "after",
                         "tool_execution_end", "message_start:tool_result", "message_end:tool_result"]
                check([phase for phase in order if phase in names], names, side + " progress, hooks, and completion")
                proposed = [entry[1]["args"] for entry in observed["trace"] if
                            entry[0] == "event" and snake(entry[1]["type"]) == "tool_execution_start"]
                progress = [entry[1]["args"] for entry in observed["trace"] if
                            entry[0] == "event" and snake(entry[1]["type"]) == "tool_execution_update"]
                check(progress, proposed, side + " progress retains the proposed arguments")
            if name == "reject-replacement" and side == "rust":
                check("duplicate tool registration" in (observed["rejected_replacement"] or ""), True,
                      side + " rejected replacement left the old authority installed")
            if case.get("direct"):
                check([snake(entry[1]["type"]) for entry in observed["trace"]],
                      ["start", "text_start", "text_delta", "text_end", "done"], side + " native stream")
            elif events:
                check((events[0], events[1], events[-2], events[-1]),
                      ("agent_start", "turn_start", "turn_end", "agent_end") if count or category == "provider-reject"
                      else ("agent_start", "turn_start", events[-2], "agent_end"), side + " Agent terminal events")
            for request in wire:
                peer = "websocket" if route.get("transport") == "websocket" else "http"
                path = route.get("rust_path", route["path"]) if side == "rust" else route["path"]
                check((request["kind"], request["method"], request["path"]),
                      (peer, "GET" if peer == "websocket" else "POST", path), side + " peer route")
                header = request["headers"]
                auth = route["auth"]
                if auth == "sigv4":
                    check(header.get("authorization", "").startswith("AWS4-HMAC-SHA256 Credential=Q05FIXTUREACCESS/"),
                          True, side + " loopback SigV4")
                elif auth in {"bearer", "codex"}:
                    check(header.get("authorization"), "Bearer " + route["key"], side + " synthetic bearer")
                else:
                    check(header.get(auth), route["key"], side + " synthetic API key")
            record[side] = {
                "requests": len(wire), "upgrades": len(lane["upgrades"]), "events": events,
                "authority": phases, "failed": bool(observed.get("failure") or observed.get("registration_error")),
            }

        evidence.append(record)
        if category in {"duplicate", "registration-schema"}:
            retained[category] += 1
            if category == "duplicate":
                check([request["body"]["tools"][0]["function"]["description"] for request in pi["wire"]],
                      ["Second fixture", "Fixture lookup"], "Pi constructor allows inconsistent duplicate projection")
                check("duplicate tool registration" in (rust["observed"]["registration_error"] or ""), True,
                      "Rust constructor rejects duplicate tool identity")
            continue
        if name == "reject-replacement":
            retained["atomic-registration"] += 1
            for side, lane, descriptions in (
                ("pi", pi, ["Rejected replacement A", "Rejected replacement B"]),
                ("rust", rust, ["Fixture lookup", "Fixture lookup"]),
            ):
                check([request["body"]["tools"][0]["function"]["description"] for request in lane["wire"]],
                      descriptions, side + " actual declarations after attempting to replace the registry")
        else:
            check(record["rust"]["events"], record["pi"]["events"], "paired public Agent event sequence")
            check([entries(w["body"], family) for w in rust["wire"]],
                  [entries(w["body"], family) for w in pi["wire"]], "every peer tool declaration envelope")
        if category == "veto":
            retained["raw-observation-veto"] += 1
        if category == "invalid":
            retained["argument-diagnostic-redaction"] += 1
        if "rust_path" in route:
            retained["openrouter-beta-query"] += 1
        if not pi["wire"] or case.get("direct"):
            if case.get("direct"):
                for side, lane in (("pi", pi), ("rust", rust)):
                    if lane["wire"]:
                        check(entries(lane["wire"][0]["body"], family), None, side + " disabled tool configuration")
            continue
        if name in {"strict-require", "strict-bare-enum", "strict-numeric-key-order",
                    "explicit-strict-enable", "prefixed-version", "remote-prefer-fallback"}:
            expected_schema = strict_schema(case["definition"])
            for side, lane in (("pi", pi), ("rust", rust)):
                if not lane["wire"]:
                    continue
                body = lane["wire"][0]["body"]
                schema, strict = first_tool(body, route)
                check(strict, True, side + " strict flag or function calling mode")
                check(schema, expected_schema, side + " strict Schema")
                if name == "remote-prefer-fallback" and len(lane["wire"]) == 3:
                    downgraded = lane["wire"][1]["body"]
                    check(entries(body, family), entries(lane["wire"][2]["body"], family),
                          side + " next turn with no session again offers the strict schema")
                    check(first_tool(downgraded, route),
                          (case["definition"]["input_schema"], None), side + " preferred retry disabled strict")
        if name in {"allow", "deny", "strict-bare-const-prefer", "outside-strict", "strict-relay", "root-combinators"} or name.startswith("existing-"):
            for side, lane in (("pi", pi), ("rust", rust)):
                if not lane["wire"]:
                    continue
                body = lane["wire"][0]["body"]
                schema, strict = first_tool(body, route)
                expected_schema = case["definition"]["input_schema"]
                if name == "root-combinators":
                    expected_schema = {key: value for key, value in expected_schema.items() if key != "allOf"}
                if family == "anthropic":
                    for key, default in (("properties", {}), ("required", [])):
                        if expected_schema.get(key) is None:
                            expected_schema = expected_schema | {key: default}
                if family == "google" and name == "strict-bare-const-prefer":
                    expected_schema = {"type": "object", "properties": {"note": {"enum": ["fixed"]}}}
                check(schema, expected_schema, side + " plain Schema")
                check(strict is True, False, side + " plain projection does not select strict")
        if name == "constants":
            expected = deepcopy(case["definition"]["input_schema"])
            properties = expected["properties"]
            properties["str"]["enum"] = [properties["str"].pop("const")]
            properties["num"]["enum"] = [properties["num"].pop("const")]
            for variant in properties["nested"]["items"]["anyOf"]:
                variant["enum"] = [variant.pop("const")]
            expected["$defs"]["sample"] = {"type": "integer", "enum": [3]}
            for side, lane in (("pi", pi), ("rust", rust)):
                if lane["wire"]:
                    check(first_tool(lane["wire"][0]["body"], route), (expected, False),
                          side + " Google Schema node constants and untouched literal values")
        if "args" not in case:
            continue
        for side, lane in (("pi", pi), ("rust", rust)):
            if len(lane["wire"]) < 2:
                continue
            calls, results = call_and_result(lane["wire"][-1]["body"], family)
            check((len(calls), len(results)), (1, 1), side + " one call and one result sent")
            if len(calls) != 1 or len(results) != 1:
                continue
            call_at, call_id, tool, args = calls[0]
            result_at, result_id, native_error, output = results[0]
            check(call_at < result_at, True, side + " provider sees the call before its result")
            check(tool, "lookup", side + " replayed tool name")
            check(call_id, result_id, side + " provider call/result ID")
            if family != "google" or route["model"].startswith("gemini-3"):
                check(result_id, "fixture01", side + " retained provider call ID")
            raw = case["args"]
            strips_strict_null = family in {"responses", "anthropic"} or route["api"] == "openai-completions"
            if side == "rust" and name == "strict-require" and strips_strict_null:
                raw = {key: value for key, value in raw.items() if key != "note"}
                retained["strict-optional-null-in-wire-history"] += 1
            check(args, raw, side + " replayed model arguments")
            tool_message = [m for m in lane["observed"]["history"] if m.get("role") in {"tool_result", "toolResult"}]
            check(len(tool_message), 1, side + " one committed tool result")
            if tool_message:
                history_error = tool_message[0].get("is_error", tool_message[0].get("isError"))
                expect_error = category in {"deny", "invalid", "veto"} or case["action"] == "error-result"
                check(history_error, expect_error, side + " committed error disposition")
                if family not in {"responses", "chat"}:
                    check(native_error, expect_error, side + " provider-native error disposition")
                text = visible_text(output)
                if expect_error and family in {"chat", "responses"}:
                    prefix = "[tool error] " if route["api"] == "mistral-conversations" else "[tool_error] "
                    if side == "rust" or route["api"] == "mistral-conversations":
                        check(text.startswith(prefix), True, side + " provider failure marker")
                        text = text.removeprefix(prefix)
                if category == "invalid":
                    token = "unconvertible-sample" if name == "invalid" else "Received arguments"
                    check(token in text, side == "pi", side + " validation result disclosure")
                    if side == "rust":
                        check("schema validation failed:" in text, True, side + " validation diagnostic")
                else:
                    expected = {
                        "success": "fixture tool result", "throw": "fixture recovered", "error-result": "fixture tool error",
                        "multiline": "part one\npart two", "blank": "" if family == "google" else "(no tool output)",
                        "image": "fixture image",
                    }[case["action"]]
                    if category == "deny":
                        expected = "Fixture policy denied the call."
                    if category == "veto":
                        expected = "Fixture veto blocked the call."
                    check(text, expected, side + " provider result content")
                    if case["action"] == "image":
                        check(output, [
                            {"type": "input_text", "text": "fixture image"},
                            {"type": "input_image", "detail": "auto", "image_url":
                             "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aLK0AAAAASUVORK5CYII="},
                        ], side + " image result parts")
    return {"observations": evidence, "retained": dict(retained), "defects": defects}


def verify_mutations(cases, rows):
    """Reject regressions even when both observers return the same bad data."""
    by_id = {row["id"]: (case, row) for case, row in zip(cases, rows)}
    verified = []

    def rejects(case_id, mutate, label):
        if case_id not in by_id:
            return
        case, initial = by_id[case_id]
        row = deepcopy(initial)
        mutate(row)
        defects = compare([case], [row])["defects"]
        if label not in {defect["check"] for defect in defects}:
            raise AssertionError("mutation escaped: " + label)
        verified.append(label)

    try:
        compare(cases, rows[:-1])
    except ValueError:
        verified.append("missing scenario")
    else:
        raise AssertionError("missing scenario escaped")

    def execute_denied(row):
        row["rust"]["observed"]["trace"].append(["execute", "fixture01", {}, "Fixture lookup"])

    def authorize_raw(row):
        auth = next(entry for entry in row["rust"]["observed"]["trace"] if entry[0] == "authorize")
        auth[1] = {"value": "42.1"}

    def reorder_progress(row):
        trace = row["rust"]["observed"]["trace"]
        after = next(i for i, entry in enumerate(trace) if entry[0] == "after")
        trace[after - 1], trace[after] = trace[after], trace[after - 1]

    def change_both_schemas(row):
        for side in ("pi", "rust"):
            row[side]["wire"][0]["body"]["tools"][0]["function"]["parameters"]["required"] = []

    def wrong_result_id(row):
        output = row["rust"]["wire"][-1]["body"]["input"]
        next(item for item in output if item.get("type") == "function_call_output")["call_id"] = "unrelated"

    def leak_diagnostic(row):
        row["rust"]["wire"][-1]["body"]["messages"][-1]["content"] += " unconvertible-sample"

    def remove_result_image(row):
        output = row["rust"]["wire"][-1]["body"]["input"]
        next(item for item in output if item.get("type") == "function_call_output")["output"].pop()

    def fail_strict_open(row):
        route = by_id[row["id"]][0]["route"]
        row["rust"]["wire"].append({
            "kind": "http", "method": "POST", "path": route["path"],
            "headers": {"authorization": "Bearer " + route["key"]}, "body": {},
        })

    rejects("openai-chat-sse/deny", execute_denied, "rust authorization, execution, and after-hook order")
    rejects("openai-chat-sse/allow", authorize_raw, "rust exact authorized arguments")
    rejects("openai-chat-sse/allow", reorder_progress, "rust progress, hooks, and completion")
    rejects("openai-chat-sse/allow", change_both_schemas, "rust plain Schema")
    rejects("openai-responses-sse/allow", wrong_result_id, "rust provider call/result ID")
    rejects("openai-chat-sse/invalid", leak_diagnostic, "rust validation result disclosure")
    rejects("openai-responses-sse/image-result", remove_result_image, "rust image result parts")
    rejects("openai-chat-sse/strict-bare-const-require", fail_strict_open, "rust model request count")
    return verified
