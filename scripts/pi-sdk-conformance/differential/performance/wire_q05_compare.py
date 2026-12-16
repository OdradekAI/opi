"""Admit only the Q05 requests and fully consumed outcomes checked before timing."""

from copy import deepcopy
import re

from lifecycle.replay_telemetry import require


def normalized_request(wire, fixture, workload, runtime):
    route = fixture["route"]
    api = route["api"]
    headers = wire["headers"]
    auth = route["auth"]
    if auth == "sigv4":
        authorization = headers.get("authorization", "")
        authority = r"(?::authority;)?" if route.get("http2") else ""
        require(bool(re.fullmatch(
            r"AWS4-HMAC-SHA256 Credential=Q05FIXTUREACCESS/\d{8}/us-west-2/bedrock/aws4_request,\s*"
            rf"SignedHeaders={authority}[\w;-]+,\s*Signature=[\da-f]{{64}}", authorization,
        )), True, "signed Bedrock request")
        require(headers.get("x-amz-security-token"), "q05-fixture-session", "Bedrock session token")
    elif auth in ("bearer", "codex"):
        require(headers.get("authorization"), f"Bearer {route['key']}", "request bearer")
    else:
        require(headers.get(auth), route["key"], "request API key")
    if auth == "codex":
        require(headers.get("chatgpt-account-id"), "acct-q05", "Codex account")
        compressed = "zstd" if runtime == "pi" and wire["kind"] == "http" else None
        require(headers.get("content-encoding"), compressed, "Codex request encoding")
    if api == "anthropic-messages":
        require(headers.get("anthropic-version"), "2023-06-01", "Anthropic API version")
    body = deepcopy(wire["body"])
    limit = fixture["max_tokens"]
    if route["family"] == "google":
        require(body["generationConfig"]["maxOutputTokens"], limit, "Google output limit")
        require(body["contents"][0]["parts"][0]["text"], fixture["prompt"], "Google prompt")
    elif route["family"] == "bedrock":
        require(body["inferenceConfig"]["maxTokens"], limit, "Bedrock output limit")
        require(body["messages"][0]["content"], [{"text": fixture["prompt"]}], "Bedrock prompt")
    elif route["family"] == "pi":
        require(body["model"], route["model"], "gateway model")
        require(body["options"], {"cacheRetention": "none", "maxTokens": limit}, "gateway options")
    else:
        require(body["model"], route["model"], "request model")
        field = {
            "openai-completions": "max_completion_tokens",
            "mistral-conversations": "max_tokens",
            "anthropic-messages": "max_tokens",
        }.get(api, "max_output_tokens")
        require(body[field], limit, "request output limit")
        require(body["stream"], True, "streaming request")
    if wire["kind"] == "upgrade":
        require(body["type"], "response.create", "WebSocket request")
    if route["family"] == "pi":
        messages = body["context"]["messages"]
        tools = messages[0].get("toolsAdded")
    else:
        messages = body.get("input", body.get("messages", []))
        tools = body.get("tools") or body.get("toolConfig")
    if workload == "tools":
        require(bool(tools), True, "declared lookup tool")
        require("lookup" in str(tools) and "Look up a value" in str(tools) and "value" in str(tools),
                True, "declared lookup schema")
    else:
        require(bool(tools), False, "tool-free text, error and cancel calls")

    # These adapters admit equivalent single-string and one-text-part requests.
    if api in ("openai-completions", "mistral-conversations", "openai-responses",
               "azure-openai-responses", "pi-messages"):
        user, = [message for message in messages if message["role"] == "user"]
        kind = "input_text" if "input" in body else "text"
        if runtime == "pi":
            require(user["content"], [{"type": kind, "text": fixture["prompt"]}], "Pi text block encoding")
            user["content"] = fixture["prompt"]
        else:
            require(user["content"], fixture["prompt"], "Rust single-string encoding")
    return body


def semantic_outcome(trace, fixture, workload, runtime):
    result = trace["result"].copy()
    route = fixture["route"]
    expected = {"text": "stop", "tools": "tool_use", "error": "error", "cancel": "aborted"}[workload]
    require(result["stop"], expected, "terminal reason")
    require(trace["eof"], True, "consumed EOF")
    events = trace["events"]
    error = workload in ("error", "cancel")
    require(events[0], ["start"], "stream start")
    require(events[-1], ["error" if error else "done", expected], "terminal event")
    require(sum(event[0] in ("error", "done") for event in events), 1, "one terminal")
    require(trace["delivery"], "typed-failure" if runtime == "rust" and error else "message", "result delivery")
    provider = route.get("rust_result_provider", route["provider"]) if runtime == "rust" else route["provider"]
    require((result["provider"], result["model"], result["api"]), (provider, route["model"], route["api"]),
            "result route")
    result["provider"] = route["provider"]
    require(result["cost"], [0] * 5, "zero-price fixture")
    if workload == "tools":
        ids = []
        for index, entry in enumerate(result["content"]):
            kind, (tool_id, name, arguments) = entry
            require((kind, name, arguments), ("tool_call", "lookup", {"value": index}), "tool outcome")
            ids.append(tool_id)
        require(len(set(ids)), 4, "four distinct tool IDs")
        ends = [entry[2] for entry in events if entry[0] == "tool_call_end"]
        require(ends, [entry[1] for entry in result["content"]], "tool events carry final ordered arguments")
    else:
        text = fixture["text"] if workload == "text" else fixture["first_chunk"]
        if workload == "cancel" and fixture["cancel_on_start"]:
            text = ""
        require(result["content"], [["text", text]] if text else [], "final text including partial outcome")
        require("".join(event[2] for event in events if event[0] == "text_delta"), text, "consumed deltas")
        if workload == "text":
            require(events, [["start"], ["text_start", 0],
                             *[["text_delta", 0, chunk] for chunk in fixture["chunks"]],
                             ["text_end", 0, text], ["done", "stop"]], "four output chunks in order")
    usage = result["usage"]
    if usage[-1] is None:
        require(runtime, "rust", "only Rust preserves an unreported total")
        require(error or route["family"] == "anthropic", True, "unreported total only where fixture omits it")
        result["usage"] = [*usage[:4], sum(usage[:4])]
    if error:
        require(bool(result["error"]), True, "error diagnostics present")
        if runtime == "rust":
            require(bool(trace["cause"]), True, "typed failure cause")
        result["error"] = None
        if workload == "error" and route["auth"] == "codex" and runtime == "rust":
            require(result["raw_stop"], "failed", "native Codex failure status")
            result["raw_stop"] = None
    else:
        require(result["error"], None, "successful result has no failure diagnostic")
        require(result["usage"], [10, 5, 0, 0, 15], "fixture token usage")
    return events, result


def compare(row, fixture):
    workload = row["workload"]
    for pi, rust in zip(row["pi"]["peer"]["wire"], row["rust"]["peer"]["wire"], strict=True):
        require(normalized_request(rust, fixture, workload, "rust"),
                normalized_request(pi, fixture, workload, "pi"), "decoded request equality")
    for pi, rust in zip(row["pi"]["traces"], row["rust"]["traces"], strict=True):
        require(semantic_outcome(rust, fixture, workload, "rust"),
                semantic_outcome(pi, fixture, workload, "pi"), "ordered paired terminal outcome")
