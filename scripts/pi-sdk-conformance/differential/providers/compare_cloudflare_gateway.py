"""Check Cloudflare Gateway requests and terminal results against the pinned scenarios."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash
from providers.replay_cloudflare_gateway import (
    ACCOUNT, AMBIENT, BINDING_HOST, BINDING_PATH, GATEWAY_HOST, GATEWAY_ID, KEY,
    PROFILES, PULSES, RAW_IDS, REST_HOST, SENTINEL, TAG, plan, write,
)
from lifecycle.replay_telemetry import require


MESSAGES = "anthropic-messages"
CHAT = "openai-completions"
RESPONSES = "openai-responses"
ENDPOINT = {MESSAGES: "/v1/messages?beta=true", CHAT: "/chat/completions", RESPONSES: "/responses"}
RESPONSE_ID = {MESSAGES: "fixture-answer", CHAT: "dispatch-chat", RESPONSES: "dispatch-response"}
ANSWER = "fixture answer"
USER = "Gateway fixture"
LOCAL_HEADERS = {"accept", "accept-encoding", "accept-language", "connection", "content-length",
                 "transfer-encoding", "user-agent", "anthropic-dangerous-direct-browser-access",
                 "sec-fetch-mode"}
TERMINAL_ONLY = {"pre-cancel", "auth"}
ROUNDS = range(1, 4)


def catalog_base(case):
    if case["mode"] == "rest":
        return f"https://{REST_HOST}/client/v4/accounts/{{{ACCOUNT}}}/ai/v1"
    return f"https://{GATEWAY_HOST}/v1/{{{ACCOUNT}}}/{{{GATEWAY_ID}}}" + case["route"]


def response_headers(id, mime):
    return {"content-type": mime, "cf-aig-log-id": "log-" + id, "x-request-id": "req-" + id}


def application_headers(wire):
    return {name: value for name, value in wire["headers"].items()
            if name not in LOCAL_HEADERS and not name.startswith("x-stainless-")}


def expected_route(case):
    scope = AMBIENT.copy()
    options = case.get("options", {})
    stored = case.get("stored", {}) if "apiKey" not in options else {}
    scope.update(stored.get("env", {}))
    scope.update(options.get("env", {}))
    key = options.get("apiKey", stored.get("key", scope[KEY]))
    mode = case["mode"]
    if mode == "binding":
        path = BINDING_PATH + case["route"] + ENDPOINT[case["api"]]
        return BINDING_HOST, path, {"cf-aig-authorization": "Bearer " + SENTINEL}
    base = case.get("base", catalog_base(case))
    for name in (ACCOUNT, GATEWAY_ID):
        base = base.replace("{" + name + "}", scope[name])
    host, _, path = base.removeprefix("https://").partition("/")
    header = "authorization" if mode == "rest" else "cf-aig-authorization"
    return host, "/" + path + ENDPOINT[case["api"]], {header: f"Bearer {key}"}


def expected_body(case, runtime):
    api = case["api"]
    body = {"model": case["model"], "stream": True}
    if api == RESPONSES:
        content = [{"type": "input_text", "text": USER}] if runtime == "pi" else USER
        return body | {"input": [{"role": "user", "content": content}], "max_output_tokens": 256, "store": False}
    content = [{"type": "text", "text": USER}] if runtime == "pi" or api == MESSAGES else USER
    body |= {"messages": [{"role": "user", "content": content}], "thinking": {"type": "disabled"}}
    limit = "max_completion_tokens" if case["mode"] == "rest" else "max_tokens"
    body[limit] = 256
    if api == CHAT:
        body["stream_options"] = {"include_usage": True}
    return body


def check_wire(case, wire, runtime):
    id = case["id"]
    host, path, auth = expected_route(case)
    expected = auth | {"host": host, TAG: id, "content-type": "application/json", "cf-aig-metadata": '{"test":"sdk-pair"}'}
    if case["api"] == MESSAGES:
        expected["anthropic-version"] = "2023-06-01"
    require(wire["method"], "POST", f"{id} method")
    require(wire["path"], path, f"{id} URL and query")
    require(wire["authority"], f"{host}:443" if runtime == "rust" and case["mode"] != "binding" else None,
            f"{id} tunnel authority")
    require(application_headers(wire), expected, f"{id} provider headers")
    require(wire["body"], expected_body(case, runtime), f"{id} complete model JSON")
    require(json.loads(bytes.fromhex(wire["bodyBytes"])), wire["body"], f"{id} raw body")
    require(wire["status"], 401 if case["stage"] == "http" else 200, f"{id} status")
    if case["stage"] == "cancel":
        require(wire.get("release") in {"eof", "reset"}, True, f"{id} peer release")
        require(0 <= wire["releasePulses"] <= PULSES, True, f"{id} keepalive bound")
    else:
        require(wire.get("release"), None, f"{id} unexpected cancel accounting")


def check_outcome(case, row, runtime):
    id, api, stage = case["id"], case["api"], case["stage"]
    require(row["api"], api, f"{id} API selection")
    require(row["catalogBase"], catalog_base(case), f"{id} catalog base")
    payload = ["payload", case["model"]]
    response = ["response", 401, response_headers(id, "application/json")] if stage == "http" else [
        "response", 200, response_headers(id, "text/event-stream")]
    trace = [payload, response]
    usage = [0, 0, 0, 0, 0]
    text, response_id = "", None
    if stage in TERMINAL_ONLY:
        trace = [payload] if runtime == "pi" and case["mode"] == "binding" and api != MESSAGES and stage == "pre-cancel" else []
        trace.append("error")
    elif stage == "http":
        trace.append("error")
    else:
        trace.extend(["start", "text_start", ["text_delta", ANSWER]])
        text, response_id = ANSWER, RESPONSE_ID[api]
        if stage == "cancel":
            if api == CHAT:
                trace.append("text_end")
            if api == MESSAGES:
                usage = [12, 0, 0, 0, 12]
            trace.append("error")
        else:
            trace.extend(["text_end", "done"])
            usage = [12, 3, 0, 0, 15]
    stop = ("aborted" if stage in {"cancel", "pre-cancel"} else
            "error" if stage in {"http", "auth"} else "stop")
    require(row["trace"], trace, f"{id} callback and event order")
    require([row["stop"], row["text"], row["responseId"], row["usage"]],
            [stop, text, response_id, usage], f"{id} terminal outcome and usage")
    error = row["error"]
    if stop == "stop":
        require(error, None, f"{id} success diagnostic")
    elif stop == "aborted":
        expected = ("aborted",) if runtime == "rust" else ("abort", "before a terminal response event")
        require(any(fragment in error.lower() for fragment in expected), True, f"{id} cancellation diagnostic")
    elif stage == "auth":
        marker = "not configured" if runtime == "pi" else "credential needed"
        require(marker in error and case["provider"] in error, True, f"{id} local auth diagnostic")
    else:
        marker = "401" if runtime == "pi" else "authentication failed"
        require(marker in error, True, f"{id} HTTP auth diagnostic")


def check_raw(binding, wire, runtime):
    if runtime == "pi":
        require((binding["bindingClass"], binding["fetchType"]), ("Ai", "function"), "workerd real AI binding")
        require(binding["failure"], {"type": "TypeError", "message": "createAiBindingFetch: the AI binding does not expose fetch()"},
                "missing fetch fails at construction")
    require([row["id"] for row in binding["rows"]], list(RAW_IDS), "raw binding outcome order")
    for index, row in enumerate(binding["rows"]):
        id = row["id"]
        request = wire[id]
        method, status = ("PUT", 202) if index == 0 else ("GET", 418)
        mime, body = ("application/octet-stream", b"\x04\x03\x02\x01") if index == 0 else (
            "application/json", b'{"success":false,"errors":[{"code":7003}]}')
        if runtime == "pi":
            require((row["sameRequest"], row["sameResponse"]), (True, True), f"{id} object identity")
        require((row["status"], request["status"]), (status, status), f"{id} status preserved")
        require(row["headers"], response_headers(id, mime), f"{id} response headers preserved")
        require(row["body"], list(body), f"{id} response body bytes")
        require((request["method"], request["path"], request["authority"]),
                (method, f"{BINDING_PATH}/openai/raw?repeat=one&repeat=two%2Fthree", None), f"{id} method/query")
        headers = {"host": BINDING_HOST, TAG: id, "cf-aig-authorization": f"Bearer {SENTINEL}"}
        if index == 0:
            headers["content-type"] = mime
            require(request["headers"].get("transfer-encoding"), "chunked", f"{id} streamed request")
        require(application_headers(request), headers, f"{id} request headers")
        require(request["bodyBytes"], "00ff0d0a" if index == 0 else "", f"{id} raw request body bytes")


def validate(capture, runtime, profile):
    require((capture["runtime"], capture["profile"]), (runtime, profile), "capture identity")
    require(capture["peerErrors"], [], "fixture peer errors")
    cases = plan()["cases"]
    expected_rows = [case["id"] for case in cases]
    rows = capture["sdk"]["rows"]
    require([row["id"] for row in rows], expected_rows, "executed SDK scenario order")
    expected_wire = [case["id"] for case in cases if case["stage"] not in TERMINAL_ONLY] + list(RAW_IDS)
    observed = capture["bindingWire"] + capture["tunnelWire"]
    ordered = sorted(observed, key=lambda row: row["arrival"])
    require([row["arrival"] for row in ordered], list(range(1, len(expected_wire) + 1)), "wire arrival sequence")
    require([row["id"] for row in ordered], expected_wire, "actual dispatch order and zero-send cases")
    wire = {row["id"]: row for row in ordered}
    for case, row in zip(cases, rows, strict=True):
        check_outcome(case, row, runtime)
        if case["stage"] not in TERMINAL_ONLY:
            check_wire(case, wire[case["id"]], runtime)
    check_raw(capture["sdk"]["binding"], wire, runtime)
    return {"cases": len(rows) + len(RAW_IDS), "requests": len(wire), "cancellations": sum("release" in row for row in ordered),
            "keepalivePulses": {row["id"]: row["releasePulses"] for row in ordered if "release" in row}}


def read_capture(location):
    return json.loads((location / "trace.json").read_bytes())


def verify(baseline, paired):
    manifest = {"baselines": [], "pairs": []}
    for profile in PROFILES:
        for round in ROUNDS:
            path = baseline / profile / str(round)
            capture = read_capture(path)
            baseline_summary = validate(capture, "pi", profile)
            manifest["baselines"].append({"profile": profile, "round": round, "captureSha256": file_hash(path / "trace.json"),
                                          "programsSha256": capture["programsSha256"], **baseline_summary})
    program_hashes = {row["programsSha256"] for row in manifest["baselines"]}
    require(len(program_hashes), 1, "one bundled release across baseline profiles")
    for profile in PROFILES:
        for round in ROUNDS:
            run = paired / profile / str(round)
            outcome = {"profile": profile, "round": round}
            for runtime in ("pi", "rust"):
                path = run / runtime
                capture = read_capture(path)
                require(capture["programsSha256"] in program_hashes, True, "same baseline and paired bundles")
                summary = validate(capture, runtime, profile)
                outcome[runtime] = {"captureSha256": file_hash(path / "trace.json"), "nativeSha256": capture["nativeSha256"], **summary}
            manifest["pairs"].append(outcome)
    require(len({row["rust"]["nativeSha256"] for row in manifest["pairs"]}), 1, "one native release per OS")
    return manifest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("paired", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    write(args.output, verify(args.baseline, args.paired))


if __name__ == "__main__":
    main()
